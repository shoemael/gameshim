use std::sync::Once;
use std::sync::atomic::{AtomicIsize, Ordering};
use tracing::warn;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUNDSMALL,
    DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DT_CALCRECT,
    DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, FF_DONTCARE, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, FillRect, GetMonitorInfoW,
    GetTextExtentPoint32W, HDC, HFONT, IntersectClipRect, InvalidateRect, LineTo,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MoveToEx, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, SelectClipRgn, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows_sys::Win32::Graphics::GdiPlus::{
    FillModeAlternate, GdipAddPathArcI, GdipClosePathFigure, GdipCreateBitmapFromStream,
    GdipCreateFromHDC, GdipCreatePath, GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush,
    GdipDeleteGraphics, GdipDeletePath, GdipDeletePen, GdipDisposeImage, GdipDrawImageRectI,
    GdipDrawPath, GdipFillPath, GdipFillRectangleI, GdipSetInterpolationMode,
    GdipSetPixelOffsetMode, GdipSetSmoothingMode, GdiplusStartup, GdiplusStartupInput, GpBitmap,
    GpBrush, GpGraphics, GpImage, GpPath, GpPen, InterpolationModeHighQualityBicubic,
    PixelOffsetModeHalf, SmoothingModeAntiAlias, UnitPixel,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_END, VK_ESCAPE,
    VK_HOME, VK_NEXT, VK_PRIOR, VK_RETURN, VK_UP,
};
use windows_sys::Win32::UI::Shell::{SHCreateMemStream, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DROPSHADOW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, HCURSOR, HICON, HTCAPTION, IDC_ARROW, IDC_HAND, IMAGE_ICON, LoadCursorW,
    LoadImageW, MSG, PostQuitMessage, RegisterClassExW, SM_CXICON, SM_CYICON, SW_RESTORE,
    SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW, SetCursor,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WM_CLOSE,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCLBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WNDCLASSEXW,
    WS_EX_APPWINDOW, WS_POPUP,
};

const WM_MOUSELEAVE: u32 = 0x02A3;

const DIGITAL_GRAFFITI_URL: &str = "https://digitalgraffiti.org/";

const ABOUT_BG_JPG: &[u8] = include_bytes!("../assets/about_bg.jpg");
const GAMESHIM_LOGO_PNG: &[u8] = include_bytes!("../assets/logo.png");
const DG_BADGE_PNG: &[u8] = include_bytes!("../assets/dg_badge.png");

const BASE_WIDTH: i32 = 436;
const BASE_HEIGHT: i32 = 342;
const RES_ICON_MAIN: u16 = 1;

const WM_USER_RESET_ABOUT_VIEW: u32 = 0x0400 + 50;

static REGISTER_CLASS_ONCE: Once = Once::new();
static GDIPLUS_INIT_ONCE: Once = Once::new();
static ACTIVE_ABOUT_HWND: AtomicIsize = AtomicIsize::new(0);

const OPEN_SOURCE_NOTICES_TEXT: &str = concat!(
    "GameShim\r\n",
    "Copyright (C) 2026 Digital Graffiti LLC. All rights reserved.\r\n",
    "https://digitalgraffiti.org/  |  https://github.com/shoemael/gameshim\r\n\r\n",
    "GameShim is built in Rust and incorporates the following open-source crates:\r\n\r\n",
    "• anyhow 1.0 — MIT OR Apache-2.0\r\n",
    "  Copyright (c) David Tolnay (https://github.com/dtolnay/anyhow)\r\n\r\n",
    "• clap 4.6 — MIT OR Apache-2.0\r\n",
    "  Copyright (c) Kevin K. & clap Contributors (https://github.com/clap-rs/clap)\r\n\r\n",
    "• ctrlc 3.5 — MIT OR Apache-2.0\r\n",
    "  Copyright (c) Antti Keränen (https://github.com/Detegr/rust-ctrlc)\r\n\r\n",
    "• nvml-wrapper 0.13 — MIT OR Apache-2.0\r\n",
    "  Copyright (c) Cldfire (https://github.com/Cldfire/nvml-wrapper)\r\n\r\n",
    "• tracing 0.1 & tracing-subscriber 0.3 — MIT\r\n",
    "  Copyright (c) Tokio Contributors (https://github.com/tokio-rs/tracing)\r\n\r\n",
    "• windows-sys 0.61 — MIT OR Apache-2.0\r\n",
    "  Copyright (c) Microsoft Corporation (https://github.com/microsoft/windows-rs)\r\n\r\n",
    "MIT License Permission Notice:\r\n",
    "Permission is hereby granted, free of charge, to any person obtaining a copy of ",
    "these components to deal in the Software without restriction, subject to the ",
    "above copyright notices. THE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND.\r\n\r\n",
    "Apache License 2.0:\r\n",
    "Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)."
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    About,
    Notices,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverTarget {
    None,
    DevLink,
    NoticesButton,
    BackButton,
    CloseButton,
}

struct AboutWindowState {
    standalone_loop: bool,
    view: ViewMode,
    hover: HoverTarget,
    pressed: HoverTarget,
    tracking_mouse: bool,
    scroll_y: i32,
    max_scroll_y: i32,
    dpi: u32,
    bg_bitmap: *mut GpBitmap,
    logo_bitmap: *mut GpBitmap,
    dg_bitmap: *mut GpBitmap,
    rect_dev_link: RECT,
    rect_notices_btn: RECT,
    rect_back_btn: RECT,
    rect_close_btn: RECT,
}

impl Drop for AboutWindowState {
    fn drop(&mut self) {
        unsafe {
            if !self.bg_bitmap.is_null() {
                GdipDisposeImage(self.bg_bitmap as *mut GpImage);
            }
            if !self.logo_bitmap.is_null() {
                GdipDisposeImage(self.logo_bitmap as *mut GpImage);
            }
            if !self.dg_bitmap.is_null() {
                GdipDisposeImage(self.dg_bitmap as *mut GpImage);
            }
        }
    }
}

fn ensure_gdiplus() {
    GDIPLUS_INIT_ONCE.call_once(|| unsafe {
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        let mut token: usize = 0;
        let status = GdiplusStartup(&mut token, &input, core::ptr::null_mut());
        if status != 0 {
            warn!("GdiplusStartup returned non-zero status: {status}");
        }
    });
}

unsafe fn release_istream(stream: *mut core::ffi::c_void) {
    if !stream.is_null() {
        let vtbl = unsafe { *(stream as *const *const usize) };
        if !vtbl.is_null() {
            unsafe {
                let release_fn: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 =
                    core::mem::transmute(*vtbl.add(2));
                release_fn(stream);
            }
        }
    }
}

fn decode_bitmap_from_bytes(bytes: &[u8]) -> *mut GpBitmap {
    let stream = unsafe { SHCreateMemStream(bytes.as_ptr(), bytes.len() as u32) };
    if stream.is_null() {
        return core::ptr::null_mut();
    }
    let mut bmp: *mut GpBitmap = core::ptr::null_mut();
    let status = unsafe {
        let s = GdipCreateBitmapFromStream(stream, &mut bmp);
        release_istream(stream);
        s
    };
    if status == 0 {
        bmp
    } else {
        core::ptr::null_mut()
    }
}

/// Opens (or focuses, if already open) the non-blocking About GameShim window on the calling UI thread.
pub fn show_about_window() {
    let existing = ACTIVE_ABOUT_HWND.load(Ordering::Acquire);
    if existing != 0 {
        let hwnd = existing as HWND;
        unsafe {
            SendMessageW(hwnd, WM_USER_RESET_ABOUT_VIEW, 0, 0);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
        return;
    }
    let _ = create_about_window(false);
}

/// Closes the About GameShim window if it is currently open (called on tray shutdown).
pub fn close_about_window_if_open() {
    let existing = ACTIVE_ABOUT_HWND.swap(0, Ordering::AcqRel);
    if existing != 0 {
        unsafe {
            DestroyWindow(existing as HWND);
        }
    }
}

/// Runs the About GameShim dialog with its own standalone Win32 message loop (`gameshim about`).
pub fn run_standalone_about() {
    if let Some(_hwnd) = create_about_window(true) {
        unsafe {
            let mut msg: MSG = core::mem::zeroed();
            while GetMessageW(&mut msg, core::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

fn create_about_window(standalone_loop: bool) -> Option<HWND> {
    ensure_gdiplus();

    let hinst = unsafe { GetModuleHandleW(core::ptr::null()) };
    let class_name = to_wide("GameShimAboutDialogWindow");

    REGISTER_CLASS_ONCE.call_once(|| unsafe {
        let icon_big = LoadImageW(
            hinst,
            core::ptr::without_provenance::<u16>(RES_ICON_MAIN as usize),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXICON).max(32),
            GetSystemMetrics(SM_CYICON).max(32),
            0,
        ) as HICON;

        let wc = WNDCLASSEXW {
            cbSize: core::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
            lpfnWndProc: Some(about_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon_big,
            hCursor: LoadCursorW(core::ptr::null_mut(), IDC_ARROW),
            hbrBackground: core::ptr::null_mut(),
            lpszMenuName: core::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: icon_big,
        };
        RegisterClassExW(&wc);
    });

    // Determine target monitor work area based on cursor position
    let mut cursor = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut cursor);
    }
    let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
    let mut mi: MONITORINFO = unsafe { core::mem::zeroed() };
    mi.cbSize = core::mem::size_of::<MONITORINFO>() as u32;
    let work_rect = unsafe {
        if GetMonitorInfoW(monitor, &mut mi) != 0 {
            mi.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        }
    };

    let init_w = BASE_WIDTH;
    let init_h = BASE_HEIGHT;
    let init_x = work_rect.left + ((work_rect.right - work_rect.left) - init_w) / 2;
    let init_y = work_rect.top + ((work_rect.bottom - work_rect.top) - init_h) / 2;

    let state = Box::new(AboutWindowState {
        standalone_loop,
        view: ViewMode::About,
        hover: HoverTarget::None,
        pressed: HoverTarget::None,
        tracking_mouse: false,
        scroll_y: 0,
        max_scroll_y: 0,
        dpi: 96,
        bg_bitmap: decode_bitmap_from_bytes(ABOUT_BG_JPG),
        logo_bitmap: decode_bitmap_from_bytes(GAMESHIM_LOGO_PNG),
        dg_bitmap: decode_bitmap_from_bytes(DG_BADGE_PNG),
        rect_dev_link: empty_rect(),
        rect_notices_btn: empty_rect(),
        rect_back_btn: empty_rect(),
        rect_close_btn: empty_rect(),
    });
    let state_ptr = Box::into_raw(state);

    let title = to_wide("About GameShim");
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            init_x,
            init_y,
            init_w,
            init_h,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            hinst,
            core::ptr::null(),
        )
    };

    if hwnd.is_null() {
        unsafe {
            drop(Box::from_raw(state_ptr));
        }
        warn!("Failed to create About GameShim window");
        return None;
    }

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

        // Apply Windows 11 native DWM dark mode + crisp small-radius rounded corners + drop shadow
        let dark_mode: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark_mode as *const _ as *const _,
            core::mem::size_of::<i32>() as u32,
        );
        let corner_pref: i32 = DWMWCP_ROUNDSMALL;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner_pref as *const _ as *const _,
            core::mem::size_of::<i32>() as u32,
        );

        // Adjust exact pixel size for per-monitor HiDPI and re-center cleanly
        let dpi = GetDpiForWindow(hwnd).max(96);
        (*state_ptr).dpi = dpi;
        let scaled_w = scale_px(BASE_WIDTH, dpi);
        let scaled_h = scale_px(BASE_HEIGHT, dpi);
        let cx = work_rect.left + ((work_rect.right - work_rect.left) - scaled_w) / 2;
        let cy = work_rect.top + ((work_rect.bottom - work_rect.top) - scaled_h) / 2;
        SetWindowPos(
            hwnd,
            core::ptr::null_mut(),
            cx,
            cy,
            scaled_w,
            scaled_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );

        ACTIVE_ABOUT_HWND.store(hwnd as isize, Ordering::Release);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);
    }

    Some(hwnd)
}

unsafe extern "system" fn about_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AboutWindowState };
    if !state_ptr.is_null() {
        let st = unsafe { &mut *state_ptr };

        match msg {
            WM_ERASEBKGND => return 1,

            WM_USER_RESET_ABOUT_VIEW => {
                st.view = ViewMode::About;
                st.scroll_y = 0;
                st.hover = HoverTarget::None;
                unsafe {
                    InvalidateRect(hwnd, core::ptr::null(), 0);
                }
                return 0;
            }

            WM_DPICHANGED => {
                let new_dpi = ((wparam as u32) & 0xFFFF).max(96);
                st.dpi = new_dpi;
                unsafe {
                    if lparam != 0 {
                        let suggested = &*(lparam as *const RECT);
                        SetWindowPos(
                            hwnd,
                            core::ptr::null_mut(),
                            suggested.left,
                            suggested.top,
                            suggested.right - suggested.left,
                            suggested.bottom - suggested.top,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    } else {
                        SetWindowPos(
                            hwnd,
                            core::ptr::null_mut(),
                            0,
                            0,
                            scale_px(BASE_WIDTH, new_dpi),
                            scale_px(BASE_HEIGHT, new_dpi),
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    InvalidateRect(hwnd, core::ptr::null(), 0);
                }
                return 0;
            }

            WM_SETCURSOR => {
                let cursor_id = if st.hover != HoverTarget::None {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                unsafe {
                    let cur: HCURSOR = LoadCursorW(core::ptr::null_mut(), cursor_id);
                    SetCursor(cur);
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
                let pt = point_from_lparam(lparam);
                let next_hover = hit_test_interactive(st, pt);
                if next_hover != st.hover {
                    st.hover = next_hover;
                    let cursor_id = if st.hover != HoverTarget::None {
                        IDC_HAND
                    } else {
                        IDC_ARROW
                    };
                    unsafe {
                        SetCursor(LoadCursorW(core::ptr::null_mut(), cursor_id));
                        InvalidateRect(hwnd, core::ptr::null(), 0);
                    }
                }
                return 0;
            }

            WM_MOUSELEAVE => {
                st.tracking_mouse = false;
                if st.hover != HoverTarget::None {
                    st.hover = HoverTarget::None;
                    unsafe {
                        InvalidateRect(hwnd, core::ptr::null(), 0);
                    }
                }
                return 0;
            }

            WM_LBUTTONDOWN => {
                let pt = point_from_lparam(lparam);
                let hit = hit_test_interactive(st, pt);
                if hit != HoverTarget::None {
                    st.pressed = hit;
                } else {
                    // Allow dragging the frameless card smoothly from any non-interactive area
                    st.pressed = HoverTarget::None;
                    unsafe {
                        ReleaseCapture();
                        SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0);
                    }
                }
                return 0;
            }

            WM_LBUTTONUP => {
                let pt = point_from_lparam(lparam);
                let hit = hit_test_interactive(st, pt);
                let activated = if hit != HoverTarget::None && hit == st.pressed {
                    hit
                } else {
                    HoverTarget::None
                };
                st.pressed = HoverTarget::None;

                match activated {
                    HoverTarget::DevLink => {
                        open_url_in_default_browser(DIGITAL_GRAFFITI_URL);
                    }
                    HoverTarget::NoticesButton => {
                        st.view = ViewMode::Notices;
                        st.scroll_y = 0;
                        st.hover = HoverTarget::None;
                        unsafe {
                            InvalidateRect(hwnd, core::ptr::null(), 0);
                        }
                    }
                    HoverTarget::BackButton => {
                        st.view = ViewMode::About;
                        st.scroll_y = 0;
                        st.hover = HoverTarget::None;
                        unsafe {
                            InvalidateRect(hwnd, core::ptr::null(), 0);
                        }
                    }
                    HoverTarget::CloseButton => unsafe {
                        DestroyWindow(hwnd);
                    },
                    HoverTarget::None => {}
                }
                return 0;
            }

            WM_MOUSEWHEEL => {
                if st.view == ViewMode::Notices && st.max_scroll_y > 0 {
                    let delta = ((wparam >> 16) as i16) as i32;
                    let step = scale_px(32, st.dpi);
                    let next = (st.scroll_y - (delta * step) / 120).clamp(0, st.max_scroll_y);
                    if next != st.scroll_y {
                        st.scroll_y = next;
                        unsafe {
                            InvalidateRect(hwnd, core::ptr::null(), 0);
                        }
                    }
                }
                return 0;
            }

            WM_KEYDOWN => {
                let vk = wparam as u16;
                match vk {
                    VK_ESCAPE => {
                        if st.view == ViewMode::Notices {
                            st.view = ViewMode::About;
                            st.scroll_y = 0;
                            st.hover = HoverTarget::None;
                            unsafe {
                                InvalidateRect(hwnd, core::ptr::null(), 0);
                            }
                        } else {
                            unsafe {
                                DestroyWindow(hwnd);
                            }
                        }
                        return 0;
                    }
                    VK_RETURN => {
                        if st.view == ViewMode::About {
                            unsafe {
                                DestroyWindow(hwnd);
                            }
                            return 0;
                        }
                    }
                    VK_UP if st.view == ViewMode::Notices => {
                        scroll_notices_by(hwnd, st, -scale_px(24, st.dpi));
                        return 0;
                    }
                    VK_DOWN if st.view == ViewMode::Notices => {
                        scroll_notices_by(hwnd, st, scale_px(24, st.dpi));
                        return 0;
                    }
                    VK_PRIOR if st.view == ViewMode::Notices => {
                        scroll_notices_by(hwnd, st, -scale_px(160, st.dpi));
                        return 0;
                    }
                    VK_NEXT if st.view == ViewMode::Notices => {
                        scroll_notices_by(hwnd, st, scale_px(160, st.dpi));
                        return 0;
                    }
                    VK_HOME if st.view == ViewMode::Notices => {
                        scroll_notices_by(hwnd, st, -st.max_scroll_y);
                        return 0;
                    }
                    VK_END if st.view == ViewMode::Notices => {
                        scroll_notices_by(hwnd, st, st.max_scroll_y);
                        return 0;
                    }
                    _ => {}
                }
            }

            WM_PAINT => {
                let mut ps: PAINTSTRUCT = unsafe { core::mem::zeroed() };
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                if !hdc.is_null() {
                    let mut client = empty_rect();
                    unsafe {
                        GetClientRect(hwnd, &mut client);
                    }
                    paint_double_buffered(hdc, &client, st);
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
                let standalone = st.standalone_loop;
                ACTIVE_ABOUT_HWND
                    .compare_exchange(hwnd as isize, 0, Ordering::AcqRel, Ordering::Relaxed)
                    .ok();
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(state_ptr));
                    if standalone {
                        PostQuitMessage(0);
                    }
                }
                return 0;
            }

            _ => {}
        }
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn scroll_notices_by(hwnd: HWND, st: &mut AboutWindowState, delta: i32) {
    if st.max_scroll_y <= 0 {
        return;
    }
    let next = (st.scroll_y + delta).clamp(0, st.max_scroll_y);
    if next != st.scroll_y {
        st.scroll_y = next;
        unsafe {
            InvalidateRect(hwnd, core::ptr::null(), 0);
        }
    }
}

fn paint_double_buffered(hdc: HDC, client: &RECT, st: &mut AboutWindowState) {
    let w = (client.right - client.left).max(1);
    let h = (client.bottom - client.top).max(1);

    let (mem_dc, mem_bmp, old_bmp) = unsafe {
        let dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old = SelectObject(dc, bmp as _);
        (dc, bmp, old)
    };

    render_frame(mem_dc, w, h, st);

    unsafe {
        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(mem_bmp as _);
        DeleteDC(mem_dc);
    }
}

fn render_frame(hdc: HDC, w: i32, h: i32, st: &mut AboutWindowState) {
    let dpi = st.dpi;
    let border = scale_px(6, dpi).max(4);

    // 1. Fill dark SpyVault outer frame (#1A1B1E) + subtle outer/inner bevel strokes
    let full = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    unsafe {
        let frame_brush = CreateSolidBrush(rgb(26, 27, 30));
        FillRect(hdc, &full, frame_brush);
        DeleteObject(frame_brush as _);
    }

    let inner_x = border;
    let inner_y = border;
    let inner_w = (w - border * 2).max(1);
    let inner_h = (h - border * 2).max(1);

    // 2. Open GDI+ graphics on mem_dc for anti-aliased images & translucent UI shapes
    let mut gfx: *mut GpGraphics = core::ptr::null_mut();
    if unsafe { GdipCreateFromHDC(hdc, &mut gfx) } == 0 && !gfx.is_null() {
        unsafe {
            GdipSetSmoothingMode(gfx, SmoothingModeAntiAlias);
            GdipSetInterpolationMode(gfx, InterpolationModeHighQualityBicubic);
            GdipSetPixelOffsetMode(gfx, PixelOffsetModeHalf);

            // Draw weathered Digital Graffiti brick backdrop inside frame
            if !st.bg_bitmap.is_null() {
                GdipDrawImageRectI(
                    gfx,
                    st.bg_bitmap as *mut GpImage,
                    inner_x,
                    inner_y,
                    inner_w,
                    inner_h,
                );
            } else {
                fill_solid_rect(
                    gfx,
                    inner_x,
                    inner_y,
                    inner_w,
                    inner_h,
                    argb(255, 42, 34, 32),
                );
            }
        }

        match st.view {
            ViewMode::About => render_about_gdiplus(gfx, w, h, st),
            ViewMode::Notices => render_notices_gdiplus(gfx, w, h, border, st),
        }

        unsafe {
            GdipDeleteGraphics(gfx);
        }
    }

    // 3. Draw crisp 1px outer & inner frame borders
    stroke_rect_gdi(hdc, 0, 0, w - 1, h - 1, rgb(62, 65, 72));
    stroke_rect_gdi(
        hdc,
        inner_x - 1,
        inner_y - 1,
        inner_x + inner_w,
        inner_y + inner_h,
        rgb(16, 17, 20),
    );

    // 4. Render ClearType typography (and scrollable license body if in Notices mode)
    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);
    }
    match st.view {
        ViewMode::About => render_about_text_and_layout(hdc, w, h, st),
        ViewMode::Notices => render_notices_text_and_scrollbar(hdc, w, h, border, st),
    }
}

fn render_about_gdiplus(gfx: *mut GpGraphics, w: i32, _h: i32, st: &mut AboutWindowState) {
    let dpi = st.dpi;

    // Reset Notices-only button rect
    st.rect_back_btn = empty_rect();

    // Top 4-CCD GameShim emblem (88x88 logical px) + soft drop shadow
    let logo_size = scale_px(88, dpi);
    let logo_x = (w - logo_size) / 2;
    let logo_y = scale_px(22, dpi);
    let logo_radius = scale_px(18, dpi);
    fill_rounded_rect(
        gfx,
        logo_x + scale_px(1, dpi),
        logo_y + scale_px(3, dpi),
        logo_size,
        logo_size,
        logo_radius,
        argb(120, 0, 0, 0),
    );
    if !st.logo_bitmap.is_null() {
        unsafe {
            GdipDrawImageRectI(
                gfx,
                st.logo_bitmap as *mut GpImage,
                logo_x,
                logo_y,
                logo_size,
                logo_size,
            );
        }
    }

    // Compute button rectangles (matching SpyVault's centered stacked buttons)
    let notices_w = scale_px(172, dpi);
    let btn_h = scale_px(28, dpi);
    let notices_x = (w - notices_w) / 2;
    let notices_y = scale_px(250, dpi);
    st.rect_notices_btn = RECT {
        left: notices_x,
        top: notices_y,
        right: notices_x + notices_w,
        bottom: notices_y + btn_h,
    };

    let close_w = scale_px(68, dpi);
    let close_x = (w - close_w) / 2;
    let close_y = scale_px(288, dpi);
    st.rect_close_btn = RECT {
        left: close_x,
        top: close_y,
        right: close_x + close_w,
        bottom: close_y + btn_h,
    };

    draw_spyvault_button(
        gfx,
        &st.rect_notices_btn,
        scale_px(4, dpi),
        st.hover == HoverTarget::NoticesButton,
    );
    draw_spyvault_button(
        gfx,
        &st.rect_close_btn,
        scale_px(4, dpi),
        st.hover == HoverTarget::CloseButton,
    );
}

fn render_about_text_and_layout(hdc: HDC, w: i32, _h: i32, st: &mut AboutWindowState) {
    let dpi = st.dpi;
    let pad_x = scale_px(20, dpi);

    // 1. App Title: "GameShim"
    let font_title = create_ui_font(scale_px(27, dpi), FW_BOLD as i32, false);
    let old_font = unsafe { SelectObject(hdc, font_title as _) };
    let mut title_rc = RECT {
        left: pad_x,
        top: scale_px(115, dpi),
        right: w - pad_x,
        bottom: scale_px(150, dpi),
    };
    draw_shadowed_centered_line(hdc, "GameShim", &mut title_rc, rgb(255, 255, 255));

    // 2. Version line: "Version X.Y.Z"
    let font_ver = create_ui_font(scale_px(14, dpi), FW_SEMIBOLD as i32, false);
    unsafe {
        SelectObject(hdc, font_ver as _);
    }
    let ver_text = format!("Version {}", env!("CARGO_PKG_VERSION"));
    let mut ver_rc = RECT {
        left: pad_x,
        top: scale_px(151, dpi),
        right: w - pad_x,
        bottom: scale_px(173, dpi),
    };
    draw_shadowed_centered_line(hdc, &ver_text, &mut ver_rc, rgb(248, 250, 255));

    // 3. Concise one-line tagline
    let font_desc = create_ui_font(scale_px(14, dpi), FW_SEMIBOLD as i32, false);
    unsafe {
        SelectObject(hdc, font_desc as _);
    }
    let mut desc_rc = RECT {
        left: pad_x,
        top: scale_px(181, dpi),
        right: w - pad_x,
        bottom: scale_px(205, dpi),
    };
    draw_shadowed_centered_line(
        hdc,
        "Zero-config dynamic CPU & GPU topology optimizer.",
        &mut desc_rc,
        rgb(255, 255, 255),
    );

    // 4. Clickable "[Dg] Developed by Digital Graffiti LLC" row
    let dev_hovered = st.hover == HoverTarget::DevLink;
    let font_dev = create_ui_font(scale_px(14, dpi), FW_SEMIBOLD as i32, dev_hovered);
    unsafe {
        SelectObject(hdc, font_dev as _);
    }

    let dev_label = "Developed by Digital Graffiti LLC";
    let dev_wide: Vec<u16> = dev_label.encode_utf16().collect();
    let mut text_sz = SIZE { cx: 0, cy: 0 };
    unsafe {
        GetTextExtentPoint32W(hdc, dev_wide.as_ptr(), dev_wide.len() as i32, &mut text_sz);
    }

    let badge_sz = scale_px(20, dpi);
    let gap = scale_px(8, dpi);
    let row_w = badge_sz + gap + text_sz.cx;
    let row_x = (w - row_w) / 2;
    let row_y = scale_px(215, dpi);
    let row_h = badge_sz.max(text_sz.cy);

    st.rect_dev_link = RECT {
        left: row_x - scale_px(8, dpi),
        top: row_y - scale_px(4, dpi),
        right: row_x + row_w + scale_px(8, dpi),
        bottom: row_y + row_h + scale_px(4, dpi),
    };

    // Draw transparent Dg icon + optional subtle hover pill via GDI+
    let mut gfx: *mut GpGraphics = core::ptr::null_mut();
    if unsafe { GdipCreateFromHDC(hdc, &mut gfx) } == 0 && !gfx.is_null() {
        unsafe {
            GdipSetSmoothingMode(gfx, SmoothingModeAntiAlias);
            GdipSetInterpolationMode(gfx, InterpolationModeHighQualityBicubic);
        }
        if dev_hovered {
            fill_rounded_rect(
                gfx,
                st.rect_dev_link.left,
                st.rect_dev_link.top,
                st.rect_dev_link.right - st.rect_dev_link.left,
                st.rect_dev_link.bottom - st.rect_dev_link.top,
                scale_px(4, dpi),
                argb(128, 16, 18, 22),
            );
        }
        if !st.dg_bitmap.is_null() {
            let icon_y = row_y + (row_h - badge_sz) / 2;
            unsafe {
                GdipDrawImageRectI(
                    gfx,
                    st.dg_bitmap as *mut GpImage,
                    row_x,
                    icon_y,
                    badge_sz,
                    badge_sz,
                );
            }
        }
        unsafe {
            GdipDeleteGraphics(gfx);
        }
    }

    let mut dev_text_rc = RECT {
        left: row_x + badge_sz + gap,
        top: row_y,
        right: row_x + row_w + scale_px(4, dpi),
        bottom: row_y + row_h,
    };
    let dev_color = if dev_hovered {
        rgb(255, 248, 165)
    } else {
        rgb(255, 255, 255)
    };
    draw_shadowed_left_line(hdc, dev_label, &mut dev_text_rc, dev_color);

    // 5. Button captions ("Open-Source Notices" and "Close")
    let font_btn = create_ui_font(scale_px(13, dpi), FW_SEMIBOLD as i32, false);
    let mut notices_rc = st.rect_notices_btn;
    let notices_w_str = to_wide("Open-Source Notices");
    let mut close_rc = st.rect_close_btn;
    let close_w_str = to_wide("Close");

    unsafe {
        SelectObject(hdc, font_btn as _);
        SetTextColor(hdc, rgb(255, 255, 255));

        DrawTextW(
            hdc,
            notices_w_str.as_ptr(),
            -1,
            &mut notices_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        DrawTextW(
            hdc,
            close_w_str.as_ptr(),
            -1,
            &mut close_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        SelectObject(hdc, old_font);
        DeleteObject(font_title as _);
        DeleteObject(font_ver as _);
        DeleteObject(font_desc as _);
        DeleteObject(font_dev as _);
        DeleteObject(font_btn as _);
    }
}

fn render_notices_gdiplus(
    gfx: *mut GpGraphics,
    w: i32,
    h: i32,
    border: i32,
    st: &mut AboutWindowState,
) {
    let dpi = st.dpi;
    st.rect_dev_link = empty_rect();
    st.rect_notices_btn = empty_rect();

    // Rich dark translucent reading card over the brick wall
    let card_margin = border + scale_px(8, dpi);
    let card_w = w - card_margin * 2;
    let card_h = h - card_margin * 2;
    let radius = scale_px(6, dpi);
    fill_rounded_rect(
        gfx,
        card_margin,
        card_margin,
        card_w,
        card_h,
        radius,
        argb(228, 16, 18, 23),
    );
    stroke_rounded_rect(
        gfx,
        card_margin,
        card_margin,
        card_w,
        card_h,
        radius,
        argb(120, 90, 96, 110),
    );

    // Header & footer separator lines
    let sep_y = scale_px(50, dpi);
    fill_solid_rect(
        gfx,
        card_margin + scale_px(12, dpi),
        sep_y,
        card_w - scale_px(24, dpi),
        1,
        argb(110, 95, 102, 118),
    );
    let footer_sep_y = h - border - scale_px(48, dpi);
    fill_solid_rect(
        gfx,
        card_margin + scale_px(12, dpi),
        footer_sep_y,
        card_w - scale_px(24, dpi),
        1,
        argb(90, 95, 102, 118),
    );

    // Bottom buttons: "Back" and "Close"
    let btn_h = scale_px(27, dpi);
    let back_w = scale_px(84, dpi);
    let close_w = scale_px(76, dpi);
    let gap = scale_px(12, dpi);
    let total_w = back_w + gap + close_w;
    let start_x = (w - total_w) / 2;
    let btn_y = h - border - scale_px(40, dpi);

    st.rect_back_btn = RECT {
        left: start_x,
        top: btn_y,
        right: start_x + back_w,
        bottom: btn_y + btn_h,
    };
    st.rect_close_btn = RECT {
        left: start_x + back_w + gap,
        top: btn_y,
        right: start_x + back_w + gap + close_w,
        bottom: btn_y + btn_h,
    };

    draw_spyvault_button(
        gfx,
        &st.rect_back_btn,
        scale_px(4, dpi),
        st.hover == HoverTarget::BackButton,
    );
    draw_spyvault_button(
        gfx,
        &st.rect_close_btn,
        scale_px(4, dpi),
        st.hover == HoverTarget::CloseButton,
    );
}

fn render_notices_text_and_scrollbar(
    hdc: HDC,
    w: i32,
    h: i32,
    border: i32,
    st: &mut AboutWindowState,
) {
    let dpi = st.dpi;

    // Header title
    let font_hdr = create_ui_font(scale_px(16, dpi), FW_SEMIBOLD as i32, false);
    let mut hdr_rc = RECT {
        left: border + scale_px(16, dpi),
        top: scale_px(20, dpi),
        right: w - border - scale_px(16, dpi),
        bottom: scale_px(46, dpi),
    };
    let hdr_str = to_wide("Open-Source Notices");
    let old_font = unsafe {
        let old = SelectObject(hdc, font_hdr as _);
        SetTextColor(hdc, rgb(246, 248, 252));
        DrawTextW(
            hdc,
            hdr_str.as_ptr(),
            -1,
            &mut hdr_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        old
    };

    // Scrollable viewport for license attributions
    let vp_left = border + scale_px(20, dpi);
    let vp_right = w - border - scale_px(28, dpi);
    let vp_top = scale_px(58, dpi);
    let vp_bottom = h - border - scale_px(54, dpi);
    let vp_h = (vp_bottom - vp_top).max(1);

    let font_body = create_ui_font(scale_px(12, dpi), FW_NORMAL as i32, false);
    let body_wide = to_wide(OPEN_SOURCE_NOTICES_TEXT);
    let mut calc_rc = RECT {
        left: vp_left,
        top: 0,
        right: vp_right,
        bottom: 0,
    };
    unsafe {
        SelectObject(hdc, font_body as _);
        DrawTextW(
            hdc,
            body_wide.as_ptr(),
            -1,
            &mut calc_rc,
            DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
        );
    }
    let content_h = calc_rc.bottom - calc_rc.top;
    st.max_scroll_y = (content_h - vp_h).max(0);
    st.scroll_y = st.scroll_y.clamp(0, st.max_scroll_y);

    // Clip to viewport and draw scrolled license text
    let mut draw_rc = RECT {
        left: vp_left,
        top: vp_top - st.scroll_y,
        right: vp_right,
        bottom: vp_top - st.scroll_y + content_h + scale_px(8, dpi),
    };
    unsafe {
        IntersectClipRect(hdc, vp_left, vp_top, vp_right, vp_bottom);
        SetTextColor(hdc, rgb(222, 227, 236));
        DrawTextW(
            hdc,
            body_wide.as_ptr(),
            -1,
            &mut draw_rc,
            DT_WORDBREAK | DT_NOPREFIX,
        );
        SelectClipRgn(hdc, core::ptr::null_mut());
    }

    // Scrollbar indicator
    if st.max_scroll_y > 0 {
        let mut gfx: *mut GpGraphics = core::ptr::null_mut();
        if unsafe { GdipCreateFromHDC(hdc, &mut gfx) } == 0 && !gfx.is_null() {
            unsafe {
                GdipSetSmoothingMode(gfx, SmoothingModeAntiAlias);
            }
            let sb_w = scale_px(4, dpi).max(3);
            let sb_x = w - border - scale_px(18, dpi);
            fill_rounded_rect(
                gfx,
                sb_x,
                vp_top,
                sb_w,
                vp_h,
                sb_w / 2,
                argb(90, 70, 76, 88),
            );
            let thumb_h = ((vp_h as i64 * vp_h as i64) / content_h.max(1) as i64)
                .max(scale_px(24, dpi) as i64) as i32;
            let travel = (vp_h - thumb_h).max(1);
            let thumb_y =
                vp_top + ((st.scroll_y as i64 * travel as i64) / st.max_scroll_y as i64) as i32;
            fill_rounded_rect(
                gfx,
                sb_x,
                thumb_y,
                sb_w,
                thumb_h,
                sb_w / 2,
                argb(200, 155, 164, 180),
            );
            unsafe {
                GdipDeleteGraphics(gfx);
            }
        }
    }

    // Bottom button labels
    let font_btn = create_ui_font(scale_px(13, dpi), FW_NORMAL as i32, false);
    let mut back_rc = st.rect_back_btn;
    let back_str = to_wide("← Back");
    let mut close_rc = st.rect_close_btn;
    let close_str = to_wide("Close");

    unsafe {
        SelectObject(hdc, font_btn as _);
        SetTextColor(hdc, rgb(238, 240, 245));

        DrawTextW(
            hdc,
            back_str.as_ptr(),
            -1,
            &mut back_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        DrawTextW(
            hdc,
            close_str.as_ptr(),
            -1,
            &mut close_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        SelectObject(hdc, old_font);
        DeleteObject(font_hdr as _);
        DeleteObject(font_body as _);
        DeleteObject(font_btn as _);
    }
}

fn draw_spyvault_button(gfx: *mut GpGraphics, rc: &RECT, radius: i32, hovered: bool) {
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let (fill, border) = if hovered {
        (argb(238, 62, 66, 74), argb(205, 142, 150, 166))
    } else {
        (argb(214, 43, 45, 50), argb(135, 92, 96, 106))
    };
    fill_rounded_rect(gfx, rc.left, rc.top, w, h, radius, fill);
    stroke_rounded_rect(gfx, rc.left, rc.top, w, h, radius, border);
}

fn build_rounded_path(x: i32, y: i32, w: i32, h: i32, radius: i32) -> *mut GpPath {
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

fn fill_rounded_rect(
    gfx: *mut GpGraphics,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    color_argb: u32,
) {
    let path = build_rounded_path(x, y, w, h, radius);
    if path.is_null() {
        return;
    }
    unsafe {
        let mut brush: *mut core::ffi::c_void = core::ptr::null_mut();
        if GdipCreateSolidFill(color_argb, &mut brush as *mut _ as *mut _) == 0 && !brush.is_null()
        {
            GdipFillPath(gfx, brush as *mut GpBrush, path);
            GdipDeleteBrush(brush as *mut GpBrush);
        }
        GdipDeletePath(path);
    }
}

fn stroke_rounded_rect(
    gfx: *mut GpGraphics,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    color_argb: u32,
) {
    let path = build_rounded_path(x, y, w, h, radius);
    if path.is_null() {
        return;
    }
    unsafe {
        let mut pen: *mut GpPen = core::ptr::null_mut();
        if GdipCreatePen1(color_argb, 1.0, UnitPixel, &mut pen) == 0 && !pen.is_null() {
            GdipDrawPath(gfx, pen, path);
            GdipDeletePen(pen);
        }
        GdipDeletePath(path);
    }
}

fn fill_solid_rect(gfx: *mut GpGraphics, x: i32, y: i32, w: i32, h: i32, color_argb: u32) {
    unsafe {
        let mut brush: *mut core::ffi::c_void = core::ptr::null_mut();
        if GdipCreateSolidFill(color_argb, &mut brush as *mut _ as *mut _) == 0 && !brush.is_null()
        {
            GdipFillRectangleI(gfx, brush as *mut GpBrush, x, y, w, h);
            GdipDeleteBrush(brush as *mut GpBrush);
        }
    }
}

fn stroke_rect_gdi(hdc: HDC, left: i32, top: i32, right: i32, bottom: i32, color: COLORREF) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, color);
        let old = SelectObject(hdc, pen as _);
        MoveToEx(hdc, left, top, core::ptr::null_mut());
        LineTo(hdc, right, top);
        LineTo(hdc, right, bottom);
        LineTo(hdc, left, bottom);
        LineTo(hdc, left, top);
        SelectObject(hdc, old);
        DeleteObject(pen as _);
    }
}

fn create_ui_font(height_px: i32, weight: i32, underline: bool) -> HFONT {
    let face = to_wide("Segoe UI");
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            weight,
            0,
            if underline { 1 } else { 0 },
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

const OUTLINE_OFFSETS: &[(i32, i32)] = &[
    (-1, 0),
    (1, 0),
    (0, -1),
    (0, 1),
    (-1, -1),
    (1, -1),
    (-1, 1),
    (1, 1),
    (0, 2),
    (1, 2),
];

fn draw_shadowed_centered_line(hdc: HDC, text: &str, rc: &mut RECT, fg: COLORREF) {
    let wide = to_wide(text);
    unsafe {
        SetTextColor(hdc, rgb(8, 9, 12));
        for &(dx, dy) in OUTLINE_OFFSETS {
            let mut shadow = RECT {
                left: rc.left + dx,
                top: rc.top + dy,
                right: rc.right + dx,
                bottom: rc.bottom + dy,
            };
            DrawTextW(
                hdc,
                wide.as_ptr(),
                -1,
                &mut shadow,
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

fn draw_shadowed_left_line(hdc: HDC, text: &str, rc: &mut RECT, fg: COLORREF) {
    let wide = to_wide(text);
    unsafe {
        SetTextColor(hdc, rgb(8, 9, 12));
        for &(dx, dy) in OUTLINE_OFFSETS {
            let mut shadow = RECT {
                left: rc.left + dx,
                top: rc.top + dy,
                right: rc.right + dx,
                bottom: rc.bottom + dy,
            };
            DrawTextW(
                hdc,
                wide.as_ptr(),
                -1,
                &mut shadow,
                DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        SetTextColor(hdc, fg);
        DrawTextW(
            hdc,
            wide.as_ptr(),
            -1,
            rc,
            DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
}

fn hit_test_interactive(st: &AboutWindowState, pt: POINT) -> HoverTarget {
    match st.view {
        ViewMode::About => {
            if pt_in_rect(&st.rect_dev_link, pt) {
                HoverTarget::DevLink
            } else if pt_in_rect(&st.rect_notices_btn, pt) {
                HoverTarget::NoticesButton
            } else if pt_in_rect(&st.rect_close_btn, pt) {
                HoverTarget::CloseButton
            } else {
                HoverTarget::None
            }
        }
        ViewMode::Notices => {
            if pt_in_rect(&st.rect_back_btn, pt) {
                HoverTarget::BackButton
            } else if pt_in_rect(&st.rect_close_btn, pt) {
                HoverTarget::CloseButton
            } else {
                HoverTarget::None
            }
        }
    }
}

fn open_url_in_default_browser(url: &str) {
    // Delegate via explorer.exe first so opening HTTPS links from an elevated tray daemon
    // always activates inside the user's non-elevated default browser session.
    if std::process::Command::new("explorer.exe")
        .arg(url)
        .spawn()
        .is_ok()
    {
        return;
    }
    let verb = to_wide("open");
    let target = to_wide(url);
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

const fn empty_rect() -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    }
}

const fn pt_in_rect(rc: &RECT, pt: POINT) -> bool {
    pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom
}

const fn point_from_lparam(lparam: LPARAM) -> POINT {
    let x = (lparam & 0xFFFF) as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
    POINT { x, y }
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
