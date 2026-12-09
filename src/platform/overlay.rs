use std::cell::Cell;
use std::marker::PhantomData;
use std::mem::size_of;

use crate::geom::RectPx;
use crate::platform::core::{AppInstance, PlatformError, PlatformResult, WindowHandle};
use crate::platform::win32::{
    BOOL, CreateWindowExW, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_TRANSITIONS_FORCEDISABLED,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DefWindowProcW, Error as Win32Error, HBRUSH,
    HINSTANCE, HTTRANSPARENT, HWND, HWND_TOPMOST, LPARAM, LRESULT, LWA_ALPHA, MA_NOACTIVATE,
    PCWSTR, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetLayeredWindowAttributes,
    SetWindowPos, ShowWindow, UnregisterClassW, ValidateRect, WM_ERASEBKGND, WM_MOUSEACTIVATE,
    WM_NCHITTEST, WM_PAINT, WNDCLASSEXW, WPARAM, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    dwm_set_attr, w, wide_nul,
};

thread_local! {
    static OVERLAY_CLASS_NAME: Cell<Option<&'static str>> = const { Cell::new(None) };
}

pub(crate) struct OverlayClass {
    hinstance: HINSTANCE,
    class_w: Vec<u16>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl OverlayClass {
    pub(crate) fn register(inst: AppInstance, class_name: &'static str) -> PlatformResult<Self> {
        if OVERLAY_CLASS_NAME.get().is_some() {
            return Err(PlatformError::message("overlay class already registered"));
        }
        let hinstance = inst.raw();
        let class_w = wide_nul(class_name);
        let ovc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(overlay_wndproc),
            hInstance: hinstance,
            hbrBackground: HBRUSH::default(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `ovc` has valid cbSize, WndProc, hInstance, and NUL-terminated UTF-16 class name.
        if unsafe { RegisterClassExW(&ovc) } == 0 {
            return Err(Win32Error::from_thread().into());
        }
        OVERLAY_CLASS_NAME.set(Some(class_name));
        Ok(Self {
            hinstance,
            class_w,
            _not_send_sync: PhantomData,
        })
    }
}

impl Drop for OverlayClass {
    fn drop(&mut self) {
        // SAFETY: Caller ensures all overlay HWNDs are destroyed before dropping OverlayClass.
        unsafe {
            let _ = UnregisterClassW(PCWSTR(self.class_w.as_ptr()), Some(self.hinstance));
        }
        OVERLAY_CLASS_NAME.set(None);
    }
}

unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            // SAFETY: DirectComposition owns overlay pixels; validate to stop GDI paint cycles.
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: Forward unhandled messages to default Win32 window procedure.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

pub(crate) fn create_overlay_window(inst: AppInstance) -> PlatformResult<WindowHandle> {
    let class_name = OVERLAY_CLASS_NAME
        .get()
        .ok_or_else(|| PlatformError::message("overlay class not registered"))?;
    let class_w = wide_nul(class_name);
    let ex_style = WS_EX_NOACTIVATE
        | WS_EX_TOOLWINDOW
        | WS_EX_TOPMOST
        | WS_EX_TRANSPARENT
        | WS_EX_LAYERED
        | WS_EX_NOREDIRECTIONBITMAP;
    // SAFETY: Click-through unowned topmost popup HWND with layered alpha + DWM corner/border/transition overrides.
    let hwnd = unsafe {
        let h = CreateWindowExW(
            ex_style,
            PCWSTR(class_w.as_ptr()),
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(inst.raw()),
            None,
        )?;
        let _ = SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA);
        let _ = dwm_set_attr(h, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_DONOTROUND);
        let _ = dwm_set_attr(h, DWMWA_BORDER_COLOR, &DWMWA_COLOR_NONE);
        let _ = dwm_set_attr(h, DWMWA_TRANSITIONS_FORCEDISABLED, &BOOL(1));
        h
    };
    Ok(WindowHandle::from_hwnd(hwnd).expect("non-null HWND from CreateWindowExW"))
}

pub(crate) fn position_overlay(hwnd: WindowHandle, rect_px: RectPx, show: bool) {
    let w_px = rect_px.width().max(1);
    let h_px = rect_px.height().max(1);
    let flags = if show {
        SWP_NOACTIVATE | SWP_SHOWWINDOW
    } else {
        SWP_NOACTIVATE
    };
    // SAFETY: Surface is painted and DComp opacity committed before showing/moving the popup.
    unsafe {
        let _ = SetWindowPos(
            hwnd.to_hwnd(),
            Some(HWND_TOPMOST),
            rect_px.left,
            rect_px.top,
            w_px,
            h_px,
            flags,
        );
    }
}

pub(crate) fn hide_overlay(hwnd: WindowHandle) {
    // SAFETY: Valid process-global overlay HWND.
    unsafe {
        let _ = ShowWindow(hwnd.to_hwnd(), SW_HIDE);
    }
}
