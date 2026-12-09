use std::ffi::c_void;
use std::mem::size_of;

use crate::geom::{PointPx, RectPx, clamp_dpi};
use crate::input::{HighContrastRgba, Key, Modifiers, OsMetrics, OsThemeRgba, PointerButtons};
use crate::platform::win32::{
    BOOL, COLOR_BTNFACE, COLOR_BTNTEXT, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT,
    COLOR_HOTLIGHT, COLOR_WINDOW, COLOR_WINDOWFRAME, COLOR_WINDOWTEXT, DATE_SHORTDATE,
    ERROR_SUCCESS, GetAsyncKeyState, GetCaretBlinkTime, GetDateFormatEx, GetDoubleClickTime,
    GetDpiForMonitor, GetKeyState, GetMonitorInfoW, GetSysColor, GetSystemMetrics,
    GetTimeFormatEx, HCF_HIGHCONTRASTON, HIGHCONTRASTW, HKEY_CURRENT_USER, LPARAM,
    MDT_EFFECTIVE_DPI, MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, POINT, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RegGetValueW, SM_CXDOUBLECLK,
    SM_CYDOUBLECLK, SM_SWAPBUTTON, SPI_GETCARETTIMEOUT, SPI_GETCARETWIDTH,
    SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST, SPI_GETMENUSHOWDELAY, SPI_GETMOUSEHOVERTIME,
    SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_ACTION,
    SystemParametersInfoW, TIME_NOSECONDS, VIRTUAL_KEY, VK_0, VK_1, VK_9, VK_ADD, VK_APPS, VK_BACK,
    VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F3, VK_F4, VK_F5, VK_F10, VK_HOME,
    VK_INSERT, VK_LBUTTON, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT,
    VK_NUMPAD0, VK_NUMPAD1, VK_NUMPAD9, VK_OEM_4, VK_OEM_6, VK_OEM_MINUS, VK_OEM_PLUS, VK_PRIOR,
    VK_RBUTTON, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SPACE,
    VK_SUBTRACT, VK_TAB, VK_UP, WPARAM, w,
};

pub(super) fn from_vk(vk: VIRTUAL_KEY) -> Key {
    if (0x41..=0x5A).contains(&vk.0) {
        return Key::Letter((vk.0 as u8 as char).to_ascii_lowercase());
    }
    if vk == VK_0 || vk == VK_NUMPAD0 {
        return Key::Digit(0);
    }
    if (VK_1.0..=VK_9.0).contains(&vk.0) {
        return Key::Digit((vk.0 - VK_1.0 + 1) as u8);
    }
    if (VK_NUMPAD1.0..=VK_NUMPAD9.0).contains(&vk.0) {
        return Key::Digit((vk.0 - VK_NUMPAD1.0 + 1) as u8);
    }
    match vk {
        VK_ESCAPE => Key::Escape,
        VK_TAB => Key::Tab,
        VK_RETURN => Key::Enter,
        VK_SPACE => Key::Space,
        VK_BACK => Key::Backspace,
        VK_DELETE => Key::Delete,
        VK_INSERT => Key::Insert,
        VK_LEFT => Key::Left,
        VK_RIGHT => Key::Right,
        VK_UP => Key::Up,
        VK_DOWN => Key::Down,
        VK_HOME => Key::Home,
        VK_END => Key::End,
        VK_PRIOR => Key::PageUp,
        VK_NEXT => Key::PageDown,
        VK_F3 => Key::F3,
        VK_F4 => Key::F4,
        VK_F5 => Key::F5,
        VK_F10 => Key::F10,
        VK_APPS => Key::Apps,
        VK_OEM_PLUS | VK_ADD => Key::Plus,
        VK_OEM_MINUS | VK_SUBTRACT => Key::Minus,
        VK_OEM_4 => Key::BracketLeft,
        VK_OEM_6 => Key::BracketRight,
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => Key::Ctrl,
        VK_MENU | VK_LMENU | VK_RMENU => Key::Alt,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => Key::Shift,
        VK_LWIN | VK_RWIN => Key::Win,
        _ => Key::Other,
    }
}

pub(super) fn pointer_buttons_from_wparam(wparam: usize) -> PointerButtons {
    let flags = wparam as u32;
    PointerButtons {
        left: (flags & MK_LBUTTON.0) != 0,
        middle: (flags & MK_MBUTTON.0) != 0,
        right: (flags & MK_RBUTTON.0) != 0,
    }
}

pub(super) fn flush_escape_key_latch() {
    // SAFETY: Clear prior low-bit latch on WM_ENTERSIZEMOVE.
    unsafe {
        let _ = GetAsyncKeyState(VK_ESCAPE.0 as i32);
    }
}

pub(super) fn take_escape_key_latch() -> bool {
    // SAFETY: Sample both currently-held (0x8000) and tapped-since-flush (0x0001).
    unsafe { (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8001) != 0 }
}

// SAFETY: Caller must pair `action` with a `T` whose size and layout match what `SystemParametersInfoW` writes.
unsafe fn spi_get<T>(action: SYSTEM_PARAMETERS_INFO_ACTION, mut default: T) -> T {
    unsafe {
        let _ = SystemParametersInfoW(action, 0, Some((&mut default as *mut T).cast()), 0);
    }
    default
}

pub(crate) fn query_os_metrics() -> OsMetrics {
    // SAFETY: Standard Win32 system metric queries with matching `BOOL` / `u32` output types.
    let (
        reduce_motion,
        raw_blink,
        double_click_ms,
        double_click_dx,
        double_click_dy,
        raw_timeout,
        wheel_chars,
        caret_width_px,
        wheel_scroll_lines,
        hover_time_ms,
        menu_show_delay_ms,
    ) = unsafe {
        (
            !spi_get(SPI_GETCLIENTAREAANIMATION, BOOL(1)).as_bool(),
            GetCaretBlinkTime(),
            GetDoubleClickTime(),
            (GetSystemMetrics(SM_CXDOUBLECLK) / 2).max(2),
            (GetSystemMetrics(SM_CYDOUBLECLK) / 2).max(2),
            spi_get(SPI_GETCARETTIMEOUT, 5000u32),
            spi_get(SPI_GETWHEELSCROLLCHARS, 3u32),
            spi_get(SPI_GETCARETWIDTH, 1u32).clamp(1, 20),
            spi_get(SPI_GETWHEELSCROLLLINES, 3u32),
            spi_get(SPI_GETMOUSEHOVERTIME, 400u32).max(10),
            spi_get(SPI_GETMENUSHOWDELAY, 400u32),
        )
    };
    let caret_blink_ms = if raw_blink == 0 || raw_blink == u32::MAX {
        None
    } else {
        Some(raw_blink.max(10))
    };
    let caret_timeout_ms = if raw_timeout == 0 || raw_timeout == u32::MAX {
        None
    } else {
        Some(raw_timeout)
    };

    OsMetrics {
        reduce_motion,
        caret_blink_ms,
        caret_timeout_ms,
        caret_width_px,
        wheel_scroll_lines,
        wheel_scroll_chars: if wheel_chars == u32::MAX { 3 } else { wheel_chars },
        double_click_ms,
        double_click_dx,
        double_click_dy,
        hover_time_ms,
        menu_show_delay_ms,
    }
}

pub(crate) fn read_modifiers() -> Modifiers {
    // SAFETY: Querying thread-synchronized key state.
    unsafe {
        let down = |vk: VIRTUAL_KEY| (GetKeyState(vk.0 as i32) as u16 & 0x8000) != 0;
        let alt_gr = down(VK_RMENU) && down(VK_LCONTROL) && !down(VK_RCONTROL);
        Modifiers {
            ctrl: down(VK_CONTROL),
            shift: down(VK_SHIFT),
            alt: down(VK_MENU),
            alt_gr,
            win: down(VK_LWIN) || down(VK_RWIN),
        }
    }
}

pub(crate) fn format_time_date() -> String {
    let mut time_buf = [0u16; 128];
    let mut date_buf = [0u16; 128];
    // SAFETY: Caller-owned UTF-16 buffers with valid sizes; returned length includes trailing NUL.
    let (time_len, date_len) = unsafe {
        let t = GetTimeFormatEx(None, TIME_NOSECONDS, None, None, Some(&mut time_buf));
        let d = GetDateFormatEx(None, DATE_SHORTDATE, None, None, Some(&mut date_buf), None);
        (t.max(0) as usize, d.max(0) as usize)
    };
    let time_s = if time_len > 1 {
        String::from_utf16_lossy(&time_buf[..time_len - 1])
    } else {
        String::new()
    };
    let date_s = if date_len > 1 {
        String::from_utf16_lossy(&date_buf[..date_len - 1])
    } else {
        String::new()
    };
    match (time_s.is_empty(), date_s.is_empty()) {
        (false, false) => format!("{time_s} {date_s}"),
        (false, true) => time_s,
        (true, false) => date_s,
        (true, true) => String::new(),
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MonitorInfo {
    pub work: RectPx,
    pub monitor: RectPx,
    pub dpi: u32,
}

pub(crate) fn monitor_info_at_point(pt: PointPx) -> MonitorInfo {
    // SAFETY: Standard Win32 monitor/DPI queries with valid output buffers.
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: pt.x, y: pt.y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (work, monitor) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            (
                RectPx::new(
                    mi.rcWork.left,
                    mi.rcWork.top,
                    mi.rcWork.right,
                    mi.rcWork.bottom,
                ),
                RectPx::new(
                    mi.rcMonitor.left,
                    mi.rcMonitor.top,
                    mi.rcMonitor.right,
                    mi.rcMonitor.bottom,
                ),
            )
        } else {
            let r = RectPx::new(0, 0, 1280, 800);
            (r, r)
        };
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let dpi = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() {
            clamp_dpi(dpi_x)
        } else {
            96
        };
        MonitorInfo { work, monitor, dpi }
    }
}

pub(crate) fn is_primary_mouse_button_down() -> bool {
    // SAFETY: Read swapped-button metric and live primary mouse button key state.
    unsafe {
        let vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
            VK_RBUTTON
        } else {
            VK_LBUTTON
        };
        (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0
    }
}

const fn colorref_to_rgba(cr: u32, alpha: u8) -> u32 {
    let r = cr & 0xFF;
    let g = (cr >> 8) & 0xFF;
    let b = (cr >> 16) & 0xFF;
    (r << 24) | (g << 16) | (b << 8) | alpha as u32
}

pub(crate) fn query_os_theme_rgba() -> OsThemeRgba {
    let high_contrast = query_high_contrast_rgba();
    if high_contrast.is_some() {
        return OsThemeRgba {
            system_dark: false,
            accents: None,
            high_contrast,
        };
    }
    OsThemeRgba {
        system_dark: query_system_dark_mode(),
        accents: query_os_accent_rgba(),
        high_contrast: None,
    }
}

fn query_os_accent_rgba() -> Option<(u32, u32)> {
    let mut bytes = [0u8; 32];
    let mut size = bytes.len() as u32;
    // SAFETY: `bytes` is a valid writable 32-byte buffer for `AccentPalette`.
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Accent"),
            w!("AccentPalette"),
            RRF_RT_REG_BINARY,
            None,
            Some(bytes.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
    };
    if err == ERROR_SUCCESS && size >= 20 {
        let dark = (u32::from(bytes[4]) << 24)
            | (u32::from(bytes[5]) << 16)
            | (u32::from(bytes[6]) << 8)
            | 0xFF;
        let light = (u32::from(bytes[16]) << 24)
            | (u32::from(bytes[17]) << 16)
            | (u32::from(bytes[18]) << 8)
            | 0xFF;
        Some((light, dark))
    } else {
        None
    }
}

fn query_high_contrast_rgba() -> Option<HighContrastRgba> {
    let mut hc = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: `hc` is initialized with `cbSize` matching `HIGHCONTRASTW`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            Some(&mut hc as *mut _ as *mut c_void),
            0,
        )
    }
    .is_ok();
    if !ok || (hc.dwFlags & HCF_HIGHCONTRASTON) == 0 {
        return None;
    }

    // SAFETY: `GetSysColor` is safe to call with standard `COLOR_*` indices.
    unsafe {
        Some(HighContrastRgba {
            window: colorref_to_rgba(GetSysColor(COLOR_WINDOW), 0xFF),
            window_text: colorref_to_rgba(GetSysColor(COLOR_WINDOWTEXT), 0xFF),
            gray_text: colorref_to_rgba(GetSysColor(COLOR_GRAYTEXT), 0xFF),
            highlight: colorref_to_rgba(GetSysColor(COLOR_HIGHLIGHT), 0xFF),
            highlight_text: colorref_to_rgba(GetSysColor(COLOR_HIGHLIGHTTEXT), 0xFF),
            btn_face: colorref_to_rgba(GetSysColor(COLOR_BTNFACE), 0xFF),
            btn_text: colorref_to_rgba(GetSysColor(COLOR_BTNTEXT), 0xFF),
            window_frame: colorref_to_rgba(GetSysColor(COLOR_WINDOWFRAME), 0xFF),
            hotlight: colorref_to_rgba(GetSysColor(COLOR_HOTLIGHT), 0xFF),
        })
    }
}

fn query_system_dark_mode() -> bool {
    let mut value: u32 = 1;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: `value` is a valid writable `u32` buffer of length `size`.
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut _ as *mut c_void),
            Some(&mut size),
        )
    };
    err == ERROR_SUCCESS && value == 0
}

pub(super) fn should_refresh_on_setting_change(wparam: WPARAM, lparam: LPARAM) -> bool {
    if lparam.0 == 0 || wparam.0 != 0 {
        return true;
    }
    let ptr = lparam.0 as *const u16;
    let mut buf = [0u16; 64];
    let mut len = 0usize;
    // SAFETY: `WM_SETTINGCHANGE` passes a NUL-terminated UTF-16 string in `lparam` when non-null; `read_unaligned` avoids alignment UB.
    unsafe {
        while len < buf.len() {
            let u = std::ptr::read_unaligned(ptr.add(len));
            if u == 0 {
                break;
            }
            buf[len] = u;
            len += 1;
        }
    }
    let name = String::from_utf16_lossy(&buf[..len]);
    matches!(
        name.as_str(),
        "ImmersiveColorSet" | "WindowMetrics" | "HighContrast"
    )
}
