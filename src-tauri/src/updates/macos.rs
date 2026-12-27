//! Install only the signed universal application, never the manual-install DMG.
//! Keep staging on the application's volume so the two bundles can be exchanged
//! atomically without removing the running copy or requesting administrator access.
use flate2::read::GzDecoder;
use std::{
    ffi::CString,
    fs,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Component, Path, PathBuf},
    process::Command,
};
use tauri::{AppHandle, Manager};
use tempfile::TempDir;

const EXECUTABLE: &str = "feishu-desktop";
const MAX_EXPANDED: u64 = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MOVE_APP: &str = "请将应用移到可写的「应用程序」文件夹，重新打开后再安装更新";

fn bundle_path(executable: &Path) -> Result<&Path, String> {
    let bundle = executable.ancestors().nth(3).ok_or(MOVE_APP)?;
    if bundle.extension().is_none_or(|ext| ext != "app")
        || bundle.join("Contents/MacOS").join(EXECUTABLE) != executable
        || bundle
            .components()
            .any(|part| part.as_os_str() == "AppTranslocation")
    {
        return Err(MOVE_APP.into());
    }
    Ok(bundle)
}

fn check_identity(bundle: &Path, identifier: &str, version: &str) -> Result<(), String> {
    let info: plist::Dictionary = plist::from_file(bundle.join("Contents/Info.plist"))
        .map_err(|e| format!("无法读取 Mac 应用信息：{e}"))?;
    for (field, expected) in [
        ("CFBundleIdentifier", identifier),
        ("CFBundleShortVersionString", version),
        ("CFBundleExecutable", EXECUTABLE),
        ("CFBundlePackageType", "APPL"),
    ] {
        if info.get(field).and_then(plist::Value::as_string) != Some(expected) {
            return Err(format!("Mac 应用信息不匹配（{field}），已停止更新"));
        }
    }
    let executable = bundle.join("Contents/MacOS").join(EXECUTABLE);
    let metadata = fs::symlink_metadata(executable).map_err(|_| "Mac 更新包缺少可执行文件")?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err("Mac 更新包中的程序不可执行".into());
    }
    Ok(())
}

fn check_signature(bundle: &Path) -> Result<(), String> {
    // codesign is available without Xcode Command Line Tools, unlike lipo.
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        _ => return Err("当前 Mac 架构不受支持".into()),
    };
    let result = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", "--deep", "--arch", arch])
        .arg(bundle)
        .output()
        .map_err(|e| format!("无法检查 Mac 应用签名：{e}"))?;
    if !result.status.success() {
        return Err("Mac 应用签名或处理器架构校验失败".into());
    }
    Ok(())
}

// The Tauri bundle for this client consists only of directories and regular
// files. Reject links, extra roots and paths outside that bundle before unpacking.
fn extract(bytes: &[u8], directory: &Path) -> Result<PathBuf, String> {
    let mut archive = tar::Archive::new(GzDecoder::new(bytes).take(MAX_EXPANDED + 1));
    archive.set_overwrite(false);
    let mut root = None;
    let mut remaining = MAX_EXPANDED;
    let invalid = |e| format!("Mac 更新包解压失败：{e}");
    for (index, entry) in archive.entries().map_err(invalid)?.enumerate() {
        let mut entry = entry.map_err(invalid)?;
        let kind = entry.header().entry_type();
        if !kind.is_dir() && !kind.is_file() {
            return Err("Mac 更新包包含不支持的文件类型".into());
        }
        if index >= MAX_ENTRIES || entry.size() > remaining {
            return Err("Mac 更新包解压后超过允许大小或文件数量".into());
        }
        remaining -= entry.size();
        let path = entry.path().map_err(invalid)?;
        let mut parts = path.components();
        let Some(Component::Normal(first)) = parts.next() else {
            return Err("Mac 更新包路径无效".into());
        };
        let bundle = directory.join(first);
        if bundle.extension().is_none_or(|ext| ext != "app")
            || root.as_ref().is_some_and(|path| path != &bundle)
            || parts.any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err("Mac 更新包必须只包含一个应用".into());
        }
        root.get_or_insert(bundle);
        if !entry.unpack_in(directory).map_err(invalid)? {
            return Err("Mac 更新包路径越界".into());
        }
    }
    root.ok_or_else(|| "Mac 更新包为空".into())
}

fn stage(bytes: &[u8], temp: &TempDir, identifier: &str, version: &str) -> Result<PathBuf, String> {
    let bundle = extract(bytes, temp.path())?;
    check_identity(&bundle, identifier, version)?;
    check_signature(&bundle)?;
    Ok(bundle)
}

pub(super) fn validate_archive(
    bytes: &[u8],
    identifier: &str,
    version: &str,
) -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|e| format!("无法创建更新校验目录：{e}"))?;
    stage(bytes, &temp, identifier, version)?;
    Ok(())
}

fn swap_bundles(current: &Path, staged: &Path) -> io::Result<()> {
    let from = CString::new(current.as_os_str().as_bytes())?;
    let to = CString::new(staged.as_os_str().as_bytes())?;
    // Both absolute paths are owned NUL-terminated strings for the duration of
    // this syscall. RENAME_SWAP either exchanges both names or changes neither.
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn replace(
    current: &Path,
    staged: &Path,
    temp: TempDir,
    verify: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    swap_bundles(current, staged).map_err(|e| format!("无法替换应用：{e}。{MOVE_APP}"))?;
    if let Err(error) = verify(current) {
        if let Err(rollback) = swap_bundles(current, staged) {
            let backup = temp.keep();
            return Err(format!(
                "{error}。未能还原旧版（{rollback}），备份保留在 {}",
                backup.display()
            ));
        }
        return Err(format!("{error}。已还原旧版"));
    }
    Ok(())
}

pub(super) fn install(app: &AppHandle, bytes: &[u8], version: &str) -> Result<(), String> {
    let executable = tauri::process::current_binary(&app.env()).map_err(|_| MOVE_APP)?;
    let current = bundle_path(&executable)?;
    let parent = current.parent().ok_or(MOVE_APP)?;
    let identifier = &app.config().identifier;
    let temp = tempfile::Builder::new()
        .prefix(".feishu-update-")
        .tempdir_in(parent)
        .map_err(|_| MOVE_APP)?;
    let staged = stage(bytes, &temp, identifier, version)?;
    check_identity(current, identifier, &app.package_info().version.to_string())?;
    replace(current, &staged, temp, |installed| {
        check_identity(installed, identifier, version)?;
        check_signature(installed)
    })?;
    // Let the Tauri exit event release the single-instance socket first.
    app.request_restart();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use tar::{Builder, EntryType, Header};

    fn archive(entries: &[(&str, EntryType)]) -> Vec<u8> {
        let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for &(path, kind) in entries {
            let mut header = Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o755);
            header.set_entry_type(kind);
            if kind.is_symlink() {
                header.set_link_name("../outside").unwrap();
            }
            // Supply raw tar path bytes so the test can represent a parent component.
            header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            builder.append(&header, io::empty()).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn only_installed_app_paths_are_eligible() {
        let path = Path::new("/Applications/飞书 文档.app/Contents/MacOS/feishu-desktop");
        assert_eq!(
            bundle_path(path).unwrap(),
            Path::new("/Applications/飞书 文档.app")
        );
        for path in [
            "/tmp/feishu-desktop",
            "/tmp/Other/Contents/MacOS/feishu-desktop",
            "/tmp/Bad.app/Contents/MacOS/other",
            "/private/var/folders/AppTranslocation/random/App.app/Contents/MacOS/feishu-desktop",
        ] {
            assert!(bundle_path(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn unpack_accepts_one_app_and_rejects_links_and_escaping_paths() {
        let dir = tempfile::tempdir().unwrap();
        let valid = archive(&[("飞书.app/Contents/Info.plist", EntryType::Regular)]);
        let app = extract(&valid, dir.path()).unwrap();
        assert!(app.join("Contents/Info.plist").is_file());
        for entries in [
            vec![("bad.app/../outside", EntryType::Regular)],
            vec![("bad.app/Contents/escape", EntryType::Symlink)],
            vec![("bad.app/Contents/escape", EntryType::Link)],
            vec![("outside", EntryType::Regular)],
            vec![
                ("a.app", EntryType::Directory),
                ("b.app", EntryType::Directory),
            ],
        ] {
            let temp = tempfile::tempdir().unwrap();
            assert!(extract(&archive(&entries), temp.path()).is_err());
            assert!(!temp.path().join("outside").exists());
        }
        assert!(extract(&valid[..valid.len() / 2], dir.path()).is_err());
    }

    #[test]
    fn reject_wrong_app_version_identity_or_non_executable_program() {
        let bundle = tempfile::tempdir().unwrap();
        let contents = bundle.path().join("Contents");
        fs::create_dir_all(contents.join("MacOS")).unwrap();
        let binary = contents.join("MacOS").join(EXECUTABLE);
        fs::write(&binary, b"not executable").unwrap();
        let info = plist::plist_dict! {
            "CFBundleIdentifier": "example.client",
            "CFBundleShortVersionString": "2.0.0",
            "CFBundlePackageType": "APPL",
            "CFBundleExecutable": EXECUTABLE,
        };
        plist::to_file_xml(contents.join("Info.plist"), &info).unwrap();
        assert!(check_identity(bundle.path(), "example.client", "2.0.0").is_err());
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        check_identity(bundle.path(), "example.client", "2.0.0").unwrap();
        assert!(check_identity(bundle.path(), "example.other", "2.0.0").is_err());
        assert!(check_identity(bundle.path(), "example.client", "2.0.1").is_err());
        assert!(check_signature(bundle.path()).is_err());
    }

    #[test]
    fn exchange_rolls_back_on_validation_failure_and_preserves_adjacent_data() {
        let parent = tempfile::tempdir().unwrap();
        let current = parent.path().join("飞书 文档.app");
        let preferences = parent.path().join("updates.json");
        fs::create_dir(&current).unwrap();
        fs::write(current.join("original"), b"old").unwrap();
        fs::write(&preferences, b"unchanged").unwrap();

        let attempt = |succeed: bool| {
            let staging = tempfile::tempdir_in(parent.path()).unwrap();
            let next = staging.path().join("new.app");
            fs::create_dir(&next).unwrap();
            fs::write(next.join("replacement"), b"new").unwrap();
            replace(&current, &next, staging, |installed| {
                assert_eq!(fs::read(installed.join("replacement")).unwrap(), b"new");
                if succeed {
                    Ok(())
                } else {
                    Err("test failure".into())
                }
            })
        };
        assert!(attempt(false).unwrap_err().contains("已还原"));
        assert_eq!(fs::read(current.join("original")).unwrap(), b"old");
        assert!(swap_bundles(&current, &parent.path().join("missing")).is_err());
        assert!(current.join("original").is_file());
        attempt(true).unwrap();
        assert!(!current.join("original").exists());
        assert!(current.join("replacement").is_file());
        assert_eq!(fs::read(preferences).unwrap(), b"unchanged");
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 2);
    }
}
