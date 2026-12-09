use std::fmt;
use std::marker::PhantomData;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::{Arc, Mutex};

use crate::platform::win32::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, Error as Win32Error, GetModuleHandleW, HINSTANCE,
    HWND, LPARAM, MB_ICONERROR, MB_OK, MessageBoxW, PCWSTR, PostMessageW,
    SetProcessDpiAwarenessContext, WM_APP, WPARAM, wide_nul,
};

pub(super) const WM_APP_VSYNC: u32 = WM_APP;

const WM_APP_MAX: u32 = 0xBFFF;
const MAX_WAKE_TOKEN: u16 = (WM_APP_MAX - WM_APP) as u16;

#[derive(Clone, Copy)]
pub(crate) struct AppIdentity {
    pub window_class: &'static str,
    pub overlay_class: &'static str,
    pub icon_resource_id: u16,
}

#[derive(Debug)]
pub(crate) struct PlatformError(String);

impl PlatformError {
    pub(super) fn message(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PlatformError {}

impl From<Win32Error> for PlatformError {
    fn from(e: Win32Error) -> Self {
        Self(e.to_string())
    }
}

pub(crate) type PlatformResult<T> = std::result::Result<T, PlatformError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct WindowHandle(NonZeroUsize);

impl WindowHandle {
    #[inline]
    pub(crate) fn from_hwnd(hwnd: HWND) -> Option<Self> {
        NonZeroUsize::new(hwnd.0 as usize).map(Self)
    }

    #[inline]
    pub(crate) fn to_hwnd(self) -> HWND {
        HWND(std::ptr::without_provenance_mut(self.0.get()))
    }

    #[inline]
    pub(crate) fn raw(self) -> NonZeroU64 {
        NonZeroU64::new(self.0.get() as u64).expect("window handle is non-zero")
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AppInstance(HINSTANCE);

impl AppInstance {
    pub(crate) fn current() -> PlatformResult<Self> {
        // SAFETY: Querying the current module's HINSTANCE has no lifetime or ownership side effects.
        let hmodule = unsafe { GetModuleHandleW(None)? };
        Ok(Self(HINSTANCE(hmodule.0)))
    }

    #[inline]
    pub(super) fn raw(self) -> HINSTANCE {
        self.0
    }
}

pub(crate) struct ComGuard(PhantomData<*mut ()>);

impl ComGuard {
    pub(crate) fn init() -> PlatformResult<Self> {
        // SAFETY: STA COM initialization on the UI thread before GPU/DWrite/HWND creation.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self(PhantomData))
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with ComGuard::init on the same UI thread after all COM/HWND teardown.
        unsafe { CoUninitialize() };
    }
}

pub(crate) fn set_dpi_awareness() {
    // SAFETY: Enable Per-Monitor V2 DPI awareness even when running without an embedded manifest.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

pub(crate) fn show_error_dialog(title: &str, body: &str) {
    let title_w = wide_nul(title);
    let body_w = wide_nul(body);
    // SAFETY: Both UTF-16 buffers are NUL-terminated and live across the modal MessageBoxW call.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(body_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct WakeToken(u16);

impl WakeToken {
    pub(crate) const fn new(id: u16) -> Self {
        assert!(id <= MAX_WAKE_TOKEN, "WakeToken exceeds WM_APP..=0xBFFF");
        Self(id)
    }

    #[inline]
    pub(crate) const fn raw(self) -> u16 {
        self.0
    }

    #[inline]
    pub(super) const fn to_wm_msg(self) -> u32 {
        WM_APP + self.0 as u32
    }

    #[inline]
    pub(super) const fn from_wm_msg(msg: u32) -> Option<Self> {
        if msg >= WM_APP && msg <= WM_APP_MAX {
            Some(Self((msg - WM_APP) as u16))
        } else {
            None
        }
    }
}

// Mutex-gated wake handle so detached worker threads can never post to a destroyed/recycled HWND.
#[derive(Clone)]
pub(crate) struct UiWaker(Arc<Mutex<Option<WindowHandle>>>);

impl UiWaker {
    pub(super) fn new(hwnd: WindowHandle) -> Self {
        Self(Arc::new(Mutex::new(Some(hwnd))))
    }

    pub(crate) fn wake(&self, token: WakeToken) -> bool {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(handle) = *guard else {
            return false;
        };
        // SAFETY: Non-blocking PostMessageW held under the invalidation lock so `hwnd` cannot be destroyed concurrently.
        unsafe {
            PostMessageW(
                Some(handle.to_hwnd()),
                token.to_wm_msg(),
                WPARAM(0),
                LPARAM(0),
            )
        }
        .is_ok()
    }

    pub(crate) fn handle(&self, token: WakeToken) -> WakeHandle {
        WakeHandle {
            waker: self.clone(),
            token,
        }
    }

    pub(super) fn invalidate(&self) {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

#[derive(Clone)]
pub(crate) struct WakeHandle {
    waker: UiWaker,
    token: WakeToken,
}

impl WakeHandle {
    pub(crate) fn wake(&self) -> bool {
        self.waker.wake(self.token)
    }
}
