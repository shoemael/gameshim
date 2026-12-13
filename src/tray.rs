use crate::engine::ShimEngine;
use crate::startup::{
    disable_startup, enable_startup, is_running_as_msix, is_startup_enabled,
    open_windows_startup_settings,
};
use crate::topology::CpuTopology;
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use tracing::{error, info, warn};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    IsUserAnAdmin, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, HICON, IDI_APPLICATION, IMAGE_ICON, LoadIconW, LoadImageW, MF_CHECKED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SW_SHOWNORMAL, SetForegroundWindow,
    SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_USER,
    WNDCLASSW,
};

const TRAY_ICON_UID: u32 = 1;
const WM_TRAY_CALLBACK: u32 = WM_USER + 10;
const WM_TRAY_REFRESH: u32 = WM_USER + 11;

const RES_ICON_MONITORING: u16 = 1;
const RES_ICON_ACTIVE: u16 = 2;
const RES_ICON_PAUSED: u16 = 3;

const CMD_TOGGLE_AUTO: usize = 1001;
const CMD_FORCE_RESET: usize = 1002;
const CMD_TOGGLE_STARTUP: usize = 1003;
const CMD_OPEN_LOG: usize = 1004;
const CMD_QUIT: usize = 1005;
const CMD_ABOUT: usize = 1006;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Monitoring,
    ActiveLocked,
    Paused,
}

#[derive(Debug, Clone)]
pub struct TrayStatusSnapshot {
    pub visual: TrayVisualState,
    pub menu_status_line: String,
    pub menu_gpu_line: String,
    pub tooltip: String,
}

impl Default for TrayStatusSnapshot {
    fn default() -> Self {
        Self {
            visual: TrayVisualState::Monitoring,
            menu_status_line: "Status: Full System Ready".into(),
            menu_gpu_line: "GPU: Initializing NVML...".into(),
            tooltip: "GameShim — Dynamic Auto-Optimize\nInitializing telemetry...".into(),
        }
    }
}

/// Thread-safe bridge shared between the background `ShimEngine` loop and the Win32 Tray UI thread.
pub struct TrayBridge {
    pub running: Arc<AtomicBool>,
    pub paused: AtomicBool,
    pub force_reset_requested: AtomicBool,
    hwnd_raw: AtomicIsize,
    snapshot: Mutex<TrayStatusSnapshot>,
}

impl TrayBridge {
    pub fn new(running: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            running,
            paused: AtomicBool::new(false),
            force_reset_requested: AtomicBool::new(false),
            hwnd_raw: AtomicIsize::new(0),
            snapshot: Mutex::new(TrayStatusSnapshot::default()),
        })
    }

    pub fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd_raw.store(hwnd as isize, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn take_force_reset(&self) -> bool {
        self.force_reset_requested.swap(false, Ordering::AcqRel)
    }

    pub fn publish_snapshot(&self, next: TrayStatusSnapshot) {
        let changed = {
            let Ok(mut cur) = self.snapshot.lock() else {
                return;
            };
            let diff = cur.visual != next.visual || cur.tooltip != next.tooltip;
            *cur = next;
            diff
        };

        if changed {
            let raw = self.hwnd_raw.load(Ordering::Acquire);
            if raw != 0 {
                unsafe {
                    let _ = PostMessageW(raw as HWND, WM_TRAY_REFRESH, 0, 0);
                }
            }
        }
    }

    pub fn read_snapshot(&self) -> TrayStatusSnapshot {
        self.snapshot.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

pub fn is_elevated() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

/// Re-launches the current executable elevated via UAC (`ShellExecuteW("runas")`) so it gets
/// Administrator + real-time ETW FPS privileges with zero console window.
pub fn relaunch_self_elevated() -> Result<()> {
    relaunch_self_elevated_with_args("--elevated")
}

/// Re-launches the current executable elevated via UAC with explicit arguments.
pub fn relaunch_self_elevated_with_args(args: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let verb = to_wide("runas");
    let file = to_wide(&exe.to_string_lossy());
    let params = to_wide(args);
    let work_dir = to_wide(&dir.to_string_lossy());

    let rc = unsafe {
        ShellExecuteW(
            core::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            work_dir.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    if (rc as isize) <= 32 {
        bail!(
            "UAC elevation was cancelled or failed (ShellExecuteW code {})",
            rc as isize
        );
    }
    Ok(())
}

struct SingletonMutex(HANDLE);
impl Drop for SingletonMutex {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn acquire_single_instance_mutex() -> Option<SingletonMutex> {
    let name = to_wide("Local\\GameShimTraySingletonMutex");
    let h = unsafe { CreateMutexW(core::ptr::null(), 0, name.as_ptr()) };
    if h.is_null() {
        return None;
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(h);
        }
        return None;
    }
    Some(SingletonMutex(h))
}

struct WindowContext {
    bridge: Arc<TrayBridge>,
    log_path: PathBuf,
    logical_thread_count: u32,
    icon_monitoring: HICON,
    icon_active: HICON,
    icon_paused: HICON,
    taskbar_created_msg: u32,
}

impl WindowContext {
    fn icon_for(&self, state: TrayVisualState) -> HICON {
        match state {
            TrayVisualState::Monitoring => self.icon_monitoring,
            TrayVisualState::ActiveLocked => self.icon_active,
            TrayVisualState::Paused => self.icon_paused,
        }
    }
}

pub fn run_tray_daemon(topo: CpuTopology, poll_ms: u64, log_path: PathBuf) -> Result<()> {
    let Some(_singleton) = acquire_single_instance_mutex() else {
        info!("GameShim is already running in the system tray; exiting duplicate instance.");
        return Ok(());
    };

    let running = Arc::new(AtomicBool::new(true));
    let bridge = TrayBridge::new(running.clone());

    let hinst: HINSTANCE = unsafe { GetModuleHandleW(core::ptr::null()) };
    let class_name = to_wide("GameShimTrayHiddenWindow");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr()) };

    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(tray_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: load_embedded_icon(hinst, RES_ICON_MONITORING),
        hCursor: core::ptr::null_mut(),
        hbrBackground: core::ptr::null_mut(),
        lpszMenuName: core::ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    unsafe {
        RegisterClassW(&wc);
    }

    // Create an unshown 0x0 top-level window (receives both tray callbacks AND TaskbarCreated broadcasts).
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            to_wide("GameShim").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            hinst,
            core::ptr::null(),
        )
    };
    if hwnd.is_null() {
        bail!("Failed to create hidden Win32 tray host window");
    }

    bridge.set_hwnd(hwnd);

    let ctx = Box::new(WindowContext {
        bridge: bridge.clone(),
        log_path: log_path.clone(),
        logical_thread_count: topo.logical_thread_count,
        icon_monitoring: load_embedded_icon(hinst, RES_ICON_MONITORING),
        icon_active: load_embedded_icon(hinst, RES_ICON_ACTIVE),
        icon_paused: load_embedded_icon(hinst, RES_ICON_PAUSED),
        taskbar_created_msg,
    });
    let ctx_ptr = Box::into_raw(ctx);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
    }

    // Register initial system tray icon
    update_notify_icon(hwnd, unsafe { &*ctx_ptr }, true);

    // Spawn the telemetry & dynamic topology worker thread
    let engine_running = running.clone();
    let engine_bridge = bridge.clone();
    let engine_hwnd_raw = hwnd as isize;
    let worker = std::thread::Builder::new()
        .name("gameshim-engine".into())
        .spawn(
            move || match ShimEngine::new_with_tray(topo, poll_ms, Some(engine_bridge)) {
                Ok(mut engine) => {
                    if let Err(e) = engine.run_loop(engine_running) {
                        error!("ShimEngine terminated with error: {e:#}");
                    }
                }
                Err(e) => {
                    error!("Failed to initialize ShimEngine: {e:#}");
                    unsafe {
                        let _ = PostMessageW(engine_hwnd_raw as HWND, WM_CLOSE, 0, 0);
                    }
                }
            },
        )?;

    info!(
        "GameShim v{} running in Windows System Tray (log: {}).",
        env!("CARGO_PKG_VERSION"),
        log_path.display()
    );

    // Pump Win32 message loop until Quit is chosen
    unsafe {
        let mut msg: MSG = core::mem::zeroed();
        while GetMessageW(&mut msg, core::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Cleanly stop worker thread and remove tray icon
    running.store(false, Ordering::Relaxed);
    let _ = worker.join();

    remove_notify_icon(hwnd);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(ctx_ptr));
    }

    Ok(())
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ctx_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowContext };
    if !ctx_ptr.is_null() {
        let ctx = unsafe { &*ctx_ptr };

        if ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg {
            // Explorer restarted -> re-add our tray icon automatically
            update_notify_icon(hwnd, ctx, true);
            return 0;
        }

        match msg {
            WM_TRAY_REFRESH => {
                update_notify_icon(hwnd, ctx, false);
                return 0;
            }
            WM_TRAY_CALLBACK => {
                let mouse_msg = (lparam as u32) & 0xFFFF;
                if mouse_msg == WM_RBUTTONUP {
                    show_context_menu(hwnd, ctx);
                    return 0;
                } else if mouse_msg == WM_LBUTTONDBLCLK {
                    open_file_in_shell(&ctx.log_path);
                    return 0;
                }
            }
            WM_COMMAND => {
                let cmd_id = wparam & 0xFFFF;
                match cmd_id {
                    CMD_TOGGLE_AUTO => {
                        let was_paused = ctx.bridge.paused.load(Ordering::Relaxed);
                        let now_paused = !was_paused;
                        ctx.bridge.paused.store(now_paused, Ordering::Relaxed);
                        info!(
                            "[Tray] Dynamic optimization {}",
                            if now_paused {
                                "PAUSED (restoring full_system)"
                            } else {
                                "RESUMED"
                            }
                        );
                    }
                    CMD_FORCE_RESET => {
                        ctx.bridge
                            .force_reset_requested
                            .store(true, Ordering::Release);
                        info!("[Tray] Manual safety reset to full_system requested");
                    }
                    CMD_TOGGLE_STARTUP => {
                        if is_running_as_msix() {
                            info!(
                                "[Tray] Opening Windows Settings -> Apps -> Startup for MSIX StartupTask"
                            );
                            open_windows_startup_settings();
                        } else if is_startup_enabled() {
                            match disable_startup() {
                                Ok(()) => info!("[Tray] Disabled Windows login auto-start task"),
                                Err(e) => warn!("[Tray] Failed to disable startup task: {e:#}"),
                            }
                        } else {
                            match enable_startup() {
                                Ok(p) => info!(
                                    "[Tray] Enabled Windows login auto-start task ({})",
                                    p.display()
                                ),
                                Err(e) => warn!("[Tray] Failed to enable startup task: {e:#}"),
                            }
                        }
                    }
                    CMD_OPEN_LOG => {
                        open_file_in_shell(&ctx.log_path);
                    }
                    CMD_ABOUT => {
                        crate::about::show_about_window();
                    }
                    CMD_QUIT => {
                        info!("[Tray] Quit selected by user; shutting down cleanly...");
                        crate::about::close_about_window_if_open();
                        ctx.bridge.running.store(false, Ordering::Relaxed);
                        unsafe {
                            DestroyWindow(hwnd);
                        }
                    }
                    _ => {}
                }
                return 0;
            }
            WM_CLOSE => {
                ctx.bridge.running.store(false, Ordering::Relaxed);
                unsafe {
                    DestroyWindow(hwnd);
                }
                return 0;
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                return 0;
            }
            _ => {}
        }
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn show_context_menu(hwnd: HWND, ctx: &WindowContext) {
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }

    let snap = ctx.bridge.read_snapshot();
    let is_paused = ctx.bridge.is_paused();
    let startup_on = is_startup_enabled();

    let header = to_wide(&format!(
        "GameShim v{} — {}",
        env!("CARGO_PKG_VERSION"),
        snap.menu_status_line
    ));
    let gpu_line = to_wide(&snap.menu_gpu_line);
    let auto_label = to_wide("Dynamic Auto-Optimize");
    let reset_label = to_wide(&format!(
        "Force Reset All to Full {}T",
        ctx.logical_thread_count
    ));
    let startup_label = if is_running_as_msix() {
        to_wide("Start Automatically at Login (Windows Settings...)")
    } else {
        to_wide("Start Automatically at Login (Admin)")
    };
    let log_label = to_wide("Open Activity Log (gameshim.log)");
    let about_label = to_wide("About GameShim");
    let quit_label = to_wide("Quit GameShim");

    let auto_flags = if !is_paused {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let startup_flags = if startup_on {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };

    unsafe {
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, header.as_ptr());
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, gpu_line.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, core::ptr::null());
        AppendMenuW(menu, auto_flags, CMD_TOGGLE_AUTO, auto_label.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_FORCE_RESET, reset_label.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, core::ptr::null());
        AppendMenuW(
            menu,
            startup_flags,
            CMD_TOGGLE_STARTUP,
            startup_label.as_ptr(),
        );
        AppendMenuW(menu, MF_STRING, CMD_OPEN_LOG, log_label.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_ABOUT, about_label.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, core::ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_QUIT, quit_label.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        // Required by Win32 so clicking outside the popup menu dismisses it cleanly.
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            core::ptr::null(),
        );
        let _ = PostMessageW(hwnd, 0, 0, 0);
        DestroyMenu(menu);
    }
}

fn update_notify_icon(hwnd: HWND, ctx: &WindowContext, add: bool) {
    let snap = ctx.bridge.read_snapshot();
    let mut nid: NOTIFYICONDATAW = unsafe { core::mem::zeroed() };
    nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_UID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = ctx.icon_for(snap.visual);

    for (i, ch) in snap.tooltip.encode_utf16().enumerate() {
        if i + 1 < nid.szTip.len() {
            nid.szTip[i] = ch;
        } else {
            break;
        }
    }

    let action = if add { NIM_ADD } else { NIM_MODIFY };
    unsafe {
        let _ = Shell_NotifyIconW(action, &nid);
    }
}

fn remove_notify_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = unsafe { core::mem::zeroed() };
    nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_UID;
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn load_embedded_icon(hinst: HINSTANCE, res_id: u16) -> HICON {
    unsafe {
        let cx = GetSystemMetrics(SM_CXSMICON).max(16);
        let cy = GetSystemMetrics(SM_CYSMICON).max(16);
        let h = LoadImageW(
            hinst,
            core::ptr::without_provenance::<u16>(res_id as usize),
            IMAGE_ICON,
            cx,
            cy,
            0,
        );
        if !h.is_null() {
            return h as HICON;
        }
        LoadIconW(core::ptr::null_mut(), IDI_APPLICATION)
    }
}

fn open_file_in_shell(path: &Path) {
    let verb = to_wide("open");
    let target = to_wide(&path.to_string_lossy());
    unsafe {
        ShellExecuteW(
            core::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}
