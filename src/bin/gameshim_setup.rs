#![cfg_attr(not(test), windows_subsystem = "windows")]

use anyhow::{Context, Result, bail};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUNDSMALL,
    DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DT_CENTER,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint,
    FF_DONTCARE, FW_BOLD, FW_SEMIBOLD, FillRect, GetMonitorInfoW, HDC, HFONT, InvalidateRect,
    LineTo, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MoveToEx, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::Graphics::GdiPlus::{
    FillModeAlternate, GdipAddPathArcI, GdipClosePathFigure, GdipCreateBitmapFromStream,
    GdipCreateFromHDC, GdipCreatePath, GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush,
    GdipDeleteGraphics, GdipDeletePath, GdipDeletePen, GdipDisposeImage, GdipDrawImageRectI,
    GdipDrawPath, GdipFillPath, GdipSetInterpolationMode, GdipSetPixelOffsetMode,
    GdipSetSmoothingMode, GdiplusStartup, GdiplusStartupInput, GpBitmap, GpBrush, GpGraphics,
    GpImage, GpPath, GpPen, InterpolationModeHighQualityBicubic, PixelOffsetModeHalf,
    SmoothingModeAntiAlias, UnitPixel,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegSetValueExW,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_RETURN,
};
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, SHCreateMemStream, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DROPSHADOW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, FindWindowW, GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowThreadProcessId, HTCAPTION, IDC_ARROW, IDC_HAND,
    IMAGE_ICON, LoadCursorW, LoadImageW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SM_CXICON, SM_CYICON, SW_SHOWNORMAL, SWP_NOACTIVATE,
    SWP_NOZORDER, SendMessageW, SetCursor, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WNDCLASSEXW,
    WS_EX_APPWINDOW, WS_POPUP,
};

const WM_MOUSELEAVE: u32 = 0x02A3;

const PAYLOAD_GAMESHIM_EXE: &[u8] = include_bytes!("../../target/release/gameshim.exe");
const ABOUT_BG_JPG: &[u8] = include_bytes!("../../assets/about_bg.jpg");
const GAMESHIM_LOGO_PNG: &[u8] = include_bytes!("../../assets/logo.png");

const BASE_WIDTH: i32 = 452;
const BASE_HEIGHT: i32 = 356;
const UNINSTALL_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\GameShim";

static GDIPLUS_ONCE: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupStage {
    Configure,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitItem {
    None,
    CheckStartup,
    CheckLaunchNow,
    PrimaryBtn,
    CancelBtn,
}

struct SetupState {
    stage: SetupStage,
    opt_startup: bool,
    opt_launch_now: bool,
    hover: HitItem,
    pressed: HitItem,
    tracking_mouse: bool,
    dpi: u32,
    bg_bitmap: *mut GpBitmap,
    logo_bitmap: *mut GpBitmap,
    rc_startup: RECT,
    rc_launch: RECT,
    rc_primary: RECT,
    rc_cancel: RECT,
}

impl Drop for SetupState {
    fn drop(&mut self) {
        unsafe {
            if !self.bg_bitmap.is_null() {
                GdipDisposeImage(self.bg_bitmap as *mut GpImage);
            }
            if !self.logo_bitmap.is_null() {
                GdipDisposeImage(self.logo_bitmap as *mut GpImage);
            }
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let silent = args
        .iter()
        .any(|a| a == "/S" || a == "--silent" || a == "--quiet");
    let already_elevated_flag = args.iter().any(|a| a == "--elevated");

    if unsafe { IsUserAnAdmin() == 0 } {
        if already_elevated_flag {
            bail!("Administrator privileges are required to install GameShim into Program Files.");
        }
        return relaunch_elevated(&args);
    }

    if silent {
        perform_installation(true, false)?;
        return Ok(());
    }

    run_gui_installer();
    Ok(())
}

fn relaunch_elevated(existing_args: &[String]) -> Result<()> {
    let exe = std::env::current_exe()?;
    let mut joined = String::from("--elevated");
    for a in existing_args {
        joined.push(' ');
        joined.push_str(a);
    }
    let verb = to_wide("runas");
    let file = to_wide(&exe.to_string_lossy());
    let params = to_wide(&joined);
    let rc = unsafe {
        ShellExecuteW(
            core::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            core::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (rc as isize) <= 32 {
        bail!("UAC elevation cancelled");
    }
    Ok(())
}

fn install_dir() -> PathBuf {
    let pf = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    pf.join("GameShim")
}

fn stop_existing_gameshim() {
    unsafe {
        let about_cls = to_wide("GameShimAboutDialogWindow");
        let about_hwnd = FindWindowW(about_cls.as_ptr(), core::ptr::null());
        if !about_hwnd.is_null() {
            let _ = PostMessageW(about_hwnd, WM_CLOSE, 0, 0);
        }

        let tray_cls = to_wide("GameShimTrayHiddenWindow");
        let tray_hwnd = FindWindowW(tray_cls.as_ptr(), core::ptr::null());
        if !tray_hwnd.is_null() {
            let mut tray_pid: u32 = 0;
            GetWindowThreadProcessId(tray_hwnd, &mut tray_pid);
            let proc_handle = if tray_pid != 0 {
                OpenProcess(PROCESS_SYNCHRONIZE, 0, tray_pid)
            } else {
                core::ptr::null_mut()
            };
            let _ = PostMessageW(tray_hwnd, WM_CLOSE, 0, 0);
            if !proc_handle.is_null() {
                WaitForSingleObject(proc_handle, 4000);
                CloseHandle(proc_handle);
            }
        }
    }
}

fn perform_installation(enable_login_startup: bool, launch_now: bool) -> Result<PathBuf> {
    stop_existing_gameshim();

    let dir = install_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("Failed to create {}", dir.display()))?;

    let target_exe = dir.join("gameshim.exe");
    std::fs::write(&target_exe, PAYLOAD_GAMESHIM_EXE)
        .with_context(|| format!("Failed to write {}", target_exe.display()))?;

    create_start_menu_shortcut(&target_exe, &dir);
    register_uninstaller(&target_exe, &dir)?;

    if enable_login_startup {
        let _ = Command::new(&target_exe)
            .arg("install-startup")
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }

    if launch_now {
        let _ = Command::new(&target_exe)
            .arg("--elevated")
            .current_dir(std::env::temp_dir())
            .spawn();
    }

    Ok(target_exe)
}

fn create_start_menu_shortcut(target_exe: &Path, work_dir: &Path) {
    let Some(prog_data) = std::env::var_os("ProgramData") else {
        return;
    };
    let lnk_path =
        PathBuf::from(prog_data).join(r"Microsoft\Windows\Start Menu\Programs\GameShim.lnk");
    let ps = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $s = $ws.CreateShortcut('{}'); \
         $s.TargetPath = '{}'; \
         $s.WorkingDirectory = '{}'; \
         $s.Description = 'GameShim - Dynamic CPU & GPU Topology Optimizer'; \
         $s.IconLocation = '{},0'; \
         $s.Save()",
        lnk_path.to_string_lossy().replace('\'', "''"),
        target_exe.to_string_lossy().replace('\'', "''"),
        work_dir.to_string_lossy().replace('\'', "''"),
        target_exe.to_string_lossy().replace('\'', "''"),
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn register_uninstaller(target_exe: &Path, install_dir: &Path) -> Result<()> {
    unsafe {
        let subkey = to_wide(UNINSTALL_REG_SUBKEY);
        let mut hkey: HKEY = core::ptr::null_mut();
        let rc = RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            core::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            core::ptr::null(),
            &mut hkey,
            core::ptr::null_mut(),
        );
        if rc != 0 {
            bail!("RegCreateKeyExW failed with win32 code {rc}");
        }

        let exe_str = target_exe.to_string_lossy();
        set_reg_sz(hkey, "DisplayName", "GameShim");
        set_reg_sz(hkey, "DisplayVersion", env!("CARGO_PKG_VERSION"));
        set_reg_sz(hkey, "Publisher", "Digital Graffiti LLC");
        set_reg_sz(hkey, "DisplayIcon", &format!("{exe_str},0"));
        set_reg_sz(hkey, "InstallLocation", &install_dir.to_string_lossy());
        set_reg_sz(hkey, "UninstallString", &format!("\"{exe_str}\" uninstall"));
        set_reg_sz(
            hkey,
            "QuietUninstallString",
            &format!("\"{exe_str}\" uninstall --quiet"),
        );
        set_reg_sz(hkey, "URLInfoAbout", "https://digitalgraffiti.org/");
        set_reg_dword(hkey, "NoModify", 1);
        set_reg_dword(hkey, "NoRepair", 1);
        set_reg_dword(
            hkey,
            "EstimatedSize",
            ((PAYLOAD_GAMESHIM_EXE.len() / 1024) as u32).max(1),
        );

        RegCloseKey(hkey);
    }
    Ok(())
}

fn set_reg_sz(hkey: HKEY, name: &str, value: &str) {
    let wname = to_wide(name);
    let wval = to_wide(value);
    unsafe {
        let _ = RegSetValueExW(
            hkey,
            wname.as_ptr(),
            0,
            REG_SZ,
            wval.as_ptr() as *const u8,
            (wval.len() * 2) as u32,
        );
    }
}

fn set_reg_dword(hkey: HKEY, name: &str, value: u32) {
    let wname = to_wide(name);
    unsafe {
        let _ = RegSetValueExW(
            hkey,
            wname.as_ptr(),
            0,
            REG_DWORD,
            &value as *const u32 as *const u8,
            core::mem::size_of::<u32>() as u32,
        );
    }
}

fn ensure_gdiplus() {
    GDIPLUS_ONCE.call_once(|| unsafe {
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        let mut token: usize = 0;
        let _ = GdiplusStartup(&mut token, &input, core::ptr::null_mut());
    });
}

fn decode_bitmap(bytes: &[u8]) -> *mut GpBitmap {
    let stream = unsafe { SHCreateMemStream(bytes.as_ptr(), bytes.len() as u32) };
    if stream.is_null() {
        return core::ptr::null_mut();
    }
    let mut bmp: *mut GpBitmap = core::ptr::null_mut();
    let status = unsafe {
        let s = GdipCreateBitmapFromStream(stream, &mut bmp);
        let vtbl = *(stream as *const *const usize);
        if !vtbl.is_null() {
            let release_fn: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 =
                core::mem::transmute(*vtbl.add(2));
            release_fn(stream);
        }
        s
    };
    if status == 0 {
        bmp
    } else {
        core::ptr::null_mut()
    }
}

fn run_gui_installer() {
    ensure_gdiplus();
    unsafe {
        let hinst = GetModuleHandleW(core::ptr::null());
        let cls = to_wide("GameShimSetupWizardWindow");
        let icon = LoadImageW(
            hinst,
            core::ptr::without_provenance::<u16>(1),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXICON).max(32),
            GetSystemMetrics(SM_CYICON).max(32),
            0,
        ) as _;

        let wc = WNDCLASSEXW {
            cbSize: core::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
            lpfnWndProc: Some(setup_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon,
            hCursor: LoadCursorW(core::ptr::null_mut(), IDC_ARROW),
            hbrBackground: core::ptr::null_mut(),
            lpszMenuName: core::ptr::null(),
            lpszClassName: cls.as_ptr(),
            hIconSm: icon,
        };
        RegisterClassExW(&wc);

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = core::mem::zeroed();
        mi.cbSize = core::mem::size_of::<MONITORINFO>() as u32;
        let work = if GetMonitorInfoW(mon, &mut mi) != 0 {
            mi.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        };

        let st = Box::new(SetupState {
            stage: SetupStage::Configure,
            opt_startup: true,
            opt_launch_now: true,
            hover: HitItem::None,
            pressed: HitItem::None,
            tracking_mouse: false,
            dpi: 96,
            bg_bitmap: decode_bitmap(ABOUT_BG_JPG),
            logo_bitmap: decode_bitmap(GAMESHIM_LOGO_PNG),
            rc_startup: empty_rect(),
            rc_launch: empty_rect(),
            rc_primary: empty_rect(),
            rc_cancel: empty_rect(),
        });
        let st_ptr = Box::into_raw(st);

        let title = to_wide("GameShim Setup");
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            work.left + ((work.right - work.left) - BASE_WIDTH) / 2,
            work.top + ((work.bottom - work.top) - BASE_HEIGHT) / 2,
            BASE_WIDTH,
            BASE_HEIGHT,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            hinst,
            core::ptr::null(),
        );
        if hwnd.is_null() {
            drop(Box::from_raw(st_ptr));
            return;
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, st_ptr as isize);

        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const _ as *const _,
            4,
        );
        let corner: i32 = DWMWCP_ROUNDSMALL;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner as *const _ as *const _,
            4,
        );

        let dpi = GetDpiForWindow(hwnd).max(96);
        (*st_ptr).dpi = dpi;
        let sw = scale_px(BASE_WIDTH, dpi);
        let sh = scale_px(BASE_HEIGHT, dpi);
        SetWindowPos(
            hwnd,
            core::ptr::null_mut(),
            work.left + ((work.right - work.left) - sw) / 2,
            work.top + ((work.bottom - work.top) - sh) / 2,
            sw,
            sh,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );

        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);

        let mut msg: MSG = core::mem::zeroed();
        while GetMessageW(&mut msg, core::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn setup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SetupState };
    if !ptr.is_null() {
        let st = unsafe { &mut *ptr };
        match msg {
            WM_ERASEBKGND => return 1,
            WM_SETCURSOR => {
                let id = if st.hover != HitItem::None {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                unsafe {
                    SetCursor(LoadCursorW(core::ptr::null_mut(), id));
                }
                return 1;
            }
            WM_MOUSEMOVE => {
                if !st.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: core::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&mut tme) } != 0 {
                        st.tracking_mouse = true;
                    }
                }
                let next = hit_test(st, point_from_lparam(lparam));
                if next != st.hover {
                    st.hover = next;
                    unsafe {
                        InvalidateRect(hwnd, core::ptr::null(), 0);
                    }
                }
                return 0;
            }
            WM_MOUSELEAVE => {
                st.tracking_mouse = false;
                if st.hover != HitItem::None {
                    st.hover = HitItem::None;
                    unsafe {
                        InvalidateRect(hwnd, core::ptr::null(), 0);
                    }
                }
                return 0;
            }
            WM_LBUTTONDOWN => {
                let hit = hit_test(st, point_from_lparam(lparam));
                if hit != HitItem::None {
                    st.pressed = hit;
                } else {
                    st.pressed = HitItem::None;
                    unsafe {
                        ReleaseCapture();
                        SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0);
                    }
                }
                return 0;
            }
            WM_LBUTTONUP => {
                let hit = hit_test(st, point_from_lparam(lparam));
                let act = if hit != HitItem::None && hit == st.pressed {
                    hit
                } else {
                    HitItem::None
                };
                st.pressed = HitItem::None;
                match act {
                    HitItem::CheckStartup if st.stage == SetupStage::Configure => {
                        st.opt_startup = !st.opt_startup;
                        unsafe {
                            InvalidateRect(hwnd, core::ptr::null(), 0);
                        }
                    }
                    HitItem::CheckLaunchNow if st.stage == SetupStage::Configure => {
                        st.opt_launch_now = !st.opt_launch_now;
                        unsafe {
                            InvalidateRect(hwnd, core::ptr::null(), 0);
                        }
                    }
                    HitItem::PrimaryBtn => {
                        if st.stage == SetupStage::Configure {
                            match perform_installation(st.opt_startup, st.opt_launch_now) {
                                Ok(_) => {
                                    st.stage = SetupStage::Completed;
                                    st.hover = HitItem::None;
                                    unsafe {
                                        InvalidateRect(hwnd, core::ptr::null(), 0);
                                    }
                                }
                                Err(e) => {
                                    let err_w = to_wide(&format!("Installation failed:\n\n{e:#}"));
                                    let cap_w = to_wide("GameShim Setup Error");
                                    unsafe {
                                        MessageBoxW(
                                            hwnd,
                                            err_w.as_ptr(),
                                            cap_w.as_ptr(),
                                            MB_OK | MB_ICONERROR,
                                        );
                                    }
                                }
                            }
                        } else {
                            unsafe {
                                DestroyWindow(hwnd);
                            }
                        }
                    }
                    HitItem::CancelBtn => unsafe {
                        DestroyWindow(hwnd);
                    },
                    _ => {}
                }
                return 0;
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                if vk == VK_ESCAPE || (vk == VK_RETURN && st.stage == SetupStage::Completed) {
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                    return 0;
                }
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = unsafe { core::mem::zeroed() };
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                if !hdc.is_null() {
                    let mut rc = empty_rect();
                    unsafe {
                        GetClientRect(hwnd, &mut rc);
                    }
                    paint_installer(hdc, rc.right - rc.left, rc.bottom - rc.top, st);
                }
                unsafe {
                    EndPaint(hwnd, &ps);
                }
                return 0;
            }
            WM_CLOSE => {
                unsafe {
                    DestroyWindow(hwnd);
                }
                return 0;
            }
            WM_DESTROY => {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                    PostQuitMessage(0);
                }
                return 0;
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn paint_installer(hdc: HDC, w: i32, h: i32, st: &mut SetupState) {
    let (mem_dc, mem_bmp, old_bmp) = unsafe {
        let dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old = SelectObject(dc, bmp as _);
        (dc, bmp, old)
    };

    let dpi = st.dpi;
    let border = scale_px(6, dpi).max(4);
    let full = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    unsafe {
        let fb = CreateSolidBrush(rgb(26, 27, 30));
        FillRect(mem_dc, &full, fb);
        DeleteObject(fb as _);
    }

    let mut gfx: *mut GpGraphics = core::ptr::null_mut();
    if unsafe { GdipCreateFromHDC(mem_dc, &mut gfx) } == 0 && !gfx.is_null() {
        unsafe {
            GdipSetSmoothingMode(gfx, SmoothingModeAntiAlias);
            GdipSetInterpolationMode(gfx, InterpolationModeHighQualityBicubic);
            GdipSetPixelOffsetMode(gfx, PixelOffsetModeHalf);

            if !st.bg_bitmap.is_null() {
                GdipDrawImageRectI(
                    gfx,
                    st.bg_bitmap as *mut GpImage,
                    border,
                    border,
                    w - border * 2,
                    h - border * 2,
                );
            }
        }

        // Top 76x76 logo
        let logo_sz = scale_px(76, dpi);
        let logo_x = (w - logo_sz) / 2;
        let logo_y = scale_px(18, dpi);
        fill_rounded(
            gfx,
            logo_x + 1,
            logo_y + 3,
            logo_sz,
            logo_sz,
            scale_px(16, dpi),
            argb(120, 0, 0, 0),
        );
        if !st.logo_bitmap.is_null() {
            unsafe {
                GdipDrawImageRectI(
                    gfx,
                    st.logo_bitmap as *mut GpImage,
                    logo_x,
                    logo_y,
                    logo_sz,
                    logo_sz,
                );
            }
        }

        // Dark options panel in the middle
        let panel_x = scale_px(32, dpi);
        let panel_y = scale_px(164, dpi);
        let panel_w = w - panel_x * 2;
        let panel_h = scale_px(112, dpi);
        fill_rounded(
            gfx,
            panel_x,
            panel_y,
            panel_w,
            panel_h,
            scale_px(6, dpi),
            argb(215, 18, 20, 25),
        );
        stroke_rounded(
            gfx,
            panel_x,
            panel_y,
            panel_w,
            panel_h,
            scale_px(6, dpi),
            argb(130, 92, 98, 112),
        );

        let btn_h = scale_px(30, dpi);
        let btn_y = h - scale_px(50, dpi);
        if st.stage == SetupStage::Configure {
            st.rc_startup = RECT {
                left: panel_x + scale_px(14, dpi),
                top: panel_y + scale_px(18, dpi),
                right: panel_x + panel_w - scale_px(14, dpi),
                bottom: panel_y + scale_px(48, dpi),
            };
            st.rc_launch = RECT {
                left: panel_x + scale_px(14, dpi),
                top: panel_y + scale_px(58, dpi),
                right: panel_x + panel_w - scale_px(14, dpi),
                bottom: panel_y + scale_px(88, dpi),
            };

            draw_checkbox(
                gfx,
                st.rc_startup.left,
                st.rc_startup.top + scale_px(5, dpi),
                dpi,
                st.opt_startup,
            );
            draw_checkbox(
                gfx,
                st.rc_launch.left,
                st.rc_launch.top + scale_px(5, dpi),
                dpi,
                st.opt_launch_now,
            );

            let pw = scale_px(116, dpi);
            let cw = scale_px(92, dpi);
            let gap = scale_px(12, dpi);
            let sx = (w - (pw + gap + cw)) / 2;
            st.rc_primary = RECT {
                left: sx,
                top: btn_y,
                right: sx + pw,
                bottom: btn_y + btn_h,
            };
            st.rc_cancel = RECT {
                left: sx + pw + gap,
                top: btn_y,
                right: sx + pw + gap + cw,
                bottom: btn_y + btn_h,
            };
            draw_btn(
                gfx,
                &st.rc_primary,
                dpi,
                true,
                st.hover == HitItem::PrimaryBtn,
            );
            draw_btn(
                gfx,
                &st.rc_cancel,
                dpi,
                false,
                st.hover == HitItem::CancelBtn,
            );
        } else {
            st.rc_startup = empty_rect();
            st.rc_launch = empty_rect();
            st.rc_cancel = empty_rect();
            let fw = scale_px(116, dpi);
            let fx = (w - fw) / 2;
            st.rc_primary = RECT {
                left: fx,
                top: btn_y,
                right: fx + fw,
                bottom: btn_y + btn_h,
            };
            draw_btn(
                gfx,
                &st.rc_primary,
                dpi,
                true,
                st.hover == HitItem::PrimaryBtn,
            );
        }

        unsafe {
            GdipDeleteGraphics(gfx);
        }
    }

    stroke_rect_gdi(mem_dc, 0, 0, w - 1, h - 1, rgb(62, 65, 72));
    unsafe {
        SetBkMode(mem_dc, TRANSPARENT as i32);
    }

    let font_title = create_font(scale_px(23, dpi), FW_BOLD as i32);
    let old_font = unsafe { SelectObject(mem_dc, font_title as _) };
    let mut title_rc = RECT {
        left: scale_px(20, dpi),
        top: scale_px(99, dpi),
        right: w - scale_px(20, dpi),
        bottom: scale_px(130, dpi),
    };
    let heading = if st.stage == SetupStage::Configure {
        format!("Install GameShim v{}", env!("CARGO_PKG_VERSION"))
    } else {
        "GameShim Installed".to_string()
    };
    draw_outlined_center(mem_dc, &heading, &mut title_rc, rgb(255, 255, 255));

    let font_sub = create_font(scale_px(13, dpi), FW_SEMIBOLD as i32);
    unsafe {
        SelectObject(mem_dc, font_sub as _);
    }
    let mut sub_rc = RECT {
        left: scale_px(20, dpi),
        top: scale_px(131, dpi),
        right: w - scale_px(20, dpi),
        bottom: scale_px(155, dpi),
    };
    let sub_txt = format!("Destination: {}", install_dir().display());
    draw_outlined_center(mem_dc, &sub_txt, &mut sub_rc, rgb(238, 242, 248));

    if st.stage == SetupStage::Configure {
        let box_offset = scale_px(28, dpi);
        let mut r1 = RECT {
            left: st.rc_startup.left + box_offset,
            top: st.rc_startup.top,
            right: st.rc_startup.right,
            bottom: st.rc_startup.bottom,
        };
        let t1 = to_wide("Start automatically at Windows login (Admin + FPS)");
        let mut r2 = RECT {
            left: st.rc_launch.left + box_offset,
            top: st.rc_launch.top,
            right: st.rc_launch.right,
            bottom: st.rc_launch.bottom,
        };
        let t2 = to_wide("Launch GameShim in System Tray now");
        let mut rp = st.rc_primary;
        let tp = to_wide("Install");
        let mut rc = st.rc_cancel;
        let tc = to_wide("Cancel");

        unsafe {
            SetTextColor(mem_dc, rgb(245, 247, 252));
            DrawTextW(
                mem_dc,
                t1.as_ptr(),
                -1,
                &mut r1,
                DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            DrawTextW(
                mem_dc,
                t2.as_ptr(),
                -1,
                &mut r2,
                DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            SetTextColor(mem_dc, rgb(12, 22, 18));
            DrawTextW(
                mem_dc,
                tp.as_ptr(),
                -1,
                &mut rp,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            SetTextColor(mem_dc, rgb(245, 247, 252));
            DrawTextW(
                mem_dc,
                tc.as_ptr(),
                -1,
                &mut rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
    } else {
        let mut msg_rc = RECT {
            left: scale_px(46, dpi),
            top: scale_px(184, dpi),
            right: w - scale_px(46, dpi),
            bottom: scale_px(258, dpi),
        };
        let done_msg = to_wide(
            "GameShim has been installed to Program Files and registered in Windows Installed Apps.",
        );
        let mut rp = st.rc_primary;
        let tp = to_wide("Finish");

        unsafe {
            SetTextColor(mem_dc, rgb(240, 244, 250));
            DrawTextW(
                mem_dc,
                done_msg.as_ptr(),
                -1,
                &mut msg_rc,
                DT_CENTER | 0x0010 /* DT_WORDBREAK */ | DT_NOPREFIX,
            );

            SetTextColor(mem_dc, rgb(12, 22, 18));
            DrawTextW(
                mem_dc,
                tp.as_ptr(),
                -1,
                &mut rp,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
    }

    unsafe {
        SelectObject(mem_dc, old_font);
        DeleteObject(font_title as _);
        DeleteObject(font_sub as _);

        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(mem_bmp as _);
        DeleteDC(mem_dc);
    }
}

fn draw_checkbox(gfx: *mut GpGraphics, x: i32, y: i32, dpi: u32, checked: bool) {
    let sz = scale_px(18, dpi);
    let r = scale_px(4, dpi);
    if checked {
        fill_rounded(gfx, x, y, sz, sz, r, argb(255, 32, 224, 152));
        stroke_rounded(gfx, x, y, sz, sz, r, argb(255, 80, 245, 180));
        unsafe {
            let mut pen: *mut GpPen = core::ptr::null_mut();
            if GdipCreatePen1(argb(255, 12, 24, 18), 2.2, UnitPixel, &mut pen) == 0
                && !pen.is_null()
            {
                windows_sys::Win32::Graphics::GdiPlus::GdipDrawLineI(
                    gfx,
                    pen,
                    x + scale_px(4, dpi),
                    y + scale_px(9, dpi),
                    x + scale_px(8, dpi),
                    y + scale_px(13, dpi),
                );
                windows_sys::Win32::Graphics::GdiPlus::GdipDrawLineI(
                    gfx,
                    pen,
                    x + scale_px(8, dpi),
                    y + scale_px(13, dpi),
                    x + scale_px(14, dpi),
                    y + scale_px(5, dpi),
                );
                GdipDeletePen(pen);
            }
        }
    } else {
        fill_rounded(gfx, x, y, sz, sz, r, argb(200, 34, 37, 44));
        stroke_rounded(gfx, x, y, sz, sz, r, argb(180, 115, 122, 138));
    }
}

fn draw_btn(gfx: *mut GpGraphics, rc: &RECT, dpi: u32, primary: bool, hovered: bool) {
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let r = scale_px(5, dpi);
    let (fill, border) = if primary {
        if hovered {
            (argb(255, 64, 242, 172), argb(255, 140, 255, 205))
        } else {
            (argb(255, 34, 222, 150), argb(255, 88, 242, 182))
        }
    } else if hovered {
        (argb(238, 62, 66, 74), argb(205, 142, 150, 166))
    } else {
        (argb(214, 43, 45, 50), argb(135, 92, 96, 106))
    };
    fill_rounded(gfx, rc.left, rc.top, w, h, r, fill);
    stroke_rounded(gfx, rc.left, rc.top, w, h, r, border);
}

fn build_path(x: i32, y: i32, w: i32, h: i32, radius: i32) -> *mut GpPath {
    let mut path: *mut GpPath = core::ptr::null_mut();
    let d = (radius * 2).min(w).min(h).max(2);
    unsafe {
        if GdipCreatePath(FillModeAlternate, &mut path) != 0 || path.is_null() {
            return core::ptr::null_mut();
        }
        GdipAddPathArcI(path, x, y, d, d, 180.0, 90.0);
        GdipAddPathArcI(path, x + w - d, y, d, d, 270.0, 90.0);
        GdipAddPathArcI(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        GdipAddPathArcI(path, x, y + h - d, d, d, 90.0, 90.0);
        GdipClosePathFigure(path);
    }
    path
}

fn fill_rounded(gfx: *mut GpGraphics, x: i32, y: i32, w: i32, h: i32, r: i32, c: u32) {
    let path = build_path(x, y, w, h, r);
    if path.is_null() {
        return;
    }
    unsafe {
        let mut b: *mut core::ffi::c_void = core::ptr::null_mut();
        if GdipCreateSolidFill(c, &mut b as *mut _ as *mut _) == 0 && !b.is_null() {
            GdipFillPath(gfx, b as *mut GpBrush, path);
            GdipDeleteBrush(b as *mut GpBrush);
        }
        GdipDeletePath(path);
    }
}

fn stroke_rounded(gfx: *mut GpGraphics, x: i32, y: i32, w: i32, h: i32, r: i32, c: u32) {
    let path = build_path(x, y, w, h, r);
    if path.is_null() {
        return;
    }
    unsafe {
        let mut p: *mut GpPen = core::ptr::null_mut();
        if GdipCreatePen1(c, 1.0, UnitPixel, &mut p) == 0 && !p.is_null() {
            GdipDrawPath(gfx, p, path);
            GdipDeletePen(p);
        }
        GdipDeletePath(path);
    }
}

fn stroke_rect_gdi(hdc: HDC, l: i32, t: i32, r: i32, b: i32, c: COLORREF) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, c);
        let old = SelectObject(hdc, pen as _);
        MoveToEx(hdc, l, t, core::ptr::null_mut());
        LineTo(hdc, r, t);
        LineTo(hdc, r, b);
        LineTo(hdc, l, b);
        LineTo(hdc, l, t);
        SelectObject(hdc, old);
        DeleteObject(pen as _);
    }
}

fn create_font(px: i32, weight: i32) -> HFONT {
    let face = to_wide("Segoe UI");
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            FF_DONTCARE as u32,
            face.as_ptr(),
        )
    }
}

fn draw_outlined_center(hdc: HDC, text: &str, rc: &mut RECT, fg: COLORREF) {
    let wide = to_wide(text);
    unsafe {
        SetTextColor(hdc, rgb(8, 9, 12));
        for (dx, dy) in [
            (-1, 0),
            (1, 0),
            (0, -1),
            (0, 1),
            (-1, -1),
            (1, -1),
            (-1, 1),
            (1, 1),
            (0, 2),
        ] {
            let mut s = RECT {
                left: rc.left + dx,
                top: rc.top + dy,
                right: rc.right + dx,
                bottom: rc.bottom + dy,
            };
            DrawTextW(
                hdc,
                wide.as_ptr(),
                -1,
                &mut s,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        SetTextColor(hdc, fg);
        DrawTextW(
            hdc,
            wide.as_ptr(),
            -1,
            rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
}

fn hit_test(st: &SetupState, pt: POINT) -> HitItem {
    for (item, rc) in [
        (HitItem::CheckStartup, &st.rc_startup),
        (HitItem::CheckLaunchNow, &st.rc_launch),
        (HitItem::PrimaryBtn, &st.rc_primary),
        (HitItem::CancelBtn, &st.rc_cancel),
    ] {
        if pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom {
            return item;
        }
    }
    HitItem::None
}

const fn empty_rect() -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    }
}

const fn point_from_lparam(lparam: LPARAM) -> POINT {
    POINT {
        x: (lparam & 0xFFFF) as i16 as i32,
        y: ((lparam >> 16) & 0xFFFF) as i16 as i32,
    }
}

const fn scale_px(px: i32, dpi: u32) -> i32 {
    ((px * dpi as i32) + 48) / 96
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

const fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}
