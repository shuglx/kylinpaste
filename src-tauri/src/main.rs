#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod appinfo;
mod clipboard_service;
mod hotkey;
mod logfile;
mod paste;
mod settings;
mod state;
mod system;
#[cfg(target_os = "linux")]
mod x11;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tauri::{Manager, WindowEvent};


/// 连续两次切换的最小间隔(毫秒):多个热键来源或键盘重复时不至于"闪一下又消失"
const TOGGLE_DEBOUNCE_MS: u64 = 250;
static LAST_TOGGLE_MS: AtomicU64 = AtomicU64::new(0);

// 主窗口"可见 / 有焦点"的镜像状态。
//
// **为什么不直接问窗口**:`Window::is_visible()/is_focused()` 在 Linux 上会直接读 GTK
// 内部状态,而调用它们的都是工作线程(热键监听线程、粘贴命令线程),GTK 不是线程安全的:
// 麒麟上表现为"按热键/点条目粘贴时直接崩溃"。所以一律只读自己维护的原子量,
// 真值只在主线程(show/hide 与 Focused 事件)里更新。
static WINDOW_VISIBLE: AtomicBool = AtomicBool::new(false);
static WINDOW_FOCUSED: AtomicBool = AtomicBool::new(false);
/// 主窗口最近一次的位置(物理坐标):
/// UKUI 等桌面会在窗口重新映射时重新摆放(呼出位置每次都变的原因),
/// 呼出时恢复,保证每次出现都在同一位置(mac 的 WM 自己记住位置,不走这里)。
///
/// 用 parking_lot 的锁:std 的会"中毒"(某个线程持锁时 panic 过,之后所有
/// `.lock().unwrap()` 都会 panic),而这个锁在窗口拖动时会被反复加解锁,
/// 一旦中毒就等于把应用打死——它保护的只是两个 i32,没有需要"中毒上报"的不变量。
static WIN_POS: Lazy<Mutex<Option<(i32, i32)>>> = Lazy::new(|| Mutex::new(None));
/// 置顶(图钉)状态镜像:粘贴链路据此决定"保持窗口显示"还是"隐藏",
/// Linux 呼出窗口后还要据此补发置顶状态(重映射会丢 ABOVE)
static ALWAYS_ON_TOP: AtomicBool = AtomicBool::new(false);

/// 当前是否置顶(镜像值,任意线程可读)
pub fn is_always_on_top() -> bool {
    ALWAYS_ON_TOP.load(Ordering::SeqCst)
}

/// 主窗口当前是否可见(镜像值,可在任意线程安全读取)
pub fn window_visible() -> bool {
    WINDOW_VISIBLE.load(Ordering::SeqCst)
}

/// 主窗口当前是否有焦点(镜像值)
pub fn window_focused() -> bool {
    WINDOW_FOCUSED.load(Ordering::SeqCst)
}

fn main() {
    // 目标机无 a11y DBus 服务时 GTK 会刷 dbind-WARNING,无害但吓人,提前关闭
    std::env::set_var("NO_AT_BRIDGE", "1");

    // Wayland 会话下 GPU/EGL 异常会让 WebKit 加速合成把窗口画成全透明。
    // 只在同时出现 WAYLAND_DISPLAY 和 DISPLAY(XWayland 兼容层)时禁用加速合成,
    // 纯 X11 会话不受影响。必须在 GTK/WebKit 初始化前设置。
    #[cfg(target_os = "linux")]
    {
        let has_wayland = std::env::var("WAYLAND_DISPLAY").map(|v| !v.is_empty()).unwrap_or(false);
        let has_x11 = std::env::var("DISPLAY").map(|v| !v.is_empty()).unwrap_or(false);
        if has_wayland && has_x11 {
            std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
        }
    }

    // 抢在应用窗口出现之前记下"当前活动窗口":应用启动后主窗口是可见的,
    // 用户不按热键、直接点选条目时,这就是最合理的粘贴落点。
    #[cfg(target_os = "linux")]
    x11::remember_target_window();
    #[cfg(target_os = "linux")]
    x11::remember_pointer_position();
    #[cfg(target_os = "macos")]
    crate::appinfo::remember_focused_window();

    tauri::Builder::default()
        .on_window_event(|event| match event.event() {
            // 任务栏右键「关闭」是用户唯一可见的关闭入口(窗口无标题栏):
            // 真退出应用。之前拦截成"收起窗口",用户以为关了、进程却还在,
            // 快捷键还能呼出,像出了 bug。窗口内没有关闭按钮,不存在误关问题。
            WindowEvent::CloseRequested { api, .. } => {
                if event.window().label() == "main" {
                    api.prevent_close();
                    klog!("[窗口] 收到关闭请求(任务栏关闭),退出应用");
                    // 落盘是 500ms 去抖的,退出前补一次:否则最后这段窗口内的改动会丢
                    state::flush_pending();
                    event.window().app_handle().exit(0);
                }
            }
            // 主窗口位置:拖动过程中持续更新(呼出时据此恢复)
            WindowEvent::Moved(position) => {
                if event.window().label() == "main" {
                    *WIN_POS.lock() = Some((position.x, position.y));
                }
            }
            // 焦点真值只在这里更新(主线程)
            WindowEvent::Focused(focused) => {
                if event.window().label() == "main" {
                    WINDOW_FOCUSED.store(*focused, Ordering::SeqCst);
                }
            }
            WindowEvent::Destroyed => {
                if event.window().label() == "main" {
                    WINDOW_VISIBLE.store(false, Ordering::SeqCst);
                    WINDOW_FOCUSED.store(false, Ordering::SeqCst);
                }
            }
            _ => {}
        })
        .setup(|app| {
            // 日志要最先起来:启动阶段的失败现场(以及 panic)都要落盘
            if let Some(dir) = app.path_resolver().app_data_dir() {
                logfile::init(dir);
            }
            logfile::install_panic_hook();
            klog!("[启动] setup 开始");
            logfile::log_environment();

            // 单实例检查:确认已有活实例(而非陈旧 socket)才退出
            if !system::acquire_single_instance(app.handle().clone()) {
                klog!("[启动] 检测到已有实例,已请求其显示窗口,本进程退出");
                std::process::exit(0);
            }

            // 设置要在历史和热键之前载入:保留条数上限、热键都要用它的值
            settings::start(&app.handle());

            // 载入上次的历史(落盘文件),再启动剪贴板监听
            state::start_persistence(&app.handle());

            // 全局热键唤起/隐藏主窗口(失败不致命:原因会记在 hotkey::status 里,
            // 设置界面会提示,用户也可以改绑)
            // Linux 优先用自建实现(原因见 x11.rs 顶部注释),抓键失败回退 Tauri 内置实现
            hotkey::init(&app.handle(), &settings::get().hotkey);

            clipboard_service::start(app.handle().clone())?;
            klog!("[启动] 剪贴板监听已启动");

            // 自检:缩略图要能被前端通过 asset 协议读到(scope 不匹配的话列表只会显示类型图标)
            if let Some(dir) = app.path_resolver().app_data_dir() {
                let sample = dir.join(state::THUMBS_DIR).join("sample.png");
                klog!(
                    "[资源] 缩略图 {} 在 asset scope 内: {}",
                    sample.display(),
                    app.asset_protocol_scope().is_allowed(&sample)
                );
            }

            // 防御性确保主窗口可见(顺带补一次聚焦,首启时用户可以直接输入/按数字键)
            let handle = app.handle();
                        // Linux:窗口外扩一圈透明边距(网页内自绘阴影),内容区大小不变
            #[cfg(target_os = "linux")]
            if let Some(win) = app.get_window("main") {
                use tauri::LogicalSize;
                let _ = win.set_size(LogicalSize::new(776.0, 536.0));
                let _ = win.set_min_size(Some(LogicalSize::new(576.0, 406.0)));
            }

show_main(&handle);

            klog!("[启动] 完成");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            state::cmd_get_history,
            state::cmd_get_total_copies,
            state::cmd_set_group,
            state::cmd_set_favorite,
            state::cmd_import_favorites,
            state::cmd_delete_records,
            state::cmd_get_asset_dirs,
            paste::cmd_paste_item,
            paste::cmd_paste_plain,
            paste::cmd_paste_rich,
            settings::cmd_get_settings,
            settings::cmd_set_settings,
            system::cmd_get_autostart,
            system::cmd_set_autostart,
            cmd_get_autostart_path,
            cmd_get_app_info,
            cmd_set_always_on_top,
            cmd_hide_main,
            cmd_quit_app,
            cmd_log,
            cmd_get_log_path,
            cmd_get_storage_files,
            cmd_open_path,
            cmd_reveal_file,
            cmd_get_hotkey_status,
            cmd_set_hotkey_recording,
        ])
        .build(tauri::generate_context!())
        .expect("KylinPaste 构建失败")
        .run(|_app, event| {
            // 事件循环结束前的最后一道收尾:兜住不走上面两个入口的退出路径
            // (macOS 从菜单/⌘Q 退出不会派发 CloseRequested)。flush_pending 是幂等的,
            // 没有待落盘的改动时直接返回。
            if let tauri::RunEvent::Exit = event {
                state::flush_pending();
            }
        });
}

/// 隐藏主窗口(隐藏到托盘)
///
/// macOS 下仅隐藏窗口时应用仍处于激活态且没有键窗口:
/// 模拟按键会被系统丢弃、焦点也不会交还目标应用,必须隐藏整个应用;
/// X11 下取消映射窗口即可,窗口管理器自动把焦点还给上一个窗口。
pub fn hide_main(app: &tauri::AppHandle) {
    WINDOW_VISIBLE.store(false, Ordering::SeqCst);
    WINDOW_FOCUSED.store(false, Ordering::SeqCst);
    #[cfg(target_os = "macos")]
    {
        let _ = app.hide();
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(win) = app.get_window("main") {
            let _ = win.hide();
        }
    }
}

/// 置顶(界面上的图钉):让主窗口始终浮在其它窗口之上
#[tauri::command]
fn cmd_set_always_on_top(app: tauri::AppHandle, enabled: bool) -> Result<bool, String> {
    let win = app.get_window("main").ok_or("主窗口不存在")?;
    ALWAYS_ON_TOP.store(enabled, Ordering::SeqCst);
    if let Err(e) = win.set_always_on_top(enabled) {
        klog!("[窗口] 置顶设置失败: {e}");
        return Err(e.to_string());
    }
    // Linux 再向窗口管理器直接发一遍 EWMH:GTK 的 keep_above 在 UKUI 等桌面
    // 上不一定被理会,置顶不生效的表现就是"点了别处窗口就被压到后面"
    #[cfg(target_os = "linux")]
    {
        let via_ewmh = x11::set_above(enabled);
        klog!("[窗口] 置顶={enabled}(GTK ✓,EWMH 请求={via_ewmh})");
    }
    #[cfg(not(target_os = "linux"))]
    klog!("[窗口] 置顶={enabled}");
    Ok(enabled)
}

/// 隐藏主窗口(窗口没有标题栏,Esc 用它收起来)
#[tauri::command]
fn cmd_hide_main(app: tauri::AppHandle) {
    hide_main(&app);
}

/// 应用名与版本(设置界面"关于"页展示)
#[derive(serde::Serialize)]
struct AppInfo {
    name: String,
    version: String,
}

#[tauri::command]
fn cmd_get_app_info(app: tauri::AppHandle) -> AppInfo {
    let pkg = app.package_info();
    AppInfo {
        name: pkg.name.clone(),
        version: pkg.version.to_string(),
    }
}

/// 退出应用。去掉托盘之后,这是唯一的退出入口(设置界面 → 关于)。
#[tauri::command]
fn cmd_quit_app(app: tauri::AppHandle) {
    klog!("[启动] 用户从设置界面退出应用");
    // 落盘是 500ms 去抖的,退出前补一次:否则最后这段窗口内的改动会丢
    state::flush_pending();
    app.exit(0);
}

/// 前端往日志里写一行(比如 WebView 的 UA:用来确认 WebKitGTK 版本,判断 CSS 支持范围)
#[tauri::command]
fn cmd_log(message: String) {
    klog!("[前端] {message}");
}

/// 日志文件路径(设置界面"关于"页可以显示出来,方便用户拷给开发者)
#[tauri::command]
fn cmd_get_log_path() -> Option<String> {
    logfile::path().map(|p| p.to_string_lossy().into_owned())
}

/// "存储"页展示的文件
#[derive(serde::Serialize)]
struct StorageFile {
    name: String,
    path: String,
}

/// 存储页展示的文件列表(记录文件 + 设置文件)
#[tauri::command]
fn cmd_get_storage_files() -> Vec<StorageFile> {
    let mut files = Vec::new();
    let mut push = |p: Option<std::path::PathBuf>| {
        if let Some(p) = p {
            files.push(StorageFile {
                name: p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path: p.to_string_lossy().into_owned(),
            });
        }
    };
    push(state::history_path());
    push(settings::file_path());
    files
}

/// 用系统默认程序打开"存储"页里的文件。
///
/// 只放行应用自己的存储文件与日志文件——不给前端一个任意路径启动器。
#[tauri::command]
fn cmd_open_path(path: String) -> Result<(), String> {
    let allowed = cmd_get_storage_files().iter().any(|f| f.path == path)
        || logfile::path().map(|p| p.to_string_lossy() == path).unwrap_or(false);
    if !allowed {
        return Err("只允许打开应用自己的存储文件".into());
    }
    let result = open_with_system(&path);
    match &result {
        Ok(()) => klog!("[存储] 已请求系统打开 {path}"),
        Err(e) => klog!("[存储] 打开 {path} 失败: {e}"),
    }
    result
}

/// 启动一个"打开器"子进程,并把它交给后台专职线程回收,返回子进程 pid。
///
/// **不能 `spawn()` 之后直接丢掉 `Child`**:Rust 的 `Child` 没有 Drop 实现,
/// 子进程退出后不会被 `wait`,会在进程表里留下一个僵尸(defunct)条目。
/// 本应用是常驻不退出的(靠全局热键唤起),这类条目会随"打开文件/定位文件"的
/// 使用次数一直累积。
///
/// 也**不能就地 `wait()`**:`open`/`xdg-open` 在部分桌面会等到被打开的程序退出
/// 才返回,"不能阻塞命令线程"正是当初改成 spawn 的原因。所以把回收挪到独立线程,
/// 两边都不牺牲。
///
/// 返回 pid 只是为了日志/测试能引用它;调用方可直接 `.map(|_| ())` 忽略。
fn spawn_detached(command: &mut std::process::Command) -> Result<u32, String> {
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let pid = child.id();
    std::thread::spawn(move || {
        // 只为回收:退出码不关心。stdio 是继承的,没有管道需要读,不会阻塞在 wait 上。
        let _ = child.wait();
    });
    Ok(pid)
}

fn open_with_system(path: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        cmd.arg(path);
        spawn_detached(&mut cmd).map(|_| ())
    }
    #[cfg(target_os = "linux")]
    {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(path);
        spawn_detached(&mut cmd).map(|_| ())
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("explorer");
        cmd.arg(path);
        spawn_detached(&mut cmd).map(|_| ())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
        Err("当前平台不支持用系统程序打开文件".to_string())
    }
}

/// 自启动 .desktop 文件的路径(设置界面提示用户"写到哪里了")
#[tauri::command]
fn cmd_get_autostart_path() -> Option<String> {
    system::autostart_path_str()
}

/// 特殊操作:在文件管理器中显示文件(mac 在 Finder 里定位,linux 打开所在目录)
#[tauri::command]
fn cmd_reveal_file(app: tauri::AppHandle, path: String) -> Result<(), String> {
    // 旧记录可能存的是 file:// + 百分号编码,先归一化成本地路径
    let real = clipboard_service::normalize_file_entry(&path);
    let p = std::path::Path::new(&real);
    if !p.is_file() {
        return Err(format!("文件不存在: {real}"));
    }
    // 先收起自己的窗口,别挡住弹出来的文件管理器
    hide_main(&app);
    #[cfg(target_os = "macos")]
    let result = {
        let mut cmd = std::process::Command::new("open");
        cmd.arg("-R").arg(&real);
        spawn_detached(&mut cmd)
            .map(|_| ())
            .map_err(|e| format!("在 Finder 中定位失败: {e}"))
    };
    #[cfg(target_os = "linux")]
    let result = {
        let dir = p
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_string());
        open_with_system(&dir)
    };
    match &result {
        Ok(()) => klog!("[特殊操作] 已在文件管理器中显示 {real}"),
        Err(e) => klog!("[特殊操作] 定位文件失败: {e}"),
    }
    result
}

/// 全局热键的注册状态(设置界面据此提示"没绑上/被占用/是 Wayland")
#[tauri::command]
fn cmd_get_hotkey_status() -> hotkey::HotkeyStatus {
    hotkey::status()
}

/// 设置界面开始/结束录快捷键:期间暂停全局热键,
/// 否则被动抓键会把按键事件从 webview 手里截走,当前生效的组合永远录不进去
#[tauri::command]
fn cmd_set_hotkey_recording(app: tauri::AppHandle, recording: bool) {
    hotkey::set_recording(&app, recording);
}

/// 显示主窗口并抢到焦点(粘贴时需要把焦点还给"上一个活动窗口",所以先记下来)
pub fn show_main(app: &tauri::AppHandle) {
    // 呼出事件:前端收到后从设置页等切回记录列表(每次呼出固定回到筛选入口)
    let _ = app.emit_all("window-summoned", ());
    #[cfg(target_os = "linux")]
    x11::remember_target_window();
    #[cfg(target_os = "linux")]
    x11::remember_pointer_position();
    // macOS:同 X11 的"记住目标窗口"——应用重新被激活时 key window 由应用自己挑,
    // 多窗口应用(如邮件客户端的写信窗口)常常回到主窗口而不是用户在打字的窗口
    #[cfg(target_os = "macos")]
    crate::appinfo::remember_focused_window();

    // macOS:应用可能整体处于隐藏状态,先恢复再显示
    #[cfg(target_os = "macos")]
    let _ = app.show();

    if let Some(win) = app.get_window("main") {
        // UKUI 会在窗口重新映射时重新摆放位置,呼出前恢复用户拖放过的位置;
        // mac 的窗口管理器自己会记住位置,不需要这一步
        #[cfg(target_os = "linux")]
        if let Some((x, y)) = *WIN_POS.lock() {
            let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
        }
        let _ = win.show();
        let _ = win.unminimize();
    }
    WINDOW_VISIBLE.store(true, Ordering::SeqCst);

    #[cfg(target_os = "linux")]
    {
        // UKUI 等桌面对 tao/GTK 的 set_focus 有"防抢焦点"式忽略:窗口已经映射时
        // set_focus 是空操作,表现就是"窗口在跑但按热键呼不到最前"。
        // 所以等窗口进入 _NET_CLIENT_LIST 后,直接发 EWMH 激活(source=2 可绕过限制),
        // 由 activate_window 内部兜底 XSetInputFocus。
        std::thread::spawn(move || {
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(80));
                if !window_visible() {
                    return;
                }
                if let Some(xid) = x11::main_window_xid() {
                    if x11::activate_window(xid) {
                        klog!("[窗口] 已通过 EWMH 前置并聚焦主窗口");
                        return;
                    }
                }
            }
            klog!("[窗口] EWMH 前置主窗口未成功(桌面可能未响应激活请求)");
        });
        // 置顶状态下补发一次 ABOVE:UKUI 这类桌面在窗口取消映射再映射后
        // 会丢 _NET_WM_STATE_ABOVE,表现为"图钉亮着但窗口被压到后面"
        if is_always_on_top() {
            let ok = x11::set_above(true);
            klog!("[窗口] 呼出后补发置顶状态: {ok}");
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        // show() 只是投递一个窗口请求,而 tao 的 set_focus() 会检查"窗口当前是否可见",
        // 紧跟着调用时窗口还没映射,聚焦请求会被直接丢弃:窗口虽然被映射出来,
        // 却拿不到焦点(还可能压在别的窗口后面),用户得再按一次热键才"真的出来"。
        // 这里用"自己记的可见状态 + 稍等再聚焦"代替轮询 is_visible()(工作线程读 GTK 会崩)。
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            for _ in 0..8 {
                if window_focused() || !window_visible() {
                    return;
                }
                let focus_handle = handle.clone();
                let _ = handle.run_on_main_thread(move || {
                    if let Some(win) = focus_handle.get_window("main") {
                        let _ = win.set_focus();
                    }
                });
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
            klog!("[窗口] 等待窗口获得焦点超时,未能补发聚焦请求");
        });
    }
}

/// 显示/隐藏主窗口
pub fn toggle_main_window(app: &tauri::AppHandle) {
    // 去抖:忽略键盘重复、或多个热键来源造成的连续触发
    let now = state::now_ms();
    let last = LAST_TOGGLE_MS.load(Ordering::SeqCst);
    if now.saturating_sub(last) < TOGGLE_DEBOUNCE_MS {
        return;
    }
    LAST_TOGGLE_MS.store(now, Ordering::SeqCst);

    let visible = window_visible();
    // Linux:活动窗口以 X11 的 _NET_ACTIVE_WINDOW 为准 —— 镜像的焦点状态依赖 GTK
    // 的 Focused 事件,UKUI 这类桌面收不到,会让切换走错分支(该前置时什么都不做)。
    // 可见但不是活动窗口 → 前置并聚焦;是活动窗口 → 隐藏;不可见 → 显示。
    #[cfg(target_os = "linux")]
    let focused = x11::main_window_is_active();
    #[cfg(not(target_os = "linux"))]
    let focused = window_focused();
    if visible && focused {
        klog!("[窗口] 热键切换: 可见={visible} 是活动窗口={focused} → 隐藏");
        hide_main(app);
    } else {
        klog!("[窗口] 热键切换: 可见={visible} 是活动窗口={focused} → 显示并前置");
        show_main(app);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    /// 指定 pid 是否还在进程表里。
    ///
    /// 关键点:**僵尸进程仍然在进程表里**,只有被 `wait` 回收之后才消失。
    /// 所以"消失"就等于"被回收了"。
    #[cfg(unix)]
    fn child_exists(pid: u32) -> bool {
        // Linux:/proc/<pid> 在回收后立刻消失(僵尸则一直存在)
        #[cfg(target_os = "linux")]
        if std::path::Path::new("/proc/self").exists() {
            return std::path::Path::new(&format!("/proc/{pid}")).exists();
        }
        // macOS(以及没有 /proc 的 Linux 容器)退回 ps:进程不存在时输出为空
        std::process::Command::new("ps")
            .arg("-p")
            .arg(pid.to_string())
            .arg("-o")
            .arg("state=")
            .output()
            .map(|out| !String::from_utf8_lossy(&out.stdout).trim().is_empty())
            .unwrap_or(false)
    }

    /// `spawn_detached` 必须真的回收子进程:只 spawn 不 wait 的话,子进程退出后会
    /// 变成僵尸(defunct)常驻进程表 —— 常驻应用积累下去就是资源泄漏。
    #[cfg(unix)]
    #[test]
    fn detached_child_is_reaped() {
        // 让子进程活一小会儿,好观察到"存在 → 消失"的完整过程:
        // 若直接 exit 0,回收线程可能在第一次探测之前就把它收掉,反而看不出区别。
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg("sleep 0.4");
        let pid = super::spawn_detached(&mut cmd).expect("启动子进程");

        // 1) 先确认它确实起来了(否则"消失"毫无意义)
        let appear_deadline = Instant::now() + Duration::from_secs(5);
        while !child_exists(pid) {
            assert!(
                Instant::now() < appear_deadline,
                "子进程 {pid} 没有出现在进程表里"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // 2) 它退出后必须从进程表消失(没被回收的话会一直以 Z 状态留着)
        let gone_deadline = Instant::now() + Duration::from_secs(5);
        while child_exists(pid) {
            assert!(
                Instant::now() < gone_deadline,
                "子进程 {pid} 退出后仍留在进程表里:未被 wait 回收(僵尸)"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
