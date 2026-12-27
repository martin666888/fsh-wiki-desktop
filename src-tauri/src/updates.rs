//! Tauri discovers and downloads updates. Reverify the signed, version-bound
//! package from local storage before installing, including after an offline restart.
#[cfg(target_os = "macos")]
mod macos;

#[cfg(any(windows, test))]
use std::io::Read;
use std::{fs, future::Future, path::Path, sync::Mutex, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::future::{select, AbortHandle, Abortable, Either};
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Error as UpdaterError, Update, UpdaterExt};
use tokio::sync::oneshot;

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const CACHE_SCHEMA: u32 = 1;
const MAX_PACKAGE_BYTES: usize = 128 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = (MAX_PACKAGE_BYTES as u64 * 4 / 3) + 1024 * 1024;
const NSIS_HEADER: &[u8] = b"\xef\xbe\xad\xdeNullsoftInst";

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Installer {
    Nsis,
    MacosApp,
}

const INSTALLER: Installer = if cfg!(target_os = "macos") {
    Installer::MacosApp
} else {
    Installer::Nsis
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UpdatePrefs {
    auto_check: bool,
    auto_download: bool,
}

impl Default for UpdatePrefs {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_download: cfg!(target_os = "macos"),
        }
    }
}

#[derive(Clone, Serialize, Default)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum UpdateStatus {
    #[default]
    Idle,
    Unavailable,
    NoPackage,
    Checking,
    UpToDate {
        checked_at: i64,
    },
    Available {
        version: String,
    },
    Downloading {
        version: String,
        received: u64,
        total: Option<u64>,
    },
    Downloaded {
        version: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
    },
    Installing {
        version: String,
    },
    Error {
        message: String,
    },
}

/// One atomic file contains both metadata and package. An interrupted write can
/// never leave a new manifest referring to an incomplete or different package.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CachedPackage {
    schema: u32,
    version: String,
    signature: String,
    download_url: String,
    installer: Installer,
    package_base64: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OperationKind {
    Check,
    Download,
    Install,
}

struct ActiveOperation {
    id: u64,
    kind: OperationKind,
    cancel: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct UpdateInner {
    status: UpdateStatus,
    pending: Option<Update>,
    // Keep the payload on disk. Installation must always verify a fresh read.
    cached_version: Option<String>,
    prefs: UpdatePrefs,
    active: Option<ActiveOperation>,
    sequence: u64,
}

impl UpdateInner {
    fn begin(
        &mut self,
        kind: OperationKind,
        status: UpdateStatus,
    ) -> Result<(u64, oneshot::Receiver<()>), String> {
        if self.active.is_some() {
            return Err("另一个更新操作正在进行".into());
        }
        self.sequence += 1;
        let (tx, rx) = oneshot::channel();
        self.active = Some(ActiveOperation {
            id: self.sequence,
            kind,
            cancel: Some(tx),
        });
        self.status = status;
        Ok((self.sequence, rx))
    }

    fn is_current(&self, id: u64) -> bool {
        self.active.as_ref().is_some_and(|op| op.id == id)
    }

    fn may_download_after(&self, id: u64) -> bool {
        self.sequence == id && self.active.is_none() && self.prefs.auto_download
    }

    fn cancel(&mut self) -> Result<(), String> {
        if self
            .active
            .as_ref()
            .is_some_and(|op| op.kind == OperationKind::Install)
        {
            return Err("安装已开始，无法取消".into());
        }
        // Invalidate the handoff between a completed check and auto-download.
        self.sequence += 1;
        if let Some(mut operation) = self.active.take() {
            if let Some(cancel) = operation.cancel.take() {
                let _ = cancel.send(());
            }
            self.status = self.resting_status(None);
        }
        Ok(())
    }

    fn resting_status(&self, notice: Option<String>) -> UpdateStatus {
        if let Some(version) = &self.cached_version {
            UpdateStatus::Downloaded {
                version: version.clone(),
                notice,
            }
        } else if let Some(update) = &self.pending {
            UpdateStatus::Available {
                version: update.version.clone(),
            }
        } else {
            UpdateStatus::Idle
        }
    }
}

pub struct UpdateState(Mutex<UpdateInner>);

impl UpdateState {
    pub fn new() -> Self {
        let prefs = fs::read(crate::data_dir().join("updates.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self(Mutex::new(UpdateInner {
            prefs,
            ..UpdateInner::default()
        }))
    }
}

fn emit_status(app: &AppHandle) {
    let status = app.state::<UpdateState>().0.lock().unwrap().status.clone();
    // The remote document WebViews must never receive application IPC events.
    let _ = app.emit_to("ui", "update-status", &status);
    let _ = app.emit_to("settings", "update-status", &status);
}

fn cache_path() -> std::path::PathBuf {
    crate::data_dir().join("update").join("pending.json")
}

fn configured_public_key(app: &AppHandle) -> Result<String, String> {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|value| value.get("pubkey"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "更新签名公钥未配置".into())
}

fn decode_text(value: &str, description: &str) -> Result<String, String> {
    let bytes = STANDARD
        .decode(value)
        .map_err(|_| format!("{description}格式无效"))?;
    String::from_utf8(bytes).map_err(|_| format!("{description}编码无效"))
}

fn verify_signed_bytes(
    bytes: &[u8],
    version: &str,
    signature: &str,
    key: &str,
) -> Result<(), String> {
    let key = PublicKey::decode(&decode_text(key, "更新公钥")?)
        .map_err(|_| "应用内的更新公钥无效，无法验证更新包")?;
    let signature = Signature::decode(&decode_text(signature, "更新签名")?)
        .map_err(|_| "更新签名无效，请重新下载")?;
    key.verify(bytes, &signature, true)
        .map_err(|_| "更新包签名校验失败，请重新下载")?;
    // Read the trusted comment only after its global signature is verified.
    let mut versions = signature
        .trusted_comment()
        .split('\t')
        .filter_map(|field| field.strip_prefix("version:"));
    let signed = versions.next().ok_or("更新签名缺少受保护的版本号")?;
    if versions.next().is_some() {
        return Err("更新签名包含多个版本号".into());
    }
    let announced = Version::parse(version).map_err(|_| "更新版本号无效")?;
    let signed =
        Version::parse(signed.trim_start_matches('v')).map_err(|_| "更新签名中的版本号无效")?;
    if signed != announced {
        return Err("更新包的签名版本与更新版本不一致".into());
    }
    Ok(())
}

fn verify_cache(
    cache: &CachedPackage,
    current: &str,
    key: &str,
    expected: Installer,
) -> Result<Vec<u8>, String> {
    if cache.schema != CACHE_SCHEMA || cache.installer != expected {
        return Err("不支持此更新缓存格式，请重新下载".into());
    }
    let version = Version::parse(&cache.version).map_err(|_| "缓存版本号无效")?;
    let current = Version::parse(current).map_err(|_| "当前版本号无效")?;
    if !version.pre.is_empty() {
        return Err("稳定更新通道不安装预发布版本".into());
    }
    if !version.cmp_precedence(&current).is_gt() {
        return Err("缓存更新不高于当前版本，已停止安装".into());
    }
    let url = tauri::Url::parse(&cache.download_url).map_err(|_| "缓存下载地址无效")?;
    if !valid_download_url(&url) {
        return Err("缓存下载地址必须使用 HTTPS".into());
    }
    if cache.package_base64.len() as u64 > MAX_CACHE_BYTES {
        return Err("更新包超过允许大小".into());
    }
    let bytes = STANDARD
        .decode(&cache.package_base64)
        .map_err(|_| "缓存更新包不完整")?;
    if bytes.len() > MAX_PACKAGE_BYTES {
        return Err("更新包超过允许大小".into());
    }
    verify_signed_bytes(&bytes, &cache.version, &cache.signature, key)?;
    match expected {
        Installer::Nsis => {
            if !bytes.starts_with(b"MZ")
                || !bytes
                    .windows(NSIS_HEADER.len())
                    .any(|part| part == NSIS_HEADER)
            {
                return Err("更新包不是受支持的 Windows NSIS 安装器".into());
            }
        }
        Installer::MacosApp => {
            if !bytes.starts_with(&[0x1f, 0x8b, 0x08]) {
                return Err("更新包不是受支持的 Mac 应用归档".into());
            }
        }
    }
    Ok(bytes)
}

fn valid_download_url(url: &tauri::Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn read_cache(path: &Path) -> Result<Option<CachedPackage>, String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法读取更新缓存：{e}")),
    };
    if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES {
        return Err("更新缓存格式或大小无效，请重新下载".into());
    }
    let bytes = fs::read(path).map_err(|e| format!("无法读取更新缓存：{e}"))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "更新缓存不完整，请重新下载".into())
}

#[cfg(any(windows, test))]
fn prepare_installer(
    path: &Path,
    cache: &CachedPackage,
    current: &str,
    key: &str,
) -> Result<std::path::PathBuf, String> {
    // Verify the cache before using its version in a filename or writing an EXE.
    let bytes = verify_cache(cache, current, key, Installer::Nsis)?;
    export_installer(path, &cache.version, &bytes)
}

#[cfg(any(windows, test))]
fn export_installer(
    path: &Path,
    version: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, String> {
    let installer = path.with_file_name(format!("setup-{version}.exe"));
    match fs::File::open(&installer) {
        Ok(file) => {
            let mut existing = Vec::new();
            file.take(bytes.len() as u64 + 1)
                .read_to_end(&mut existing)
                .map_err(|e| format!("无法准备更新：{e}"))?;
            if existing == bytes {
                return Ok(installer);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("无法准备更新：{e}")),
    }
    crate::storage::atomic_write(&installer, bytes)?;
    Ok(installer)
}

fn updates_supported(app: &AppHandle) -> bool {
    cfg!(windows)
        || (cfg!(target_os = "macos")
            && app.config().identifier != "com.webstudy.feishu-desktop.test")
}

fn validate_package(app: &AppHandle, cache: &CachedPackage) -> Result<(), String> {
    let bytes = verify_cache(
        cache,
        &app.package_info().version.to_string(),
        &configured_public_key(app)?,
        INSTALLER,
    )?;
    #[cfg(target_os = "macos")]
    macos::validate_archive(&bytes, &app.config().identifier, &cache.version)?;
    #[cfg(not(target_os = "macos"))]
    drop(bytes);
    Ok(())
}

pub fn restore_pending_on_boot(app: &AppHandle) {
    if !updates_supported(app) {
        app.state::<UpdateState>().0.lock().unwrap().status = UpdateStatus::Unavailable;
        emit_status(app);
        return;
    }
    let result = (|| {
        let Some(cache) = read_cache(&cache_path())? else {
            return Ok(None);
        };
        // A successfully installed cache is harmless; retain it without offering
        // it again. Unknown legacy files are also left untouched.
        if Version::parse(&cache.version)
            .ok()
            .is_some_and(|v| !v.cmp_precedence(&app.package_info().version).is_gt())
        {
            return Ok(None);
        }
        #[cfg(windows)]
        prepare_installer(
            &cache_path(),
            &cache,
            &app.package_info().version.to_string(),
            &configured_public_key(app)?,
        )?;
        #[cfg(not(windows))]
        validate_package(app, &cache)?;
        Ok::<_, String>(Some(cache))
    })();
    {
        let state = app.state::<UpdateState>();
        let mut inner = state.0.lock().unwrap();
        match result {
            Ok(Some(cache)) => {
                inner.cached_version = Some(cache.version);
                inner.status = inner.resting_status(None);
            }
            Ok(None) => {}
            Err(message) => inner.status = UpdateStatus::Error { message },
        }
    }
    emit_status(app);
}

#[derive(Debug)]
enum NetworkFailure {
    Cancelled,
    Failed(String),
}

async fn run_network<T>(
    future: impl Future<Output = Result<T, String>>,
    cancel: oneshot::Receiver<()>,
    timeout: Duration,
) -> Result<T, NetworkFailure> {
    match tokio::time::timeout(timeout, select(Box::pin(future), Box::pin(cancel))).await {
        Ok(Either::Left((result, _))) => result.map_err(NetworkFailure::Failed),
        Ok(Either::Right(_)) => Err(NetworkFailure::Cancelled),
        Err(_) => Err(NetworkFailure::Failed(
            "更新请求超时，可重试或稍后检查".into(),
        )),
    }
}

fn finish_failure(app: &AppHandle, id: u64, failure: NetworkFailure) {
    {
        let state = app.state::<UpdateState>();
        let mut inner = state.0.lock().unwrap();
        if !inner.is_current(id) {
            return;
        }
        inner.active = None;
        inner.status = match failure {
            NetworkFailure::Cancelled => inner.resting_status(None),
            NetworkFailure::Failed(message) if inner.cached_version.is_some() => {
                inner.resting_status(Some(message))
            }
            NetworkFailure::Failed(message) => UpdateStatus::Error { message },
        };
    }
    emit_status(app);
}

#[tauri::command]
pub fn get_update_status(app: AppHandle) -> UpdateStatus {
    app.state::<UpdateState>().0.lock().unwrap().status.clone()
}

#[tauri::command]
pub fn get_update_prefs(app: AppHandle) -> UpdatePrefs {
    app.state::<UpdateState>().0.lock().unwrap().prefs.clone()
}

#[tauri::command]
pub fn set_update_prefs(app: AppHandle, prefs: UpdatePrefs) -> Result<(), String> {
    if !updates_supported(&app) {
        return Err("此版本不支持安装正式版更新".into());
    }
    let state = app.state::<UpdateState>();
    let mut inner = state.0.lock().unwrap();
    let bytes = serde_json::to_vec_pretty(&prefs).map_err(|e| e.to_string())?;
    crate::storage::atomic_write(&crate::data_dir().join("updates.json"), &bytes)?;
    inner.prefs = prefs;
    Ok(())
}

fn updater_error(error: UpdaterError) -> String {
    match error {
        UpdaterError::SignedVersionMismatch { .. } | UpdaterError::MissingSignedVersion => {
            "更新包的签名版本与发布信息不符，已停止更新".into()
        }
        UpdaterError::Minisign(_) | UpdaterError::Base64(_) | UpdaterError::SignatureUtf8(_) => {
            "更新包签名校验失败，请重新检查更新".into()
        }
        UpdaterError::Reqwest(e) if e.is_timeout() => "更新请求超时，请稍后重试".into(),
        UpdaterError::Reqwest(_) | UpdaterError::Network(_) | UpdaterError::ReleaseNotFound => {
            "无法获取更新，请检查网络连接后重试".into()
        }
        UpdaterError::Serialization(_) => "更新清单格式无效，请稍后重试".into(),
        other => format!("无法完成更新：{other}"),
    }
}

#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<(), String> {
    if !updates_supported(&app) {
        return Err("此版本不支持安装正式版更新".into());
    }
    let (id, cancel) = {
        let state = app.state::<UpdateState>();
        let mut inner = state.0.lock().unwrap();
        // Keep the verified package installable, including when offline. Do not
        // replace it with a fresh remote release until it has been installed.
        if inner.cached_version.is_some() {
            return Ok(());
        }
        inner.begin(OperationKind::Check, UpdateStatus::Checking)?
    };
    emit_status(&app);
    let network = async {
        let updater = app
            .updater_builder()
            .timeout(CHECK_TIMEOUT)
            .version_comparator(|current, release| {
                release.version.pre.is_empty() && release.version.cmp_precedence(&current).is_gt()
            })
            .configure_client(|client| {
                client
                    .https_only(true)
                    .connect_timeout(Duration::from_secs(15))
                    .read_timeout(Duration::from_secs(30))
            })
            .build()
            .map_err(updater_error)?;
        match updater.check().await {
            Ok(Some(update)) => {
                if !valid_download_url(&update.download_url) {
                    return Err("更新包下载地址必须使用 HTTPS".into());
                }
                let status = UpdateStatus::Available {
                    version: update.version.clone(),
                };
                Ok((Some(update), status))
            }
            Ok(None) => Ok((
                None,
                UpdateStatus::UpToDate {
                    checked_at: now_millis(),
                },
            )),
            // Releases before Mac updates existed have a Windows-only platform map.
            Err(UpdaterError::TargetsNotFound(_) | UpdaterError::TargetNotFound(_))
                if cfg!(target_os = "macos") =>
            {
                Ok((None, UpdateStatus::NoPackage))
            }
            Err(error) => Err(updater_error(error)),
        }
    };
    match run_network(network, cancel, CHECK_TIMEOUT).await {
        Ok((update, status)) => {
            let auto_download = {
                let state = app.state::<UpdateState>();
                let mut inner = state.0.lock().unwrap();
                if !inner.is_current(id) {
                    return Ok(());
                }
                inner.active = None;
                inner.pending = update;
                inner.status = status;
                inner.prefs.auto_download && inner.pending.is_some()
            };
            emit_status(&app);
            if auto_download {
                // Both manual and boot checks use this one transition. A
                // cancellation between discovery and the next task invalidates
                // the sequence, so it cannot silently restart a download.
                download_update_inner(app.clone(), Some(id)).await?;
            }
        }
        Err(failure) => finish_failure(&app, id, failure),
    }
    Ok(())
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Default)]
struct DownloadProgress {
    received: u64,
    last_percent: Option<u64>,
    last_reported: u64,
}

impl DownloadProgress {
    fn add(&mut self, chunk: usize, total: Option<u64>) -> bool {
        self.received = self.received.saturating_add(chunk as u64);
        let percent = total
            .filter(|total| *total > 0)
            .map(|total| self.received.saturating_mul(100) / total);
        let report = percent != self.last_percent
            || self.last_reported == 0
            || (percent.is_none() && self.received.saturating_sub(self.last_reported) >= 64 * 1024);
        if report {
            self.last_percent = percent;
            self.last_reported = self.received;
        }
        report
    }
}

#[tauri::command]
pub async fn download_update(app: AppHandle) -> Result<(), String> {
    if !updates_supported(&app) {
        return Err("此版本不支持安装正式版更新".into());
    }
    download_update_inner(app, None).await
}

async fn download_update_inner(app: AppHandle, after_check: Option<u64>) -> Result<(), String> {
    let (id, cancel, mut update) = {
        let state = app.state::<UpdateState>();
        let mut inner = state.0.lock().unwrap();
        if after_check.is_some_and(|id| !inner.may_download_after(id)) {
            return Ok(());
        }
        if inner.cached_version.is_some() {
            return Ok(());
        }
        let update = inner.pending.clone().ok_or("请先检查更新")?;
        let (id, cancel) = inner.begin(
            OperationKind::Download,
            UpdateStatus::Downloading {
                version: update.version.clone(),
                received: 0,
                total: None,
            },
        )?;
        (id, cancel, update)
    };
    // Updater 2.12 does not copy its check timeout into the returned Update.
    update.timeout = Some(DOWNLOAD_TIMEOUT);
    emit_status(&app);
    let progress_app = app.clone();
    let version = update.version.clone();
    let mut progress = DownloadProgress::default();
    let network = async {
        let (stop, registration) = AbortHandle::new_pair();
        let download = update.download(
            move |chunk, total| {
                let report = progress.add(chunk, total);
                if progress.received > MAX_PACKAGE_BYTES as u64
                    || total.is_some_and(|size| size > MAX_PACKAGE_BYTES as u64)
                {
                    stop.abort();
                    return;
                }
                if !report {
                    return;
                }
                {
                    let state = progress_app.state::<UpdateState>();
                    let mut inner = state.0.lock().unwrap();
                    if !inner.is_current(id) {
                        return;
                    }
                    inner.status = UpdateStatus::Downloading {
                        version: version.clone(),
                        received: progress.received,
                        total,
                    };
                }
                emit_status(&progress_app);
            },
            || {},
        );
        Abortable::new(download, registration)
            .await
            .map_err(|_| "更新包超过允许大小".to_string())?
            .map_err(updater_error)
    };
    match run_network(network, cancel, DOWNLOAD_TIMEOUT).await {
        Ok(bytes) => {
            let result = (|| {
                if bytes.len() > MAX_PACKAGE_BYTES {
                    return Err("更新包超过允许大小".into());
                }
                let cache = CachedPackage {
                    schema: CACHE_SCHEMA,
                    version: update.version.clone(),
                    signature: update.signature.clone(),
                    download_url: update.download_url.to_string(),
                    installer: INSTALLER,
                    package_base64: STANDARD.encode(bytes),
                };
                validate_package(&app, &cache)?;
                let state = app.state::<UpdateState>();
                let mut inner = state.0.lock().unwrap();
                if !inner.is_current(id) {
                    return Ok(());
                }
                let serialized = serde_json::to_vec(&cache).map_err(|e| e.to_string())?;
                crate::storage::atomic_write(&cache_path(), &serialized)?;
                #[cfg(windows)]
                prepare_installer(
                    &cache_path(),
                    &cache,
                    &app.package_info().version.to_string(),
                    &configured_public_key(&app)?,
                )?;
                inner.cached_version = Some(cache.version);
                inner.active = None;
                inner.status = inner.resting_status(None);
                Ok::<_, String>(())
            })();
            match result {
                Ok(()) => emit_status(&app),
                Err(message) => finish_failure(&app, id, NetworkFailure::Failed(message)),
            }
        }
        Err(failure) => finish_failure(&app, id, failure),
    }
    Ok(())
}

#[tauri::command]
pub fn cancel_update(app: AppHandle) -> Result<(), String> {
    {
        let state = app.state::<UpdateState>();
        let mut inner = state.0.lock().unwrap();
        inner.cancel()?;
    }
    emit_status(&app);
    Ok(())
}

#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    if !updates_supported(&app) {
        return Err("此版本不支持安装正式版更新".into());
    }
    let (id, expected_version) = {
        let state = app.state::<UpdateState>();
        let mut inner = state.0.lock().unwrap();
        let version = inner
            .cached_version
            .clone()
            .ok_or("没有已验证的更新包，请先下载")?;
        let (id, _) = inner.begin(
            OperationKind::Install,
            UpdateStatus::Installing {
                version: version.clone(),
            },
        )?;
        (id, version)
    };
    emit_status(&app);
    let worker = app.clone();
    let result =
        tauri::async_runtime::spawn_blocking(move || install_cached(&worker, &expected_version))
            .await
            .unwrap_or_else(|error| Err(format!("无法完成安装：{error}")));
    if let Err(message) = &result {
        finish_failure(&app, id, NetworkFailure::Failed(message.clone()));
    }
    result
}

fn install_cached(app: &AppHandle, expected_version: &str) -> Result<(), String> {
    // Cache verification failures require another download. A valid package
    // stays available for retry if the OS refuses the install or launch.
    let key = configured_public_key(app)?;
    let verified = (|| {
        let cache = read_cache(&cache_path())?.ok_or("更新缓存已不存在，请重新下载")?;
        if cache.version != expected_version {
            return Err("更新缓存已改变，请重新下载".to_string());
        }
        let current = app.package_info().version.to_string();
        let bytes = verify_cache(&cache, &current, &key, INSTALLER)?;
        Ok((cache, bytes))
    })();
    let (cache, bytes) = verified.inspect_err(|_| {
        app.state::<UpdateState>().0.lock().unwrap().cached_version = None;
    })?;
    #[cfg(windows)]
    {
        let path = export_installer(&cache_path(), &cache.version, &bytes)?;
        launch_verified_nsis(app, &cache, &path, &key)
    }
    #[cfg(target_os = "macos")]
    {
        macos::install(app, &bytes, &cache.version)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (cache, bytes);
        Err("不支持此平台".into())
    }
}

#[cfg(windows)]
fn open_verified_installer(
    path: &Path,
    cache: &CachedPackage,
    key: &str,
) -> Result<fs::File, String> {
    use std::os::windows::fs::OpenOptionsExt;

    let mut guard = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut actual = Vec::new();
    (&mut guard)
        .take(MAX_PACKAGE_BYTES as u64 + 1)
        .read_to_end(&mut actual)
        .map_err(|e| e.to_string())?;
    verify_signed_bytes(&actual, &cache.version, &cache.signature, key)?;
    Ok(guard)
}

#[cfg(windows)]
fn launch_verified_nsis(
    app: &AppHandle,
    cache: &CachedPackage,
    path: &Path,
    key: &str,
) -> Result<(), String> {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOW};

    // Reproduce the Windows NSIS launch contract for offline installation.
    // Keep a read-only handle that denies writes/deletion until ShellExecute
    // succeeds. Reverify through that handle so the launched file is the exact
    // signed package, even if the visible EXE was changed after preparation.
    let _guard = open_verified_installer(path, cache, key)?;
    let mut parameters = std::ffi::OsString::from("/P /UPDATE /R /ARGS");
    for arg in app.env().args_os.iter().skip(1) {
        parameters.push(" ");
        parameters.push(escape_nsis_arg(arg));
    }
    let encode = |value: &OsStr| value.encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let file = encode(path.as_os_str());
    let parameters = encode(&parameters);
    let verb = encode(OsStr::new("open"));
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            parameters.as_ptr(),
            std::ptr::null(),
            SW_SHOW,
        )
    };
    if result as isize <= 32 {
        return Err(format!(
            "无法启动更新安装器（Windows 错误码 {}）",
            result as isize
        ));
    }
    app.cleanup_before_exit();
    std::process::exit(0);
}

#[cfg(windows)]
fn escape_nsis_arg(arg: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let units = arg.encode_wide().collect::<Vec<_>>();
    let quote = units.is_empty() || units.iter().any(|unit| matches!(*unit, 9 | 32 | 34 | 47));
    let mut result = Vec::new();
    if quote {
        result.push(34);
    }
    let mut slashes = 0;
    for unit in units {
        if unit == 92 {
            slashes += 1;
        } else {
            if unit == 34 {
                result.extend(std::iter::repeat_n(92, slashes + 1));
            }
            slashes = 0;
        }
        result.push(unit);
    }
    if quote {
        result.extend(std::iter::repeat_n(92, slashes));
        result.push(34);
    }
    std::ffi::OsString::from_wide(&result)
}

#[cfg(all(any(windows, target_os = "macos"), not(debug_assertions)))]
pub fn spawn_update_boot(app: AppHandle) {
    let should_check = {
        let state = app.state::<UpdateState>();
        let inner = state.0.lock().unwrap();
        updates_supported(&app) && inner.prefs.auto_check && inner.cached_version.is_none()
    };
    if !should_check {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let _ = check_update(app.clone()).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    // Independently generated public fixture. No production key or installer is
    // used; the fixture bytes are deliberately not a runnable program.
    const KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IGdlbmVyYXRlZCB0ZXN0IGZpeHR1cmUKUldRQkFnTUVCUVlIQ0hYMENzZG5nUzBWSG05T0dya2NURHZyUjdjU2t2MnN0WkJwOEFtSlozRSs=";
    const SIGNATURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IGdlbmVyYXRlZCB0ZXN0IGZpeHR1cmUKUldRQkFnTUVCUVlIQ1AxOE96bG5LT25ZRXgvM3BoNU1xK2JYa2Zqd1lCQjQ2UjlPQ0ZHNXQwV0RmYkx5am9SVDBBcm5qMjE3WEcxYTRmNjBlSHlMdFRpaCtNZGZEUTh1QVEwPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxCWZpbGU6Zml4dHVyZS5leGUJdmVyc2lvbjoyLjAuMApIZmJkMDJCd1dacGlUZjVlOTZIb0l0clB1TjBkWDhJNFV0R2pjT1U1QkY4Z2pXbWJmWTR2bG1qS2xocno5V2M1M3dwaHpVVnFsOHFENW5RYnVZZTVBdz09";

    fn fixture() -> CachedPackage {
        let mut bytes = b"MZ".to_vec();
        bytes.extend([0; 18]);
        bytes.extend(NSIS_HEADER);
        CachedPackage {
            schema: 1,
            version: "2.0.0".into(),
            signature: SIGNATURE.into(),
            download_url: "https://example.invalid/setup.exe".into(),
            installer: Installer::Nsis,
            package_base64: STANDARD.encode(bytes),
        }
    }

    #[test]
    fn cache_is_offline_verifiable_and_rejects_modified_bytes_or_versions() {
        let cache = fixture();
        assert!(verify_cache(&cache, "1.0.0", KEY, Installer::Nsis).is_ok());
        let mut changed = cache.clone();
        changed.package_base64 = STANDARD.encode(b"tampered");
        assert!(verify_cache(&changed, "1.0.0", KEY, Installer::Nsis)
            .unwrap_err()
            .contains("签名"));
        changed = cache.clone();
        changed.version = "3.0.0".into();
        assert!(verify_cache(&changed, "1.0.0", KEY, Installer::Nsis)
            .unwrap_err()
            .contains("版本不一致"));
        assert!(verify_cache(&cache, "2.0.0", KEY, Installer::Nsis).is_err());
        assert!(verify_cache(&cache, "3.0.0", KEY, Installer::Nsis).is_err());
    }

    #[test]
    fn windows_cache_is_backward_compatible_and_cannot_install_on_mac() {
        let cache = fixture();
        let json = serde_json::to_value(&cache).unwrap();
        assert_eq!(json["installer"], "nsis");
        let mut restored: CachedPackage = serde_json::from_value(json).unwrap();
        assert!(verify_cache(&restored, "1.0.0", KEY, Installer::MacosApp).is_err());
        restored.installer = Installer::MacosApp;
        assert!(verify_cache(&restored, "1.0.0", KEY, Installer::MacosApp)
            .unwrap_err()
            .contains("归档"));
        assert!(verify_cache(&restored, "1.0.0", KEY, Installer::Nsis).is_err());
    }

    #[test]
    fn update_sources_must_use_https_without_credentials() {
        for url in [
            "http://example.org/file",
            "https://user@example.org/file",
            "file:///tmp/update",
        ] {
            assert!(!valid_download_url(&tauri::Url::parse(url).unwrap()));
        }
        assert!(valid_download_url(
            &tauri::Url::parse("https://github.com/example/file").unwrap()
        ));
    }

    #[test]
    fn cached_updates_export_and_restore_their_installer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        let cache_bytes = serde_json::to_vec(&fixture()).unwrap();
        fs::write(&path, &cache_bytes).unwrap();
        let cache = read_cache(&path).unwrap().unwrap();
        let expected = verify_cache(&cache, "1.0.0", KEY, Installer::Nsis).unwrap();
        let installer = prepare_installer(&path, &cache, "1.0.0", KEY).unwrap();
        assert_eq!(installer, dir.path().join("setup-2.0.0.exe"));
        assert_eq!(fs::read(&installer).unwrap(), expected);

        fs::remove_file(&installer).unwrap();
        prepare_installer(&path, &cache, "1.0.0", KEY).unwrap();
        assert_eq!(fs::read(&installer).unwrap(), expected);
        fs::write(&installer, b"incomplete or modified").unwrap();
        prepare_installer(&path, &cache, "1.0.0", KEY).unwrap();
        assert_eq!(fs::read(&installer).unwrap(), expected);
        assert_eq!(fs::read(&path).unwrap(), cache_bytes);
    }

    #[test]
    fn invalid_cache_cannot_create_or_replace_an_installer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        let cache = fixture();
        let installer = prepare_installer(&path, &cache, "1.0.0", KEY).unwrap();
        let expected = fs::read(&installer).unwrap();
        let mut changed = cache.clone();
        changed.package_base64 = STANDARD.encode(b"tampered");
        assert!(prepare_installer(&path, &changed, "1.0.0", KEY).is_err());
        changed = cache;
        changed.version = "../../outside".into();
        assert!(prepare_installer(&path, &changed, "1.0.0", KEY).is_err());
        assert_eq!(fs::read(&installer).unwrap(), expected);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_preparation_keeps_cached_update_and_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        let cache = fixture();
        let cache_bytes = serde_json::to_vec(&cache).unwrap();
        fs::write(&path, &cache_bytes).unwrap();
        let blocked = dir.path().join("setup-2.0.0.exe");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("keep"), b"existing data").unwrap();

        assert!(prepare_installer(&path, &cache, "1.0.0", KEY).is_err());
        assert_eq!(fs::read(&path).unwrap(), cache_bytes);
        assert_eq!(fs::read(blocked.join("keep")).unwrap(), b"existing data");
    }

    #[cfg(windows)]
    #[test]
    fn visible_installer_is_verified_and_locked_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        let cache = fixture();
        let installer = prepare_installer(&path, &cache, "1.0.0", KEY).unwrap();
        let guard = open_verified_installer(&installer, &cache, KEY).unwrap();
        assert!(fs::write(&installer, b"modified").is_err());
        assert!(fs::remove_file(&installer).is_err());
        assert_eq!(
            prepare_installer(&path, &cache, "1.0.0", KEY).unwrap(),
            installer
        );
        drop(guard);
        assert!(installer.is_file());

        fs::write(&installer, b"modified after download").unwrap();
        assert!(open_verified_installer(&installer, &cache, KEY).is_err());
        prepare_installer(&path, &cache, "1.0.0", KEY).unwrap();
        assert!(open_verified_installer(&installer, &cache, KEY).is_ok());
    }

    #[test]
    fn unknown_or_incomplete_cache_cannot_be_installed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        fs::write(dir.path().join("pending-2.0.0.exe"), b"legacy").unwrap();
        assert!(read_cache(&path).unwrap().is_none());
        fs::write(&path, b"{\"schema\":1").unwrap();
        assert!(read_cache(&path).is_err());
        assert!(dir.path().join("pending-2.0.0.exe").exists());
    }

    #[test]
    fn downloaded_state_is_preserved_without_network_metadata() {
        let state = UpdateInner {
            cached_version: Some(fixture().version),
            ..UpdateInner::default()
        };
        assert!(state.pending.is_none());
        assert!(matches!(
            state.resting_status(None),
            UpdateStatus::Downloaded { .. }
        ));
    }

    #[test]
    fn operation_claim_is_atomic_and_duplicate_install_is_rejected() {
        let state = std::sync::Arc::new(Mutex::new(UpdateInner::default()));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers = (0..2)
            .map(|_| {
                let state = state.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    state
                        .lock()
                        .unwrap()
                        .begin(
                            OperationKind::Install,
                            UpdateStatus::Installing {
                                version: "2.0.0".into(),
                            },
                        )
                        .is_ok()
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        let claimed = workers
            .into_iter()
            .map(|worker| worker.join().unwrap() as usize)
            .sum::<usize>();
        assert_eq!(claimed, 1);
    }

    #[test]
    fn progress_accumulates_chunks_with_or_without_content_length() {
        let mut progress = DownloadProgress::default();
        for (chunk, received) in [(25, 25), (25, 50), (50, 100)] {
            assert!(progress.add(chunk, Some(100)));
            assert_eq!(progress.received, received);
        }
        let mut unknown = DownloadProgress::default();
        assert!(unknown.add(12, None));
        unknown.add(24, None);
        assert_eq!(unknown.received, 36);
    }

    #[test]
    fn cancellation_invalidates_automatic_download_but_never_installation() {
        let mut inner = UpdateInner::default();
        inner.prefs.auto_download = true;
        let (check_id, _) = inner
            .begin(OperationKind::Check, UpdateStatus::Checking)
            .unwrap();
        inner.active = None;
        assert!(inner.may_download_after(check_id));
        inner.cancel().unwrap();
        assert!(!inner.may_download_after(check_id));
        let (install_id, _) = inner
            .begin(
                OperationKind::Install,
                UpdateStatus::Installing {
                    version: "2.0.0".into(),
                },
            )
            .unwrap();
        assert!(inner.cancel().is_err());
        assert!(inner.is_current(install_id));
    }

    #[cfg(windows)]
    #[test]
    fn restart_arguments_are_quoted_for_nsis() {
        use std::ffi::OsStr;
        for (value, expected) in [
            ("plain", "plain"),
            ("", "\"\""),
            ("a b", "\"a b\""),
            ("/silent", "\"/silent\""),
            ("a\"b", "\"a\\\"b\""),
        ] {
            assert_eq!(escape_nsis_arg(OsStr::new(value)), OsStr::new(expected));
        }
    }

    #[test]
    fn stalled_network_can_be_cancelled_or_timed_out() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (cancel, receive) = oneshot::channel();
            cancel.send(()).unwrap();
            assert!(matches!(
                run_network(
                    std::future::pending::<Result<(), String>>(),
                    receive,
                    Duration::from_secs(1)
                )
                .await,
                Err(NetworkFailure::Cancelled)
            ));
            let (_cancel, receive) = oneshot::channel();
            assert!(matches!(
                run_network(
                    std::future::pending::<Result<(), String>>(),
                    receive,
                    Duration::from_millis(1)
                )
                .await,
                Err(NetworkFailure::Failed(_))
            ));
        });
    }
}
