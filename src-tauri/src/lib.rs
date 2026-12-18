#![cfg_attr(windows, windows_subsystem = "windows")]

mod affinity;
mod config;
mod disk_limit;
mod error;
mod logger;
mod low_power;
mod monitor;
mod power;
mod priority;
mod process;
mod startup;

use config::Config;
use monitor::{Command, Event, RuleSnapshot};
use serde::Serialize;
use std::{io::Write, path::Path, sync::{atomic::{AtomicBool, Ordering}, mpsc, Mutex}, thread::JoinHandle};
use tauri::{Emitter, Manager, RunEvent, State, WindowEvent};

const LOG_LIMIT: usize = 100;
/// 日志按行追加，超过该大小时才裁剪为最近 `LOG_LIMIT` 行，避免每写一行都重写整个文件。
const LOG_TRIM_BYTES: u64 = 64 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub struct AppState {
    config: Mutex<Config>,
    monitor_tx: Mutex<mpsc::Sender<Command>>,
    runtime: Mutex<RuntimeStatus>,
    /// 配置文件解析失败、当前使用默认配置。此时不做任何自动保存，直到用户主动保存设置。
    load_failed: AtomicBool,
    monitor_thread: Mutex<Option<JoinHandle<()>>>,
    event_thread: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeStatus {
    pub enabled: bool,
    pub paused: bool,
    pub logical_cpus: usize,
    pub processor_group_supported: bool,
    pub permission_denied: bool,
    pub elevated: bool,
    pub config_error: Option<String>,
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Result<Config, String> { state.config.lock().map(|config| config.clone()).map_err(|e| e.to_string()) }

/// 同步命令会在主线程执行，耗时操作放到阻塞线程池，避免卡住界面。
async fn blocking<T: Send + 'static>(task: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(task).await.map_err(|error| error.to_string())
}

/// 自动保存（窗口尺寸、开机启动同步等）。配置加载失败时跳过，避免默认配置覆盖用户原文件。
fn auto_save(state: &AppState, config: &Config) -> Result<(), String> {
    if state.load_failed.load(Ordering::Acquire) { return Ok(()); }
    config::save(config).map_err(|e| e.to_string())
}

#[tauri::command]
async fn save_config(mut config: Config, app: tauri::AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let cpus = state.runtime.lock().map_err(|e| e.to_string())?.logical_cpus;
    let errors = config::validate(&config, cpus);
    if !errors.is_empty() { return Err(errors.join("\n")); }
    {
        // 窗口尺寸由后端跟踪，前端持有的可能是旧值。
        let current = state.config.lock().map_err(|e| e.to_string())?;
        config.general.window_width = current.general.window_width;
        config.general.window_height = current.general.window_height;
    }
    config::save(&config).map_err(|e| e.to_string())?;
    state.load_failed.store(false, Ordering::Release);
    *state.config.lock().map_err(|e| e.to_string())? = config.clone();
    {
        let mut runtime = state.runtime.lock().map_err(|e| e.to_string())?;
        runtime.enabled = config.general.enabled;
        runtime.config_error = None;
    }
    state.monitor_tx.lock().map_err(|e| e.to_string())?.send(Command::SetConfig(config)).map_err(|e| e.to_string())?;
    request_tray_refresh(&app);
    Ok(())
}

#[tauri::command]
async fn list_running_processes() -> Result<Vec<process::ProcessInfo>, String> { blocking(process::list_processes).await }

#[tauri::command]
async fn preview_name_pattern(pattern: String) -> Result<process::NamePreview, String> {
    blocking(move || process::preview_name(&pattern, &process::list_processes())).await
}

#[tauri::command]
async fn get_rule_snapshots(state: State<'_, AppState>) -> Result<Vec<RuleSnapshot>, String> {
    let config = state.config.lock().map_err(|e| e.to_string())?.clone();
    blocking(move || {
        let processes = process::list_processes();
        config.processes.iter().enumerate().filter(|(_, rule)| rule.enabled).map(|(index, rule)| {
            let pids = process::matching_from(&processes, rule).iter().map(|item| item.pid).collect::<Vec<_>>();
            RuleSnapshot { index, name: rule.name.clone(), running: !pids.is_empty(), pids }
        }).collect()
    }).await
}

#[tauri::command]
fn scan_now(state: State<'_, AppState>) -> Result<(), String> { state.monitor_tx.lock().map_err(|e| e.to_string())?.send(Command::Scan).map_err(|e| e.to_string()) }

#[tauri::command]
fn apply_all(state: State<'_, AppState>) -> Result<(), String> { scan_now(state) }

#[tauri::command]
fn set_monitor_paused(paused: bool, app: tauri::AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    set_paused(&state, paused)?;
    request_tray_refresh(&app);
    Ok(())
}

fn set_paused(state: &AppState, paused: bool) -> Result<(), String> {
    let command = if paused { Command::Pause } else { Command::Resume };
    state.monitor_tx.lock().map_err(|e| e.to_string())?.send(command).map_err(|e| e.to_string())?;
    state.runtime.lock().map_err(|e| e.to_string())?.paused = paused;
    Ok(())
}

#[tauri::command]
async fn set_start_with_windows(enabled: bool, app: tauri::AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    // schtasks 每次调用约 250 毫秒，放到后台执行；以系统真实状态为准，避免计划任务被策略删除后界面仍显示已开启。
    let actual = blocking(move || startup::set_enabled(enabled).map(|()| startup::is_enabled())).await??;
    if actual != enabled { return Err(format!("开机启动注册失败：{}", if enabled { "计划任务不存在" } else { "计划任务仍然存在" })); }
    let mut next = state.config.lock().map_err(|e| e.to_string())?.clone();
    next.general.start_with_windows = enabled;
    auto_save(&state, &next)?;
    *state.config.lock().map_err(|e| e.to_string())? = next;
    append_log(if enabled { "已开启开机启动（登录计划任务，最高权限）" } else { "已关闭开机启动" });
    request_tray_refresh(&app);
    Ok(())
}

#[tauri::command]
async fn list_power_plans() -> Result<Vec<power::PowerPlan>, String> { blocking(power::list_plans).await }

#[tauri::command]
fn get_runtime_status(state: State<'_, AppState>) -> Result<RuntimeStatus, String> { state.runtime.lock().map(|status| status.clone()).map_err(|e| e.to_string()) }

#[tauri::command]
fn get_logs() -> Vec<String> {
    let Ok(_guard) = LOG_LOCK.lock() else { return Vec::new(); };
    std::fs::read_to_string(config::log_path())
        .map(|text| recent_logs(&text))
        .unwrap_or_default()
}

fn recent_logs(text: &str) -> Vec<String> {
    let mut lines = text.lines().rev().take(LOG_LIMIT)
        .map(|line| if has_timestamp(line) { line.to_owned() } else { timestamp_line(line) })
        .collect::<Vec<_>>();
    lines.reverse();
    lines
}

#[tauri::command]
fn clear_logs() -> Result<(), String> {
    let _guard = LOG_LOCK.lock().map_err(|error| error.to_string())?;
    let path = config::log_path();
    if path.exists() { std::fs::write(path, "").map_err(|error| error.to_string())?; }
    Ok(())
}

fn has_timestamp(line: &str) -> bool {
    let bytes = line.as_bytes();
    bytes.len() >= 10 && bytes[0] == b'[' && bytes[9] == b']'
        && bytes[1..9].iter().enumerate().all(|(index, byte)| if index == 2 || index == 5 { *byte == b':' } else { byte.is_ascii_digit() })
}

#[cfg(windows)]
fn current_time_text() -> String {
    #[repr(C)]
    struct SystemTime { year: u16, month: u16, day_of_week: u16, day: u16, hour: u16, minute: u16, second: u16, milliseconds: u16 }
    #[link(name = "kernel32")]
    unsafe extern "system" { fn GetLocalTime(system_time: *mut SystemTime); }
    let mut time = SystemTime { year: 0, month: 0, day_of_week: 0, day: 0, hour: 0, minute: 0, second: 0, milliseconds: 0 };
    unsafe { GetLocalTime(&mut time); }
    format!("{:02}:{:02}:{:02}", time.hour, time.minute, time.second)
}

#[cfg(not(windows))]
fn current_time_text() -> String { "00:00:00".into() }

#[cfg(windows)]
fn is_process_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = HANDLE::default();
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() { return false; }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let queried = GetTokenInformation(token, TokenElevation, Some(std::ptr::from_mut(&mut elevation).cast()), std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut size).is_ok();
        let _ = CloseHandle(token);
        queried && elevation.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
fn is_process_elevated() -> bool { false }

fn timestamp_line(message: &str) -> String { format!("[{}] {}", current_time_text(), message) }

#[tauri::command]
fn delete_process_rule(index: usize, state: State<'_, AppState>) -> Result<(), String> {
    let mut config = state.config.lock().map_err(|e| e.to_string())?;
    if index >= config.processes.len() { return Err("进程规则不存在".into()); }
    config.processes.remove(index);
    config::save(&config).map_err(|e| e.to_string())?;
    state.monitor_tx.lock().map_err(|e| e.to_string())?.send(Command::SetConfig(config.clone())).map_err(|e| e.to_string())
}

/// 窗口尺寸在缩放时只更新内存，避免拖动过程中反复落盘；隐藏、关闭或退出时再保存。
fn persist_window_size(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        if let Ok(config) = state.config.lock() {
            if let Err(error) = auto_save(&state, &config) { append_log(&format!("保存窗口尺寸失败：{error}")); }
        }
    }
}

/// 程序退出：保存窗口尺寸，通知监控线程还原电源计划，并等待其和日志线程处理完毕。
fn shutdown(app: &tauri::AppHandle) {
    persist_window_size(app);
    let Some(state) = app.try_state::<AppState>() else { return; };
    if let Ok(tx) = state.monitor_tx.lock() { let _ = tx.send(Command::Stop); }
    for slot in [&state.monitor_thread, &state.event_thread] {
        let handle = slot.lock().ok().and_then(|mut handle| handle.take());
        if let Some(handle) = handle { let _ = handle.join(); }
    }
}

/// 开机启动以计划任务为准。schtasks 较慢，放在后台线程执行，不阻塞窗口显示。
fn sync_startup_task(app: &tauri::AppHandle, autostart_launch: bool) {
    let enabled = startup::is_enabled();
    // 程序被移动或重装后，计划任务里的路径会失效，这里静默刷新一次。
    if enabled && !autostart_launch {
        if let Err(error) = startup::set_enabled(true) { append_log(&format!("刷新开机启动项失败：{error}")); }
    }
    let Some(state) = app.try_state::<AppState>() else { return; };
    let Ok(mut config) = state.config.lock() else { return; };
    if config.general.start_with_windows == enabled { return; }
    config.general.start_with_windows = enabled;
    let _ = auto_save(&state, &config);
    drop(config);
    if !enabled { append_log("开机启动的计划任务已不存在，已同步关闭该选项"); }
    let _ = app.emit("startup-changed", enabled);
    request_tray_refresh(app);
}

fn append_log(message: &str) {
    let Ok(_guard) = LOG_LOCK.lock() else { return; };
    let _ = write_log(&config::log_path(), message);
}

fn write_log(path: &Path, message: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", timestamp_line(message))?;
    let size = file.metadata()?.len();
    drop(file);
    if size > LOG_TRIM_BYTES {
        let text = std::fs::read_to_string(path)?;
        config::write_atomic(path, format!("{}\n", recent_logs(&text).join("\n")).as_bytes())?;
    }
    Ok(())
}

/// 托盘菜单中随状态变化的条目，统一由 `refresh_tray` 在主线程更新。
struct TrayMenu {
    tray: tauri::tray::TrayIcon<tauri::Wry>,
    status: tauri::menu::MenuItem<tauri::Wry>,
    apply: tauri::menu::MenuItem<tauri::Wry>,
    pause: tauri::menu::CheckMenuItem<tauri::Wry>,
    startup: tauri::menu::CheckMenuItem<tauri::Wry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrayState { enabled: bool, paused: bool, start_with_windows: bool }

fn tray_status_text(tray: TrayState) -> &'static str {
    if !tray.enabled { "自动监控已关闭" } else if tray.paused { "监控已暂停" } else { "监控运行中" }
}

fn current_tray_state(state: &AppState) -> TrayState {
    let paused = state.runtime.lock().map(|runtime| runtime.paused).unwrap_or(false);
    let (enabled, start_with_windows) = state.config.lock().map(|config| (config.general.enabled, config.general.start_with_windows)).unwrap_or((true, false));
    TrayState { enabled, paused, start_with_windows }
}

/// 只能在主线程调用；其他线程请使用 `request_tray_refresh`。
fn refresh_tray(app: &tauri::AppHandle) {
    let (Some(menu), Some(state)) = (app.try_state::<TrayMenu>(), app.try_state::<AppState>()) else { return; };
    let tray = current_tray_state(&state);
    let status = tray_status_text(tray);
    let _ = menu.status.set_text(format!("状态：{status}"));
    let _ = menu.apply.set_enabled(tray.enabled && !tray.paused);
    let _ = menu.pause.set_enabled(tray.enabled);
    let _ = menu.pause.set_checked(tray.paused);
    let _ = menu.startup.set_checked(tray.start_with_windows);
    let _ = menu.tray.set_tooltip(Some(format!("270K Plus管理器 · {status}")));
}

/// 菜单接口会同步等待主线程；后台线程直接调用可能在退出等待线程结束时互相卡住，所以只投递到主线程执行。
fn request_tray_refresh(app: &tauri::AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || refresh_tray(&handle));
}

fn create_tray(app: &mut tauri::App) -> tauri::Result<()> {
    use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::{MouseButton, TrayIconBuilder, TrayIconEvent};
    let status = MenuItem::with_id(app, "status", "状态：监控运行中", false, None::<&str>)?;
    let show = MenuItem::with_id(app, "show", "显示主界面", true, None::<&str>)?;
    let apply = MenuItem::with_id(app, "apply", "立即扫描并应用", true, None::<&str>)?;
    let pause = CheckMenuItem::with_id(app, "pause", "暂停监控", true, false, None::<&str>)?;
    let startup_item = CheckMenuItem::with_id(app, "startup", "开机启动", true, false, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[
        &status,
        &PredefinedMenuItem::separator(app)?,
        &show,
        &apply,
        &PredefinedMenuItem::separator(app)?,
        &pause,
        &startup_item,
        &PredefinedMenuItem::separator(app)?,
        &quit,
    ])?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.ico"))?;
    let tray = TrayIconBuilder::new().icon(icon).menu(&menu).show_menu_on_left_click(false).tooltip("270K Plus管理器").on_tray_icon_event(|app, event| {
        // 左键单击（含双击的首击）直接唤出主窗口；菜单改为仅在右键时弹出。
        let open = matches!(
            event,
            TrayIconEvent::Click { button: MouseButton::Left, .. } | TrayIconEvent::DoubleClick { .. }
        );
        if open { show_main_window(app.app_handle()); }
    }).on_menu_event(|app, event| {
        match event.id().as_ref() {
            "show" => show_main_window(app),
            "apply" => { if let Some(state) = app.try_state::<AppState>() { let _ = state.monitor_tx.lock().ok().and_then(|tx| tx.send(Command::Scan).ok()); } },
            "pause" => {
                // 勾选状态以实际运行状态为准，点击后由 refresh_tray 重新同步。
                if let Some(state) = app.try_state::<AppState>() {
                    let paused = state.runtime.lock().map(|runtime| !runtime.paused).unwrap_or(true);
                    if let Err(error) = set_paused(&state, paused) { append_log(&format!("托盘：切换暂停状态失败：{error}")); }
                }
                refresh_tray(app);
            },
            "startup" => {
                // schtasks 较慢，不在主线程（菜单回调）里执行。
                let app = app.clone();
                std::thread::spawn(move || {
                    let Some(state) = app.try_state::<AppState>() else { return; };
                    let enabled = state.config.lock().map(|config| !config.general.start_with_windows).unwrap_or(true);
                    match startup::set_enabled(enabled) {
                        Ok(()) if startup::is_enabled() == enabled => {
                            if let Ok(mut config) = state.config.lock() { config.general.start_with_windows = enabled; let _ = auto_save(&state, &config); }
                            let _ = app.emit("startup-changed", enabled);
                            append_log(if enabled { "托盘：已开启开机启动" } else { "托盘：已关闭开机启动" });
                        }
                        Ok(()) => append_log("托盘：开机启动状态未生效，请检查计划任务「270K Plus管理器」"),
                        Err(error) => append_log(&format!("托盘：切换开机启动失败：{error}")),
                    }
                    request_tray_refresh(&app);
                });
            },
            // 收尾（保存窗口尺寸、还原电源计划）在 RunEvent::Exit 中统一处理。
            "quit" => app.exit(0),
            _ => {}
        }
    }).build(app)?;
    app.manage(TrayMenu { tray, status, apply, pause, startup: startup_item });
    refresh_tray(app.handle());
    Ok(())
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

pub fn run() {
    let _ = logger::init();
    if let Err(error) = process::enable_debug_privilege() { append_log(&format!("无法启用调试权限：{}", error)); }
    let topology = affinity::cpu_topology();
    let logical_cpus = topology.logical_cpus;
    let (config, config_error, load_failed) = match config::load() {
        Ok(loaded) => {
            let (clean, problems) = config::sanitize(loaded, logical_cpus);
            let notice = (!problems.is_empty()).then(|| {
                let message = format!("以下配置无效，已自动停用：{}。请编辑后重新启用", problems.join("；"));
                append_log(&message);
                message
            });
            (clean, notice, false)
        }
        Err(error) => {
            let backup = config::backup_broken()
                .and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()));
            let message = match backup {
                Some(name) => format!("配置加载失败，已使用默认配置，原文件已备份为 {name}，并且在你保存设置前不会被覆盖：{error}"),
                None => format!("配置加载失败，已使用默认配置，原文件在你保存设置前不会被覆盖：{error}"),
            };
            append_log(&message);
            (Config::default(), Some(message), true)
        }
    };
    let autostart_launch = startup::is_autostart_launch();
    let (command_tx, command_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let monitor_thread = monitor::spawn(config.clone(), topology, command_rx, event_tx);
    let state = AppState {
        config: Mutex::new(config.clone()),
        monitor_tx: Mutex::new(command_tx),
        runtime: Mutex::new(RuntimeStatus { enabled: config.general.enabled, paused: false, logical_cpus, processor_group_supported: topology.single_group, permission_denied: false, elevated: is_process_elevated(), config_error }),
        load_failed: AtomicBool::new(load_failed),
        monitor_thread: Mutex::new(Some(monitor_thread)),
        event_thread: Mutex::new(None),
    };
    let builder = tauri::Builder::default().manage(state).invoke_handler(tauri::generate_handler![get_config, save_config, list_running_processes, get_rule_snapshots, get_logs, clear_logs, scan_now, apply_all, set_monitor_paused, set_start_with_windows, get_runtime_status, delete_process_rule, list_power_plans, preview_name_pattern]);
    builder.setup(move |app| {
        create_tray(app)?;
        let startup_handle = app.handle().clone();
        std::thread::spawn(move || sync_startup_task(&startup_handle, autostart_launch));
        if let Some(window) = app.get_webview_window("main") {
            if let Some(state) = app.try_state::<AppState>() {
                if let Ok(config) = state.config.lock() {
                    let (width, height) = config::clamp_window_size(config.general.window_width, config.general.window_height);
                    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(width, height)));
                }
            }
            let window_handle = window.clone();
            let app_handle = app.handle().clone();
            // 窗口在配置中初始隐藏，这里按启动来源决定是否显示，避免首帧白屏闪烁。
            if autostart_launch {
                let _ = window.hide();
                append_log("已由开机自启启动，主窗口保持隐藏，可在托盘图标中打开");
            } else {
                let _ = window.show();
            }
            window.on_window_event(move |event| {
                match event {
                    WindowEvent::Resized(size) => {
                        // 最小化时会收到 0x0，最大化时是屏幕尺寸，都不应作为下次启动的窗口大小。
                        if size.width == 0 || size.height == 0 { return; }
                        if window_handle.is_minimized().unwrap_or(false) || window_handle.is_maximized().unwrap_or(false) { return; }
                        let (width, height) = config::clamp_window_size(size.width, size.height);
                        if let Some(state) = app_handle.try_state::<AppState>() {
                            if let Ok(mut config) = state.config.lock() {
                                config.general.window_width = width;
                                config.general.window_height = height;
                            }
                        }
                    }
                    WindowEvent::CloseRequested { api, .. } => {
                        persist_window_size(&app_handle);
                        let minimize = app_handle.try_state::<AppState>().and_then(|state| state.config.lock().ok().map(|config| config.general.minimize_to_tray)).unwrap_or(true);
                        if minimize { api.prevent_close(); let _ = window_handle.hide(); }
                    }
                    _ => {}
                }
            });
        }
        let handle = app.handle().clone();
        let event_thread = std::thread::spawn(move || { while let Ok(event) = event_rx.recv() { handle_event(&handle, event); } });
        if let Some(state) = app.try_state::<AppState>() {
            if let Ok(mut slot) = state.event_thread.lock() { *slot = Some(event_thread); }
        }
        Ok(())
    }).build(tauri::generate_context!()).expect("Tauri 运行失败").run(|app, event| {
        // 托盘退出、关闭窗口（未开启最小化到托盘）都会走到这里。
        if let RunEvent::Exit = event { shutdown(app); }
    });
}

fn handle_event(app: &tauri::AppHandle, event: Event) {
    let update_runtime = |update: &dyn Fn(&mut RuntimeStatus)| {
        if let Some(state) = app.try_state::<AppState>() {
            if let Ok(mut runtime) = state.runtime.lock() { update(&mut runtime); }
        }
    };
    match &event {
        Event::Applied { result, rule_name } => {
            append_log(&format!("{} PID={} {}", rule_name, result.pid, result.message));
            if !result.ok && result.message.contains("错误码 5") { update_runtime(&|runtime| runtime.permission_denied = true); }
        }
        Event::Status { message, paused } => {
            append_log(message);
            update_runtime(&|runtime| runtime.paused = *paused);
            request_tray_refresh(app);
        }
        Event::LowPower { message, .. } => append_log(message),
        Event::DiskLimit { message } => append_log(message),
        Event::Snapshot { .. } => {}
    }
    let _ = app.emit("monitor-event", event);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_status_prefers_disabled_over_paused() {
        let state = |enabled, paused| TrayState { enabled, paused, start_with_windows: false };
        assert_eq!(tray_status_text(state(true, false)), "监控运行中");
        assert_eq!(tray_status_text(state(true, true)), "监控已暂停");
        assert_eq!(tray_status_text(state(false, true)), "自动监控已关闭");
        assert_eq!(tray_status_text(state(false, false)), "自动监控已关闭");
    }

    #[test]
    fn log_timestamp_is_recognized() {
        assert!(has_timestamp("[12:34:56] 应用成功"));
        assert!(!has_timestamp("应用成功"));
        assert!(!has_timestamp("[1:34:56] 应用成功"));
    }

    #[test]
    fn timestamp_line_has_expected_shape() {
        let line = timestamp_line("应用成功");
        assert!(has_timestamp(&line));
        assert!(line.ends_with(" 应用成功"));
    }

    #[test]
    fn recent_logs_keeps_latest_hundred_in_order() {
        let text = (0..105).map(|i| format!("[12:34:56] 日志 {i}\n")).collect::<String>();
        let lines = recent_logs(&text);
        assert_eq!(lines.len(), 100);
        assert_eq!(lines.first().unwrap(), "[12:34:56] 日志 5");
        assert_eq!(lines.last().unwrap(), "[12:34:56] 日志 104");
        assert!(recent_logs("").is_empty());
        assert_eq!(recent_logs("[12:34:56] 一条日志").len(), 1);
    }

    #[test]
    fn log_file_stays_bounded_after_append() {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("affinity-log-test-{}-{suffix}", std::process::id())).join("app.log");
        write_log(&path, "初次记录").unwrap();
        write_log(&path, "第二条").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "追加写入不应丢失已有日志");
        let initial = (0..4000).map(|i| format!("[12:34:56] 日志 {i}\n")).collect::<String>();
        assert!(initial.len() as u64 > LOG_TRIM_BYTES);
        std::fs::write(&path, initial).unwrap();
        write_log(&path, "最新记录").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 100);
        assert_eq!(lines.first().unwrap(), &"[12:34:56] 日志 3901");
        assert!(lines.last().unwrap().ends_with(" 最新记录"));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
