use tauri::Url;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Destination {
    Document,
    Browser,
    Denied,
}

pub(crate) fn classify(url: &Url) -> Destination {
    if !url.username().is_empty() || url.password().is_some() {
        return Destination::Denied;
    }
    let Some(host) = url.host_str() else {
        return Destination::Denied;
    };
    let feishu = host == "feishu.cn"
        || host.ends_with(".feishu.cn")
        || host == "larksuite.com"
        || host.ends_with(".larksuite.com");
    if url.scheme() == "https" && feishu && url.port_or_known_default() == Some(443) {
        Destination::Document
    } else if matches!(url.scheme(), "https" | "http") {
        Destination::Browser
    } else {
        Destination::Denied
    }
}

// 飞书登录需要在原 WebView 中完成豆包授权回跳，不能交给系统浏览器。
pub(crate) fn is_feishu_login_redirect(url: &Url) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str() != Some("accounts.doubao.com")
        || url.port_or_known_default() != Some(443)
        || url.path() != "/flow-account/oauth/authorize/"
    {
        return false;
    }
    let mut callbacks = url.query_pairs().filter(|(key, _)| key == "redirect_uri");
    let Some((_, callback)) = callbacks.next() else {
        return false;
    };
    callbacks.next().is_none()
        && callback == "https://www.feishu.cn/suite/passport/authentication/idpx/doubao/callback"
}

pub(crate) fn open_external(url: &Url) -> Result<(), String> {
    if classify(url) != Destination::Browser {
        return Err("仅允许在系统浏览器中打开 HTTP 或 HTTPS 链接".into());
    }
    #[cfg(target_os = "windows")]
    let result = {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url.as_str()])
            .creation_flags(0x08000000)
            .spawn()
    };
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(url.as_str()).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open")
        .arg(url.as_str())
        .spawn();
    result
        .map(|_| ())
        .map_err(|e| format!("无法打开系统浏览器：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_urls_without_launching_handlers() {
        for (input, expected) in [
            ("https://www.feishu.cn/drive/home/", Destination::Document),
            ("https://tenant.feishu.cn:443/wiki/a", Destination::Document),
            ("https://a.b.larksuite.com/docx/a", Destination::Document),
            ("http://www.feishu.cn/", Destination::Browser),
            ("https://tenant.feishu.cn:8443/", Destination::Browser),
            ("https://feishu.cn.evil.example/", Destination::Browser),
            ("https://notfeishu.cn/", Destination::Browser),
            ("https://example.com/", Destination::Browser),
            ("https://user:secret@www.feishu.cn/", Destination::Denied),
            ("file:///C:/example.exe", Destination::Denied),
            ("javascript:alert(1)", Destination::Denied),
            ("data:text/html,hello", Destination::Denied),
            ("about:blank", Destination::Denied),
            ("lark://client/open", Destination::Denied),
        ] {
            assert_eq!(classify(&Url::parse(input).unwrap()), expected, "{input}");
        }
    }

    #[test]
    fn login_redirect_stays_in_the_existing_view_only() {
        let mut auth =
            Url::parse("https://accounts.doubao.com/flow-account/oauth/authorize/").unwrap();
        assert!(!is_feishu_login_redirect(&auth));
        let callback = "https://www.feishu.cn/suite/passport/authentication/idpx/doubao/callback";
        auth.query_pairs_mut().append_pair("redirect_uri", callback);
        assert!(is_feishu_login_redirect(&auth));
        assert_eq!(classify(&auth), Destination::Browser);
        for invalid in [
            "http://accounts.doubao.com/flow-account/oauth/authorize/",
            "https://accounts.doubao.com:8443/flow-account/oauth/authorize/",
            "https://accounts.doubao.com.example.org/flow-account/oauth/authorize/",
            "https://user@accounts.doubao.com/flow-account/oauth/authorize/",
            "https://accounts.doubao.com/other/",
        ] {
            let mut url = Url::parse(invalid).unwrap();
            url.set_query(auth.query());
            assert!(!is_feishu_login_redirect(&url), "{invalid}");
        }
        let mut wrong = auth.clone();
        wrong.set_query(Some("redirect_uri=https://www.feishu.cn/other"));
        assert!(!is_feishu_login_redirect(&wrong));
        auth.query_pairs_mut()
            .append_pair("redirect_uri", "https://example.org/");
        assert!(!is_feishu_login_redirect(&auth));
    }

    #[test]
    fn reject_non_browser_inputs_before_native_launch() {
        for input in [
            "file:///C:/example.exe",
            "custom:open",
            "https://www.feishu.cn/",
        ] {
            assert!(open_external(&Url::parse(input).unwrap()).is_err());
        }
    }
}
