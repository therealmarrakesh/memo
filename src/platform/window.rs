use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::marker::PhantomData;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use crate::geom::{ClientRect, PointPx, RectPx, clamp_dpi, dpi_scale};
use crate::input::{
    CaptionBtn, CursorKind, ImeAction, ImeComposition, Key, Modifiers, MouseButton, NcHit,
    PointerButtons, PointerZone,
};
use crate::platform::core::{
    AppIdentity, AppInstance, PlatformError, PlatformResult, WM_APP_VSYNC, WindowHandle,
};
use crate::platform::ime::{self, ImeCompFlags};
use crate::platform::os::{
    MonitorInfo, flush_escape_key_latch, from_vk, is_primary_mouse_button_down,
    monitor_info_at_point, pointer_buttons_from_wparam, read_modifiers,
    should_refresh_on_setting_change, take_escape_key_latch,
};
use crate::platform::win32::{
    BOOL, ClientToScreen, CreateCaret, CreateWindowExW, DWMSBT_TABBEDWINDOW, DWMWA_CLOAK,
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE,
    DefWindowProcW, DestroyCaret, DestroyWindow, DispatchMessageW, DragAcceptFiles, DragFinish,
    DragQueryFileW, DwmExtendFrameIntoClientArea, EnableWindow, EnumWindows, Error as Win32Error,
    GUI_INMOVESIZE, GUITHREADINFO, GWL_EXSTYLE, GWLP_USERDATA, GetActiveWindow, GetCapture,
    GetClientRect, GetCurrentThreadId, GetCursorPos, GetDpiForWindow, GetFocus, GetGUIThreadInfo,
    GetKeyState, GetMessagePos, GetMessageTime, GetMessageW, GetSystemMetrics,
    GetSystemMetricsForDpi, GetWindowLongPtrW, GetWindowLongW, GetWindowPlacement, GetWindowRect,
    HBRUSH, HCURSOR, HDROP, HICON, HINSTANCE, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION,
    HTCLIENT, HTCLOSE, HTLEFT, HTMAXBUTTON, HTMINBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    HTTRANSPARENT, HWND, IDC_ARROW, IDC_IBEAM, IMAGE_ICON, IMECHARPOSITION, IMR_QUERYCHARPOSITION,
    IsIconic, IsWindow, IsWindowEnabled, IsWindowVisible, IsZoomed, KillTimer, LPARAM,
    LR_DEFAULTSIZE, LR_SHARED, LRESULT, LoadCursorW, LoadImageW, MA_NOACTIVATE, MARGINS,
    MINMAXINFO, MSG, NCCALCSIZE_PARAMS, PCWSTR, POINT, PostMessageW, PostQuitMessage, RECT,
    RegisterClassExW, ReleaseCapture, SC_MAXIMIZE, SC_MINIMIZE, SC_MOVE, SC_RESTORE,
    SIZE_MINIMIZED, SM_CXFRAME, SM_CXPADDEDBORDER, SM_CXSMICON, SM_CYFRAME, SM_CYSMICON,
    SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_FRAMECHANGED,
    SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, ScreenToClient,
    SetCapture, SetCaretPos, SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW,
    SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowWindow, ShutdownBlockReasonCreate,
    ShutdownBlockReasonDestroy, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
    TranslateMessage, UnregisterClassW, VIRTUAL_KEY, VK_PACKET, VK_SHIFT, VK_SPACE, ValidateRect,
    WINDOWPLACEMENT, WM_ACTIVATE, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_DESTROY,
    WM_DESTROYCLIPBOARD, WM_DPICHANGED, WM_DROPFILES, WM_DWMCOLORIZATIONCOLORCHANGED,
    WM_ENDSESSION, WM_ENTERMENULOOP, WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITMENULOOP,
    WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_REQUEST,
    WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEHWHEEL, WM_MOUSELEAVE, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_MOVE, WM_MOVING, WM_NCCALCSIZE, WM_NCCREATE, WM_NCDESTROY, WM_NCHITTEST,
    WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
    WM_PAINT, WM_QUERYENDSESSION, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS,
    WM_SETTINGCHANGE, WM_SIZE, WM_SYSCHAR, WM_SYSCOLORCHANGE, WM_SYSCOMMAND, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_THEMECHANGED, WM_TIMER, WNDCLASSEXW, WPARAM, WPF_RESTORETOMAXIMIZED,
    WS_EX_APPWINDOW, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    WS_SYSMENU, WS_THICKFRAME, WindowFromPoint, dwm_get_attr, dwm_set_attr, wide_nul,
};

const USERDATA_NONE: isize = 0;
const USERDATA_LIVE: isize = 1;
const USERDATA_DYING: isize = 2;

#[inline]
fn to_win_point(pt: PointPx) -> POINT {
    POINT { x: pt.x, y: pt.y }
}

#[inline]
fn from_win_point(pt: POINT) -> PointPx {
    PointPx::new(pt.x, pt.y)
}

#[inline]
fn from_win_rect(r: RECT) -> RectPx {
    RectPx::new(r.left, r.top, r.right, r.bottom)
}

#[derive(Clone, Copy)]
struct CursorSet {
    arrow: HCURSOR,
    ibeam: HCURSOR,
}

impl CursorSet {
    fn set(&self, kind: CursorKind) {
        let cursor = match kind {
            CursorKind::Arrow => self.arrow,
            CursorKind::IBeam => self.ibeam,
        };
        // SAFETY: Setting a shared stock cursor handle loaded at startup.
        unsafe {
            SetCursor(Some(cursor));
        }
    }
}

pub(crate) fn set_cursor(kind: CursorKind) {
    if let Some(hooks) = APP_HOOKS.get() {
        hooks.cursors.set(kind);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorReply {
    PassToDefault,
    KeepCurrent,
    Set(CursorKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventOutcome {
    Handled,
    PassToDefault,
    DefaultThenFlush { probe_pointer: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BorderHit {
    Left,
    Right,
    Top,
    TopLeft,
    TopRight,
    Bottom,
    BottomLeft,
    BottomRight,
}

impl BorderHit {
    const fn to_ht(self) -> u32 {
        match self {
            Self::Left => HTLEFT,
            Self::Right => HTRIGHT,
            Self::Top => HTTOP,
            Self::TopLeft => HTTOPLEFT,
            Self::TopRight => HTTOPRIGHT,
            Self::Bottom => HTBOTTOM,
            Self::BottomLeft => HTBOTTOMLEFT,
            Self::BottomRight => HTBOTTOMRIGHT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NcHitResult {
    Border(BorderHit),
    Interior(NcHit),
}

impl NcHitResult {
    const fn to_ht(self) -> u32 {
        match self {
            Self::Border(b) => b.to_ht(),
            Self::Interior(NcHit::Caption) => HTCAPTION,
            Self::Interior(NcHit::Button(CaptionBtn::Minimize)) => HTMINBUTTON,
            Self::Interior(NcHit::Button(CaptionBtn::Maximize)) => HTMAXBUTTON,
            Self::Interior(NcHit::Button(CaptionBtn::Close)) => HTCLOSE,
            Self::Interior(NcHit::Client) => HTCLIENT,
        }
    }
}

const fn pointer_zone_from_ht(ht: u32) -> PointerZone {
    match ht {
        HTCAPTION => PointerZone::Caption,
        HTMINBUTTON => PointerZone::Button(CaptionBtn::Minimize),
        HTMAXBUTTON => PointerZone::Button(CaptionBtn::Maximize),
        HTCLOSE => PointerZone::Button(CaptionBtn::Close),
        _ => PointerZone::Other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptionAction {
    Minimize,
    Maximize,
    Restore,
    Close,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum WindowSizeEvent {
    Minimized {
        restores_max: bool,
    },
    Active {
        width_px: u32,
        height_px: u32,
        dpi: u32,
        maximized: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SysCommandKind {
    MoveByMouse,
    MoveOther,
    Other,
}

pub(crate) enum WindowEvent {
    SizeMove(SizeMoveEvent),
    Focus(FocusEvent),
    Input(InputEvent),
    Lifecycle(LifecycleEvent),
}

pub(crate) enum SizeMoveEvent {
    Moving {
        cursor_px: Option<PointPx>,
    },
    Moved {
        cursor_px: Option<PointPx>,
    },
    Size(WindowSizeEvent),
    DpiChanged {
        dpi: u32,
        suggested_rect: Option<RectPx>,
    },
    EnterSizeMove {
        cursor_px: Option<PointPx>,
    },
    EnterMenuLoop,
    ExitSizeMove {
        cursor_px: PointPx,
        escape_cancelled: bool,
        primary_down: bool,
    },
    ExitMenuLoop,
}

pub(crate) enum FocusEvent {
    Activate { active: bool },
    SetFocus,
    KillFocus,
}

pub(crate) enum InputEvent {
    KeyDown {
        key: Key,
        sys: bool,
        is_repeat: bool,
        modifiers: Modifiers,
    },
    KeyUp {
        key: Key,
    },
    Char(char),
    ImeStartComposition,
    ImeComposition(ImeComposition),
    ImeEndComposition,
    MouseWheel {
        horizontal: bool,
        delta: f32,
        client_px: PointPx,
        modifiers: Modifiers,
    },
    PointerMove {
        zone: PointerZone,
        client_px: Option<PointPx>,
        screen_px: PointPx,
        buttons: Option<PointerButtons>,
        moved: bool,
    },
    PointerDown {
        zone: PointerZone,
        button: MouseButton,
        client_px: Option<PointPx>,
        msg_time_ms: u32,
        shift: bool,
    },
    PointerUp {
        zone: PointerZone,
        button: MouseButton,
        client_px: Option<PointPx>,
    },
    CaptureChanged,
    PointerLeave,
}

pub(crate) enum LifecycleEvent {
    SysCommand(SysCommandKind),
    Timer { id: usize },
    Vsync,
    DropFiles(Vec<PathBuf>),
    EndSession { ending: bool },
    ThemeOrMetricsChanged,
    Close,
    Destroy,
}

#[derive(Clone, Copy)]
pub(crate) struct WindowCallbacks {
    pub min_track_size_dip: fn(WindowHandle) -> (f32, f32),
    pub nc_hit_test: fn(WindowHandle, PointPx) -> NcHitResult,
    // Returns client-space (anchor_px, line_height_px); trampoline converts to screen space.
    pub ime_char_position: fn(WindowHandle, usize) -> Option<(PointPx, u32)>,
    pub set_cursor: fn(WindowHandle, bool, Option<PointPx>) -> CursorReply,
    pub can_end_session: fn() -> bool,
    pub on_event: fn(WindowHandle, WindowEvent) -> EventOutcome,
    pub around_defproc: fn(bool, &mut dyn FnMut()),
    pub is_panicked: fn() -> bool,
}

#[derive(Clone, Copy)]
struct AppHooks {
    window_class: &'static str,
    cursors: CursorSet,
    callbacks: WindowCallbacks,
}

#[derive(Clone, Copy, Default)]
struct PointerState {
    last_screen_px: Option<PointPx>,
    last_hwnd: Option<WindowHandle>,
}

#[derive(Clone, Copy)]
struct WindowAdapter {
    hwnd: WindowHandle,
    tracking_client: bool,
    tracking_nc: bool,
    surrogate_high: Option<u16>,
    ime_echo_guard: bool,
}

thread_local! {
    static APP_HOOKS: Cell<Option<AppHooks>> = const { Cell::new(None) };
    // Leaf-only borrows: never hold a WIN_ADAPTERS borrow across any Win32 call or callback.
    static WIN_ADAPTERS: RefCell<Vec<WindowAdapter>> = const { RefCell::new(Vec::new()) };
    static LAST_POINTER: Cell<PointerState> = const {
        Cell::new(PointerState {
            last_screen_px: None,
            last_hwnd: None,
        })
    };
}

fn adapter_insert(hwnd: WindowHandle) {
    WIN_ADAPTERS.with(|list| {
        let mut v = list.borrow_mut();
        if !v.iter().any(|a| a.hwnd == hwnd) {
            v.push(WindowAdapter {
                hwnd,
                tracking_client: false,
                tracking_nc: false,
                surrogate_high: None,
                ime_echo_guard: false,
            });
        }
    });
}

fn adapter_remove(hwnd: WindowHandle) {
    WIN_ADAPTERS.with(|list| {
        list.borrow_mut().retain(|a| a.hwnd != hwnd);
    });
}

fn adapter_exists(hwnd: WindowHandle) -> bool {
    WIN_ADAPTERS.with(|list| list.borrow().iter().any(|a| a.hwnd == hwnd))
}

fn adapter_get(hwnd: WindowHandle) -> Option<WindowAdapter> {
    WIN_ADAPTERS.with(|list| list.borrow().iter().copied().find(|a| a.hwnd == hwnd))
}

fn adapter_update<R>(hwnd: WindowHandle, f: impl FnOnce(&mut WindowAdapter) -> R) -> Option<R> {
    WIN_ADAPTERS.with(|list| {
        list.borrow_mut()
            .iter_mut()
            .find(|a| a.hwnd == hwnd)
            .map(f)
    })
}

impl WindowAdapter {
    fn clear_tracking(hwnd: WindowHandle, clear_surrogate: bool) {
        let _ = adapter_update(hwnd, |a| {
            a.tracking_client = false;
            a.tracking_nc = false;
            if clear_surrogate {
                a.surrogate_high = None;
            }
        });
    }

    fn clear_surrogate(hwnd: WindowHandle) {
        let _ = adapter_update(hwnd, |a| a.surrogate_high = None);
    }

    fn clear_ime_echo_guard(hwnd: WindowHandle) {
        let _ = adapter_update(hwnd, |a| a.ime_echo_guard = false);
    }

    fn reset_ime_and_surrogate(hwnd: WindowHandle) {
        let _ = adapter_update(hwnd, |a| {
            a.surrogate_high = None;
            a.ime_echo_guard = false;
        });
    }

    fn decode_wm_char(hwnd: WindowHandle, unit: u16) -> Option<char> {
        adapter_update(hwnd, |a| {
            a.ime_echo_guard = false;
            if unit < 0x20 || unit == 0x7F {
                a.surrogate_high = None;
                None
            } else if (0xD800..=0xDBFF).contains(&unit) {
                a.surrogate_high = Some(unit);
                None
            } else if (0xDC00..=0xDFFF).contains(&unit) {
                a.surrogate_high
                    .take()
                    .and_then(|hi| char::decode_utf16([hi, unit]).next()?.ok())
            } else {
                a.surrogate_high = None;
                char::from_u32(u32::from(unit))
            }
        })
        .flatten()
    }

    fn note_pointer_move(hwnd: WindowHandle, client_px: Option<PointPx>) -> bool {
        let moved = observe_pointer(hwnd, message_screen_pos());
        match client_px {
            Some(pt) => ensure_client_mouse_tracked_if_inside(hwnd, pt),
            None => hwnd.ensure_mouse_tracked(true),
        }
        moved
    }

    fn check_ime_composition_guarded(hwnd: WindowHandle) -> bool {
        adapter_update(hwnd, |a| {
            a.surrogate_high = None;
            a.ime_echo_guard
        })
        .unwrap_or(false)
    }

    fn is_ime_echo_guarded(hwnd: WindowHandle) -> bool {
        adapter_get(hwnd).is_some_and(|a| a.ime_echo_guard)
    }
}

fn observe_pointer(hwnd: WindowHandle, screen_px: PointPx) -> bool {
    let prev = LAST_POINTER.get();
    let moved = prev.last_screen_px != Some(screen_px);
    LAST_POINTER.set(PointerState {
        last_screen_px: Some(screen_px),
        last_hwnd: Some(hwnd),
    });
    moved
}

fn record_pointer(hwnd: WindowHandle, screen_px: PointPx) {
    LAST_POINTER.set(PointerState {
        last_screen_px: Some(screen_px),
        last_hwnd: Some(hwnd),
    });
}

fn clear_pointer_if_owner(hwnd: WindowHandle) {
    let prev = LAST_POINTER.get();
    if prev.last_hwnd == Some(hwnd) {
        LAST_POINTER.set(PointerState::default());
    }
}

pub(crate) fn reseed_pointer() {
    let (screen_px, hit_hwnd) = match cursor_pos_and_window() {
        Some((pt, h)) => (Some(pt), h),
        None => (None, None),
    };
    let owner = hit_hwnd.filter(|&h| adapter_exists(h));
    LAST_POINTER.set(PointerState {
        last_screen_px: screen_px,
        last_hwnd: screen_px.and(owner),
    });
}

fn ensure_client_mouse_tracked_if_inside(hwnd: WindowHandle, client_px: PointPx) {
    if adapter_get(hwnd).is_none_or(|a| a.tracking_client) {
        return;
    }
    let mut cr = RECT::default();
    // SAFETY: Non-mutating client bounds query on live HWND before arming TrackMouseEvent.
    let inside = unsafe {
        GetClientRect(hwnd.to_hwnd(), &mut cr).is_ok()
            && client_px.x >= 0
            && client_px.y >= 0
            && client_px.x < cr.right
            && client_px.y < cr.bottom
    };
    if inside {
        hwnd.ensure_mouse_tracked(false);
    }
}

pub(crate) struct AppClasses {
    hinstance: HINSTANCE,
    class_w: Vec<u16>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl AppClasses {
    pub(crate) fn register(
        inst: AppInstance,
        identity: AppIdentity,
        callbacks: WindowCallbacks,
    ) -> PlatformResult<Self> {
        if APP_HOOKS.get().is_some() {
            return Err(PlatformError::message("window class already registered"));
        }
        let hinstance = inst.raw();
        let class_w = wide_nul(identity.window_class);
        // SAFETY: Load shared stock cursors and embedded icon resources.
        let (arrow_cursor, ibeam_cursor, app_icon, app_icon_sm) = unsafe {
            let arrow = LoadCursorW(None, IDC_ARROW)?;
            let ibeam = LoadCursorW(None, IDC_IBEAM)?;
            let (icon, icon_sm) = if identity.icon_resource_id != 0 {
                // SAFETY: Integer resource ID with LR_SHARED; shared handles must not be destroyed.
                let icon_id = PCWSTR::from_raw(std::ptr::without_provenance(usize::from(
                    identity.icon_resource_id,
                )));
                let icon = LoadImageW(
                    Some(hinstance),
                    icon_id,
                    IMAGE_ICON,
                    0,
                    0,
                    LR_DEFAULTSIZE | LR_SHARED,
                )
                .ok()
                .map(|h| HICON(h.0))
                .unwrap_or_default();
                let icon_sm = LoadImageW(
                    Some(hinstance),
                    icon_id,
                    IMAGE_ICON,
                    GetSystemMetrics(SM_CXSMICON),
                    GetSystemMetrics(SM_CYSMICON),
                    LR_SHARED,
                )
                .ok()
                .map(|h| HICON(h.0))
                .unwrap_or_default();
                (icon, icon_sm)
            } else {
                (HICON::default(), HICON::default())
            };
            (arrow, ibeam, icon, icon_sm)
        };

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            // Omit CS_DBLCLKS so double/triple-click tracking is handled manually.
            style: 0,
            lpfnWndProc: Some(main_wndproc_trampoline),
            hInstance: hinstance,
            hIcon: app_icon,
            hIconSm: app_icon_sm,
            hCursor: arrow_cursor,
            hbrBackground: HBRUSH::default(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };

        // SAFETY: `wc` is initialized with valid cbSize, WndProc, hInstance, and NUL-terminated class name.
        if unsafe { RegisterClassExW(&wc) } == 0 {
            return Err(Win32Error::from_thread().into());
        }

        APP_HOOKS.set(Some(AppHooks {
            window_class: identity.window_class,
            cursors: CursorSet {
                arrow: arrow_cursor,
                ibeam: ibeam_cursor,
            },
            callbacks,
        }));
        LAST_POINTER.set(PointerState {
            last_screen_px: cursor_pos(),
            last_hwnd: None,
        });

        Ok(Self {
            hinstance,
            class_w,
            _not_send_sync: PhantomData,
        })
    }
}

impl Drop for AppClasses {
    fn drop(&mut self) {
        // SAFETY: Caller ensures all HWNDs using this class are destroyed before dropping AppClasses.
        unsafe {
            let _ = UnregisterClassW(PCWSTR(self.class_w.as_ptr()), Some(self.hinstance));
        }
        APP_HOOKS.set(None);
        WIN_ADAPTERS.with(|list| list.borrow_mut().clear());
        LAST_POINTER.set(PointerState::default());
    }
}

pub(crate) fn run_message_loop(should_translate_keydown: fn(Option<WindowHandle>) -> bool) {
    let mut msg = MSG::default();
    // SAFETY: Standard blocking Win32 message pump; exits cleanly on WM_QUIT (0) or error (-1).
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        let translate =
            msg.message != WM_KEYDOWN || should_translate_keydown(WindowHandle::from_hwnd(msg.hwnd));
        unsafe {
            if translate {
                let _ = TranslateMessage(&msg);
            }
            DispatchMessageW(&msg);
        }
    }
}

fn message_screen_pos() -> PointPx {
    // SAFETY: Reads the screen coordinates captured when the current message was queued.
    let raw = unsafe { GetMessagePos() };
    PointPx::new((raw & 0xFFFF) as i16 as i32, ((raw >> 16) & 0xFFFF) as i16 as i32)
}

fn unpack_point(lparam: LPARAM) -> PointPx {
    PointPx::new(
        (lparam.0 & 0xFFFF) as i16 as i32,
        ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
    )
}

fn handle_nc_calc_size(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: Non-zero lparam on WM_NCCALCSIZE with wparam != 0 points to NCCALCSIZE_PARAMS.
    // Access via raw pointer so no `&mut` aliases DefWindowProcW's mutation of the same struct.
    unsafe {
        let params = lparam.0 as *mut NCCALCSIZE_PARAMS;
        let orig_top = (*params).rgrc[0].top;
        let _ = DefWindowProcW(hwnd, msg, wparam, lparam);
        let top_inset = if IsZoomed(hwnd).as_bool() {
            frame_border_px(clamp_dpi(GetDpiForWindow(hwnd))).1
        } else {
            0
        };
        (*params).rgrc[0].top = orig_top + top_inset;
    }
    LRESULT(0)
}

fn handle_get_min_max_info(wh: WindowHandle, lparam: LPARAM, cb: &WindowCallbacks) -> LRESULT {
    if lparam.0 != 0 {
        let (min_w_dip, min_h_dip) = (cb.min_track_size_dip)(wh);
        let dpi = wh.dpi();
        let scale = dpi_scale(dpi);
        let (bx, by) = frame_border_px(dpi);
        // SAFETY: Non-zero lparam on WM_GETMINMAXINFO points to OS-provided MINMAXINFO.
        unsafe {
            let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
            mmi.ptMinTrackSize.x = (min_w_dip * scale).ceil() as i32 + 2 * bx;
            mmi.ptMinTrackSize.y = (min_h_dip * scale).ceil() as i32 + by;
        }
    }
    LRESULT(0)
}

fn handle_ime_query_char_pos(
    wh: WindowHandle,
    wparam: WPARAM,
    lparam: LPARAM,
    cb: &WindowCallbacks,
) -> Option<LRESULT> {
    if wparam.0 as u32 != IMR_QUERYCHARPOSITION || lparam.0 == 0 {
        return None;
    }
    // SAFETY: Non-zero lparam for IMR_QUERYCHARPOSITION points to IMECHARPOSITION.
    let char_pos = unsafe { (*(lparam.0 as *const IMECHARPOSITION)).dwCharPos as usize };
    let (client_pt, line_h_px) = (cb.ime_char_position)(wh, char_pos)?;
    let screen_pt = wh.client_to_screen(client_pt).unwrap_or(client_pt);
    // SAFETY: Non-zero lparam for IMR_QUERYCHARPOSITION points to mutable IMECHARPOSITION.
    unsafe {
        let icp = &mut *(lparam.0 as *mut IMECHARPOSITION);
        icp.pt = to_win_point(screen_pt);
        icp.cLineHeight = line_h_px;
    }
    Some(LRESULT(1))
}

fn handle_mouse_leave(wh: WindowHandle, non_client: bool) -> Option<WindowEvent> {
    let hwnd = wh.to_hwnd();
    let both_clear = adapter_update(wh, |a| {
        if non_client {
            a.tracking_nc = false;
        } else {
            a.tracking_client = false;
        }
        !a.tracking_client && !a.tracking_nc
    })
    .unwrap_or(false);
    // SAFETY: Non-mutating capture check on UI thread.
    if !both_clear || unsafe { GetCapture() == hwnd } || !cursor_outside_window(wh) {
        return None;
    }
    // Re-check after WindowFromPoint in case synchronous WM_NCHITTEST/moves re-armed tracking.
    let still_clear = adapter_get(wh).is_some_and(|a| !a.tracking_client && !a.tracking_nc);
    // SAFETY: Non-mutating capture check on UI thread.
    if !still_clear || unsafe { GetCapture() == hwnd } {
        return None;
    }
    clear_pointer_if_owner(wh);
    Some(WindowEvent::Input(InputEvent::PointerLeave))
}

fn read_dropped_files(wparam: WPARAM) -> Vec<PathBuf> {
    let hdrop = HDROP(std::ptr::without_provenance_mut(wparam.0));
    let mut paths = Vec::new();
    // SAFETY: Always pair WM_DROPFILES with DragFinish regardless of dialog/closing state.
    unsafe {
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None) as usize;
            if len > 0 {
                let mut buf = vec![0u16; len + 1];
                let copied = DragQueryFileW(hdrop, i, Some(&mut buf)) as usize;
                if copied > 0 {
                    paths.push(PathBuf::from(OsString::from_wide(&buf[..copied])));
                }
            }
        }
        DragFinish(hdrop);
    }
    paths
}

unsafe extern "system" fn main_wndproc_trampoline(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Fallback forwarding for default Win32 message handling.
    let call_def = || unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };

    if msg == WM_NCCREATE {
        if let Some(wh) = WindowHandle::from_hwnd(hwnd) {
            adapter_insert(wh);
        }
        // SAFETY: Mark HWND live in GWLP_USERDATA before any subsequent messages arrive.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, USERDATA_LIVE);
        }
        let res = call_def();
        if res.0 == 0 {
            if let Some(wh) = WindowHandle::from_hwnd(hwnd) {
                adapter_remove(wh);
            }
            // SAFETY: Roll back live sentinel if WM_NCCREATE fails.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, USERDATA_NONE);
            }
        }
        return res;
    }
    if msg == WM_NCDESTROY {
        if let Some(wh) = WindowHandle::from_hwnd(hwnd) {
            adapter_remove(wh);
            clear_pointer_if_owner(wh);
        }
        // SAFETY: Clear sentinel so any trailing messages become safe no-ops.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, USERDATA_NONE);
        }
        return call_def();
    }

    let Some(hooks) = APP_HOOKS.get() else {
        return call_def();
    };
    let cb = hooks.callbacks;
    // SAFETY: Checking GWLP_USERDATA sentinel guards against pre-create (0), dying (2), and post-destroy (0) messages.
    let userdata = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if userdata == USERDATA_NONE || (cb.is_panicked)() {
        return call_def();
    }
    if userdata == USERDATA_DYING {
        return match msg {
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            _ => call_def(),
        };
    }

    let Some(wh) = WindowHandle::from_hwnd(hwnd) else {
        return call_def();
    };

    let event = match msg {
        WM_NCCALCSIZE => {
            return if wparam.0 == 0 || lparam.0 == 0 {
                call_def()
            } else {
                handle_nc_calc_size(hwnd, msg, wparam, lparam)
            };
        }

        WM_GETMINMAXINFO => return handle_get_min_max_info(wh, lparam, &cb),

        WM_NCHITTEST => return LRESULT((cb.nc_hit_test)(wh, unpack_point(lparam)).to_ht() as isize),

        WM_SETCURSOR => {
            let in_client = (lparam.0 & 0xFFFF) as u32 == HTCLIENT;
            let client_px =
                in_client.then(|| wh.screen_to_client(cursor_pos().unwrap_or_default()).0);
            return match (cb.set_cursor)(wh, in_client, client_px) {
                CursorReply::PassToDefault => call_def(),
                CursorReply::KeepCurrent => LRESULT(1),
                CursorReply::Set(kind) => {
                    hooks.cursors.set(kind);
                    LRESULT(1)
                }
            };
        }

        WM_IME_REQUEST => {
            return handle_ime_query_char_pos(wh, wparam, lparam, &cb).unwrap_or_else(call_def);
        }

        WM_QUERYENDSESSION => return LRESULT(isize::from((cb.can_end_session)())),

        WM_SYSCHAR => {
            return if (wparam.0 & 0xFFFF) as u16 == VK_SPACE.0 {
                call_def()
            } else {
                LRESULT(0)
            };
        }

        WM_ERASEBKGND => return LRESULT(1),

        WM_DESTROYCLIPBOARD => return LRESULT(0),

        WM_PAINT => {
            // SAFETY: DirectComposition owns pixels; validate to clear Win32 GDI dirty region.
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            return LRESULT(0);
        }

        WM_MOVING => WindowEvent::SizeMove(SizeMoveEvent::Moving {
            cursor_px: cursor_pos(),
        }),

        WM_MOVE => WindowEvent::SizeMove(SizeMoveEvent::Moved {
            cursor_px: cursor_pos(),
        }),

        WM_SIZE => {
            let ev = if wparam.0 as u32 == SIZE_MINIMIZED {
                WindowSizeEvent::Minimized {
                    restores_max: wh.is_maximized_or_restores_maximized(),
                }
            } else {
                let width_px = (lparam.0 & 0xFFFF) as u32;
                let height_px = ((lparam.0 >> 16) & 0xFFFF) as u32;
                let (dpi, maximized) = if width_px > 0 && height_px > 0 {
                    // SAFETY: Query DPI and zoomed state on live HWND.
                    unsafe { (clamp_dpi(GetDpiForWindow(hwnd)), IsZoomed(hwnd).as_bool()) }
                } else {
                    (96, false)
                };
                WindowSizeEvent::Active {
                    width_px,
                    height_px,
                    dpi,
                    maximized,
                }
            };
            WindowEvent::SizeMove(SizeMoveEvent::Size(ev))
        }

        WM_DPICHANGED => {
            let dpi = clamp_dpi((wparam.0 & 0xFFFF) as u32);
            let suggested_rect = (lparam.0 != 0).then(|| {
                // SAFETY: lparam points to the OS-suggested RECT for the new monitor DPI.
                from_win_rect(unsafe { *(lparam.0 as *const RECT) })
            });
            WindowEvent::SizeMove(SizeMoveEvent::DpiChanged {
                dpi,
                suggested_rect,
            })
        }

        WM_ENTERSIZEMOVE => {
            WindowAdapter::clear_tracking(wh, true);
            flush_escape_key_latch();
            WindowEvent::SizeMove(SizeMoveEvent::EnterSizeMove {
                cursor_px: cursor_pos(),
            })
        }

        WM_ENTERMENULOOP => {
            WindowAdapter::clear_tracking(wh, true);
            WindowEvent::SizeMove(SizeMoveEvent::EnterMenuLoop)
        }

        WM_EXITSIZEMOVE => {
            WindowAdapter::clear_tracking(wh, false);
            reseed_pointer();
            WindowEvent::SizeMove(SizeMoveEvent::ExitSizeMove {
                cursor_px: cursor_pos().unwrap_or_default(),
                escape_cancelled: take_escape_key_latch(),
                primary_down: is_primary_mouse_button_down(),
            })
        }

        WM_EXITMENULOOP => {
            WindowAdapter::clear_tracking(wh, false);
            reseed_pointer();
            WindowEvent::SizeMove(SizeMoveEvent::ExitMenuLoop)
        }

        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0 && ((wparam.0 >> 16) & 0xFFFF) == 0;
            if active {
                reseed_pointer();
            } else {
                // Clear before on_event so Deactivate -> finalize_active_ime can re-arm before DefWindowProcW.
                WindowAdapter::reset_ime_and_surrogate(wh);
            }
            WindowEvent::Focus(FocusEvent::Activate { active })
        }

        WM_SETFOCUS => WindowEvent::Focus(FocusEvent::SetFocus),

        WM_KILLFOCUS => {
            WindowAdapter::clear_surrogate(wh);
            WindowEvent::Focus(FocusEvent::KillFocus)
        }

        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = VIRTUAL_KEY((wparam.0 & 0xFFFF) as u16);
            if vk == VK_PACKET {
                // Preserve surrogate_high across the two KEYEVENTF_UNICODE packets of a non-BMP char.
                WindowAdapter::clear_ime_echo_guard(wh);
                return LRESULT(0);
            }
            WindowAdapter::reset_ime_and_surrogate(wh);
            WindowEvent::Input(InputEvent::KeyDown {
                key: from_vk(vk),
                sys: msg == WM_SYSKEYDOWN,
                is_repeat: (lparam.0 & (1 << 30)) != 0,
                modifiers: read_modifiers(),
            })
        }

        WM_KEYUP | WM_SYSKEYUP => {
            let vk = VIRTUAL_KEY((wparam.0 & 0xFFFF) as u16);
            if vk == VK_PACKET {
                return LRESULT(0);
            }
            WindowEvent::Input(InputEvent::KeyUp { key: from_vk(vk) })
        }

        WM_CHAR => {
            let Some(ch) = WindowAdapter::decode_wm_char(wh, (wparam.0 & 0xFFFF) as u16) else {
                return LRESULT(0);
            };
            WindowEvent::Input(InputEvent::Char(ch))
        }

        WM_IME_STARTCOMPOSITION => {
            WindowAdapter::reset_ime_and_surrogate(wh);
            WindowEvent::Input(InputEvent::ImeStartComposition)
        }

        WM_IME_COMPOSITION => {
            if WindowAdapter::check_ime_composition_guarded(wh) {
                return LRESULT(0);
            }
            let Some(comp) = ime::read_composition(wh, ImeCompFlags::from_lparam(lparam.0)) else {
                return LRESULT(0);
            };
            WindowEvent::Input(InputEvent::ImeComposition(comp))
        }

        WM_IME_ENDCOMPOSITION => {
            if WindowAdapter::is_ime_echo_guarded(wh) {
                return call_def();
            }
            WindowEvent::Input(InputEvent::ImeEndComposition)
        }

        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            if delta == 0.0 {
                return LRESULT(0);
            }
            let (client_px, _) = wh.screen_to_client(unpack_point(lparam));
            WindowEvent::Input(InputEvent::MouseWheel {
                horizontal: msg == WM_MOUSEHWHEEL,
                delta,
                client_px,
                modifiers: read_modifiers(),
            })
        }

        WM_NCMOUSEMOVE => {
            let screen_px = unpack_point(lparam);
            let moved = WindowAdapter::note_pointer_move(wh, None);
            let (pt, ok) = wh.screen_to_client(screen_px);
            WindowEvent::Input(InputEvent::PointerMove {
                zone: pointer_zone_from_ht(wparam.0 as u32),
                client_px: ok.then_some(pt),
                screen_px,
                buttons: None,
                moved,
            })
        }

        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => {
            WindowAdapter::clear_surrogate(wh);
            record_pointer(wh, message_screen_pos());
            let (pt, ok) = wh.screen_to_client(unpack_point(lparam));
            WindowEvent::Input(InputEvent::PointerDown {
                zone: pointer_zone_from_ht(wparam.0 as u32),
                button: MouseButton::Left,
                client_px: ok.then_some(pt),
                msg_time_ms: 0,
                shift: false,
            })
        }

        WM_NCLBUTTONUP => {
            WindowAdapter::clear_surrogate(wh);
            record_pointer(wh, message_screen_pos());
            let (pt, ok) = wh.screen_to_client(unpack_point(lparam));
            WindowEvent::Input(InputEvent::PointerUp {
                zone: pointer_zone_from_ht(wparam.0 as u32),
                button: MouseButton::Left,
                client_px: ok.then_some(pt),
            })
        }

        WM_MOUSEMOVE => {
            let client_px = unpack_point(lparam);
            let moved = WindowAdapter::note_pointer_move(wh, Some(client_px));
            let screen_px = wh.client_to_screen(client_px).unwrap_or(client_px);
            WindowEvent::Input(InputEvent::PointerMove {
                zone: PointerZone::Client,
                client_px: Some(client_px),
                screen_px,
                buttons: Some(pointer_buttons_from_wparam(wparam.0)),
                moved,
            })
        }

        WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN => {
            WindowAdapter::clear_surrogate(wh);
            record_pointer(wh, message_screen_pos());
            let button = match msg {
                WM_LBUTTONDOWN => MouseButton::Left,
                WM_MBUTTONDOWN => MouseButton::Middle,
                _ => MouseButton::Right,
            };
            let client_px = unpack_point(lparam);
            let (msg_time_ms, shift) = if button == MouseButton::Left {
                // SAFETY: Reading current message timestamp and Shift state on UI thread.
                unsafe {
                    (
                        GetMessageTime() as u32,
                        (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0,
                    )
                }
            } else {
                (0, false)
            };
            WindowEvent::Input(InputEvent::PointerDown {
                zone: PointerZone::Client,
                button,
                client_px: Some(client_px),
                msg_time_ms,
                shift,
            })
        }

        WM_LBUTTONUP | WM_MBUTTONUP | WM_RBUTTONUP => {
            WindowAdapter::clear_surrogate(wh);
            record_pointer(wh, message_screen_pos());
            let button = match msg {
                WM_LBUTTONUP => MouseButton::Left,
                WM_MBUTTONUP => MouseButton::Middle,
                _ => MouseButton::Right,
            };
            WindowEvent::Input(InputEvent::PointerUp {
                zone: PointerZone::Client,
                button,
                client_px: Some(unpack_point(lparam)),
            })
        }

        WM_CAPTURECHANGED => WindowEvent::Input(InputEvent::CaptureChanged),

        WM_MOUSELEAVE | WM_NCMOUSELEAVE => {
            let Some(ev) = handle_mouse_leave(wh, msg == WM_NCMOUSELEAVE) else {
                return LRESULT(0);
            };
            ev
        }

        WM_SYSCOMMAND => {
            let kind = if wparam.0 == (SC_MOVE as usize) | 0x0002 {
                SysCommandKind::MoveByMouse
            } else if ((wparam.0 & 0xFFF0) as u32) == SC_MOVE {
                SysCommandKind::MoveOther
            } else {
                SysCommandKind::Other
            };
            WindowEvent::Lifecycle(LifecycleEvent::SysCommand(kind))
        }

        WM_TIMER => WindowEvent::Lifecycle(LifecycleEvent::Timer { id: wparam.0 }),

        WM_APP_VSYNC => WindowEvent::Lifecycle(LifecycleEvent::Vsync),

        WM_DROPFILES => WindowEvent::Lifecycle(LifecycleEvent::DropFiles(read_dropped_files(wparam))),

        WM_ENDSESSION => WindowEvent::Lifecycle(LifecycleEvent::EndSession {
            ending: wparam.0 != 0,
        }),

        WM_THEMECHANGED | WM_DWMCOLORIZATIONCOLORCHANGED | WM_SYSCOLORCHANGE | WM_SETTINGCHANGE => {
            if msg != WM_SETTINGCHANGE || should_refresh_on_setting_change(wparam, lparam) {
                WindowEvent::Lifecycle(LifecycleEvent::ThemeOrMetricsChanged)
            } else {
                return call_def();
            }
        }

        WM_CLOSE => WindowEvent::Lifecycle(LifecycleEvent::Close),

        WM_DESTROY => WindowEvent::Lifecycle(LifecycleEvent::Destroy),

        _ => return call_def(),
    };

    let guard_live = matches!(msg, WM_EXITSIZEMOVE | WM_EXITMENULOOP);
    match (cb.on_event)(wh, event) {
        EventOutcome::Handled => LRESULT(0),
        EventOutcome::PassToDefault => {
            // SAFETY: Modal loop exit may have destroyed this HWND before unwinding.
            if guard_live && !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                LRESULT(0)
            } else {
                call_def()
            }
        }
        EventOutcome::DefaultThenFlush { probe_pointer } => {
            let mut res = LRESULT(0);
            (cb.around_defproc)(probe_pointer, &mut || {
                res = call_def();
            });
            res
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum WindowShow {
    Normal,
    NoActivate,
    Maximized,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WindowPosFlags {
    pub no_activate: bool,
    pub frame_changed: bool,
    pub no_size: bool,
}

// Sends WM_NCCREATE/WM_NCCALCSIZE/WM_GETMINMAXINFO synchronously.
pub(crate) fn create_main_window(
    inst: AppInstance,
    title: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> PlatformResult<WindowHandle> {
    let class_name = APP_HOOKS
        .get()
        .ok_or_else(|| PlatformError::message("window class not registered"))?
        .window_class;
    let class_w = wide_nul(class_name);
    let title_w = wide_nul(title);
    // SAFETY: Creates our top-level frameless-top window, applies initial WM_NCCALCSIZE, and enables file drops.
    let hwnd = unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_SYSMENU | WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(inst.raw()),
            None,
        )?;
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        DragAcceptFiles(hwnd, true);
        hwnd
    };
    Ok(WindowHandle::from_hwnd(hwnd).expect("non-null HWND from CreateWindowExW"))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowMetrics {
    pub dpi: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub maximized: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BorderHitInfo {
    pub border: Option<BorderHit>,
    pub client_pt: PointPx,
    pub client_ok: bool,
    pub client_rect: RectPx,
    pub dpi: u32,
}

fn arm_track_mouse(hwnd: WindowHandle, non_client: bool) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: if non_client {
            TME_LEAVE | TME_NONCLIENT
        } else {
            TME_LEAVE
        },
        hwndTrack: hwnd.to_hwnd(),
        dwHoverTime: 0,
    };
    // SAFETY: `tme` is initialized with `cbSize` matching `TRACKMOUSEEVENT` and valid `hwnd`.
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

fn get_window_placement(hwnd: HWND) -> Option<WINDOWPLACEMENT> {
    let mut wp = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: Valid HWND and length-initialized WINDOWPLACEMENT struct.
    unsafe { GetWindowPlacement(hwnd, &mut wp) }
        .is_ok()
        .then_some(wp)
}

fn workspace_offset_at(pt: PointPx) -> (MonitorInfo, i32, i32) {
    let mon = monitor_info_at_point(pt);
    (
        mon,
        mon.work.left - mon.monitor.left,
        mon.work.top - mon.monitor.top,
    )
}

fn set_dwm_bool(hwnd: WindowHandle, attr: DWMWINDOWATTRIBUTE, value: bool) {
    // SAFETY: Valid HWND and BOOL payload for boolean DWM attributes.
    unsafe {
        let _ = dwm_set_attr(hwnd.to_hwnd(), attr, &BOOL::from(value));
    }
}

impl WindowHandle {
    // Persistent echo guard is armed only for Complete (never Cancel, which may fire when idle).
    pub(crate) fn arm_ime_echo_guard(self) {
        let _ = adapter_update(self, |a| a.ime_echo_guard = true);
    }

    pub(crate) fn notify_ime(self, action: ImeAction) {
        if action == ImeAction::Complete {
            self.arm_ime_echo_guard();
        }
        ime::notify(self, action);
    }

    pub(crate) fn ensure_mouse_tracked(self, non_client: bool) {
        let need_arm = adapter_update(self, |a| {
            let slot = if non_client {
                &mut a.tracking_nc
            } else {
                &mut a.tracking_client
            };
            if *slot {
                false
            } else {
                *slot = true;
                true
            }
        })
        .unwrap_or(false);
        if need_arm {
            arm_track_mouse(self, non_client);
        }
    }

    // Sends WM_DESTROY/WM_NCDESTROY synchronously.
    pub(crate) fn destroy(self) {
        // SAFETY: Standard Win32 DestroyWindow on a live window handle.
        unsafe {
            let _ = DestroyWindow(self.to_hwnd());
        }
    }

    pub(crate) fn show(self, cmd: WindowShow) {
        let sw = match cmd {
            WindowShow::Normal => SW_SHOWNORMAL,
            WindowShow::NoActivate => SW_SHOWNOACTIVATE,
            WindowShow::Maximized => SW_SHOWMAXIMIZED,
        };
        // SAFETY: Standard Win32 ShowWindow on a live window handle.
        unsafe {
            let _ = ShowWindow(self.to_hwnd(), sw);
        }
    }

    pub(crate) fn set_pos_rect(self, x: i32, y: i32, w: i32, h: i32, flags: WindowPosFlags) {
        let mut swp = SWP_NOZORDER;
        if flags.no_activate {
            swp |= SWP_NOACTIVATE;
        }
        if flags.frame_changed {
            swp |= SWP_FRAMECHANGED;
        }
        if flags.no_size {
            swp |= SWP_NOSIZE;
        }
        // SAFETY: Standard Win32 SetWindowPos on a live window handle.
        unsafe {
            let _ = SetWindowPos(self.to_hwnd(), None, x, y, w, h, swp);
        }
    }

    pub(crate) fn set_title(self, title: &str) {
        let wide = wide_nul(title);
        // SAFETY: Standard Win32 SetWindowTextW with NUL-terminated UTF-16 buffer.
        unsafe {
            let _ = SetWindowTextW(self.to_hwnd(), PCWSTR(wide.as_ptr()));
        }
    }

    pub(crate) fn set_enabled(self, enabled: bool) {
        // SAFETY: Standard Win32 EnableWindow on a live window handle.
        unsafe {
            let _ = EnableWindow(self.to_hwnd(), enabled);
        }
    }

    pub(crate) fn bring_to_front(self) {
        let raw = self.to_hwnd();
        // SAFETY: Restore iconic window and bring to foreground.
        unsafe {
            if IsIconic(raw).as_bool() {
                let _ = ShowWindow(raw, SW_RESTORE);
            }
            let _ = SetForegroundWindow(raw);
        }
    }

    pub(crate) fn restore_if_iconic_and_disable(self) {
        let raw = self.to_hwnd();
        // SAFETY: Restore minimized owner and disable before spawning STA Shell dialog.
        unsafe {
            if IsIconic(raw).as_bool() {
                let _ = ShowWindow(raw, SW_RESTORE);
            }
            let _ = EnableWindow(raw, false);
        }
    }

    pub(crate) fn set_foreground(self) {
        // SAFETY: Standard Win32 SetForegroundWindow on a live window handle.
        unsafe {
            let _ = SetForegroundWindow(self.to_hwnd());
        }
    }

    pub(crate) fn mark_dying_and_hide(self) {
        clear_pointer_if_owner(self);
        self.set_dwm_transitions_disabled(true);
        self.set_dwm_cloaked(true);
        let raw = self.to_hwnd();
        // SAFETY: Mark dying sentinel (HTTRANSPARENT) and clear WS_VISIBLE without destroying HWND yet.
        unsafe {
            SetWindowLongPtrW(raw, GWLP_USERDATA, USERDATA_DYING);
            let _ = SetWindowPos(
                raw,
                None,
                0,
                0,
                0,
                0,
                SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
        }
    }

    pub(crate) fn is_visible(self) -> bool {
        // SAFETY: Non-mutating visibility probe.
        unsafe { IsWindowVisible(self.to_hwnd()).as_bool() }
    }

    pub(crate) fn is_iconic(self) -> bool {
        // SAFETY: Non-mutating iconic state probe.
        unsafe { IsIconic(self.to_hwnd()).as_bool() }
    }

    pub(crate) fn is_live_non_iconic(self) -> bool {
        let raw = self.to_hwnd();
        // SAFETY: Non-mutating handle validity and iconic probes.
        unsafe { IsWindow(Some(raw)).as_bool() && !IsIconic(raw).as_bool() }
    }

    pub(crate) fn client_origin_if_live(self) -> Option<PointPx> {
        let raw = self.to_hwnd();
        // SAFETY: Query validity and client (0, 0) in screen space.
        unsafe {
            if !IsWindow(Some(raw)).as_bool() || IsIconic(raw).as_bool() {
                return None;
            }
            let mut pt = POINT { x: 0, y: 0 };
            ClientToScreen(raw, &mut pt)
                .as_bool()
                .then_some(from_win_point(pt))
        }
    }

    pub(crate) fn dpi(self) -> u32 {
        // SAFETY: Standard Win32 DPI query on a live HWND.
        clamp_dpi(unsafe { GetDpiForWindow(self.to_hwnd()) })
    }

    pub(crate) fn client_metrics(self) -> WindowMetrics {
        let raw = self.to_hwnd();
        let mut cr = RECT::default();
        // SAFETY: Query client rect, DPI, and zoomed state on a live HWND.
        let (dpi, maximized) = unsafe {
            let _ = GetClientRect(raw, &mut cr);
            (clamp_dpi(GetDpiForWindow(raw)), IsZoomed(raw).as_bool())
        };
        WindowMetrics {
            dpi,
            width_px: (cr.right - cr.left).max(0) as u32,
            height_px: (cr.bottom - cr.top).max(0) as u32,
            maximized,
        }
    }

    pub(crate) fn set_capture(self) {
        // SAFETY: Atomic capture acquisition or cross-window handoff.
        unsafe {
            SetCapture(self.to_hwnd());
        }
    }

    pub(crate) fn release_capture_if_owner(self) {
        // SAFETY: Release capture only if this window still owns OS capture.
        unsafe {
            if GetCapture() == self.to_hwnd() {
                let _ = ReleaseCapture();
            }
        }
    }

    pub(crate) fn post_caption_action(self, action: CaptionAction) {
        let (msg, wp) = match action {
            CaptionAction::Minimize => (WM_SYSCOMMAND, SC_MINIMIZE as usize),
            CaptionAction::Maximize => (WM_SYSCOMMAND, SC_MAXIMIZE as usize),
            CaptionAction::Restore => (WM_SYSCOMMAND, SC_RESTORE as usize),
            CaptionAction::Close => (WM_CLOSE, 0),
        };
        // SAFETY: Posting standard WM_SYSCOMMAND / WM_CLOSE asynchronously avoids synchronous reentrancy.
        unsafe {
            let _ = PostMessageW(Some(self.to_hwnd()), msg, WPARAM(wp), LPARAM(0));
        }
    }

    pub(crate) fn is_maximized_or_restores_maximized(self) -> bool {
        let raw = self.to_hwnd();
        // SAFETY: Query IsIconic/IsZoomed on a live HWND.
        if !unsafe { IsIconic(raw).as_bool() } {
            return unsafe { IsZoomed(raw).as_bool() };
        }
        get_window_placement(raw).is_some_and(|wp| (wp.flags & WPF_RESTORETOMAXIMIZED) != 0)
    }

    pub(crate) fn arm_timer(self, id: usize, ms: u32) {
        let clamped = ms.clamp(10, i32::MAX as u32);
        // SAFETY: Standard Win32 timer bounded to USER_TIMER_MINIMUM..=USER_TIMER_MAXIMUM.
        unsafe {
            SetTimer(Some(self.to_hwnd()), id, clamped, None);
        }
    }

    pub(crate) fn kill_timer(self, id: usize) {
        // SAFETY: Standard Win32 timer cancellation on a valid HWND.
        unsafe {
            let _ = KillTimer(Some(self.to_hwnd()), id);
        }
    }

    pub(crate) fn set_shutdown_block_reason(self, reason: Option<&str>) {
        let raw = self.to_hwnd();
        // SAFETY: Standard Vista+ ShutdownBlockReason lifecycle on a live HWND.
        unsafe {
            if let Some(msg) = reason {
                let wide = wide_nul(msg);
                let _ = ShutdownBlockReasonCreate(raw, PCWSTR(wide.as_ptr()));
            } else {
                let _ = ShutdownBlockReasonDestroy(raw);
            }
        }
    }

    pub(crate) fn set_dwm_dark_mode(self, is_dark: bool) {
        set_dwm_bool(self, DWMWA_USE_IMMERSIVE_DARK_MODE, is_dark);
    }

    pub(crate) fn set_dwm_cloaked(self, cloaked: bool) {
        set_dwm_bool(self, DWMWA_CLOAK, cloaked);
    }

    pub(crate) fn set_dwm_transitions_disabled(self, disabled: bool) {
        set_dwm_bool(self, DWMWA_TRANSITIONS_FORCEDISABLED, disabled);
    }

    pub(crate) fn apply_dwm_chrome(self, is_dark: bool) {
        let raw = self.to_hwnd();
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        // SAFETY: Valid HWND and correctly sized DWM attribute payloads.
        unsafe {
            let _ = DwmExtendFrameIntoClientArea(raw, &margins);
            let _ = dwm_set_attr(raw, DWMWA_SYSTEMBACKDROP_TYPE, &DWMSBT_TABBEDWINDOW);
        }
        self.set_dwm_dark_mode(is_dark);
    }

    pub(crate) fn place_client_rect_dip(
        self,
        client_w_dip: f32,
        client_h_dip: f32,
        expected_dpi: u32,
        first_flags: WindowPosFlags,
        origin_for_dpi: impl Fn(u32) -> (f32, f32),
    ) {
        let (cx, cy) = origin_for_dpi(expected_dpi);
        let (ox, oy, ow, oh) = client_to_outer_rect(
            cx,
            cy,
            client_w_dip,
            client_h_dip,
            expected_dpi,
            frame_border_px(expected_dpi),
        );
        self.set_pos_rect(ox, oy, ow, oh, first_flags);
        let actual_dpi = self.dpi();
        if actual_dpi != expected_dpi {
            let (cx2, cy2) = origin_for_dpi(actual_dpi);
            let (ox2, oy2, ow2, oh2) = client_to_outer_rect(
                cx2,
                cy2,
                client_w_dip,
                client_h_dip,
                actual_dpi,
                frame_border_px(actual_dpi),
            );
            self.set_pos_rect(
                ox2,
                oy2,
                ow2,
                oh2,
                WindowPosFlags {
                    no_activate: first_flags.no_activate,
                    frame_changed: true,
                    no_size: false,
                },
            );
        }
    }

    fn set_normal_placement(self, ox: i32, oy: i32, ow: i32, oh: i32) {
        let raw = self.to_hwnd();
        let (_, off_x, off_y) = workspace_offset_at(PointPx::new(ox + ow / 2, oy + oh / 2));
        let mut wp = get_window_placement(raw).unwrap_or(WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        });
        wp.length = size_of::<WINDOWPLACEMENT>() as u32;
        wp.flags = 0;
        wp.showCmd = SW_SHOWNORMAL.0 as u32;
        // Screen -> workspace coordinates: subtract (off_x, off_y).
        wp.rcNormalPosition = RECT {
            left: ox - off_x,
            top: oy - off_y,
            right: ox - off_x + ow,
            bottom: oy - off_y + oh,
        };
        // SAFETY: Clear stale flags and set rcNormalPosition with target-center workspace offset.
        unsafe {
            let _ = SetWindowPlacement(raw, &wp);
        }
    }

    pub(crate) fn clear_maximized_placement(self, ox: i32, oy: i32, ow: i32, oh: i32) {
        // SAFETY: Clear WS_MAXIMIZE via SetWindowPlacement only when zoomed.
        if unsafe { IsZoomed(self.to_hwnd()).as_bool() } {
            self.set_normal_placement(ox, oy, ow, oh);
        }
    }

    pub(crate) fn restore_maximized_to_client_rect(
        self,
        client_x: f32,
        client_y: f32,
        client_w_dip: f32,
        client_h_dip: f32,
        cursor_screen: PointPx,
    ) {
        let raw = self.to_hwnd();
        let dpi = monitor_info_at_point(cursor_screen).dpi;
        let border = frame_border_px(dpi);
        let (ox, oy, ow, oh) =
            client_to_outer_rect(client_x, client_y, client_w_dip, client_h_dip, dpi, border);
        self.set_normal_placement(ox, oy, ow, oh);
        // SAFETY: Only apply follow-up SetWindowPos when SetWindowPlacement landed on a different rect (e.g., cross-DPI).
        unsafe {
            let mut wr = RECT::default();
            let matches = GetWindowRect(raw, &mut wr).is_ok()
                && wr.left == ox
                && wr.top == oy
                && (wr.right - wr.left) == ow
                && (wr.bottom - wr.top) == oh;
            if !matches {
                let _ = SetWindowPos(raw, None, ox, oy, ow, oh, SWP_NOZORDER | SWP_FRAMECHANGED);
            }
        }
    }

    pub(crate) fn restored_client_rect(self) -> Option<ClientRect> {
        let raw = self.to_hwnd();
        // WINDOWPLACEMENT::rcNormalPosition is in workspace coords offset by rcWork - rcMonitor.
        let rc = get_window_placement(raw)?.rcNormalPosition;
        let probe = PointPx::new(
            rc.left + (rc.right - rc.left) / 2,
            rc.top + (rc.bottom - rc.top) / 2,
        );
        let (mon, off_x, off_y) = workspace_offset_at(probe);
        // SAFETY: Query zoomed state and DPI on a live HWND.
        let dpi = unsafe {
            if IsZoomed(raw).as_bool() {
                mon.dpi
            } else {
                clamp_dpi(GetDpiForWindow(raw))
            }
        };
        let (bx, by) = frame_border_px(dpi);
        let scale = dpi_scale(dpi);
        // Workspace -> screen coordinates: add (off_x, off_y).
        Some(ClientRect {
            x_px: (rc.left + off_x + bx) as f32,
            y_px: (rc.top + off_y) as f32,
            w_dip: ((rc.right - rc.left - 2 * bx).max(1) as f32) / scale,
            h_dip: ((rc.bottom - rc.top - by).max(1) as f32) / scale,
            dpi,
        })
    }

    pub(crate) fn initiate_os_move(self) -> bool {
        if !is_primary_mouse_button_down() {
            return false;
        }
        let raw = self.to_hwnd();
        // SAFETY: SC_MOVE | HTCAPTION (0x0002) enters mouse-drag move rather than keyboard move.
        unsafe {
            let _ = SetForegroundWindow(raw);
            PostMessageW(
                Some(raw),
                WM_SYSCOMMAND,
                WPARAM((SC_MOVE as usize) | 0x0002),
                LPARAM(0),
            )
            .is_ok()
        }
    }

    pub(crate) fn cancel_os_move_if_active(self) -> bool {
        let raw = self.to_hwnd();
        // SAFETY: Verify hwnd actually owns the thread's modal move loop before posting WM_CANCELMODE.
        unsafe {
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(GetCurrentThreadId(), &mut gui).is_ok()
                && (gui.flags & GUI_INMOVESIZE) != 0
                && gui.hwndMoveSize == raw
            {
                return PostMessageW(Some(raw), WM_CANCELMODE, WPARAM(0), LPARAM(0)).is_ok();
            }
            false
        }
    }

    pub(crate) fn screen_to_client(self, pt: PointPx) -> (PointPx, bool) {
        let mut raw_pt = to_win_point(pt);
        // SAFETY: Pure coordinate conversion from screen space to client space.
        let ok = unsafe { ScreenToClient(self.to_hwnd(), &mut raw_pt).as_bool() };
        (from_win_point(raw_pt), ok)
    }

    pub(crate) fn client_to_screen(self, pt: PointPx) -> Option<PointPx> {
        let mut raw_pt = to_win_point(pt);
        // SAFETY: Pure coordinate conversion from client space to screen space.
        let ok = unsafe { ClientToScreen(self.to_hwnd(), &mut raw_pt).as_bool() };
        ok.then_some(from_win_point(raw_pt))
    }

    pub(crate) fn classify_border_hit(self, screen_px: PointPx) -> BorderHitInfo {
        let raw = self.to_hwnd();
        let mut pt = to_win_point(screen_px);
        let mut cr = RECT::default();
        // SAFETY: Valid HWND and output pointers.
        let (client_ok, dpi, zoomed) = unsafe {
            let ok = ScreenToClient(raw, &mut pt).as_bool();
            let _ = GetClientRect(raw, &mut cr);
            (
                ok,
                clamp_dpi(GetDpiForWindow(raw)),
                IsZoomed(raw).as_bool(),
            )
        };
        let client_pt = from_win_point(pt);
        let client_rect = from_win_rect(cr);
        let border = if client_ok && !zoomed {
            let (bx, by) = frame_border_px(dpi);
            let top_b = by.max(6);
            if client_pt.x < 0
                || client_pt.x >= client_rect.right
                || client_pt.y < top_b
                || client_pt.y >= client_rect.bottom
            {
                let col = usize::from(client_pt.x >= bx)
                    + usize::from(client_pt.x >= client_rect.right - bx);
                let row = usize::from(client_pt.y >= top_b)
                    + usize::from(client_pt.y >= client_rect.bottom - by);
                const MATRIX: [[Option<BorderHit>; 3]; 3] = [
                    [
                        Some(BorderHit::TopLeft),
                        Some(BorderHit::Top),
                        Some(BorderHit::TopRight),
                    ],
                    [Some(BorderHit::Left), None, Some(BorderHit::Right)],
                    [
                        Some(BorderHit::BottomLeft),
                        Some(BorderHit::Bottom),
                        Some(BorderHit::BottomRight),
                    ],
                ];
                MATRIX[row][col]
            } else {
                None
            }
        } else {
            None
        };
        BorderHitInfo {
            border,
            client_pt,
            client_ok,
            client_rect,
            dpi,
        }
    }
}

pub(crate) fn active_and_focused_windows() -> (Option<WindowHandle>, Option<WindowHandle>) {
    // SAFETY: Querying thread-local active/focus HWNDs.
    let (a, f) = unsafe { (GetActiveWindow(), GetFocus()) };
    (WindowHandle::from_hwnd(a), WindowHandle::from_hwnd(f))
}

pub(crate) fn post_quit_message(code: i32) {
    // SAFETY: Post WM_QUIT on the UI thread.
    unsafe {
        PostQuitMessage(code);
    }
}

pub(crate) fn frame_border_px(dpi: u32) -> (i32, i32) {
    let dpi = clamp_dpi(dpi);
    // SAFETY: Standard Win32 DPI-scaled system metric queries.
    unsafe {
        let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        let bx = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + pad;
        let by = GetSystemMetricsForDpi(SM_CYFRAME, dpi) + pad;
        (bx, by)
    }
}

// Win32 system caret is a per-thread singleton; track the owning handle so blur/close never destroys another window's caret.
#[derive(Default)]
pub(crate) struct SystemCaret {
    owner: Option<WindowHandle>,
    size: (i32, i32),
    pos: (i32, i32),
    _not_send_sync: PhantomData<*mut ()>,
}

impl SystemCaret {
    pub(crate) fn sync(&mut self, hwnd: WindowHandle, x: i32, y: i32, w: i32, h: i32) {
        let w = w.max(1);
        let h = h.max(1);
        let need_create = self.owner != Some(hwnd) || self.size != (w, h);
        if need_create {
            // SAFETY: CreateCaret without ShowCaret exposes caret geometry to Magnifier/IME without GDI drawing.
            if unsafe { CreateCaret(hwnd.to_hwnd(), None, w, h) }.is_ok() {
                self.owner = Some(hwnd);
                self.size = (w, h);
                self.pos = (i32::MIN, i32::MIN);
            } else {
                return;
            }
        }
        if self.pos != (x, y) {
            // SAFETY: SetCaretPos updates the thread's active caret position.
            let _ = unsafe { SetCaretPos(x, y) };
            self.pos = (x, y);
        }
    }

    pub(crate) fn destroy_if_owner(&mut self, hwnd: WindowHandle) {
        if self.owner == Some(hwnd) {
            // SAFETY: Only destroy when `hwnd` is the current caret owner.
            let _ = unsafe { DestroyCaret() };
            self.owner = None;
            self.size = (0, 0);
            self.pos = (0, 0);
        }
    }
}

// Top non-client chrome is absorbed into the client area; left, right, and bottom frames stay native.
pub(crate) fn client_to_outer_rect(
    client_x: f32,
    client_y: f32,
    client_w_dip: f32,
    client_h_dip: f32,
    dpi: u32,
    border: (i32, i32),
) -> (i32, i32, i32, i32) {
    let scale = dpi_scale(dpi);
    let (bx, by) = border;
    let x = client_x.round() as i32 - bx;
    let y = client_y.round() as i32;
    let w = (client_w_dip * scale).round().max(1.0) as i32 + 2 * bx;
    let h = (client_h_dip * scale).round().max(1.0) as i32 + by;
    (x, y, w, h)
}

pub(crate) fn cursor_pos() -> Option<PointPx> {
    let mut pt = POINT::default();
    // SAFETY: GetCursorPos writes the current screen-space cursor position into `pt`.
    unsafe { GetCursorPos(&mut pt) }
        .is_ok()
        .then_some(from_win_point(pt))
}

// WindowFromPoint sends WM_NCHITTEST synchronously.
pub(crate) fn cursor_pos_and_window() -> Option<(PointPx, Option<WindowHandle>)> {
    let mut pt = POINT::default();
    // SAFETY: Query global cursor position and owning HWND.
    unsafe {
        if GetCursorPos(&mut pt).is_ok() {
            let hit = WindowFromPoint(pt);
            Some((from_win_point(pt), WindowHandle::from_hwnd(hit)))
        } else {
            None
        }
    }
}

fn cursor_outside_window(hwnd: WindowHandle) -> bool {
    let mut pt = POINT::default();
    // SAFETY: Query global cursor position and owning HWND.
    unsafe {
        if GetCursorPos(&mut pt).is_err() {
            return true;
        }
        WindowFromPoint(pt) != hwnd.to_hwnd()
    }
}

pub(crate) fn find_topmost_dock_target(
    exclude: WindowHandle,
    pt: PointPx,
    candidates: &[(WindowHandle, RectPx)],
) -> Option<WindowHandle> {
    struct Ctx<'a> {
        pt: PointPx,
        exclude: HWND,
        candidates: &'a [(WindowHandle, RectPx)],
        result: Option<WindowHandle>,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to stack-owned `Ctx` alive for the synchronous EnumWindows call.
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx<'_>) };
        if hwnd == ctx.exclude {
            return BOOL(1);
        }

        // SAFETY: Standard Win32 / DWM window visibility and bounds queries on enumerated HWND.
        let rect = unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TRANSPARENT.0) != 0 {
                return BOOL(1);
            }
            if dwm_get_attr::<u32>(hwnd, DWMWA_CLOAKED).is_ok_and(|c| c != 0) {
                return BOOL(1);
            }
            let rect = match dwm_get_attr::<RECT>(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS) {
                Ok(r) => r,
                Err(_) => {
                    let mut r = RECT::default();
                    if GetWindowRect(hwnd, &mut r).is_err() {
                        return BOOL(1);
                    }
                    r
                }
            };
            from_win_rect(rect)
        };

        let in_exact = rect.contains(ctx.pt);

        if let Some(&(handle, dock_rect)) = ctx
            .candidates
            .iter()
            .find(|&&(h, _)| h.to_hwnd() == hwnd)
        {
            let in_dock = dock_rect.contains(ctx.pt);
            // SAFETY: Query enabled state of live candidate HWND.
            if in_dock && unsafe { IsWindowEnabled(hwnd).as_bool() } {
                ctx.result = Some(handle);
                return BOOL(0);
            }
            if in_exact {
                return BOOL(0);
            }
        } else if in_exact {
            // Foreign or ineligible window occludes any Memo windows behind it.
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut ctx = Ctx {
        pt,
        exclude: exclude.to_hwnd(),
        candidates,
        result: None,
    };
    // SAFETY: Synchronous top-to-bottom Z-order enumeration with valid stack Ctx pointer.
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.result
}

#[cfg(test)]
mod tests {
    use super::client_to_outer_rect;

    #[test]
    fn client_to_outer_rect_asymmetry() {
        let (x, y, w, h) = client_to_outer_rect(100.0, 50.0, 800.0, 600.0, 96, (8, 8));
        assert_eq!((x, y, w, h), (92, 50, 816, 608));

        let (x2, y2, w2, h2) = client_to_outer_rect(100.0, 50.0, 800.0, 600.0, 144, (11, 11));
        assert_eq!((x2, y2, w2, h2), (89, 50, 1222, 911));
    }
}
