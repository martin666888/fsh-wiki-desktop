# 飞书文档轻客户端

将飞书文档网页版封装为桌面窗口。基于 Tauri 2、React，Windows 使用系统 WebView2，macOS 使用系统 WKWebView。支持多标签、分屏和自定义显示字体；Windows 和 Mac 均支持在应用内检查、下载并安装更新。

## 功能与边界

- 每个页面使用独立 WebView，切换时隐藏而不销毁，保留当前页面状态。标签放不下时，点击该栏两端的箭头或使用普通鼠标滚轮可查看其他标签。点击标签切换文档，中键关闭。
- 后台页面连续闲置 10 分钟后自动尝试休眠（每 30 秒检查），切回时由 WebView2 自动唤醒，不重新加载文档。可见的分屏页面不休眠，导航和加载会重置等待时间。休眠保留页面实例，但会暂停脚本与定时器，协作更新可能等到唤醒后恢复；浏览器拒绝休眠时稍后再试，不强制卸载页面。实际内存回收由 WebView2 和系统决定。
- 顶部「分屏」支持单页、左侧文章加右侧选页、左右双文档三种状态。复用原标签的 WebView，分屏、切换和退出均不重新导航页面。
- 无边框主窗口支持拖动、双击最大化和窗口控制；设置窗口复用时可从最小化恢复，关闭主窗口会同时关闭设置窗口。
- 设置窗口从左侧切换显示字体和关于，右侧显示对应选项。西文、中文、代码字体分别设置，只改变本地显示，不修改文档。代码与图标子树单独保护；关闭字体后，已有标签重新导航同样清除覆盖样式。
- 飞书和 Lark 域的标准 HTTPS 链接在应用内打开。飞书登录时，当前页面可通过 `https://accounts.doubao.com/flow-account/oauth/authorize/` 完成授权，要求唯一的 `redirect_uri` 指向 `https://www.feishu.cn/suite/passport/authentication/idpx/doubao/callback`。其他 HTTP/HTTPS 链接交给系统浏览器。带用户名密码的 URL、文件链接及未知协议不交给系统执行。
- `target="_blank"` 由原生新窗口回调分流，内部文档打开为标签。文档页面保留浏览器默认右键菜单，具体菜单项取决于右键目标；飞书页面自己的菜单仍由页面处理。
- 文档菜单“下载为”（Word / PDF / Markdown）及附件下载沿用 WebView2 的默认下载目录和下载行为；下载开始、完成和取消提示显示在标签栏右侧，5 秒后渐隐；悬停或键盘聚焦时保留，长路径以省略号显示，悬停可查看完整路径。完成提示使用实际保存路径（包含重名时自动调整的文件名），失败提示保留至手动关闭。下载期间该页面不进入闲置休眠，结束后重新计时。
- 单实例：再次启动时还原并激活已有主窗口。开发版与安装版共用应用标识，会相互排斥。
- 更新可自动检查、可选自动下载，安装始终需要点击「重启并安装」。

## 代码入口与权限

`src-tauri/src/lib.rs` 负责应用装配和设置窗口；`tabs.rs` 管理标签和工作区快照；`layout.rs` 定义布局状态与尺寸约束；`native.rs` 接入 WebView2 焦点、加载结果、预览和分隔线鼠标捕获；`fonts.rs` 管理字体；`navigation.rs` 统一链接分类；`storage.rs` 提供原子写入；`updates.rs` 管理更新任务、签名缓存和安装。

主窗口使用 `WindowBuilder`，再通过 `add_child()` 挂载高 42 逻辑像素的本地 `ui` 标签栏、本地 `workspace` 选页与分隔线、独立内容 WebView。窗口过窄时显示布局提示；布局按 `scale_factor` 换算成物理像素。布局操作串行执行，原生位置统一在主线程更新。涉及 WebView 增删的命令保持 `async`，避免主线程重入阻塞。

标题通过 Tauri 的原生 `on_document_title_changed` 回调读取，Rust 保存完整标签快照并通知本地标签栏和工作区。应用命令由 `build.rs` 声明 ACL，仅本地 `ui/settings/workspace` WebView 获得各自所需能力；远程飞书页面没有本地 IPC 权限。CSP 限制本地界面资源，开发 CSP 单独允许 Vite 连接；这不替代飞书网页自己的 CSP。

前端入口为 `src/App.tsx`、`src/Workspace.tsx` 和 `src/Settings.tsx`。设置保存失败会显示原因，只有后端保存成功才确认新值；更新状态包含检查、下载、取消和安装阶段。

## 分屏浏览

- 点击「分屏」，从右侧选页区将已打开的标签移到右栏，或选择「在此打开首页」。选页支持搜索、预览、方向键和 Enter，Esc 取消选页。
- 两栏各有一排横向标签和「＋」。点击标签只切换所在栏，网页请求新开飞书文档时也在来源栏添加标签。主页面保持飞书网页版。
- 拖动标签可在栏内排序或移到另一栏。单栏有多个标签时，将标签拖到下方网页的左、右边缘即可分栏。标签获得键盘焦点后，Ctrl+Shift+左/右方向键也可以分栏或移到对应一侧。
- 关闭标签只关闭该文档。某栏空了，另一栏自动铺满窗口。「合并」按先左后右的顺序保留所有标签，显示最近操作的文档。切换、移动、合并均复用原 WebView。
- 分隔线宽 6 逻辑像素，可拖动，双击恢复均分；获得焦点后支持方向键、Shift 加方向键、Home/End、Enter，拖动时 Esc 撤销。每栏最小宽度 480，窗口至少 966 逻辑像素宽才可分屏。变窄时暂时显示当前页面，扩大后恢复原比例。
- 页面加载状态和失败重试入口位于标签栏。
- 标签与分屏布局只在本次运行中保留，重启仍打开首页。

## 数据目录

```text
<安装目录>\
├── feishu-desktop.exe
├── uninstall.exe
└── data\
    ├── fonts.json         字体配置
    ├── updates.json       更新偏好
    ├── update\
    │   ├── pending.json   安装包、签名与版本组成的原子缓存
    │   └── setup-<版本>.exe  验签后生成的 NSIS 安装包
    └── webview\           WebView2 缓存与登录状态
```

目录以 exe 所在位置为基准，运行账户必须能写入。开发模式对应 `src-tauri/target/debug/data/`，与安装版各自维护登录数据。安装目录数据、登录状态、私钥、依赖及本地验证产物不入库。卸载后如需彻底清理登录状态，请检查并手动移除遗留 `data\`；删除前先备份需要保留的数据。

配置和更新缓存采用同目录临时文件写完、同步后替换，失败保留原文件。旧版本的独立 `pending-*.exe` 没有保存完整验证信息，新版本不会直接信任或安装它们，也不会自动删除；需要重新下载一次更新。

### macOS 数据

Mac 在 `~/Library/Application Support/com.webstudy.feishu-desktop/` 保存字体配置、`updates.json` 更新偏好和 `update/pending.json` 待安装缓存。开发构建使用该目录下的 `debug/`。应用包和 DMG 内不写入用户数据，替换 `.app` 时保留字体等配置。WKWebView 的登录状态与网页缓存由系统 WebKit 默认持久化存储管理，`data_directory` 不控制它的位置；开发版和安装版可能共用网站登录状态，自动化原生回归须使用独立应用标识或临时网页存储。

## 应用内更新

在「设置 → 关于」中可以手动检查更新，也可以分别控制「启动时检查更新」和「发现新版本后自动下载」。两端正式构建默认在启动时检查。Mac 默认自动下载，Windows 默认手动下载。自动下载也适用于手动检查发现的新版。开发构建不会在启动时查询线上更新。

1. 有新版时，设置图标会显示提示，点击后直接进入「关于」。检查和下载都可以取消。检查超时为 30 秒，下载超时为 5 分钟。没有总长度时显示已下载大小。
2. 下载完成后，客户端使用内置公钥验证签名，核对签名绑定的版本和当前平台，将更新包与签名、版本一起原子写入缓存。包大小上限为 128 MiB。重新启动会复核已有缓存，有有效待安装包时跳过联网检查。
3. 保存正在编辑的内容，点击「重启并安装」。客户端重新读取和验证缓存，支持断网安装。不会在后台自行重启。重启后按原有规则打开首页。

更新入口配置在 `src-tauri/tauri.conf.json` 的 `plugins.updater.endpoints`，读取最新稳定版的 `latest.json`。两端只安装高于当前版本的稳定版本。

### Mac

v0.1.20 和更早的 Mac 版本需先用 DMG 手动升级一次。退出旧应用，将新版拖入「应用程序」或个人目录下可写的「应用程序」文件夹，再从该位置启动。旧清单只有 Windows 安装器时，「关于」会提示当前发布尚未提供 Mac 更新包。

Mac 的两个处理器架构共用签名的 `.app.tar.gz`。安装前验证应用标识、版本、可执行文件、处理器架构和应用签名。安装在应用所在卷的临时目录内完成准备，再原子交换新旧应用。替换后校验失败会尝试换回旧版。只读映像、系统隔离运行位置或目录权限不足时，先把应用移到可写的安装位置，再重试已下载的包。更新不修改钥匙串权限。

### Windows

Windows 使用 `data/update/setup-<版本>.exe`。启动时可用有效缓存恢复缺失或损坏的 EXE。安装前用禁止改写和删除的只读句柄再次验签，只启动 NSIS 安装器。安装器成功启动后客户端才退出。启动失败、取消安装或安装完成后保留 EXE 与缓存。

## 开发与本地检查

需要 Node.js 22 或更高版本、Rust stable、Windows C++ 构建工具和 WebView2 Runtime。CI 使用 Node.js 22；本机依赖版本以锁文件为准。

```powershell
npm ci
npm run tauri dev
```

启动开发版前应退出安装版；本地检查无需启动客户端，也不会读取生产登录资料或使用生产签名私钥：

```powershell
npm run check
npm run check:rust
```

- `check:project`：核对 npm、Cargo、Tauri、两份锁文件的版本，并检查 CSP、远程权限与签名发布配置。指定 tag 可运行 `npm run check:project -- --tag v0.1.21`。
- `check:signatures`：使用 Node 内置 `assert/crypto` 和公开签名向量验证 Ed/ED 兼容、bytes 与可信注释篡改拒绝、版本绑定和稳定版顺序，覆盖 Windows 独立验签和双平台更新清单。只用公开测试数据，不使用私钥或可执行安装器。
- `check`：依次执行上述脚本及 TypeScript/Vite 构建。
- `check:rust`：依次运行 Rust 格式检查、锁定依赖检查、严格 Clippy 和 Rust 自带的单元测试。已有依赖齐全时，可单独运行 cargo check/clippy/test 并增加 `--offline`。

没有引入第三方测试框架。GitHub 的常规提交/PR 检查使用相同命令；这些检查不能替代真实飞书登录、混合 DPI、读屏器与真实安装升级验收。原生操作验证应使用独立测试账户和临时数据目录，避免影响日常安装版。

下载状态可用 `cargo run --manifest-path src-tauri/Cargo.toml --example download-smoke` 做 Windows 原生回归，追加 `-- --auto` 可自动验证 HTTP 附件下载、文件内容及下载活动计数释放。测试窗口使用临时 WebView2 配置及本机回环 HTTP 页面，下载到 `.local-artifacts/download-smoke-output/`，不连接飞书、不读取正式登录信息。点击各格式按钮并重复下载，检查开始/完成提示、实际路径和重名文件；这些文件是用于校验传输的测试文本，并非有效的 Office/PDF 文档。此检查不能替代真实飞书菜单导出验收。

## macOS 开发与打包

需要 macOS 12 或更高版本、Node.js 22 或更高版本、Rust stable，以及 Xcode Command Line Tools。可用 `xcode-select -p` 检查 Apple 编译工具，用 `cargo --version` 检查 Rust；未安装时分别运行 `xcode-select --install`，并按 [Tauri 环境要求](https://v2.tauri.app/start/prerequisites/) 安装 Rust。

若安装 Rust 后当前终端仍找不到 `cargo`，先运行 `source "$HOME/.cargo/env"`。在项目根目录执行：

```sh
npm ci
npm run tauri dev
```

修改 `src/` 中的界面或 `src-tauri/src/` 中的 Rust 代码后，运行检查并重新打包：

```sh
npm run check
npm run check:rust
npm run build:mac
```

`tauri.macos.conf.json` 会在 Mac 上自动合并到基础配置，生成当前机器架构的包，不改变 Windows 的 NSIS 发布流程。Apple Silicon Mac 的输出为：

- `src-tauri/target/release/bundle/macos/飞书文档轻客户端.app`
- `src-tauri/target/release/bundle/dmg/飞书文档轻客户端_0.1.21_aarch64.dmg`

打开 DMG，将应用拖入「应用程序」后启动。后续修改重复检查和打包，再退出旧应用并替换即可；包内已嵌入前端资源，启动不依赖 Vite。Intel Mac 需在 Intel Mac 上构建，或在本机安装对应 Rust target 后构建通用包：

```sh
rustup target add x86_64-apple-darwin
npm run tauri -- build --ci --bundles app,dmg --target universal-apple-darwin -- --locked
```

通用包位于 `src-tauri/target/universal-apple-darwin/release/bundle/`。当前本地包采用 ad-hoc 签名，未经过 Apple 公证。向其他 Mac 分发时，Gatekeeper 可能要求用户在「系统设置 → 隐私与安全性」中允许打开；若要让用户通过 Gatekeeper 直接验证，需要使用自己的 Developer ID Application 证书并完成 Apple 公证，参见 [Tauri macOS 签名指南](https://v2.tauri.app/distribute/sign/macos/)。正式签名可通过 `--config` 覆盖 `bundle.macOS.signingIdentity`，再提供指南中的公证环境变量；它与 Windows 更新签名是两套独立机制。

Mac 的远程飞书页面使用 Chromium 兼容 User-Agent 请求现代网页资源，避免飞书 WebKit/Safari 资源分支的主页初始化模块冲突。实际渲染引擎仍是系统 WKWebView；该兼容标识只用于远程文档页面，Windows 使用 WebView2 的默认标识。

Mac 版当前限制：WebView2 闲置休眠、选页缩略图、原生分隔线鼠标拖动及页面焦点跟踪尚未移植。分隔线可获得焦点后用方向键、Home/End、Enter 调整。下载使用 WKWebView 的下载回调保存到系统下载文件夹并显示完成或失败提示，完成回调不提供实际路径。Mac 使用通用页面加载回调，尚无与 WebView2 等价的网络错误分类。真实飞书登录和各格式导出仍需人工验收。

WKWebView 在网页持久化 WebCrypto 密钥时可能请求访问钥匙串中的「应用名称 WebCrypto Master Key」。这是 WebKit 用来加密本地持久化密钥的主密钥，参见 [WebKit 源码](https://github.com/WebKit/WebKit/blob/main/Source/WebCore/platform/LocalizedStrings.cpp#L1412-L1419)。若系统要求密码，通常使用登录钥匙串的密码；该密码一般与 Mac 登录密码相同。重新编译或更换应用身份后可能重新要求授权。拒绝可能影响网页加密密钥的持久化，但不影响构建和打包；本地验证无需为此授予长期访问。

## 手动测试打包

1. 在 GitHub 仓库打开 **Actions → 测试打包 → Run workflow**，选择要测试的分支，再点 **Run workflow**。首次使用前，默认分支和所选分支都要包含 `.github/workflows/test-build.yml`。
2. 打开这次运行，在 **Artifacts** 下载 Windows x64 的 `setup.exe` 或 Mac 通用 `.dmg`（Apple Silicon 和 Intel）。文件名包含源码版本、运行编号和重试次数，保留 14 天。两边独立构建，一边失败时仍可下载另一边已成功上传的包。
3. 安装后打开「飞书文档轻客户端测试版」。测试包通过 `src-tauri/tauri.test.conf.json` 使用独立名称和应用标识，保留源码版本号。Mac 测试版使用临时签名，未经 Apple 公证，禁用正式版更新。Windows 客户端仍会检查正式版更新，测试期间请勿安装正式版更新。

该流程只接受手动触发，不读取发布私钥、不生成更新签名或 `latest.json`，也不会创建标签或 Release。普通分支推送仍走 Check，正式发布仍走 Release。

## Windows 构建与签名

正式构建的 `bundle.createUpdaterArtifacts` 保持开启，发布构建必须取得原有签名私钥。公钥在 `tauri.conf.json` 中，私钥及密码保存在仓库之外；不要打印到日志或提交到 Git。

```powershell
$keyDir = Join-Path $env:USERPROFILE '.tauri'
$env:TAURI_SIGNING_PRIVATE_KEY = (Get-Content -Raw (Join-Path $keyDir 'fsh-wiki.key')).Trim()
$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = (Get-Content -Raw (Join-Path $keyDir 'fsh-wiki.key.password')).Trim()
npm run tauri -- build --ci -- --locked
```

`--ci` 禁止交互式询问，缺少必要签名配置时应直接失败。产物位于 `src-tauri/target/release/bundle/nsis/`：

- `飞书文档轻客户端_<版本>_x64-setup.exe`：NSIS 安装器，同时用作更新包。
- 同名 `.sig`：更新签名，必须随安装器保存并上传；`latest.json` 引用它的内容。

Tauri 2 的 NSIS 更新产物是安装器与签名，无需 v1 的 `.nsis.zip` 包装。Windows 版的离线更新和发布校验仅支持中文 NSIS 安装器。

## 发版流程

推送 `v<SemVer>` tag 会触发 Release 工作流；这一步会对外发布，需要先完成本地检查并获得发版授权。版本与 tag 必须保持一致。Release 标题与 tag 相同，例如 `v0.1.21`。

准备新版本时同步修改 `package.json`、`src-tauri/Cargo.toml`、`src-tauri/tauri.conf.json`，再更新 `package-lock.json` 和 `src-tauri/Cargo.lock` 中对应的应用版本。不得只改 tag。同步更新 `.github/workflows/release.yml` 中的 `releaseBody` 为该版本的发布说明。先验证待发布版本，例如：

```powershell
npm run check:project -- --tag v0.1.21
npm run check
npm run check:rust
```

只有源码与锁文件已经全部升级到示例版本，上述 tag 检查才会通过。每次正式发布需高于当前最新稳定版；已公开版本禁止重新上传覆盖。

正式发布使用同一个草稿，两个平台都通过校验后才会公开。

1. Windows 构建签名的 NSIS 安装器并上传草稿。运行 `node scripts/release.mjs verify-windows`，重新下载 EXE 和签名，校验安装器格式和可信版本。
2. Mac 在 `tauri.macos.conf.json` 上叠加 `tauri.macos-release.conf.json`，生成通用 DMG、`.app.tar.gz` 及其 `.sig`。验证应用标识、版本、双架构、签名、磁盘映像及归档解包后的内容。上传后重新下载并比对。
3. `release:manifest` 重新下载并验证两个签名包，生成一份 `latest.json`。`windows-x86_64` 仍指向 EXE，`darwin-aarch64` 和 `darwin-x86_64` 指向同一个通用应用归档。
4. `release:publish` 从草稿复核两种签名和三条平台记录，再一次性公开。中途失败保留草稿，现有稳定入口不变。

Release 工作流全局串行；最终公开前再次拒绝低于或等于当前稳定版的任务。包含预发布标识的 tag（如 `v0.2.0-beta.1`）发布为 prerelease，并明确不修改 latest。当前客户端只跟随稳定入口，不自动接收这些预发布版本。

清单脚本使用构建步骤返回的 Release ID 读取草稿，并按资源 ID 下载验证，避免按 tag 查询仅公开版本时遗漏草稿。下载链接使用 API 的真实资源名，避免 GitHub 规范化中文文件名造成链接错误。`includeUpdaterJson` 关闭，由 `scripts/release.mjs` 统一生成和校验清单。`release:prepare`、`release:manifest`、`release:publish` 是供 CI 使用的发布操作，需要 `GH_TOKEN`、`GITHUB_REPOSITORY` 和 `RELEASE_TAG`；`verify-windows`、`manifest` 和 `publish` 还需构建输出的 `RELEASE_ID`。不要把它们当成普通本地检查命令。

### 签名保留

仓库 Secrets 保留既有 `TAURI_SIGNING_PRIVATE_KEY` 和 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`。两端共用原有 Tauri 更新密钥，私钥只传给各自的正式构建步骤，后续校验只使用公开配置；PR 检查无需签名 Secrets。维护签名密钥及密码的独立备份，发布修复不能重新生成或替换公钥，否则现有安装版无法验证新更新。

只有从未对外分发过的初始项目才可新建签名密钥：

```powershell
npm run tauri -- signer generate -w ~/.tauri/fsh-wiki.key -p '<密码>'
```

已有项目的密钥轮换需另行安排迁移。丢失当前私钥时无法为旧公钥签发可信更新，必须通过明确的手动重新安装或预先设计的迁移流程处理。

## 已知范围

线上发布提供 Windows x64 NSIS 安装包和 Mac 通用 DMG（Apple Silicon / Intel，macOS 12 及以上）。Mac 采用 ad-hoc 应用签名，未经 Apple 公证。应用内更新另用 Tauri 更新签名，DMG 仍用于首次安装和手动升级。Windows 依赖可用的 WebView2 Runtime；精简系统或缺少 Runtime 的设备需要安装运行时。字体规则对图标和代码子树做了保护，但飞书页面结构可能改变，应结合真实文档回归。当前没有承诺重启恢复全部已打开标签、离线阅读正文或多账户隔离。

公开签名向量的第三方许可见 `scripts/NOTICE-minisign.txt`。
