pub(crate) use crate::layout::TAB_BAR_HEIGHT;
use crate::{
    data_dir, fonts,
    layout::{Layout, Pane, Viewport, PANE_BORDER, PANE_HEADER_HEIGHT},
    native, navigation, report_ui_error,
};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Mutex,
};
use std::time::Instant;
use tauri::webview::{Color, WebviewBuilder};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl};
pub(crate) const DEFAULT_URL: &str = "https://www.feishu.cn/drive/home/";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TabInfo {
    pub label: String,
    pub title: String,
    pub loading: bool,
    pub error: Option<String>,
    pub generation: u64,
    #[serde(skip)]
    pub navigation_id: u64,
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TabsSnapshot {
    pub tabs: Vec<TabInfo>,
    pub left_tabs: Vec<String>,
    pub right_tabs: Vec<String>,
    pub active: Option<String>,
    pub revision: u64,
    pub layout: Layout,
    pub viewport: Viewport,
    pub picker_session: u64,
}

#[derive(Default)]
pub(crate) struct TabState {
    pub snapshot: Mutex<TabsSnapshot>,
    counter: AtomicUsize,
    pub operations: tauri::async_runtime::Mutex<()>,
    pub previews: tauri::async_runtime::Mutex<()>,
    pub arranging: AtomicBool,
    pub dragging: AtomicBool,
    resize_pending: AtomicBool,
    last_open: Mutex<Option<(String, String, Instant)>>,
}

pub(crate) fn publish(app: &AppHandle) {
    let app = app.clone();
    let runner = app.clone();
    let _ = runner.run_on_main_thread(move || {
        let snap = app.state::<TabState>().snapshot.lock().unwrap().clone();
        if let Some(tab) = snap
            .tabs
            .iter()
            .find(|tab| Some(tab.label.as_str()) == snap.layout.retained())
        {
            if let Some(window) = app.get_window("main") {
                let _ = window.set_title(&format!("{} - 飞书文档", tab.title));
            }
        }
        let _ = app.emit_to("ui", "tabs-changed", &snap);
        let _ = app.emit_to("workspace", "tabs-changed", &snap);
    });
}

/// Native callbacks never acquire the operation mutex or wait for a UI task.
#[cfg(windows)]
pub(crate) fn focused(app: &AppHandle, label: &str) {
    let state = app.state::<TabState>();
    if state.arranging.load(Ordering::Acquire) || state.dragging.load(Ordering::Acquire) {
        return;
    }
    let mut snap = state.snapshot.lock().unwrap();
    let Some(pane) = snap.layout.pane(label) else {
        return;
    };
    if pane == snap.layout.focused() {
        return;
    }
    snap.layout.focus(pane);
    snap.active = snap.layout.active().map(str::to_owned);
    snap.revision += 1;
    drop(snap);
    publish(app);
}

pub(crate) fn navigation_started(app: &AppHandle, label: &str, id: u64) {
    crate::power::navigation(app, label);
    let state = app.state::<TabState>();
    let mut snap = state.snapshot.lock().unwrap();
    if let Some(tab) = snap.tabs.iter_mut().find(|tab| tab.label == label) {
        tab.navigation_id = id;
        tab.loading = true;
        tab.error = None;
        tab.generation += 1;
        snap.revision += 1;
    }
    drop(snap);
    publish(app);
}

pub(crate) fn navigation_finished(app: &AppHandle, label: &str, id: u64, error: Option<String>) {
    crate::power::navigation(app, label);
    let state = app.state::<TabState>();
    let mut snap = state.snapshot.lock().unwrap();
    if let Some(tab) = snap.tabs.iter_mut().find(|tab| tab.label == label) {
        if tab.navigation_id != 0 && id != tab.navigation_id {
            return;
        }
        tab.navigation_id = id;
        tab.loading = false;
        tab.error = error;
        tab.generation += 1;
        snap.revision += 1;
    }
    drop(snap);
    publish(app);
}

fn bounds(webview: &tauri::Webview, x: f64, y: f64, width: f64, height: f64) -> Result<(), String> {
    webview
        .set_bounds(tauri::Rect {
            position: tauri::LogicalPosition::new(x, y).into(),
            size: tauri::LogicalSize::new(width.max(1.0), height.max(1.0)).into(),
        })
        .map_err(|e| e.to_string())
}

#[derive(Clone, Copy)]
pub(crate) enum Focus {
    Keep,
    Content,
    Toolbar,
    Picker,
}

/// All bounds in one UI turn; the local workspace is below the content views.
fn apply_on_ui(app: &AppHandle, focus: Focus) -> Result<(), String> {
    let window = app.get_window("main").ok_or("主窗口未就绪")?;
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let size = window.inner_size().map_err(|e| e.to_string())?;
    if size.width == 0 || size.height == 0 {
        return Ok(());
    }
    let width = size.width as f64 / scale;
    let height = (size.height as f64 / scale - TAB_BAR_HEIGHT).max(1.0);
    let state = app.state::<TabState>();
    let snap = {
        let mut snap = state.snapshot.lock().unwrap();
        let viewport = Viewport::calculate(width, height, scale, &snap.layout);
        if snap.viewport != viewport {
            snap.viewport = viewport;
            snap.revision += 1;
        }
        snap.clone()
    };
    if let Some(ui) = app.get_webview("ui") {
        bounds(&ui, 0.0, 0.0, width, TAB_BAR_HEIGHT)?;
    }
    let workspace = app.get_webview("workspace").ok_or("阅读工作区未就绪")?;
    bounds(&workspace, 0.0, TAB_BAR_HEIGHT, width, height)?;
    workspace.show().map_err(|e| e.to_string())?;
    let split = snap.layout.is_split();
    let suspended = snap.viewport.suspended;
    for tab in &snap.tabs {
        let Some(webview) = app.get_webview(&tab.label) else {
            continue;
        };
        let pane = snap.layout.pane(&tab.label);
        let shown = if suspended {
            snap.layout.retained() == Some(tab.label.as_str())
        } else {
            pane.is_some()
        };
        if !shown {
            webview.hide().map_err(|e| e.to_string())?;
            crate::power::visibility(app, &tab.label, false);
            continue;
        }
        let header = if suspended { PANE_HEADER_HEIGHT } else { 0.0 };
        let border = if split { PANE_BORDER } else { 0.0 };
        let (x, pane_width) = if !split || suspended {
            (0.0, width)
        } else if pane == Some(Pane::Left) {
            (0.0, snap.viewport.left_width)
        } else {
            (snap.viewport.right_x, width - snap.viewport.right_x)
        };
        bounds(
            &webview,
            x + border,
            TAB_BAR_HEIGHT + header,
            pane_width - border * 2.0,
            height - header - border,
        )?;
        webview.show().map_err(|e| e.to_string())?;
        crate::power::visibility(app, &tab.label, true);
    }
    match focus {
        Focus::Keep => {}
        Focus::Toolbar => {
            if let Some(ui) = app.get_webview("ui") {
                ui.set_focus().map_err(|e| e.to_string())?;
            }
        }
        Focus::Picker if !suspended && matches!(snap.layout, Layout::Picking { .. }) => {
            workspace.set_focus().map_err(|e| e.to_string())?;
            let _ = app.emit_to("workspace", "focus-picker", snap.picker_session);
        }
        Focus::Picker | Focus::Content => {
            if let Some(label) = snap.layout.active().or_else(|| {
                if suspended {
                    snap.layout.retained()
                } else {
                    None
                }
            }) {
                if let Some(webview) = app.get_webview(label) {
                    webview.set_focus().map_err(|e| e.to_string())?;
                }
            } else {
                workspace.set_focus().map_err(|e| e.to_string())?;
                let _ = app.emit_to("workspace", "focus-picker", snap.picker_session);
            }
        }
    }
    Ok(())
}

pub(crate) async fn apply(app: &AppHandle, focus: Focus) -> Result<(), String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let state = handle.state::<TabState>();
        state.arranging.store(true, Ordering::Release);
        let result = apply_on_ui(&handle, focus);
        state.arranging.store(false, Ordering::Release);
        let _ = send.send(result);
    })
    .map_err(|e| e.to_string())?;
    receive.await.map_err(|_| "窗口已关闭".to_string())?
}

// Only replace the tab order and layout. Navigation callbacks can update titles,
// load errors and generation counters while a native view is being created.
async fn commit(app: &AppHandle, next: TabsSnapshot, focus: Focus) -> Result<(), String> {
    let state = app.state::<TabState>();
    let before = {
        let mut snap = state.snapshot.lock().unwrap();
        let before = snap.clone();
        snap.apply_workspace(next);
        before
    };
    if let Err(error) = apply(app, focus).await {
        state.snapshot.lock().unwrap().apply_workspace(before);
        let _ = apply(app, Focus::Keep).await;
        publish(app);
        return Err(error);
    }
    publish(app);
    Ok(())
}

impl TabsSnapshot {
    fn apply_workspace(&mut self, next: Self) {
        if self.layout.is_split() != next.layout.is_split()
            || matches!(self.layout, Layout::Picking { .. })
                != matches!(next.layout, Layout::Picking { .. })
        {
            self.picker_session += 1;
        }
        self.left_tabs = next.left_tabs;
        self.right_tabs = next.right_tabs;
        self.layout = next.layout;
        self.active = self.layout.active().map(str::to_owned);
        self.revision += 1;
    }

    fn owner(&self, label: &str) -> Result<Pane, String> {
        if self.left_tabs.iter().any(|id| id == label) {
            Ok(Pane::Left)
        } else if self.right_tabs.iter().any(|id| id == label) {
            Ok(Pane::Right)
        } else {
            Err("标签已关闭".into())
        }
    }

    fn strip(&mut self, pane: Pane) -> &mut Vec<String> {
        match pane {
            Pane::Left => &mut self.left_tabs,
            Pane::Right => &mut self.right_tabs,
        }
    }

    fn insert(&mut self, label: String, pane: Pane, before: Option<&str>) -> Result<(), String> {
        if pane == Pane::Right && !self.layout.is_split() {
            return Err("分栏已关闭".into());
        }
        let tabs = self.strip(pane);
        let index = match before {
            Some(id) => tabs.iter().position(|t| t == id).ok_or("目标标签已移动")?,
            None => tabs.len(),
        };
        tabs.insert(index, label.clone());
        self.layout.select(label, pane);
        Ok(())
    }

    fn merge(&mut self) {
        self.left_tabs.append(&mut self.right_tabs);
        self.layout.exit();
    }

    // Prefer the next tab in the same pane. Collapse only an empty pane.
    fn remove(&mut self, label: &str) -> Result<(), String> {
        let pane = self.owner(label)?;
        let tabs = self.strip(pane);
        let index = tabs.iter().position(|id| id == label).ok_or("标签已关闭")?;
        tabs.remove(index);
        let adjacent = tabs.get(index).or_else(|| tabs.last()).cloned();
        if self.layout.pane(label).is_none() {
            return Ok(());
        }
        let focused = self.layout.focused();
        if let Some(next) = adjacent {
            self.layout.select(next, pane);
            self.layout.focus(focused);
        } else {
            let other = if pane == Pane::Left {
                Pane::Right
            } else {
                Pane::Left
            };
            let tab = self
                .layout
                .document(other)
                .ok_or("请至少保留一个标签")?
                .to_owned();
            self.merge();
            self.layout = Layout::Single { tab };
        }
        Ok(())
    }

    fn move_tab(&mut self, label: &str, target: Pane, before: Option<&str>) -> Result<(), String> {
        let source = self.owner(label)?;
        if source == target {
            if before == Some(label) {
                return Ok(());
            }
            self.strip(source).retain(|id| id != label);
        } else {
            self.remove(label)?;
        }
        // Removing the final left tab promotes the right strip to the left.
        let pane = if self.layout.is_split() {
            target
        } else {
            Pane::Left
        };
        self.insert(label.to_owned(), pane, before)
    }

    fn split_at(&mut self, label: &str, side: Pane) -> Result<(), String> {
        if !self.viewport.can_split {
            return Err("请先扩大窗口再分栏".into());
        }
        if self.left_tabs.len() < 2 {
            return Err("请先打开另一个标签".into());
        }
        self.layout.enter()?;
        self.move_tab(label, Pane::Right, None)?;
        if side == Pane::Left {
            std::mem::swap(&mut self.left_tabs, &mut self.right_tabs);
            if let Layout::Split {
                left,
                right,
                focused,
                ..
            } = &mut self.layout
            {
                std::mem::swap(left, right);
                *focused = Pane::Left;
            }
        }
        Ok(())
    }
}

async fn spawn_tab(app: &AppHandle, url: &str, pane: Pane, focus: Focus) -> Result<String, String> {
    let parsed = url.parse::<tauri::Url>().map_err(|_| "链接格式无效")?;
    if navigation::classify(&parsed) != navigation::Destination::Document {
        return Err("应用内仅支持飞书或 Lark 的 HTTPS 文档链接".into());
    }
    let window = app.get_window("main").ok_or("主窗口未就绪")?;
    let state = app.state::<TabState>();
    let label = format!("tab-{}", state.counter.fetch_add(1, Ordering::Relaxed));
    {
        let mut snap = state.snapshot.lock().unwrap();
        snap.tabs.push(TabInfo {
            label: label.clone(),
            title: "新标签页".into(),
            loading: true,
            error: None,
            generation: 0,
            navigation_id: 0,
        });
        snap.revision += 1;
    }
    let navigation_app = app.clone();
    let new_window_app = app.clone();
    let source_label = label.clone();
    let builder = WebviewBuilder::new(&label, WebviewUrl::External(parsed))
        .background_color(Color(255, 255, 255, 255))
        .data_directory(data_dir().join("webview"))
        .initialization_script(fonts::current_script(app))
        .focused(false)
        .on_document_title_changed(|webview, title| {
            let app = webview.app_handle();
            let title: String = title
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect();
            let title = if title.trim().is_empty() {
                "新标签页".into()
            } else {
                title
            };
            let state = app.state::<TabState>();
            let mut snap = state.snapshot.lock().unwrap();
            let Some(tab) = snap
                .tabs
                .iter_mut()
                .find(|tab| tab.label == webview.label())
            else {
                return;
            };
            if tab.title == title {
                return;
            }
            tab.title = title;
            snap.revision += 1;
            drop(snap);
            publish(app);
        })
        .on_page_load(|webview, payload| {
            #[cfg(target_os = "macos")]
            match payload.event() {
                tauri::webview::PageLoadEvent::Started => {
                    navigation_started(webview.app_handle(), webview.label(), 0);
                }
                tauri::webview::PageLoadEvent::Finished => {
                    navigation_finished(webview.app_handle(), webview.label(), 0, None);
                }
            }
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
                let _ = webview.eval(fonts::current_script(webview.app_handle()));
                let state = webview.app_handle().state::<TabState>();
                let mut snap = state.snapshot.lock().unwrap();
                if let Some(tab) = snap
                    .tabs
                    .iter_mut()
                    .find(|tab| tab.label == webview.label())
                {
                    if tab.navigation_id == 0 {
                        tab.loading = false;
                        tab.generation += 1;
                        snap.revision += 1;
                    }
                }
                drop(snap);
                publish(webview.app_handle());
            }
        })
        .on_navigation(move |url| {
            if url.as_str() == "about:blank" || navigation::is_feishu_login_redirect(url) {
                return true;
            }
            match navigation::classify(url) {
                navigation::Destination::Document => true,
                navigation::Destination::Browser => {
                    if let Err(error) = navigation::open_external(url) {
                        report_ui_error(&navigation_app, error);
                    }
                    false
                }
                navigation::Destination::Denied => {
                    report_ui_error(&navigation_app, "不支持此链接协议，已阻止打开".into());
                    false
                }
            }
        })
        .on_new_window(move |url, _| {
            let app = new_window_app.clone();
            let source = source_label.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(error) = open_request(&app, &source, url.as_str()).await {
                    report_ui_error(&app, error);
                }
            });
            tauri::webview::NewWindowResponse::Deny
        });
    #[cfg(target_os = "macos")]
    let builder = builder.user_agent(native::DOCUMENT_USER_AGENT);
    // WKWebView only enables downloads when a handler is registered. Its
    // default destination is Downloads, with duplicate names resolved by Wry.
    #[cfg(target_os = "macos")]
    let builder = builder.on_download(|webview, event| {
        let (name, message) = match event {
            tauri::webview::DownloadEvent::Requested { destination, .. } => {
                ("ui-notice", format!("开始下载：{}", destination.display()))
            }
            tauri::webview::DownloadEvent::Finished { success: true, .. } => {
                ("ui-notice", "下载完成，请在下载文件夹查看".into())
            }
            tauri::webview::DownloadEvent::Finished { success: false, .. } => {
                ("ui-error", "下载失败或已取消，请重试".into())
            }
            _ => return true,
        };
        let _ = webview
            .app_handle()
            .emit_to("ui", name, crate::UiError { message });
        true
    });
    // Start offscreen; the previous article stays visible during native creation.
    let created = window.add_child(
        builder,
        tauri::LogicalPosition::new(-10000.0, TAB_BAR_HEIGHT),
        tauri::LogicalSize::new(640.0, 600.0),
    );
    let result = async {
        let webview = created.map_err(|e| format!("无法创建文档标签：{e}"))?;
        native::attach(&webview).await?;
        let mut snap = state.snapshot.lock().unwrap().clone();
        snap.insert(label.clone(), pane, None)?;
        commit(app, snap, focus).await
    }
    .await;
    if let Err(error) = result {
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.close();
        }
        let mut snap = state.snapshot.lock().unwrap();
        snap.tabs.retain(|tab| tab.label != label);
        snap.revision += 1;
        drop(snap);
        publish(app);
        return Err(error);
    }
    Ok(label)
}

fn open_request<'a>(
    app: &'a AppHandle,
    source: &'a str,
    url: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        let parsed = url.parse::<tauri::Url>().map_err(|_| "链接格式无效")?;
        let state = app.state::<TabState>();
        let _operation = state.operations.lock().await;
        if !state
            .snapshot
            .lock()
            .unwrap()
            .tabs
            .iter()
            .any(|tab| tab.label == source)
        {
            return Ok(());
        }
        {
            let mut last = state.last_open.lock().unwrap();
            if last
                .as_ref()
                .is_some_and(|(previous_source, previous_url, at)| {
                    previous_source == source
                        && previous_url == url
                        && at.elapsed().as_millis() < 500
                })
            {
                return Ok(());
            }
            *last = Some((source.into(), url.into(), Instant::now()));
        }
        match navigation::classify(&parsed) {
            navigation::Destination::Document => {
                let pane = state.snapshot.lock().unwrap().owner(source)?;
                spawn_tab(app, url, pane, Focus::Content).await.map(|_| ())
            }
            navigation::Destination::Browser => navigation::open_external(&parsed),
            navigation::Destination::Denied => Err("不支持此链接协议，已阻止打开".into()),
        }
    })
}

#[tauri::command]
pub(crate) async fn create_tab(
    app: AppHandle,
    url: Option<String>,
    pane: Option<Pane>,
) -> Result<String, String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    let pane = pane.unwrap_or_else(|| state.snapshot.lock().unwrap().layout.focused());
    spawn_tab(
        &app,
        url.as_deref().unwrap_or(DEFAULT_URL),
        pane,
        Focus::Content,
    )
    .await
}

#[tauri::command]
pub(crate) async fn activate_tab(
    app: AppHandle,
    label: String,
    focus_content: Option<bool>,
) -> Result<(), String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    let mut snap = state.snapshot.lock().unwrap().clone();
    let pane = snap.owner(&label)?;
    snap.layout.select(label, pane);
    commit(
        &app,
        snap,
        if focus_content.unwrap_or(true) {
            Focus::Content
        } else {
            Focus::Toolbar
        },
    )
    .await
}

#[tauri::command]
pub(crate) async fn close_tab(
    app: AppHandle,
    label: String,
    focus_content: Option<bool>,
) -> Result<(), String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    let mut snap = state.snapshot.lock().unwrap().clone();
    if snap.owner(&label).is_err() {
        return Ok(());
    }
    if snap.left_tabs.len() + snap.right_tabs.len() == 1 {
        spawn_tab(&app, DEFAULT_URL, Pane::Left, Focus::Keep).await?;
        snap = state.snapshot.lock().unwrap().clone();
    }
    let focus = if !focus_content.unwrap_or(true) {
        Focus::Toolbar
    } else if snap.layout.active() == Some(&label) {
        Focus::Content
    } else {
        Focus::Keep
    };
    let before = snap.clone();
    snap.remove(&label)?;
    commit(&app, snap, focus).await?;
    if let Some(view) = app.get_webview(&label) {
        if let Err(error) = view.close() {
            commit(&app, before, Focus::Keep).await?;
            return Err(format!("无法关闭标签：{error}"));
        }
    }
    {
        let mut snap = state.snapshot.lock().unwrap();
        snap.tabs.retain(|tab| tab.label != label);
        snap.revision += 1;
    }
    publish(&app);
    Ok(())
}

#[tauri::command]
pub(crate) async fn move_tab(
    app: AppHandle,
    label: String,
    pane: Pane,
    before: Option<String>,
    session: u64,
    split: bool,
) -> Result<(), String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    let mut snap = state.snapshot.lock().unwrap().clone();
    if session != snap.picker_session {
        return Err("分栏已改变，请重新拖动".into());
    }
    if split {
        snap.split_at(&label, pane)?;
    } else {
        if pane == Pane::Right && !snap.layout.is_split() {
            return Err("右栏已关闭".into());
        }
        snap.move_tab(&label, pane, before.as_deref())?;
    }
    commit(&app, snap, Focus::Content).await
}

#[tauri::command]
pub(crate) fn list_tabs(app: AppHandle) -> TabsSnapshot {
    app.state::<TabState>().snapshot.lock().unwrap().clone()
}

#[tauri::command]
pub(crate) async fn set_split(app: AppHandle, enabled: bool) -> Result<(), String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    apply(&app, Focus::Keep).await?;
    let mut snap = state.snapshot.lock().unwrap().clone();
    if enabled == snap.layout.is_split() {
        return Ok(());
    }
    if enabled {
        if !snap.viewport.can_split {
            return Err(format!(
                "窗口太窄，请先扩大到至少 {} 像素宽再分屏",
                crate::layout::MIN_SPLIT_WIDTH as u32
            ));
        }
        snap.layout.enter()?;
        commit(&app, snap, Focus::Picker).await
    } else {
        snap.merge();
        commit(&app, snap, Focus::Content).await
    }
}

#[tauri::command]
pub(crate) async fn choose_split_tab(
    app: AppHandle,
    label: String,
    session: u64,
) -> Result<(), String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    let snap = state.snapshot.lock().unwrap().clone();
    if !matches!(snap.layout, Layout::Picking { .. }) || session != snap.picker_session {
        return Err("选页状态已改变，请重新选择".into());
    }
    if snap.layout.document(Pane::Left) == Some(&label) {
        return Err("此页面正在左侧显示".into());
    }
    let mut snap = snap;
    snap.move_tab(&label, Pane::Right, None)?;
    commit(&app, snap, Focus::Content).await
}

#[tauri::command]
pub(crate) async fn create_split_page(app: AppHandle, session: u64) -> Result<String, String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    let snap = state.snapshot.lock().unwrap().clone();
    if session != snap.picker_session || !matches!(snap.layout, Layout::Picking { .. }) {
        return Err("选页状态已改变，请重试".into());
    }
    spawn_tab(&app, DEFAULT_URL, Pane::Right, Focus::Content).await
}

#[tauri::command]
pub(crate) async fn focus_pane(
    app: AppHandle,
    pane: Pane,
    focus_content: bool,
) -> Result<(), String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    let mut snap = state.snapshot.lock().unwrap().clone();
    if !snap.layout.is_split() {
        return Ok(());
    }
    snap.layout.focus(pane);
    commit(
        &app,
        snap,
        if focus_content {
            Focus::Content
        } else {
            Focus::Keep
        },
    )
    .await
}

#[tauri::command]
pub(crate) async fn set_split_ratio(
    app: AppHandle,
    ratio: f64,
    session: u64,
) -> Result<(), String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    let snap = state.snapshot.lock().unwrap().clone();
    if snap.picker_session != session {
        return Ok(());
    }
    if snap.viewport.suspended {
        return Err("请先扩大窗口再调整分屏".into());
    }
    let mut snap = snap;
    snap.layout
        .set_ratio(ratio.clamp(snap.viewport.min_ratio, 1.0 - snap.viewport.min_ratio))?;
    commit(&app, snap, Focus::Keep).await
}

#[tauri::command]
pub(crate) async fn reload_tab(app: AppHandle, label: String) -> Result<(), String> {
    let state = app.state::<TabState>();
    let _operation = state.operations.lock().await;
    if !state
        .snapshot
        .lock()
        .unwrap()
        .tabs
        .iter()
        .any(|tab| tab.label == label)
    {
        return Err("该标签已关闭".into());
    }
    app.get_webview(&label)
        .ok_or("页面未就绪")?
        .reload()
        .map_err(|e| e.to_string())
}

pub(crate) fn resize(app: &AppHandle) {
    let state = app.state::<TabState>();
    if state.resize_pending.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<TabState>();
        let _operation = state.operations.lock().await;
        state.resize_pending.store(false, Ordering::Release);
        let before = state.snapshot.lock().unwrap().viewport.suspended;
        if let Err(error) = apply(&app, Focus::Keep).await {
            report_ui_error(&app, error);
        }
        let snap = state.snapshot.lock().unwrap().clone();
        if before != snap.viewport.suspended {
            let focus = if !snap.viewport.suspended
                && matches!(
                    snap.layout,
                    Layout::Picking {
                        focused: Pane::Right,
                        ..
                    }
                ) {
                Focus::Picker
            } else {
                Focus::Content
            };
            let _ = apply(&app, focus).await;
        }
        publish(&app);
    });
}

#[tauri::command]
pub(crate) fn report_workspace_error(app: AppHandle, message: String) {
    report_ui_error(&app, message.chars().take(2048).collect());
}

#[cfg(test)]
mod pane_tests {
    use super::*;

    fn workspace() -> TabsSnapshot {
        let mut snap = TabsSnapshot::default();
        snap.viewport.can_split = true;
        for label in ["a", "b", "c"] {
            snap.insert(label.into(), Pane::Left, None).unwrap();
        }
        snap
    }

    #[test]
    fn each_strip_keeps_its_selection_and_ratio() {
        let mut s = workspace();
        s.layout.enter().unwrap();
        s.move_tab("b", Pane::Right, None).unwrap();
        s.layout.set_ratio(0.6).unwrap();
        s.insert("d".into(), Pane::Right, None).unwrap();
        s.layout.select("a".into(), s.owner("a").unwrap());
        assert_eq!(s.layout.document(Pane::Right), Some("d"));
        s.layout.select("b".into(), s.owner("b").unwrap());
        assert_eq!(s.layout.document(Pane::Left), Some("a"));
        assert_eq!(s.layout.ratio(), 0.6);
        s.merge();
        assert_eq!(s.left_tabs, ["a", "c", "b", "d"]);
        assert!(s.right_tabs.is_empty());
        assert_eq!(s.layout.active(), Some("b"));
    }

    #[test]
    fn moving_the_selected_tab_preserves_the_neighbor() {
        let mut s = workspace();
        s.split_at("c", Pane::Right).unwrap();
        assert_eq!(s.layout.document(Pane::Left), Some("b"));
        s.move_tab("b", Pane::Right, Some("c")).unwrap();
        assert_eq!(s.right_tabs, ["b", "c"]);
        assert_eq!(s.layout.document(Pane::Left), Some("a"));
        s.move_tab("a", Pane::Right, Some("c")).unwrap();
        assert_eq!(s.left_tabs, ["b", "a", "c"]);
        assert!(!s.layout.is_split());
        assert_eq!(s.layout.active(), Some("a"));
    }

    #[test]
    fn closing_a_tab_never_closes_its_partner() {
        let mut s = workspace();
        s.split_at("a", Pane::Left).unwrap();
        s.remove("c").unwrap();
        assert_eq!(s.layout.active(), Some("a"));
        assert_eq!(s.layout.document(Pane::Right), Some("b"));
        s.remove("a").unwrap();
        assert_eq!(s.left_tabs, ["b"]);
        assert_eq!(s.layout, Layout::Single { tab: "b".into() });
    }

    #[test]
    fn reorder_and_close_background_tab() {
        let mut s = workspace();
        s.move_tab("c", Pane::Left, Some("a")).unwrap();
        assert_eq!(s.left_tabs, ["c", "a", "b"]);
        s.remove("a").unwrap();
        assert_eq!(s.layout.active(), Some("c"));
        s.split_at("b", Pane::Right).unwrap();
        s.remove("b").unwrap();
        assert_eq!(s.layout, Layout::Single { tab: "c".into() });
    }

    #[test]
    fn session_changes_only_on_layout_transitions() {
        let mut s = workspace();
        let mut next = s.clone();
        next.layout.enter().unwrap();
        s.apply_workspace(next);
        let session = s.picker_session;
        let mut next = s.clone();
        next.layout.set_ratio(0.55).unwrap();
        s.apply_workspace(next);
        assert_eq!(s.picker_session, session);
        let mut next = s.clone();
        next.move_tab("a", Pane::Right, None).unwrap();
        s.apply_workspace(next);
        assert_ne!(s.picker_session, session);
        assert_eq!(s.active.as_deref(), Some("a"));
    }
}
