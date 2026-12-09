use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{OsString, c_void};
use std::marker::PhantomData;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::core::{
    AppInstance, PlatformError, PlatformResult, UiWaker, WakeToken, WindowHandle,
};
use crate::platform::win32::{
    AllowSetForegroundWindow, COPYDATASTRUCT, ConvertSidToStringSidW, CreateMutexW,
    CreateWindowExW, DefWindowProcW, DestroyWindow, ERROR_ALREADY_EXISTS, Error as Win32Error,
    FindWindowExW, GetCurrentProcess, GetLastError, GetTokenInformation, GetWindowTextLengthW,
    GetWindowThreadProcessId, HANDLE, HINSTANCE, HLOCAL, HWND, HWND_MESSAGE, LPARAM, LRESULT,
    OpenProcessToken, OwnedHandle, OwnedLocal, PCWSTR, PWSTR, PostMessageW, RegisterClassExW,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, SetWindowTextW, TOKEN_ELEVATION,
    TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser, UnregisterClassW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_COPYDATA, WNDCLASSEXW, WPARAM, w, wide_nul, wide_ptr_to_slice,
};

#[derive(Clone, Copy)]
struct HandoffHooks {
    handoff_token: WakeToken,
    on_wake: fn(WakeToken),
    is_panicked: fn() -> bool,
}

thread_local! {
    static HANDOFF_SHUTTING_DOWN: Cell<bool> = const { Cell::new(false) };
    static HANDOFF_QUEUE: RefCell<VecDeque<Vec<PathBuf>>> = const { RefCell::new(VecDeque::new()) };
    static HANDOFF_HOOKS: Cell<Option<HandoffHooks>> = const { Cell::new(None) };
    static HANDOFF_HWND: Cell<Option<WindowHandle>> = const { Cell::new(None) };
}

pub(crate) fn mark_shutting_down() {
    HANDOFF_SHUTTING_DOWN.set(true);
}

pub(crate) fn is_shutting_down() -> bool {
    HANDOFF_SHUTTING_DOWN.get()
}

pub(crate) fn has_pending_handoff() -> bool {
    HANDOFF_QUEUE.with(|cell| !cell.borrow().is_empty())
}

pub(crate) fn drain_handoff_batches() -> Vec<Vec<PathBuf>> {
    HANDOFF_QUEUE.with(|cell| cell.borrow_mut().drain(..).collect())
}

pub(crate) fn clear_handoff_title() {
    if let Some(h) = HANDOFF_HWND.get() {
        // SAFETY: Clears the live message-only handoff window title on the UI thread.
        unsafe {
            let _ = SetWindowTextW(h.to_hwnd(), w!(""));
        }
    }
}

fn accept_copydata(hwnd: HWND, lparam: LPARAM, handoff_token: WakeToken) -> bool {
    if HANDOFF_SHUTTING_DOWN.get() {
        return false;
    }
    let Some(paths) = parse_copydata(hwnd, lparam) else {
        return false;
    };
    HANDOFF_QUEUE.with(|cell| {
        cell.borrow_mut().push_back(paths);
    });
    // SAFETY: Post the handoff wake message directly to this live handoff HWND.
    unsafe {
        let _ = PostMessageW(Some(hwnd), handoff_token.to_wm_msg(), WPARAM(0), LPARAM(0));
    }
    true
}

unsafe extern "system" fn handoff_wndproc_trampoline(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(hooks) = HANDOFF_HOOKS.get() else {
        // SAFETY: Forward to DefWindowProcW when hooks are cleared.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    if (hooks.is_panicked)() {
        // SAFETY: Forward to DefWindowProcW when panicked to avoid touching app state.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_COPYDATA {
        return LRESULT(isize::from(accept_copydata(
            hwnd,
            lparam,
            hooks.handoff_token,
        )));
    }
    if let Some(token) = WakeToken::from_wm_msg(msg) {
        (hooks.on_wake)(token);
        return LRESULT(0);
    }
    // SAFETY: Forward unhandled messages to default Win32 window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

const HANDOFF_CLASS_NAME: PCWSTR = w!("MemoHandoffClass");
const COPYDATA_TAG: usize = 0x4D45_4D4F;
const MAX_COPYDATA_BYTES: u32 = 1024 * 1024;

pub(crate) struct HandoffWindow {
    hinstance: HINSTANCE,
    hwnd: Option<WindowHandle>,
    class_registered: bool,
    waker: UiWaker,
    _not_send_sync: PhantomData<*mut ()>,
}

impl HandoffWindow {
    pub(crate) fn create(
        inst: AppInstance,
        title: Option<&str>,
        handoff_token: WakeToken,
        on_wake: fn(WakeToken),
        is_panicked: fn() -> bool,
    ) -> PlatformResult<Self> {
        if HANDOFF_HOOKS.get().is_some() {
            return Err(PlatformError::message("handoff window already registered"));
        }
        let hinstance = inst.raw();
        let hwc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(handoff_wndproc_trampoline),
            hInstance: hinstance,
            lpszClassName: HANDOFF_CLASS_NAME,
            ..Default::default()
        };
        // SAFETY: `hwc` has valid cbSize, WndProc, hInstance, and static class name.
        if unsafe { RegisterClassExW(&hwc) } == 0 {
            return Err(Win32Error::from_thread().into());
        }
        HANDOFF_HOOKS.set(Some(HandoffHooks {
            handoff_token,
            on_wake,
            is_panicked,
        }));

        let title_w = wide_nul(title.unwrap_or(""));
        // SAFETY: Message-only window with zero styles and HWND_MESSAGE parent.
        let raw = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                HANDOFF_CLASS_NAME,
                PCWSTR(title_w.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance),
                None,
            )
        } {
            Ok(raw) => raw,
            Err(err) => {
                HANDOFF_HOOKS.set(None);
                // SAFETY: Unregister class after CreateWindowExW failure.
                unsafe {
                    let _ = UnregisterClassW(HANDOFF_CLASS_NAME, Some(hinstance));
                }
                return Err(err.into());
            }
        };
        let handle = WindowHandle::from_hwnd(raw).expect("non-null HWND from CreateWindowExW");
        HANDOFF_HWND.set(Some(handle));
        let waker = UiWaker::new(handle);
        Ok(Self {
            hinstance,
            hwnd: Some(handle),
            class_registered: true,
            waker,
            _not_send_sync: PhantomData,
        })
    }

    pub(crate) fn waker(&self) -> UiWaker {
        self.waker.clone()
    }

    pub(crate) fn clear_title(&self) {
        clear_handoff_title();
    }

    pub(crate) fn destroy(&mut self) {
        // Invalidate UiWaker before DestroyWindow so detached workers cannot post to a recycled HWND.
        self.waker.invalidate();
        HANDOFF_HWND.set(None);
        if let Some(h) = self.hwnd.take() {
            // SAFETY: Destroy the message-only HWND before unregistering its class.
            unsafe {
                let _ = DestroyWindow(h.to_hwnd());
            }
        }
        if self.class_registered {
            self.class_registered = false;
            // SAFETY: Message-only HWND has been destroyed above.
            unsafe {
                let _ = UnregisterClassW(HANDOFF_CLASS_NAME, Some(self.hinstance));
            }
        }
        HANDOFF_HOOKS.set(None);
    }
}

impl Drop for HandoffWindow {
    fn drop(&mut self) {
        self.destroy();
    }
}

pub(crate) struct InstanceLock {
    mutex: Option<OwnedHandle>,
    pub handoff_title: String,
}

impl InstanceLock {
    pub(crate) fn release(&mut self) {
        self.mutex = None;
    }
}

pub(crate) enum InstanceRole {
    Primary(InstanceLock),
    HandedOff,
    Isolated,
}

fn query_instance_scope() -> String {
    let mut raw_token = HANDLE::default();
    // SAFETY: Open current process token with TOKEN_QUERY; exclusively owned via OwnedHandle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }.is_err() {
        return "default_std".to_owned();
    }
    // SAFETY: `raw_token` was newly created by OpenProcessToken above.
    let Some(token_guard) = (unsafe { OwnedHandle::from_raw(raw_token) }) else {
        return "default_std".to_owned();
    };
    let token = token_guard.raw();

    let mut elev = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    // SAFETY: `elev` is a valid writable TOKEN_ELEVATION buffer for `token`.
    let elevated = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    }
    .is_ok()
        && elev.TokenIsElevated != 0;

    let mut sid_str = "default".to_owned();
    let mut user_len = 0u32;
    // SAFETY: Query required buffer size for TokenUser.
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut user_len);
    }
    if user_len >= size_of::<TOKEN_USER>() as u32 {
        let words = (user_len as usize).div_ceil(size_of::<usize>());
        let mut buf = vec![0usize; words];
        // SAFETY: `buf` is usize-aligned and at least `user_len` bytes long.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr() as *mut c_void),
                user_len,
                &mut user_len,
            )
            .is_ok()
        };
        if ok {
            // SAFETY: `buf` holds a valid `TOKEN_USER` written by GetTokenInformation.
            let sid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };
            let mut pwstr = PWSTR::null();
            // SAFETY: ConvertSidToStringSidW allocates a NUL-terminated UTF-16 string freed via OwnedLocal.
            unsafe {
                if ConvertSidToStringSidW(sid, &mut pwstr).is_ok()
                    && let Some(local) = OwnedLocal::from_raw(HLOCAL(pwstr.0 as *mut c_void))
                {
                    sid_str = String::from_utf16_lossy(wide_ptr_to_slice(local.as_ptr().cast()));
                }
            }
        }
    }

    format!("{sid_str}_{}", if elevated { "elev" } else { "std" })
}

fn encode_payload(paths: &[PathBuf]) -> Vec<u16> {
    let mut units = Vec::new();
    for p in paths {
        let w: Vec<u16> = p.as_os_str().encode_wide().collect();
        if w.is_empty() {
            continue;
        }
        if !units.is_empty() {
            units.push(0);
        }
        units.extend_from_slice(&w);
    }
    units
}

pub(crate) fn acquire_or_handoff(paths: &[PathBuf]) -> InstanceRole {
    let scope = query_instance_scope();
    let mutex_name = format!("Local\\Memo_SingleInstance_{scope}");
    let title = format!("MemoHandoff_{scope}");
    let mutex_w = wide_nul(&mutex_name);
    let title_w = wide_nul(&title);

    let payload = encode_payload(paths);
    let Some(payload_bytes) = payload
        .len()
        .checked_mul(size_of::<u16>())
        .and_then(|n| u32::try_from(n).ok())
    else {
        return InstanceRole::Isolated;
    };
    if payload_bytes > MAX_COPYDATA_BYTES {
        return InstanceRole::Isolated;
    }
    let cds = COPYDATASTRUCT {
        dwData: COPYDATA_TAG,
        cbData: payload_bytes,
        lpData: if payload.is_empty() {
            std::ptr::null_mut()
        } else {
            payload.as_ptr() as *mut c_void
        },
    };

    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        // SAFETY: Create or probe the session-local single-instance mutex and read GetLastError immediately.
        let mutex_probe = unsafe {
            CreateMutexW(false, PCWSTR(mutex_w.as_ptr())).map(|h| (h, GetLastError()))
        };
        if let Ok((handle, last_err)) = mutex_probe {
            // SAFETY: `handle` was returned by CreateMutexW and is exclusively owned here.
            let owned = unsafe { OwnedHandle::from_raw(handle) };
            if last_err != ERROR_ALREADY_EXISTS {
                return InstanceRole::Primary(InstanceLock {
                    mutex: owned,
                    handoff_title: title,
                });
            }
        }

        // SAFETY: Locate primary's message-only handoff window and deliver paths via SendMessageTimeoutW.
        let target = unsafe {
            FindWindowExW(
                Some(HWND_MESSAGE),
                None,
                HANDOFF_CLASS_NAME,
                PCWSTR(title_w.as_ptr()),
            )
        };
        if let Ok(target_hwnd) = target {
            let mut pid = 0u32;
            // SAFETY: `cds` and its payload buffer stay alive across synchronous SendMessageTimeoutW.
            unsafe {
                GetWindowThreadProcessId(target_hwnd, Some(&mut pid));
                if pid != 0 {
                    let _ = AllowSetForegroundWindow(pid);
                }
                let mut result: usize = 0;
                let sent = SendMessageTimeoutW(
                    target_hwnd,
                    WM_COPYDATA,
                    WPARAM(0),
                    LPARAM(&cds as *const _ as isize),
                    SMTO_ABORTIFHUNG | SMTO_BLOCK,
                    2000,
                    Some(&mut result),
                );
                // Require BOTH delivery success and explicit receiver acceptance (1).
                if sent.0 != 0 && result == 1 {
                    return InstanceRole::HandedOff;
                }
            }
        }

        if Instant::now() >= deadline {
            return InstanceRole::Isolated;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn parse_copydata(hwnd: HWND, lparam: LPARAM) -> Option<Vec<PathBuf>> {
    if lparam.0 == 0 {
        return None;
    }
    // Reject handoffs once the handoff window title has been cleared for shutdown.
    // SAFETY: GetWindowTextLengthW on our own live message-only HWND.
    if unsafe { GetWindowTextLengthW(hwnd) } == 0 {
        return None;
    }
    // SAFETY: `WM_COPYDATA` passes a valid `COPYDATASTRUCT` pointer in `lparam` for the duration of the call.
    let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
    if cds.dwData != COPYDATA_TAG || cds.cbData > MAX_COPYDATA_BYTES {
        return None;
    }
    if cds.cbData == 0 {
        return Some(Vec::new());
    }
    if cds.lpData.is_null() || cds.cbData % 2 != 0 {
        return None;
    }
    // SAFETY: `lpData` is non-null and holds `cbData` bytes validated above; byte slice requires no u16 alignment.
    let raw_bytes = unsafe { std::slice::from_raw_parts(cds.lpData.cast::<u8>(), cds.cbData as usize) };
    let mut paths = Vec::new();
    let mut current = Vec::new();
    for &pair in raw_bytes.as_chunks::<2>().0 {
        let u = u16::from_ne_bytes(pair);
        if u == 0 {
            if !current.is_empty() {
                paths.push(PathBuf::from(OsString::from_wide(&current)));
                current.clear();
            }
        } else {
            current.push(u);
        }
    }
    if !current.is_empty() {
        paths.push(PathBuf::from(OsString::from_wide(&current)));
    }
    // Reject all-NUL non-empty payloads.
    if paths.is_empty() {
        return None;
    }
    Some(paths)
}
