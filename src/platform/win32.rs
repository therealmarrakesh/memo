// x64 MSVC COM ABI: any future COM method returning a struct by value (e.g. D2D1_SIZE_F)
// must use the hidden-out-pointer signature `fn(*mut c_void, *mut T) -> *mut T`.

#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::too_many_arguments,
    clippy::upper_case_acronyms
)]

#[cfg(not(target_pointer_width = "64"))]
compile_error!("Memo requires 64-bit Windows for GetWindowLongPtrW/SetWindowLongPtrW");

use std::ffi::c_void;
use std::fmt;
use std::mem::{size_of, zeroed};
use std::ops::{BitAnd, BitOr, BitOrAssign};
use std::ptr::{self, NonNull};

pub const fn utf16_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let (mut i, mut len) = (0, 1);
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            i += 1;
            len += 1;
        } else if b < 0xE0 {
            i += 2;
            len += 1;
        } else if b < 0xF0 {
            i += 3;
            len += 1;
        } else {
            i += 4;
            len += 2;
        }
    }
    len
}

pub const fn utf16_encode<const N: usize>(s: &str) -> [u16; N] {
    let bytes = s.as_bytes();
    let mut out = [0u16; N];
    let (mut i, mut o) = (0, 0);
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 {
            out[o] = b0 as u16;
            i += 1;
            o += 1;
        } else if b0 < 0xE0 {
            out[o] = ((((b0 & 0x1F) as u32) << 6) | ((bytes[i + 1] & 0x3F) as u32)) as u16;
            i += 2;
            o += 1;
        } else if b0 < 0xF0 {
            out[o] = ((((b0 & 0x0F) as u32) << 12)
                | (((bytes[i + 1] & 0x3F) as u32) << 6)
                | ((bytes[i + 2] & 0x3F) as u32)) as u16;
            i += 3;
            o += 1;
        } else {
            let cp = (((b0 & 0x07) as u32) << 18)
                | (((bytes[i + 1] & 0x3F) as u32) << 12)
                | (((bytes[i + 2] & 0x3F) as u32) << 6)
                | ((bytes[i + 3] & 0x3F) as u32);
            let adj = cp - 0x10000;
            out[o] = (0xD800 + (adj >> 10)) as u16;
            out[o + 1] = (0xDC00 + (adj & 0x3FF)) as u16;
            i += 4;
            o += 2;
        }
    }
    out[o] = 0;
    out
}

macro_rules! w {
    ($s:literal) => {{
        const LEN: usize = $crate::platform::win32::utf16_len($s);
        const BUF: &'static [u16] = &$crate::platform::win32::utf16_encode::<LEN>($s);
        $crate::platform::win32::PCWSTR(BUF.as_ptr())
    }};
}
pub(crate) use w;

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BOOL(pub i32);

impl BOOL {
    #[inline]
    pub const fn as_bool(self) -> bool {
        self.0 != 0
    }
}

impl From<bool> for BOOL {
    #[inline]
    fn from(v: bool) -> Self {
        Self(i32::from(v))
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HRESULT(pub i32);

impl HRESULT {
    #[inline]
    pub const fn is_ok(self) -> bool {
        self.0 >= 0
    }

    #[inline]
    pub const fn ok(self) -> Result<()> {
        if self.is_ok() { Ok(()) } else { Err(Error(self)) }
    }

    #[inline]
    pub const fn from_win32(error: u32) -> Self {
        Self(if error as i32 <= 0 {
            error
        } else {
            (error & 0x0000_FFFF) | (7 << 16) | 0x8000_0000
        } as i32)
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WIN32_ERROR(pub u32);

impl WIN32_ERROR {
    #[inline]
    pub const fn to_hresult(self) -> HRESULT {
        HRESULT::from_win32(self.0)
    }
}

pub const E_POINTER: HRESULT = HRESULT(0x8000_4003_u32 as i32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error(pub HRESULT);

impl Error {
    #[inline]
    pub fn from_thread() -> Self {
        // SAFETY: `GetLastError` reads the calling thread's last-error slot without side effects.
        Self(unsafe { ffi::GetLastError() }.to_hresult())
    }

    #[inline]
    pub const fn code(&self) -> HRESULT {
        self.0
    }

    pub fn to_io_error(self) -> std::io::Error {
        let raw = self.0.0 as u32;
        if (raw & 0xFFFF_0000) == 0x8007_0000 && (raw & 0xFFFF) != 0 {
            std::io::Error::from_raw_os_error((raw & 0xFFFF) as i32)
        } else {
            std::io::Error::from_raw_os_error(self.0.0)
        }
    }

    pub fn message(&self) -> String {
        strip_os_error_code(&std::io::Error::from_raw_os_error(self.0.0).to_string())
    }
}

pub(crate) fn strip_os_error_code(msg: &str) -> String {
    if let Some(without_paren) = msg.strip_suffix(')')
        && let Some(idx) = without_paren.rfind(" (os error ")
    {
        let num = &without_paren[idx + " (os error ".len()..];
        let digits = num.strip_prefix('-').unwrap_or(num);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return msg[..idx].to_owned();
        }
    }
    msg.to_owned()
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (0x{:08X})", self.message(), self.0.0 as u32)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PCWSTR(pub *const u16);

impl PCWSTR {
    #[inline]
    pub const fn null() -> Self {
        Self(ptr::null())
    }
    #[inline]
    pub const fn from_raw(ptr: *const u16) -> Self {
        Self(ptr)
    }
}

impl Default for PCWSTR {
    #[inline]
    fn default() -> Self {
        Self::null()
    }
}

pub(crate) fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// # Safety
/// `ptr` must be non-null, 2-byte aligned, and point to a NUL-terminated UTF-16 string valid for `'a`.
pub(crate) unsafe fn wide_ptr_to_slice<'a>(ptr: *const u16) -> &'a [u16] {
    let mut len = 0usize;
    // SAFETY: Caller guarantees `ptr` is aligned and NUL-terminated within one allocation.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(ptr, len)
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PWSTR(pub *mut u16);

impl PWSTR {
    #[inline]
    pub const fn null() -> Self {
        Self(ptr::null_mut())
    }
}

impl Default for PWSTR {
    #[inline]
    fn default() -> Self {
        Self::null()
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GUID {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl GUID {
    pub const fn from_u128(uuid: u128) -> Self {
        Self {
            data1: (uuid >> 96) as u32,
            data2: ((uuid >> 80) & 0xFFFF) as u16,
            data3: ((uuid >> 64) & 0xFFFF) as u16,
            data4: (uuid as u64).to_be_bytes(),
        }
    }
}

macro_rules! ptr_handle {
    ($($name:ident),* $(,)?) => {$(
        #[repr(transparent)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct $name(pub *mut c_void);

        impl Default for $name {
            #[inline]
            fn default() -> Self {
                Self(ptr::null_mut())
            }
        }
    )*};
}

ptr_handle!(
    HANDLE, HWND, HINSTANCE, HMODULE, HGLOBAL, HLOCAL, HCURSOR, HICON, HBRUSH, HMONITOR, HIMC,
    HDROP, HKEY, HBITMAP, HMENU, PSID, DPI_AWARENESS_CONTEXT, PTP_WORK, PTP_CALLBACK_INSTANCE,
);

// SAFETY: Win32 threadpool work handles may be submitted, waited on, and closed from any thread.
unsafe impl Send for PTP_WORK {}

impl HANDLE {
    #[inline]
    pub fn is_invalid(&self) -> bool {
        self.0.is_null() || self.0 == ptr::without_provenance_mut(usize::MAX)
    }
}

#[must_use]
pub(crate) struct OwnedHandle(HANDLE);

impl OwnedHandle {
    /// # Safety
    /// `h` must be an exclusively owned Win32 handle valid to close with `CloseHandle` (or invalid/null).
    #[inline]
    pub unsafe fn from_raw(h: HANDLE) -> Option<Self> {
        (!h.is_invalid()).then_some(Self(h))
    }

    #[inline]
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a uniquely owned, valid OS handle guaranteed by `from_raw`.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[must_use]
pub(crate) struct OwnedLocal(HLOCAL);

impl OwnedLocal {
    /// # Safety
    /// `h` must be an exclusively owned `LocalAlloc` pointer valid to free with `LocalFree` (or null).
    #[inline]
    pub unsafe fn from_raw(h: HLOCAL) -> Option<Self> {
        (!h.0.is_null()).then_some(Self(h))
    }

    #[inline]
    pub fn as_ptr(&self) -> *mut c_void {
        self.0.0
    }
}

impl Drop for OwnedLocal {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a uniquely owned LocalAlloc pointer guaranteed by `from_raw`.
        unsafe {
            let _ = LocalFree(Some(self.0));
        }
    }
}

#[must_use]
pub(crate) struct ImeContextGuard {
    hwnd: HWND,
    himc: HIMC,
}

impl ImeContextGuard {
    pub fn acquire(hwnd: HWND) -> Option<Self> {
        // SAFETY: Acquires the window's IME context; released on Drop.
        let himc = unsafe { ffi::ImmGetContext(hwnd) };
        (!himc.0.is_null()).then_some(Self { hwnd, himc })
    }

    #[inline]
    pub fn raw(&self) -> HIMC {
        self.himc
    }
}

impl Drop for ImeContextGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with `ImmGetContext` in `ImeContextGuard::acquire`.
        unsafe {
            let _ = ffi::ImmReleaseContext(self.hwnd, self.himc);
        }
    }
}

macro_rules! int_flags {
    ($($name:ident($ty:ty)),* $(,)?) => {$(
        #[repr(transparent)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $name(pub $ty);

        impl BitOr for $name {
            type Output = Self;
            #[inline]
            fn bitor(self, rhs: Self) -> Self { Self(self.0 | rhs.0) }
        }
        impl BitAnd for $name {
            type Output = Self;
            #[inline]
            fn bitand(self, rhs: Self) -> Self { Self(self.0 & rhs.0) }
        }
        impl BitOrAssign for $name {
            #[inline]
            fn bitor_assign(&mut self, rhs: Self) { self.0 |= rhs.0; }
        }
    )*};
}

macro_rules! int_enum {
    ($($name:ident($ty:ty)),* $(,)?) => {$(
        #[repr(transparent)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $name(pub $ty);
    )*};
}

int_flags!(
    FILE_FLAGS_AND_ATTRIBUTES(u32), FILE_SHARE_MODE(u32), GETFINALPATHNAMEBYHANDLE_FLAGS(u32),
    REPLACE_FILE_FLAGS(u32), VIRTUAL_ALLOCATION_TYPE(u32), REG_ROUTINE_FLAGS(u32),
    MODIFIERKEYS_FLAGS(u32), IME_COMPOSITION_STRING(u32), TRACKMOUSEEVENT_FLAGS(u32),
    FILEOPENDIALOGOPTIONS(u32), IMAGE_FLAGS(u32), MESSAGEBOX_STYLE(u32),
    SEND_MESSAGE_TIMEOUT_FLAGS(u32), SET_WINDOW_POS_FLAGS(u32), WINDOW_EX_STYLE(u32),
    WINDOW_STYLE(u32),
);

int_enum!(
    WPARAM(usize), LPARAM(isize), LRESULT(isize),
    D2D1_ANTIALIAS_MODE(i32), D3D_DRIVER_TYPE(i32), D3D_FEATURE_LEVEL(i32),
    DWRITE_FONT_WEIGHT(i32), DWRITE_TEXT_ALIGNMENT(i32), DWRITE_WORD_WRAPPING(i32),
    DWMWINDOWATTRIBUTE(i32), SYS_COLOR_INDEX(i32), TOKEN_INFORMATION_CLASS(i32),
    NOTIFY_IME_INDEX(u32), VIRTUAL_KEY(u16), SHOW_WINDOW_CMD(i32),
    SYSTEM_METRICS_INDEX(i32), SYSTEM_PARAMETERS_INFO_ACTION(u32), WINDOW_LONG_PTR_INDEX(i32),
);

pub type WNDPROC = Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>;
pub type WNDENUMPROC = Option<unsafe extern "system" fn(HWND, LPARAM) -> BOOL>;
pub type TIMERPROC = Option<unsafe extern "system" fn(HWND, u32, usize, u32)>;
pub type PTP_SIMPLE_CALLBACK = Option<unsafe extern "system" fn(PTP_CALLBACK_INSTANCE, *mut c_void)>;
pub type PTP_WORK_CALLBACK =
    Option<unsafe extern "system" fn(PTP_CALLBACK_INSTANCE, *mut c_void, PTP_WORK)>;

macro_rules! zero_default {
    ($($ty:ty),* $(,)?) => {$(
        impl Default for $ty {
            fn default() -> Self {
                // SAFETY: All-zero representation is valid for this POD Win32 struct.
                unsafe { zeroed() }
            }
        }
    )*};
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct POINT { pub x: i32, pub y: i32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RECT { pub left: i32, pub top: i32, pub right: i32, pub bottom: i32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FILETIME { pub dwLowDateTime: u32, pub dwHighDateTime: u32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vector2 { pub x: f32, pub y: f32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Matrix3x2 { pub m11: f32, pub m12: f32, pub m21: f32, pub m22: f32, pub m31: f32, pub m32: f32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct D2D_RECT_F { pub left: f32, pub top: f32, pub right: f32, pub bottom: f32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D2D_SIZE_U { pub width: u32, pub height: u32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct D2D1_COLOR_F { pub r: f32, pub g: f32, pub b: f32, pub a: f32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D2D1_PIXEL_FORMAT { pub format: i32, pub alphaMode: i32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct D2D1_ROUNDED_RECT { pub rect: D2D_RECT_F, pub radiusX: f32, pub radiusY: f32 }

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D2D1_BITMAP_PROPERTIES1 {
    pub pixelFormat: D2D1_PIXEL_FORMAT,
    pub dpiX: f32,
    pub dpiY: f32,
    pub bitmapOptions: i32,
    pub colorContext: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D2D1_LAYER_PARAMETERS1 {
    pub contentBounds: D2D_RECT_F,
    pub geometricMask: *mut c_void,
    pub maskAntialiasMode: D2D1_ANTIALIAS_MODE,
    pub maskTransform: Matrix3x2,
    pub opacity: f32,
    pub opacityBrush: *mut c_void,
    pub layerOptions: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DWRITE_CLUSTER_METRICS { pub width: f32, pub length: u16, pub _bitfield: u16 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DWRITE_HIT_TEST_METRICS {
    pub textPosition: u32,
    pub length: u32,
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
    pub bidiLevel: u32,
    pub isText: BOOL,
    pub isTrimmed: BOOL,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DWRITE_LINE_METRICS {
    pub length: u32,
    pub trailingWhitespaceLength: u32,
    pub newlineLength: u32,
    pub height: f32,
    pub baseline: f32,
    pub isTrimmed: BOOL,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DWRITE_TEXT_METRICS {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub widthIncludingTrailingWhitespace: f32,
    pub height: f32,
    pub layoutWidth: f32,
    pub layoutHeight: f32,
    pub maxBidiReorderingDepth: u32,
    pub lineCount: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DWRITE_TRIMMING {
    pub granularity: i32,
    pub delimiter: u32,
    pub delimiterCount: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CPINFO { pub MaxCharSize: u32, pub DefaultChar: [u8; 2], pub LeadByte: [u8; 12] }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MONITORINFO { pub cbSize: u32, pub rcMonitor: RECT, pub rcWork: RECT, pub dwFlags: u32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SID_AND_ATTRIBUTES { pub Sid: PSID, pub Attributes: u32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TOKEN_ELEVATION { pub TokenIsElevated: u32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TOKEN_USER { pub User: SID_AND_ATTRIBUTES }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BY_HANDLE_FILE_INFORMATION {
    pub dwFileAttributes: u32,
    pub ftCreationTime: FILETIME,
    pub ftLastAccessTime: FILETIME,
    pub ftLastWriteTime: FILETIME,
    pub dwVolumeSerialNumber: u32,
    pub nFileSizeHigh: u32,
    pub nFileSizeLow: u32,
    pub nNumberOfLinks: u32,
    pub nFileIndexHigh: u32,
    pub nFileIndexLow: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FILE_ALLOCATION_INFO { pub AllocationSize: i64 }

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct COPYDATASTRUCT { pub dwData: usize, pub cbData: u32, pub lpData: *mut c_void }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HIGHCONTRASTW { pub cbSize: u32, pub dwFlags: u32, pub lpszDefaultScheme: PWSTR }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MARGINS { pub cxLeftWidth: i32, pub cxRightWidth: i32, pub cyTopHeight: i32, pub cyBottomHeight: i32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CANDIDATEFORM { pub dwIndex: u32, pub dwStyle: u32, pub ptCurrentPos: POINT, pub rcArea: RECT }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct COMPOSITIONFORM { pub dwStyle: u32, pub ptCurrentPos: POINT, pub rcArea: RECT }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IMECHARPOSITION { pub dwSize: u32, pub dwCharPos: u32, pub pt: POINT, pub cLineHeight: u32, pub rcDocument: RECT }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TRACKMOUSEEVENT { pub cbSize: u32, pub dwFlags: TRACKMOUSEEVENT_FLAGS, pub hwndTrack: HWND, pub dwHoverTime: u32 }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct COMDLG_FILTERSPEC { pub pszName: PCWSTR, pub pszSpec: PCWSTR }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GUITHREADINFO {
    pub cbSize: u32,
    pub flags: u32,
    pub hwndActive: HWND,
    pub hwndFocus: HWND,
    pub hwndCapture: HWND,
    pub hwndMenuOwner: HWND,
    pub hwndMoveSize: HWND,
    pub hwndCaret: HWND,
    pub rcCaret: RECT,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MINMAXINFO {
    pub ptReserved: POINT,
    pub ptMaxSize: POINT,
    pub ptMaxPosition: POINT,
    pub ptMinTrackSize: POINT,
    pub ptMaxTrackSize: POINT,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MSG { pub hwnd: HWND, pub message: u32, pub wParam: WPARAM, pub lParam: LPARAM, pub time: u32, pub pt: POINT }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WINDOWPOS {
    pub hwnd: HWND,
    pub hwndInsertAfter: HWND,
    pub x: i32,
    pub y: i32,
    pub cx: i32,
    pub cy: i32,
    pub flags: SET_WINDOW_POS_FLAGS,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NCCALCSIZE_PARAMS { pub rgrc: [RECT; 3], pub lppos: *mut WINDOWPOS }

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WINDOWPLACEMENT {
    pub length: u32,
    pub flags: u32,
    pub showCmd: u32,
    pub ptMinPosition: POINT,
    pub ptMaxPosition: POINT,
    pub rcNormalPosition: RECT,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WNDCLASSEXW {
    pub cbSize: u32,
    pub style: u32,
    pub lpfnWndProc: WNDPROC,
    pub cbClsExtra: i32,
    pub cbWndExtra: i32,
    pub hInstance: HINSTANCE,
    pub hIcon: HICON,
    pub hCursor: HCURSOR,
    pub hbrBackground: HBRUSH,
    pub lpszMenuName: PCWSTR,
    pub lpszClassName: PCWSTR,
    pub hIconSm: HICON,
}

zero_default!(
    D2D1_BITMAP_PROPERTIES1, D2D1_LAYER_PARAMETERS1, COPYDATASTRUCT,
    NCCALCSIZE_PARAMS, WNDCLASSEXW,
);

/// # Safety
/// Implementors must be `#[repr(transparent)]` around a valid non-null COM pointer matching `IID`.
pub(crate) unsafe trait ComInterface: Sized {
    const IID: GUID;
    fn as_raw(&self) -> *mut c_void;
    /// # Safety
    /// `ptr` must be a non-null owned COM pointer for `Self`.
    unsafe fn from_raw(ptr: NonNull<c_void>) -> Self;
}

#[inline(always)]
unsafe fn vtbl_slot<F: Copy>(this: *mut c_void, slot: usize) -> F {
    const { assert!(size_of::<F>() == size_of::<*const c_void>()) };
    // SAFETY: Every COM object's first pointer word is its vtable; caller guarantees `slot` and `F` match the interface ABI.
    let vtbl = unsafe { *(this as *const *const *const c_void) };
    unsafe { *(vtbl.add(slot) as *const F) }
}

macro_rules! com_call {
    ($this:expr, $slot:expr, ($($arg_ty:ty),* $(,)?) -> $ret:ty; $($arg:expr),* $(,)?) => {{
        let raw = $this.as_raw();
        let f: unsafe extern "system" fn(*mut c_void, $($arg_ty),*) -> $ret =
            vtbl_slot(raw, $slot);
        f(raw, $($arg),*)
    }};
    ($this:expr, $slot:expr, ($($arg_ty:ty),* $(,)?); $($arg:expr),* $(,)?) => {{
        let raw = $this.as_raw();
        let f: unsafe extern "system" fn(*mut c_void, $($arg_ty),*) =
            vtbl_slot(raw, $slot);
        f(raw, $($arg),*)
    }};
}

macro_rules! com_out_call {
    ($this:expr, $slot:expr, ($($arg_ty:ty),* $(,)?) -> HRESULT; $($arg:expr),* $(,)?) => {{
        let mut out = ptr::null_mut();
        let hr = com_call!($this, $slot, ($($arg_ty,)* *mut *mut c_void) -> HRESULT; $($arg,)* &mut out);
        com_out(hr, out)
    }};
}

#[inline]
unsafe fn com_out<T: ComInterface>(hr: HRESULT, ptr: *mut c_void) -> Result<T> {
    hr.ok()?;
    let nn = NonNull::new(ptr).ok_or(Error(E_POINTER))?;
    // SAFETY: COM call succeeded and wrote an owned non-null interface pointer of type `T`.
    Ok(unsafe { T::from_raw(nn) })
}

macro_rules! com_interface {
    ($name:ident, $iid:expr) => {
        #[repr(transparent)]
        #[derive(Debug, PartialEq, Eq)]
        pub struct $name(NonNull<c_void>);

        // SAFETY: `$name` is `#[repr(transparent)]` around a valid owned COM pointer for `$iid`.
        unsafe impl ComInterface for $name {
            const IID: GUID = GUID::from_u128($iid);
            #[inline]
            fn as_raw(&self) -> *mut c_void { self.0.as_ptr() }
            #[inline]
            unsafe fn from_raw(ptr: NonNull<c_void>) -> Self { Self(ptr) }
        }

        impl $name {
            #[allow(dead_code)]
            #[inline]
            pub fn cast<T: ComInterface>(&self) -> Result<T> {
                let mut out = ptr::null_mut();
                // SAFETY: `self` is a valid live COM pointer; `QueryInterface` (slot 0) writes an owned pointer on S_OK.
                unsafe {
                    let hr = com_call!(self, 0, (*const GUID, *mut *mut c_void) -> HRESULT; &T::IID, &mut out);
                    com_out(hr, out)
                }
            }
        }

        impl Clone for $name {
            #[inline]
            fn clone(&self) -> Self {
                // SAFETY: `self` is a valid live COM pointer; `AddRef` (slot 1) increments its reference count.
                unsafe {
                    com_call!(self, 1, () -> u32;);
                }
                Self(self.0)
            }
        }

        impl Drop for $name {
            #[inline]
            fn drop(&mut self) {
                // SAFETY: `self` owns one COM reference count released exactly once via `Release` (slot 2).
                unsafe {
                    com_call!(self, 2, () -> u32;);
                }
            }
        }
    };
}

macro_rules! com_methods {
    ($iface:ident { $($body:tt)* }) => {
        impl $iface {
            com_methods!(@item $($body)*);
        }
    };
    (@item) => {};
    (@item $slot:literal : $name:ident ($($params:tt)*); $($rest:tt)*) => {
        com_methods!(@parse $slot, $name, [$($params)*], [], [], [], [void]);
        com_methods!(@item $($rest)*);
    };
    (@item $slot:literal : $name:ident ($($params:tt)*) -> raw $ret:ty; $($rest:tt)*) => {
        com_methods!(@parse $slot, $name, [$($params)*], [], [], [], [raw $ret]);
        com_methods!(@item $($rest)*);
    };
    (@item $slot:literal : $name:ident ($($params:tt)*) -> Result<()>; $($rest:tt)*) => {
        com_methods!(@parse $slot, $name, [$($params)*], [], [], [], [ok]);
        com_methods!(@item $($rest)*);
    };
    (@item $slot:literal : $name:ident ($($params:tt)*) -> Result<out $pod:ty>; $($rest:tt)*) => {
        com_methods!(@parse $slot, $name, [$($params)*], [], [], [], [pod $pod]);
        com_methods!(@item $($rest)*);
    };
    (@item $slot:literal : $name:ident ($($params:tt)*) -> Result<$com:ident>; $($rest:tt)*) => {
        com_methods!(@parse $slot, $name, [$($params)*], [], [], [], [com $com]);
        com_methods!(@item $($rest)*);
    };

    (@parse $slot:literal, $name:ident, [], [$($sig:tt)*], [$($abi:ty),*], [$($arg:expr),*], [$($ret:tt)*]) => {
        com_methods!(@emit $slot, $name, ($($sig)*), ($($abi),*), ($($arg),*), $($ret)*);
    };
    (@parse $slot:literal, $name:ident, [$p:ident : Option<&$com:ident> $(, $($rest:tt)*)?], [$($sig:tt)*], [$($abi:ty),*], [$($arg:expr),*], [$($ret:tt)*]) => {
        com_methods!(@parse $slot, $name, [$($($rest)*)?], [$($sig)* $p: Option<&$com>,], [$($abi,)* *mut c_void], [$($arg,)* $p.map_or(ptr::null_mut(), ComInterface::as_raw)], [$($ret)*]);
    };
    (@parse $slot:literal, $name:ident, [$p:ident : &$com:ident $(, $($rest:tt)*)?], [$($sig:tt)*], [$($abi:ty),*], [$($arg:expr),*], [$($ret:tt)*]) => {
        com_methods!(@parse $slot, $name, [$($($rest)*)?], [$($sig)* $p: &$com,], [$($abi,)* *mut c_void], [$($arg,)* $p.as_raw()], [$($ret)*]);
    };
    (@parse $slot:literal, $name:ident, [$p:ident : bool $(, $($rest:tt)*)?], [$($sig:tt)*], [$($abi:ty),*], [$($arg:expr),*], [$($ret:tt)*]) => {
        com_methods!(@parse $slot, $name, [$($($rest)*)?], [$($sig)* $p: bool,], [$($abi,)* BOOL], [$($arg,)* BOOL::from($p)], [$($ret)*]);
    };
    (@parse $slot:literal, $name:ident, [$p:ident : $ty:ty $(, $($rest:tt)*)?], [$($sig:tt)*], [$($abi:ty),*], [$($arg:expr),*], [$($ret:tt)*]) => {
        com_methods!(@parse $slot, $name, [$($($rest)*)?], [$($sig)* $p: $ty,], [$($abi,)* $ty], [$($arg,)* $p], [$($ret)*]);
    };

    (@emit $slot:literal, $name:ident, ($($sig:tt)*), ($($abi:ty),*), ($($arg:expr),*), void) => {
        pub unsafe fn $name(&self, $($sig)*) {
            unsafe { com_call!(self, $slot, ($($abi),*); $($arg),*) };
        }
    };
    (@emit $slot:literal, $name:ident, ($($sig:tt)*), ($($abi:ty),*), ($($arg:expr),*), raw $ret:ty) => {
        pub unsafe fn $name(&self, $($sig)*) -> $ret {
            unsafe { com_call!(self, $slot, ($($abi),*) -> $ret; $($arg),*) }
        }
    };
    (@emit $slot:literal, $name:ident, ($($sig:tt)*), ($($abi:ty),*), ($($arg:expr),*), ok) => {
        pub unsafe fn $name(&self, $($sig)*) -> Result<()> {
            unsafe { com_call!(self, $slot, ($($abi),*) -> HRESULT; $($arg),*) }.ok()
        }
    };
    (@emit $slot:literal, $name:ident, ($($sig:tt)*), ($($abi:ty),*), ($($arg:expr),*), pod $pod:ty) => {
        pub unsafe fn $name(&self, $($sig)*) -> Result<$pod> {
            let mut out = <$pod>::default();
            unsafe { com_call!(self, $slot, ($($abi,)* *mut $pod) -> HRESULT; $($arg,)* &mut out) }.ok()?;
            Ok(out)
        }
    };
    (@emit $slot:literal, $name:ident, ($($sig:tt)*), ($($abi:ty),*), ($($arg:expr),*), com $com:ident) => {
        pub unsafe fn $name(&self, $($sig)*) -> Result<$com> {
            unsafe { com_out_call!(self, $slot, ($($abi),*) -> HRESULT; $($arg),*) }
        }
    };
}

com_interface!(ID3D11Device, 0xdb6f6ddb_ac77_4e88_8253_819df9bbf140);
com_interface!(IDXGIDevice, 0x54ec77fa_1377_44e6_8c32_88fd5f44c84c);
com_interface!(ID2D1Factory1, 0xbb12d362_daee_4b9a_aa1d_14ba401cfa1f);
com_interface!(ID2D1Device, 0x47dd575d_ac05_4cdd_8049_9b02cd16f44c);
com_interface!(ID2D1DeviceContext, 0xe8f7fe7a_191c_466d_ad95_975678bda998);
com_interface!(ID2D1SolidColorBrush, 0x2cd906a9_12e2_11dc_9fed_001143a055f9);
com_interface!(ID2D1Bitmap1, 0xa898a84c_3873_4588_b08b_ebbf978df041);
com_interface!(IDCompositionDesktopDevice, 0x5f4633fe_1e08_4cb8_8c75_ce24333f5602);
com_interface!(IDCompositionSurface, 0xbb8a4953_2c99_4f5a_96f5_4819027fa3ac);
com_interface!(IDCompositionTarget, 0xeacdd04c_117e_4e17_88f4_d1b12b0e3d89);
com_interface!(IDCompositionVisual, 0x4d93059d_097b_4651_9a60_f0f25116e2f3);
com_interface!(IDCompositionEffectGroup, 0xa7929a74_e6b2_4bd6_8b95_4040119ca34d);
com_interface!(IDWriteFactory, 0xb859ee5a_d838_4b5b_a2e8_1adc7d93db48);
com_interface!(IDWriteFontCollection, 0xa84cee02_3eea_4eee_a827_87c1a02a0fcc);
com_interface!(IDWriteInlineObject, 0x8339fde3_106f_47ab_8373_1c6295eb10b3);
com_interface!(IDWriteTextFormat, 0x9c906818_31d7_4fd3_a151_7c5e225db55a);
com_interface!(IDWriteTextLayout, 0x53737037_6d14_410b_9bfe_0b182bb70961);
com_interface!(IFileDialog, 0x42f85136_db7e_439c_85f1_e4075d135fc8);
com_interface!(IFileOpenDialog, 0xd57c7288_d4ad_4768_be02_9d969532d960);
com_interface!(IFileSaveDialog, 0x84bccd23_5fde_4cdb_aea4_af64b83d78ab);
com_interface!(IFileDialogCustomize, 0xe6fdd21a_163f_4975_9c8c_a69f1ba37034);
com_interface!(IShellItem, 0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
com_interface!(IShellItemArray, 0xb63ea76d_1f85_456f_a19c_48159efa858b);

com_methods!(ID3D11Device {
    39: GetDeviceRemovedReason() -> Result<()>;
});
com_methods!(ID2D1Factory1 {
    17: CreateDevice(dxgi_device: &IDXGIDevice) -> Result<ID2D1Device>;
});
com_methods!(ID2D1Device {
    4: CreateDeviceContext(options: i32) -> Result<ID2D1DeviceContext>;
});
com_methods!(ID2D1SolidColorBrush {
    8: SetColor(color: *const D2D1_COLOR_F);
});
com_methods!(ID2D1DeviceContext {
    8: CreateSolidColorBrush(color: *const D2D1_COLOR_F, props: *const c_void) -> Result<ID2D1SolidColorBrush>;
    17: FillRectangle(rect: *const D2D_RECT_F, brush: &ID2D1SolidColorBrush);
    18: DrawRoundedRectangle(rr: *const D2D1_ROUNDED_RECT, brush: &ID2D1SolidColorBrush, sw: f32, style: *mut c_void);
    19: FillRoundedRectangle(rr: *const D2D1_ROUNDED_RECT, brush: &ID2D1SolidColorBrush);
    28: DrawTextLayout(origin: Vector2, layout: &IDWriteTextLayout, brush: &ID2D1SolidColorBrush, opts: i32);
    30: SetTransform(transform: *const Matrix3x2);
    34: SetTextAntialiasMode(mode: i32);
    41: PopLayer();
    45: PushAxisAlignedClip(rect: *const D2D_RECT_F, aa: D2D1_ANTIALIAS_MODE);
    46: PopAxisAlignedClip();
    47: Clear(color: *const D2D1_COLOR_F);
    51: SetDpi(dpi_x: f32, dpi_y: f32);
    55: GetMaximumBitmapSize() -> raw u32;
    57: CreateBitmap(size: D2D_SIZE_U, src: *const c_void, pitch: u32, props: *const D2D1_BITMAP_PROPERTIES1) -> Result<ID2D1Bitmap1>;
    80: SetUnitMode(mode: i32);
    85: DrawBitmap(bitmap: &ID2D1Bitmap1, dst: *const D2D_RECT_F, opacity: f32, interp: i32, src: *const D2D_RECT_F, xform: *const c_void);
    86: PushLayer(params: *const D2D1_LAYER_PARAMETERS1, layer: *mut c_void);
});
com_methods!(IDCompositionDesktopDevice {
    3: Commit() -> Result<()>;
    4: WaitForCommitCompletion() -> Result<()>;
    // CreateVisual outputs IDCompositionVisual2* which single-inherits IDCompositionVisual.
    6: CreateVisual() -> Result<IDCompositionVisual>;
    8: CreateSurface(w: u32, h: u32, fmt: i32, alpha: i32) -> Result<IDCompositionSurface>;
    21: CreateEffectGroup() -> Result<IDCompositionEffectGroup>;
    24: CreateTargetForHwnd(hwnd: HWND, topmost: bool) -> Result<IDCompositionTarget>;
});
com_methods!(IDCompositionSurface {
    4: EndDraw() -> Result<()>;
});
impl IDCompositionSurface {
    pub unsafe fn BeginDraw<T: ComInterface>(&self, update_rect: Option<*const RECT>, offset: *mut POINT) -> Result<T> {
        let mut out = ptr::null_mut();
        unsafe {
            let hr = com_call!(
                self, 3,
                (*const RECT, *const GUID, *mut *mut c_void, *mut POINT) -> HRESULT;
                update_rect.unwrap_or(ptr::null()), &T::IID, &mut out, offset
            );
            com_out(hr, out)
        }
    }
}
com_methods!(IDCompositionTarget {
    3: SetRoot(visual: Option<&IDCompositionVisual>) -> Result<()>;
});
com_methods!(IDCompositionVisual {
    // IDCompositionEffectGroup single-inherits from IDCompositionEffect.
    10: SetEffect(effect: Option<&IDCompositionEffectGroup>) -> Result<()>;
    // MSVC reverses adjacent overloaded virtual methods in dcomp.h:
    // SetClip(IDCompositionClip*) is slot 13, SetClip(const D2D_RECT_F&) is slot 14.
    14: SetClipRect(rect: *const D2D_RECT_F) -> Result<()>;
    15: SetContent(content: Option<&IDCompositionSurface>) -> Result<()>;
});
impl IDCompositionVisual {
    pub unsafe fn ClearClip(&self) -> Result<()> {
        // MSVC reverses adjacent overloaded virtual methods in dcomp.h:
        // SetClip(IDCompositionClip*) is slot 13, SetClip(const D2D_RECT_F&) is slot 14.
        unsafe { com_call!(self, 13, (*mut c_void) -> HRESULT; ptr::null_mut()) }.ok()
    }
}
com_methods!(IDCompositionEffectGroup {
    // MSVC reverses adjacent overloaded virtual methods in dcomp.h:
    // SetOpacity(IDCompositionAnimation*) is slot 3, SetOpacity(float) is slot 4.
    4: SetOpacity(opacity: f32) -> Result<()>;
});
com_methods!(IDWriteFactory {
    15: CreateTextFormat(family: PCWSTR, col: Option<&IDWriteFontCollection>, weight: DWRITE_FONT_WEIGHT, style: i32, stretch: i32, size: f32, locale: PCWSTR) -> Result<IDWriteTextFormat>;
    20: CreateEllipsisTrimmingSign(fmt: &IDWriteTextFormat) -> Result<IDWriteInlineObject>;
});
impl IDWriteFactory {
    pub unsafe fn GetSystemFontCollection(&self, check: bool) -> Result<IDWriteFontCollection> {
        let mut out = ptr::null_mut();
        unsafe {
            let hr = com_call!(self, 3, (*mut *mut c_void, BOOL) -> HRESULT; &mut out, BOOL::from(check));
            com_out(hr, out)
        }
    }
    pub unsafe fn CreateTextLayout(&self, s: &[u16], fmt: &IDWriteTextFormat, max_w: f32, max_h: f32) -> Result<IDWriteTextLayout> {
        let len = u32::try_from(s.len()).map_err(|_| Error(ERROR_INVALID_PARAMETER.to_hresult()))?;
        let mut out = ptr::null_mut();
        unsafe {
            let hr = com_call!(
                self, 18,
                (PCWSTR, u32, *mut c_void, f32, f32, *mut *mut c_void) -> HRESULT;
                PCWSTR(s.as_ptr()), len, fmt.as_raw(), max_w, max_h, &mut out
            );
            com_out(hr, out)
        }
    }
}
com_methods!(IDWriteFontCollection {
    5: FindFamilyName(family: PCWSTR, index: *mut u32, exists: *mut BOOL) -> Result<()>;
});
com_methods!(IDWriteTextFormat {
    3: SetTextAlignment(a: DWRITE_TEXT_ALIGNMENT) -> Result<()>;
    4: SetParagraphAlignment(a: i32) -> Result<()>;
    5: SetWordWrapping(w: DWRITE_WORD_WRAPPING) -> Result<()>;
    8: SetIncrementalTabStop(stop: f32) -> Result<()>;
    9: SetTrimming(opt: *const DWRITE_TRIMMING, sign: Option<&IDWriteInlineObject>) -> Result<()>;
    10: SetLineSpacing(m: i32, spacing: f32, baseline: f32) -> Result<()>;
});
com_methods!(IDWriteTextLayout {
    28: SetMaxWidth(w: f32) -> Result<()>;
    29: SetMaxHeight(h: f32) -> Result<()>;
    60: GetMetrics(metrics: *mut DWRITE_TEXT_METRICS) -> Result<()>;
    64: HitTestPoint(x: f32, y: f32, trailing: *mut BOOL, inside: *mut BOOL, htm: *mut DWRITE_HIT_TEST_METRICS) -> Result<()>;
    65: HitTestTextPosition(pos: u32, trailing: bool, x: *mut f32, y: *mut f32, htm: *mut DWRITE_HIT_TEST_METRICS) -> Result<()>;
});
impl IDWriteTextLayout {
    pub unsafe fn GetLineMetrics(&self, out: Option<&mut [DWRITE_LINE_METRICS]>, count: *mut u32) -> Result<()> {
        let (p, n) = out.map_or((ptr::null_mut(), 0), |s| (s.as_mut_ptr(), u32::try_from(s.len()).unwrap_or(u32::MAX)));
        unsafe { com_call!(self, 59, (*mut DWRITE_LINE_METRICS, u32, *mut u32) -> HRESULT; p, n, count) }.ok()
    }
    pub unsafe fn GetClusterMetrics(&self, out: Option<&mut [DWRITE_CLUSTER_METRICS]>, count: *mut u32) -> Result<()> {
        let (p, n) = out.map_or((ptr::null_mut(), 0), |s| (s.as_mut_ptr(), u32::try_from(s.len()).unwrap_or(u32::MAX)));
        unsafe { com_call!(self, 62, (*mut DWRITE_CLUSTER_METRICS, u32, *mut u32) -> HRESULT; p, n, count) }.ok()
    }
    pub unsafe fn HitTestTextRange(&self, pos: u32, len: u32, ox: f32, oy: f32, out: Option<&mut [DWRITE_HIT_TEST_METRICS]>, count: *mut u32) -> Result<()> {
        let (p, n) = out.map_or((ptr::null_mut(), 0), |s| (s.as_mut_ptr(), u32::try_from(s.len()).unwrap_or(u32::MAX)));
        unsafe { com_call!(self, 66, (u32, u32, f32, f32, *mut DWRITE_HIT_TEST_METRICS, u32, *mut u32) -> HRESULT; pos, len, ox, oy, p, n, count) }.ok()
    }
}
com_methods!(IFileDialog {
    3: Show(owner: HWND) -> Result<()>;
    5: SetFileTypeIndex(index: u32) -> Result<()>;
    9: SetOptions(fos: FILEOPENDIALOGOPTIONS) -> Result<()>;
    10: GetOptions() -> Result<out FILEOPENDIALOGOPTIONS>;
    12: SetFolder(psi: &IShellItem) -> Result<()>;
    15: SetFileName(name: PCWSTR) -> Result<()>;
    17: SetTitle(title: PCWSTR) -> Result<()>;
    20: GetResult() -> Result<IShellItem>;
    22: SetDefaultExtension(ext: PCWSTR) -> Result<()>;
});
impl IFileDialog {
    pub unsafe fn SetFileTypes(&self, specs: &[COMDLG_FILTERSPEC]) -> Result<()> {
        let len = u32::try_from(specs.len()).map_err(|_| Error(ERROR_INVALID_PARAMETER.to_hresult()))?;
        unsafe { com_call!(self, 4, (u32, *const COMDLG_FILTERSPEC) -> HRESULT; len, specs.as_ptr()) }.ok()
    }
}
com_methods!(IFileOpenDialog {
    27: GetResults() -> Result<IShellItemArray>;
});
com_methods!(IFileDialogCustomize {
    6: AddComboBox(id: u32) -> Result<()>;
    19: AddControlItem(id: u32, item: u32, label: PCWSTR) -> Result<()>;
    24: GetSelectedControlItem(id: u32) -> Result<out u32>;
    25: SetSelectedControlItem(id: u32, item: u32) -> Result<()>;
    26: StartVisualGroup(id: u32, label: PCWSTR) -> Result<()>;
    27: EndVisualGroup() -> Result<()>;
});
com_methods!(IShellItem {
    5: GetDisplayName(sigdn: i32) -> Result<out PWSTR>;
});
com_methods!(IShellItemArray {
    7: GetCount() -> Result<out u32>;
    8: GetItemAt(index: u32) -> Result<IShellItem>;
});

pub const D2DERR_RECREATE_TARGET: HRESULT = HRESULT(0x8899_000C_u32 as i32);
pub const DXGI_ERROR_DEVICE_REMOVED: HRESULT = HRESULT(0x887A_0005_u32 as i32);
pub const DXGI_ERROR_DEVICE_RESET: HRESULT = HRESULT(0x887A_0007_u32 as i32);

pub const ERROR_SUCCESS: WIN32_ERROR = WIN32_ERROR(0);
pub const ERROR_FILE_NOT_FOUND: WIN32_ERROR = WIN32_ERROR(2);
pub const ERROR_PATH_NOT_FOUND: WIN32_ERROR = WIN32_ERROR(3);
pub const ERROR_ACCESS_DENIED: WIN32_ERROR = WIN32_ERROR(5);
pub const ERROR_SHARING_VIOLATION: WIN32_ERROR = WIN32_ERROR(32);
pub const ERROR_LOCK_VIOLATION: WIN32_ERROR = WIN32_ERROR(33);
pub const ERROR_INVALID_PARAMETER: WIN32_ERROR = WIN32_ERROR(87);
pub const ERROR_DISK_FULL: WIN32_ERROR = WIN32_ERROR(112);
pub const ERROR_INSUFFICIENT_BUFFER: WIN32_ERROR = WIN32_ERROR(122);
pub const ERROR_ALREADY_EXISTS: WIN32_ERROR = WIN32_ERROR(183);
pub const ERROR_INVALID_FLAGS: WIN32_ERROR = WIN32_ERROR(1004);
pub const ERROR_UNABLE_TO_MOVE_REPLACEMENT_2: WIN32_ERROR = WIN32_ERROR(1177);
pub const ERROR_CANCELLED: WIN32_ERROR = WIN32_ERROR(1223);

pub const CP_ACP: u32 = 0;
pub const DATE_SHORTDATE: u32 = 1;
pub const MB_ERR_INVALID_CHARS: u32 = 8;
pub const TIME_NOSECONDS: u32 = 2;
pub const WC_NO_BEST_FIT_CHARS: u32 = 1024;

pub const D2D1_ALPHA_MODE_PREMULTIPLIED: i32 = 1;
pub const D2D1_ANTIALIAS_MODE_PER_PRIMITIVE: D2D1_ANTIALIAS_MODE = D2D1_ANTIALIAS_MODE(0);
pub const D2D1_ANTIALIAS_MODE_ALIASED: D2D1_ANTIALIAS_MODE = D2D1_ANTIALIAS_MODE(1);
pub const D2D1_BITMAP_OPTIONS_NONE: i32 = 0;
pub const D2D1_DEVICE_CONTEXT_OPTIONS_NONE: i32 = 0;
pub const D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT: i32 = 4;
pub const D2D1_FACTORY_TYPE_SINGLE_THREADED: i32 = 0;
pub const D2D1_INTERPOLATION_MODE_LINEAR: i32 = 1;
pub const D2D1_LAYER_OPTIONS1_NONE: i32 = 0;
pub const D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE: i32 = 2;
pub const D2D1_UNIT_MODE_DIPS: i32 = 0;

pub const D3D_DRIVER_TYPE_HARDWARE: D3D_DRIVER_TYPE = D3D_DRIVER_TYPE(1);
pub const D3D_DRIVER_TYPE_WARP: D3D_DRIVER_TYPE = D3D_DRIVER_TYPE(5);
pub const D3D_FEATURE_LEVEL_9_1: D3D_FEATURE_LEVEL = D3D_FEATURE_LEVEL(0x9100);
pub const D3D_FEATURE_LEVEL_9_2: D3D_FEATURE_LEVEL = D3D_FEATURE_LEVEL(0x9200);
pub const D3D_FEATURE_LEVEL_9_3: D3D_FEATURE_LEVEL = D3D_FEATURE_LEVEL(0x9300);
pub const D3D_FEATURE_LEVEL_10_0: D3D_FEATURE_LEVEL = D3D_FEATURE_LEVEL(0xA000);
pub const D3D_FEATURE_LEVEL_10_1: D3D_FEATURE_LEVEL = D3D_FEATURE_LEVEL(0xA100);
pub const D3D_FEATURE_LEVEL_11_0: D3D_FEATURE_LEVEL = D3D_FEATURE_LEVEL(0xB000);
pub const D3D_FEATURE_LEVEL_11_1: D3D_FEATURE_LEVEL = D3D_FEATURE_LEVEL(0xB100);
pub const D3D11_CREATE_DEVICE_BGRA_SUPPORT: u32 = 32;
pub const D3D11_SDK_VERSION: u32 = 7;

pub const DWRITE_FACTORY_TYPE_SHARED: i32 = 0;
pub const DWRITE_FONT_STRETCH_NORMAL: i32 = 5;
pub const DWRITE_FONT_STYLE_NORMAL: i32 = 0;
pub const DWRITE_FONT_WEIGHT_REGULAR: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT(400);
pub const DWRITE_FONT_WEIGHT_SEMI_BOLD: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT(600);
pub const DWRITE_LINE_SPACING_METHOD_UNIFORM: i32 = 1;
pub const DWRITE_PARAGRAPH_ALIGNMENT_CENTER: i32 = 2;
pub const DWRITE_TEXT_ALIGNMENT_TRAILING: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT(1);
pub const DWRITE_TEXT_ALIGNMENT_CENTER: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT(2);
pub const DWRITE_TRIMMING_GRANULARITY_CHARACTER: i32 = 1;
pub const DWRITE_WORD_WRAPPING_WRAP: DWRITE_WORD_WRAPPING = DWRITE_WORD_WRAPPING(0);
pub const DWRITE_WORD_WRAPPING_NO_WRAP: DWRITE_WORD_WRAPPING = DWRITE_WORD_WRAPPING(1);
pub const DWRITE_WORD_WRAPPING_EMERGENCY_BREAK: DWRITE_WORD_WRAPPING = DWRITE_WORD_WRAPPING(2);

pub const DWMSBT_TABBEDWINDOW: i32 = 4;
pub const DWMWCP_DONOTROUND: i32 = 1;
pub const DWMWA_TRANSITIONS_FORCEDISABLED: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(3);
pub const DWMWA_EXTENDED_FRAME_BOUNDS: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(9);
pub const DWMWA_CLOAK: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(13);
pub const DWMWA_CLOAKED: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(14);
pub const DWMWA_USE_IMMERSIVE_DARK_MODE: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(20);
pub const DWMWA_WINDOW_CORNER_PREFERENCE: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(33);
pub const DWMWA_BORDER_COLOR: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(34);
pub const DWMWA_SYSTEMBACKDROP_TYPE: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(38);
pub const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

pub const DXGI_ALPHA_MODE_PREMULTIPLIED: i32 = 1;
pub const DXGI_FORMAT_B8G8R8A8_UNORM: i32 = 87;

pub const COLOR_WINDOW: SYS_COLOR_INDEX = SYS_COLOR_INDEX(5);
pub const COLOR_WINDOWFRAME: SYS_COLOR_INDEX = SYS_COLOR_INDEX(6);
pub const COLOR_WINDOWTEXT: SYS_COLOR_INDEX = SYS_COLOR_INDEX(8);
pub const COLOR_HIGHLIGHT: SYS_COLOR_INDEX = SYS_COLOR_INDEX(13);
pub const COLOR_HIGHLIGHTTEXT: SYS_COLOR_INDEX = SYS_COLOR_INDEX(14);
pub const COLOR_BTNFACE: SYS_COLOR_INDEX = SYS_COLOR_INDEX(15);
pub const COLOR_GRAYTEXT: SYS_COLOR_INDEX = SYS_COLOR_INDEX(17);
pub const COLOR_BTNTEXT: SYS_COLOR_INDEX = SYS_COLOR_INDEX(18);
pub const COLOR_HOTLIGHT: SYS_COLOR_INDEX = SYS_COLOR_INDEX(26);
pub const MONITOR_DEFAULTTONEAREST: u32 = 2;

pub const TOKEN_QUERY: u32 = 8;
pub const TokenUser: TOKEN_INFORMATION_CLASS = TOKEN_INFORMATION_CLASS(1);
pub const TokenElevation: TOKEN_INFORMATION_CLASS = TOKEN_INFORMATION_CLASS(20);

pub const FILE_ATTRIBUTE_READONLY: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(1);
pub const FILE_ATTRIBUTE_HIDDEN: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(2);
pub const FILE_ATTRIBUTE_SYSTEM: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(4);
pub const FILE_ATTRIBUTE_DIRECTORY: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(16);
pub const FILE_ATTRIBUTE_NORMAL: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(128);
pub const FILE_FLAG_BACKUP_SEMANTICS: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(0x0200_0000);
pub const FILE_FLAG_SEQUENTIAL_SCAN: FILE_FLAGS_AND_ATTRIBUTES = FILE_FLAGS_AND_ATTRIBUTES(0x0800_0000);
pub const FILE_NAME_NORMALIZED: GETFINALPATHNAMEBYHANDLE_FLAGS = GETFINALPATHNAMEBYHANDLE_FLAGS(0);
pub const VOLUME_NAME_DOS: GETFINALPATHNAMEBYHANDLE_FLAGS = GETFINALPATHNAMEBYHANDLE_FLAGS(0);
pub const FILE_SHARE_READ: FILE_SHARE_MODE = FILE_SHARE_MODE(1);
pub const FILE_SHARE_WRITE: FILE_SHARE_MODE = FILE_SHARE_MODE(2);
pub const FILE_SHARE_DELETE: FILE_SHARE_MODE = FILE_SHARE_MODE(4);
pub const FILE_TYPE_DISK: u32 = 1;
pub const FileAllocationInfo: i32 = 5;
pub const MOVEFILE_REPLACE_EXISTING: u32 = 1;
pub const OPEN_EXISTING: u32 = 3;
pub const REPLACEFILE_IGNORE_MERGE_ERRORS: REPLACE_FILE_FLAGS = REPLACE_FILE_FLAGS(2);
pub const REPLACEFILE_IGNORE_ACL_ERRORS: REPLACE_FILE_FLAGS = REPLACE_FILE_FLAGS(4);

pub const CLSCTX_INPROC_SERVER: u32 = 1;
pub const COINIT_APARTMENTTHREADED: u32 = 2;
pub const CF_TEXT: u32 = 1;
pub const CF_UNICODETEXT: u32 = 13;
pub const GMEM_MOVEABLE: u32 = 2;
pub const MEM_COMMIT: VIRTUAL_ALLOCATION_TYPE = VIRTUAL_ALLOCATION_TYPE(0x1000);
pub const MEM_RESERVE: VIRTUAL_ALLOCATION_TYPE = VIRTUAL_ALLOCATION_TYPE(0x2000);
pub const MEM_RELEASE: u32 = 0x8000;
pub const PAGE_READWRITE: u32 = 4;

pub const HKEY_CURRENT_USER: HKEY = HKEY(ptr::without_provenance_mut(0x8000_0001_u32 as i32 as isize as usize));
pub const RRF_RT_REG_BINARY: REG_ROUTINE_FLAGS = REG_ROUTINE_FLAGS(8);
pub const RRF_RT_REG_DWORD: REG_ROUTINE_FLAGS = REG_ROUTINE_FLAGS(16);

pub const MK_LBUTTON: MODIFIERKEYS_FLAGS = MODIFIERKEYS_FLAGS(1);
pub const MK_RBUTTON: MODIFIERKEYS_FLAGS = MODIFIERKEYS_FLAGS(2);
pub const MK_MBUTTON: MODIFIERKEYS_FLAGS = MODIFIERKEYS_FLAGS(0x10);
pub const HCF_HIGHCONTRASTON: u32 = 1;
pub const WM_MOUSELEAVE: u32 = 0x02A3;
pub const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: DPI_AWARENESS_CONTEXT = DPI_AWARENESS_CONTEXT(ptr::without_provenance_mut((-4isize) as usize));
pub const MDT_EFFECTIVE_DPI: i32 = 0;

pub const ATTR_TARGET_CONVERTED: u32 = 1;
pub const ATTR_TARGET_NOTCONVERTED: u32 = 3;
pub const CFS_POINT: u32 = 2;
pub const CFS_CANDIDATEPOS: u32 = 64;
pub const CPS_COMPLETE: NOTIFY_IME_INDEX = NOTIFY_IME_INDEX(1);
pub const CPS_CANCEL: NOTIFY_IME_INDEX = NOTIFY_IME_INDEX(4);
pub const GCS_COMPSTR: IME_COMPOSITION_STRING = IME_COMPOSITION_STRING(0x0008);
pub const GCS_COMPATTR: IME_COMPOSITION_STRING = IME_COMPOSITION_STRING(0x0010);
pub const GCS_COMPCLAUSE: IME_COMPOSITION_STRING = IME_COMPOSITION_STRING(0x0020);
pub const GCS_CURSORPOS: IME_COMPOSITION_STRING = IME_COMPOSITION_STRING(0x0080);
pub const GCS_RESULTSTR: IME_COMPOSITION_STRING = IME_COMPOSITION_STRING(0x0800);
pub const IMR_QUERYCHARPOSITION: u32 = 6;
pub const NI_COMPOSITIONSTR: u32 = 21;

pub const TME_LEAVE: TRACKMOUSEEVENT_FLAGS = TRACKMOUSEEVENT_FLAGS(2);
pub const TME_NONCLIENT: TRACKMOUSEEVENT_FLAGS = TRACKMOUSEEVENT_FLAGS(16);

pub const VK_LBUTTON: VIRTUAL_KEY = VIRTUAL_KEY(0x01);
pub const VK_RBUTTON: VIRTUAL_KEY = VIRTUAL_KEY(0x02);
pub const VK_BACK: VIRTUAL_KEY = VIRTUAL_KEY(0x08);
pub const VK_TAB: VIRTUAL_KEY = VIRTUAL_KEY(0x09);
pub const VK_RETURN: VIRTUAL_KEY = VIRTUAL_KEY(0x0D);
pub const VK_SHIFT: VIRTUAL_KEY = VIRTUAL_KEY(0x10);
pub const VK_CONTROL: VIRTUAL_KEY = VIRTUAL_KEY(0x11);
pub const VK_MENU: VIRTUAL_KEY = VIRTUAL_KEY(0x12);
pub const VK_ESCAPE: VIRTUAL_KEY = VIRTUAL_KEY(0x1B);
pub const VK_SPACE: VIRTUAL_KEY = VIRTUAL_KEY(0x20);
pub const VK_PRIOR: VIRTUAL_KEY = VIRTUAL_KEY(0x21);
pub const VK_NEXT: VIRTUAL_KEY = VIRTUAL_KEY(0x22);
pub const VK_END: VIRTUAL_KEY = VIRTUAL_KEY(0x23);
pub const VK_HOME: VIRTUAL_KEY = VIRTUAL_KEY(0x24);
pub const VK_LEFT: VIRTUAL_KEY = VIRTUAL_KEY(0x25);
pub const VK_UP: VIRTUAL_KEY = VIRTUAL_KEY(0x26);
pub const VK_RIGHT: VIRTUAL_KEY = VIRTUAL_KEY(0x27);
pub const VK_DOWN: VIRTUAL_KEY = VIRTUAL_KEY(0x28);
pub const VK_INSERT: VIRTUAL_KEY = VIRTUAL_KEY(0x2D);
pub const VK_DELETE: VIRTUAL_KEY = VIRTUAL_KEY(0x2E);
pub const VK_0: VIRTUAL_KEY = VIRTUAL_KEY(0x30);
pub const VK_1: VIRTUAL_KEY = VIRTUAL_KEY(0x31);
pub const VK_9: VIRTUAL_KEY = VIRTUAL_KEY(0x39);
pub const VK_LWIN: VIRTUAL_KEY = VIRTUAL_KEY(0x5B);
pub const VK_RWIN: VIRTUAL_KEY = VIRTUAL_KEY(0x5C);
pub const VK_APPS: VIRTUAL_KEY = VIRTUAL_KEY(0x5D);
pub const VK_NUMPAD0: VIRTUAL_KEY = VIRTUAL_KEY(0x60);
pub const VK_NUMPAD1: VIRTUAL_KEY = VIRTUAL_KEY(0x61);
pub const VK_NUMPAD9: VIRTUAL_KEY = VIRTUAL_KEY(0x69);
pub const VK_ADD: VIRTUAL_KEY = VIRTUAL_KEY(0x6B);
pub const VK_SUBTRACT: VIRTUAL_KEY = VIRTUAL_KEY(0x6D);
pub const VK_F3: VIRTUAL_KEY = VIRTUAL_KEY(0x72);
pub const VK_F4: VIRTUAL_KEY = VIRTUAL_KEY(0x73);
pub const VK_F5: VIRTUAL_KEY = VIRTUAL_KEY(0x74);
pub const VK_F10: VIRTUAL_KEY = VIRTUAL_KEY(0x79);
pub const VK_LSHIFT: VIRTUAL_KEY = VIRTUAL_KEY(0xA0);
pub const VK_RSHIFT: VIRTUAL_KEY = VIRTUAL_KEY(0xA1);
pub const VK_LCONTROL: VIRTUAL_KEY = VIRTUAL_KEY(0xA2);
pub const VK_RCONTROL: VIRTUAL_KEY = VIRTUAL_KEY(0xA3);
pub const VK_LMENU: VIRTUAL_KEY = VIRTUAL_KEY(0xA4);
pub const VK_RMENU: VIRTUAL_KEY = VIRTUAL_KEY(0xA5);
pub const VK_OEM_PLUS: VIRTUAL_KEY = VIRTUAL_KEY(0xBB);
pub const VK_OEM_MINUS: VIRTUAL_KEY = VIRTUAL_KEY(0xBD);
pub const VK_OEM_4: VIRTUAL_KEY = VIRTUAL_KEY(0xDB);
pub const VK_OEM_6: VIRTUAL_KEY = VIRTUAL_KEY(0xDD);
pub const VK_PACKET: VIRTUAL_KEY = VIRTUAL_KEY(0xE7);

pub const FOLDERID_Documents: GUID = GUID::from_u128(0xfdd39ad0_238f_46af_adb4_6c85480369c7);
pub const FileOpenDialog: GUID = GUID::from_u128(0xdc1c5a9c_e88a_4dde_a5a1_60f82a20aef7);
pub const FileSaveDialog: GUID = GUID::from_u128(0xc0b4e2f3_ba21_4773_8dba_335ec946eb8b);
pub const FOS_OVERWRITEPROMPT: FILEOPENDIALOGOPTIONS = FILEOPENDIALOGOPTIONS(0x0002);
pub const FOS_FORCEFILESYSTEM: FILEOPENDIALOGOPTIONS = FILEOPENDIALOGOPTIONS(0x0040);
pub const FOS_ALLOWMULTISELECT: FILEOPENDIALOGOPTIONS = FILEOPENDIALOGOPTIONS(0x0200);
pub const FOS_PATHMUSTEXIST: FILEOPENDIALOGOPTIONS = FILEOPENDIALOGOPTIONS(0x0800);
pub const FOS_FILEMUSTEXIST: FILEOPENDIALOGOPTIONS = FILEOPENDIALOGOPTIONS(0x1000);
pub const KF_FLAG_DEFAULT: i32 = 0;
pub const SIGDN_FILESYSPATH: i32 = 0x8005_8000_u32 as i32;

pub const GUI_INMOVESIZE: u32 = 2;
pub const GWL_EXSTYLE: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(-20);
pub const GWLP_USERDATA: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(-21);

pub const HTTRANSPARENT: i32 = -1;
pub const HTCLIENT: u32 = 1;
pub const HTCAPTION: u32 = 2;
pub const HTMINBUTTON: u32 = 8;
pub const HTMAXBUTTON: u32 = 9;
pub const HTLEFT: u32 = 10;
pub const HTRIGHT: u32 = 11;
pub const HTTOP: u32 = 12;
pub const HTTOPLEFT: u32 = 13;
pub const HTTOPRIGHT: u32 = 14;
pub const HTBOTTOM: u32 = 15;
pub const HTBOTTOMLEFT: u32 = 16;
pub const HTBOTTOMRIGHT: u32 = 17;
pub const HTCLOSE: u32 = 20;

pub const HWND_TOPMOST: HWND = HWND(ptr::without_provenance_mut((-1isize) as usize));
pub const HWND_MESSAGE: HWND = HWND(ptr::without_provenance_mut((-3isize) as usize));
pub const IDC_ARROW: PCWSTR = PCWSTR(ptr::without_provenance(32512));
pub const IDC_IBEAM: PCWSTR = PCWSTR(ptr::without_provenance(32513));
pub const IMAGE_ICON: u32 = 1;
pub const INFINITE: u32 = 0xFFFF_FFFF;
pub const LR_DEFAULTSIZE: IMAGE_FLAGS = IMAGE_FLAGS(0x0040);
pub const LR_SHARED: IMAGE_FLAGS = IMAGE_FLAGS(0x8000);
pub const LWA_ALPHA: u32 = 2;
pub const MA_NOACTIVATE: u32 = 3;
pub const MB_OK: MESSAGEBOX_STYLE = MESSAGEBOX_STYLE(0);
pub const MB_ICONERROR: MESSAGEBOX_STYLE = MESSAGEBOX_STYLE(0x10);
pub const MWMO_INPUTAVAILABLE: u32 = 0x0004;
pub const PM_NOREMOVE: u32 = 0;
pub const PM_REMOVE: u32 = 1;
pub const QS_ALLINPUT: u32 = 0x04FF;
pub const SC_MOVE: u32 = 0xF010;
pub const SC_MINIMIZE: u32 = 0xF020;
pub const SC_MAXIMIZE: u32 = 0xF030;
pub const SC_RESTORE: u32 = 0xF120;
pub const SIZE_MINIMIZED: u32 = 1;
pub const SMTO_BLOCK: SEND_MESSAGE_TIMEOUT_FLAGS = SEND_MESSAGE_TIMEOUT_FLAGS(1);
pub const SMTO_ABORTIFHUNG: SEND_MESSAGE_TIMEOUT_FLAGS = SEND_MESSAGE_TIMEOUT_FLAGS(2);
pub const SM_SWAPBUTTON: SYSTEM_METRICS_INDEX = SYSTEM_METRICS_INDEX(23);
pub const SM_CXFRAME: SYSTEM_METRICS_INDEX = SYSTEM_METRICS_INDEX(32);
pub const SM_CYFRAME: SYSTEM_METRICS_INDEX = SYSTEM_METRICS_INDEX(33);
pub const SM_CXDOUBLECLK: SYSTEM_METRICS_INDEX = SYSTEM_METRICS_INDEX(36);
pub const SM_CYDOUBLECLK: SYSTEM_METRICS_INDEX = SYSTEM_METRICS_INDEX(37);
pub const SM_CXSMICON: SYSTEM_METRICS_INDEX = SYSTEM_METRICS_INDEX(49);
pub const SM_CYSMICON: SYSTEM_METRICS_INDEX = SYSTEM_METRICS_INDEX(50);
pub const SM_CXPADDEDBORDER: SYSTEM_METRICS_INDEX = SYSTEM_METRICS_INDEX(92);
pub const SPI_GETHIGHCONTRAST: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(66);
pub const SPI_GETMOUSEHOVERTIME: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(102);
pub const SPI_GETWHEELSCROLLLINES: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(104);
pub const SPI_GETMENUSHOWDELAY: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(106);
pub const SPI_GETWHEELSCROLLCHARS: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(108);
pub const SPI_GETCLIENTAREAANIMATION: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(0x1042);
pub const SPI_GETCARETWIDTH: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(0x2006);
pub const SPI_GETCARETTIMEOUT: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(0x2022);
pub const SWP_NOSIZE: SET_WINDOW_POS_FLAGS = SET_WINDOW_POS_FLAGS(0x0001);
pub const SWP_NOMOVE: SET_WINDOW_POS_FLAGS = SET_WINDOW_POS_FLAGS(0x0002);
pub const SWP_NOZORDER: SET_WINDOW_POS_FLAGS = SET_WINDOW_POS_FLAGS(0x0004);
pub const SWP_NOACTIVATE: SET_WINDOW_POS_FLAGS = SET_WINDOW_POS_FLAGS(0x0010);
pub const SWP_FRAMECHANGED: SET_WINDOW_POS_FLAGS = SET_WINDOW_POS_FLAGS(0x0020);
pub const SWP_SHOWWINDOW: SET_WINDOW_POS_FLAGS = SET_WINDOW_POS_FLAGS(0x0040);
pub const SWP_HIDEWINDOW: SET_WINDOW_POS_FLAGS = SET_WINDOW_POS_FLAGS(0x0080);
pub const SW_HIDE: SHOW_WINDOW_CMD = SHOW_WINDOW_CMD(0);
pub const SW_SHOWNORMAL: SHOW_WINDOW_CMD = SHOW_WINDOW_CMD(1);
pub const SW_SHOWMAXIMIZED: SHOW_WINDOW_CMD = SHOW_WINDOW_CMD(3);
pub const SW_SHOWNOACTIVATE: SHOW_WINDOW_CMD = SHOW_WINDOW_CMD(4);
pub const SW_RESTORE: SHOW_WINDOW_CMD = SHOW_WINDOW_CMD(9);
pub const WAIT_FAILED: u32 = 0xFFFF_FFFF;
pub const WPF_RESTORETOMAXIMIZED: u32 = 2;
pub const WS_EX_TOPMOST: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0x0000_0008);
pub const WS_EX_TRANSPARENT: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0x0000_0020);
pub const WS_EX_TOOLWINDOW: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0x0000_0080);
pub const WS_EX_APPWINDOW: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0x0004_0000);
pub const WS_EX_LAYERED: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0x0008_0000);
pub const WS_EX_NOREDIRECTIONBITMAP: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0x0020_0000);
pub const WS_EX_NOACTIVATE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0x0800_0000);
pub const WS_MAXIMIZEBOX: WINDOW_STYLE = WINDOW_STYLE(0x0001_0000);
pub const WS_MINIMIZEBOX: WINDOW_STYLE = WINDOW_STYLE(0x0002_0000);
pub const WS_THICKFRAME: WINDOW_STYLE = WINDOW_STYLE(0x0004_0000);
pub const WS_SYSMENU: WINDOW_STYLE = WINDOW_STYLE(0x0008_0000);
pub const WS_POPUP: WINDOW_STYLE = WINDOW_STYLE(0x8000_0000);

pub const WM_DESTROY: u32 = 0x0002;
pub const WM_MOVE: u32 = 0x0003;
pub const WM_SIZE: u32 = 0x0005;
pub const WM_ACTIVATE: u32 = 0x0006;
pub const WM_SETFOCUS: u32 = 0x0007;
pub const WM_KILLFOCUS: u32 = 0x0008;
pub const WM_PAINT: u32 = 0x000F;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_QUERYENDSESSION: u32 = 0x0011;
pub const WM_QUIT: u32 = 0x0012;
pub const WM_ERASEBKGND: u32 = 0x0014;
pub const WM_SYSCOLORCHANGE: u32 = 0x0015;
pub const WM_ENDSESSION: u32 = 0x0016;
pub const WM_SETTINGCHANGE: u32 = 0x001A;
pub const WM_CANCELMODE: u32 = 0x001F;
pub const WM_SETCURSOR: u32 = 0x0020;
pub const WM_MOUSEACTIVATE: u32 = 0x0021;
pub const WM_GETMINMAXINFO: u32 = 0x0024;
pub const WM_COPYDATA: u32 = 0x004A;
pub const WM_NCCREATE: u32 = 0x0081;
pub const WM_NCDESTROY: u32 = 0x0082;
pub const WM_NCCALCSIZE: u32 = 0x0083;
pub const WM_NCHITTEST: u32 = 0x0084;
pub const WM_NCMOUSEMOVE: u32 = 0x00A0;
pub const WM_NCLBUTTONDOWN: u32 = 0x00A1;
pub const WM_NCLBUTTONUP: u32 = 0x00A2;
pub const WM_NCLBUTTONDBLCLK: u32 = 0x00A3;
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_CHAR: u32 = 0x0102;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_SYSCHAR: u32 = 0x0106;
pub const WM_IME_STARTCOMPOSITION: u32 = 0x010D;
pub const WM_IME_ENDCOMPOSITION: u32 = 0x010E;
pub const WM_IME_COMPOSITION: u32 = 0x010F;
pub const WM_SYSCOMMAND: u32 = 0x0112;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MBUTTONDOWN: u32 = 0x0207;
pub const WM_MBUTTONUP: u32 = 0x0208;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_MOUSEHWHEEL: u32 = 0x020E;
pub const WM_ENTERMENULOOP: u32 = 0x0211;
pub const WM_EXITMENULOOP: u32 = 0x0212;
pub const WM_CAPTURECHANGED: u32 = 0x0215;
pub const WM_MOVING: u32 = 0x0216;
pub const WM_ENTERSIZEMOVE: u32 = 0x0231;
pub const WM_EXITSIZEMOVE: u32 = 0x0232;
pub const WM_DROPFILES: u32 = 0x0233;
pub const WM_IME_REQUEST: u32 = 0x0288;
pub const WM_NCMOUSELEAVE: u32 = 0x02A2;
pub const WM_DPICHANGED: u32 = 0x02E0;
pub const WM_DESTROYCLIPBOARD: u32 = 0x0307;
pub const WM_THEMECHANGED: u32 = 0x031A;
pub const WM_DWMCOLORIZATIONCOLORCHANGED: u32 = 0x0320;
pub const WM_APP: u32 = 0x8000;

mod ffi {
    use super::*;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CloseHandle(hobject: HANDLE) -> BOOL;
        pub fn CloseThreadpoolWork(pwk: PTP_WORK);
        pub fn CreateEventW(lpeventattributes: *const c_void, bmanualreset: BOOL, binitialstate: BOOL, lpname: PCWSTR) -> HANDLE;
        pub fn CreateFileW(lpfilename: PCWSTR, dwdesiredaccess: u32, dwsharemode: FILE_SHARE_MODE, lpsecurityattributes: *const c_void, dwcreationdisposition: u32, dwflagsandattributes: FILE_FLAGS_AND_ATTRIBUTES, htemplatefile: HANDLE) -> HANDLE;
        pub fn CreateMutexW(lpmutexattributes: *const c_void, binitialowner: BOOL, lpname: PCWSTR) -> HANDLE;
        pub fn CreateThreadpoolWork(pfnwk: PTP_WORK_CALLBACK, pv: *mut c_void, pcbe: *const c_void) -> PTP_WORK;
        pub fn GetACP() -> u32;
        pub fn GetCPInfo(codepage: u32, lpcpinfo: *mut CPINFO) -> BOOL;
        pub fn GetCurrentProcess() -> HANDLE;
        pub fn GetCurrentThreadId() -> u32;
        pub fn GetDateFormatEx(lplocalename: PCWSTR, dwflags: u32, lpdate: *const c_void, lpformat: PCWSTR, lpdatestr: PWSTR, cchdate: i32, lpcalendar: PCWSTR) -> i32;
        pub fn GetFileInformationByHandle(hfile: HANDLE, lpfileinformation: *mut BY_HANDLE_FILE_INFORMATION) -> BOOL;
        pub fn GetFileType(hfile: HANDLE) -> u32;
        pub fn GetFinalPathNameByHandleW(hfile: HANDLE, lpszfilepath: PWSTR, cchfilepath: u32, dwflags: GETFINALPATHNAMEBYHANDLE_FLAGS) -> u32;
        pub fn GetLastError() -> WIN32_ERROR;
        pub fn GetModuleHandleW(lpmodulename: PCWSTR) -> HMODULE;
        pub fn GetTimeFormatEx(lplocalename: PCWSTR, dwflags: u32, lptime: *const c_void, lpformat: PCWSTR, lptimestr: PWSTR, cchtime: i32) -> i32;
        pub fn GlobalAlloc(uflags: u32, dwbytes: usize) -> HGLOBAL;
        pub fn GlobalFree(hmem: HGLOBAL) -> HGLOBAL;
        pub fn GlobalLock(hmem: HGLOBAL) -> *mut c_void;
        pub fn GlobalSize(hmem: HGLOBAL) -> usize;
        pub fn GlobalUnlock(hmem: HGLOBAL) -> BOOL;
        pub fn IsDBCSLeadByteEx(codepage: u32, testchar: u8) -> BOOL;
        pub fn LocalFree(hmem: HLOCAL) -> HLOCAL;
        pub fn MoveFileExW(lpexistingfilename: PCWSTR, lpnewfilename: PCWSTR, dwflags: u32) -> BOOL;
        pub fn MultiByteToWideChar(codepage: u32, dwflags: u32, lpmultibytestr: *const u8, cbmultibyte: i32, lpwidecharstr: PWSTR, cchwidechar: i32) -> i32;
        pub fn ReplaceFileW(lpreplacedfilename: PCWSTR, lpreplacementfilename: PCWSTR, lpbackupfilename: PCWSTR, dwreplaceflags: REPLACE_FILE_FLAGS, lpexclude: *const c_void, lpreserved: *const c_void) -> BOOL;
        pub fn SetEvent(hevent: HANDLE) -> BOOL;
        pub fn SetFileAttributesW(lpfilename: PCWSTR, dwfileattributes: FILE_FLAGS_AND_ATTRIBUTES) -> BOOL;
        pub fn SetFileInformationByHandle(hfile: HANDLE, fileinformationclass: i32, lpfileinformation: *const c_void, dwbuffersize: u32) -> BOOL;
        pub fn SetLastError(dwerrcode: WIN32_ERROR);
        pub fn SubmitThreadpoolWork(pwk: PTP_WORK);
        pub fn TrySubmitThreadpoolCallback(pfns: PTP_SIMPLE_CALLBACK, pv: *mut c_void, pcbe: *const c_void) -> BOOL;
        pub fn VirtualAlloc(lpaddress: *const c_void, dwsize: usize, flallocationtype: VIRTUAL_ALLOCATION_TYPE, flprotect: u32) -> *mut c_void;
        pub fn VirtualFree(lpaddress: *mut c_void, dwsize: usize, dwfreetype: u32) -> BOOL;
        pub fn WaitForThreadpoolWorkCallbacks(pwk: PTP_WORK, fcancelpendingcallbacks: BOOL);
        pub fn WideCharToMultiByte(codepage: u32, dwflags: u32, lpwidecharstr: PCWSTR, cchwidechar: i32, lpmultibytestr: *mut u8, cbmultibyte: i32, lpdefaultchar: *const u8, lpuseddefaultchar: *mut BOOL) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn AllowSetForegroundWindow(dwprocessid: u32) -> BOOL;
        pub fn ClientToScreen(hwnd: HWND, lppoint: *mut POINT) -> BOOL;
        pub fn CloseClipboard() -> BOOL;
        pub fn CreateCaret(hwnd: HWND, hbitmap: HBITMAP, nwidth: i32, nheight: i32) -> BOOL;
        pub fn CreateWindowExW(dwexstyle: WINDOW_EX_STYLE, lpclassname: PCWSTR, lpwindowname: PCWSTR, dwstyle: WINDOW_STYLE, x: i32, y: i32, nwidth: i32, nheight: i32, hwndparent: HWND, hmenu: HMENU, hinstance: HINSTANCE, lpparam: *const c_void) -> HWND;
        pub fn DefWindowProcW(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT;
        pub fn DestroyCaret() -> BOOL;
        pub fn DestroyWindow(hwnd: HWND) -> BOOL;
        pub fn DispatchMessageW(lpmsg: *const MSG) -> LRESULT;
        pub fn EmptyClipboard() -> BOOL;
        pub fn EnableWindow(hwnd: HWND, benable: BOOL) -> BOOL;
        pub fn EnumThreadWindows(dwthreadid: u32, lpfn: WNDENUMPROC, lparam: LPARAM) -> BOOL;
        pub fn EnumWindows(lpenumfunc: WNDENUMPROC, lparam: LPARAM) -> BOOL;
        pub fn FindWindowExW(hwndparent: HWND, hwndchildafter: HWND, lpszclass: PCWSTR, lpszwindow: PCWSTR) -> HWND;
        pub fn GetActiveWindow() -> HWND;
        pub fn GetAsyncKeyState(vkey: i32) -> i16;
        pub fn GetCapture() -> HWND;
        pub fn GetCaretBlinkTime() -> u32;
        pub fn GetClientRect(hwnd: HWND, lprect: *mut RECT) -> BOOL;
        pub fn GetClipboardData(uformat: u32) -> HANDLE;
        pub fn GetCursorPos(lppoint: *mut POINT) -> BOOL;
        pub fn GetDoubleClickTime() -> u32;
        pub fn GetDpiForWindow(hwnd: HWND) -> u32;
        pub fn GetFocus() -> HWND;
        pub fn GetGUIThreadInfo(idthread: u32, pgui: *mut GUITHREADINFO) -> BOOL;
        pub fn GetKeyState(nvirtkey: i32) -> i16;
        pub fn GetMessagePos() -> u32;
        pub fn GetMessageTime() -> i32;
        pub fn GetMessageW(lpmsg: *mut MSG, hwnd: HWND, wmsgfiltermin: u32, wmsgfiltermax: u32) -> BOOL;
        pub fn GetMonitorInfoW(hmonitor: HMONITOR, lpmi: *mut MONITORINFO) -> BOOL;
        pub fn GetSysColor(nindex: SYS_COLOR_INDEX) -> u32;
        pub fn GetSystemMetrics(nindex: SYSTEM_METRICS_INDEX) -> i32;
        pub fn GetSystemMetricsForDpi(nindex: SYSTEM_METRICS_INDEX, dpi: u32) -> i32;
        pub fn GetWindowLongPtrW(hwnd: HWND, nindex: WINDOW_LONG_PTR_INDEX) -> isize;
        pub fn GetWindowLongW(hwnd: HWND, nindex: WINDOW_LONG_PTR_INDEX) -> i32;
        pub fn GetWindowPlacement(hwnd: HWND, lpwndpl: *mut WINDOWPLACEMENT) -> BOOL;
        pub fn GetWindowRect(hwnd: HWND, lprect: *mut RECT) -> BOOL;
        pub fn GetWindowTextLengthW(hwnd: HWND) -> i32;
        pub fn GetWindowThreadProcessId(hwnd: HWND, lpdwprocessid: *mut u32) -> u32;
        pub fn IsClipboardFormatAvailable(format: u32) -> BOOL;
        pub fn IsIconic(hwnd: HWND) -> BOOL;
        pub fn IsWindow(hwnd: HWND) -> BOOL;
        pub fn IsWindowEnabled(hwnd: HWND) -> BOOL;
        pub fn IsWindowVisible(hwnd: HWND) -> BOOL;
        pub fn IsZoomed(hwnd: HWND) -> BOOL;
        pub fn KillTimer(hwnd: HWND, uidevent: usize) -> BOOL;
        pub fn LoadCursorW(hinstance: HINSTANCE, lpcursorname: PCWSTR) -> HCURSOR;
        pub fn LoadImageW(hinst: HINSTANCE, name: PCWSTR, r#type: u32, cx: i32, cy: i32, fuload: IMAGE_FLAGS) -> HANDLE;
        pub fn MessageBoxW(hwnd: HWND, lptext: PCWSTR, lpcaption: PCWSTR, utype: MESSAGEBOX_STYLE) -> i32;
        pub fn MonitorFromPoint(pt: POINT, dwflags: u32) -> HMONITOR;
        pub fn MsgWaitForMultipleObjectsEx(ncount: u32, phandles: *const HANDLE, dwmilliseconds: u32, dwwakemask: u32, dwflags: u32) -> u32;
        pub fn OpenClipboard(hwndnewowner: HWND) -> BOOL;
        pub fn PeekMessageW(lpmsg: *mut MSG, hwnd: HWND, wmsgfiltermin: u32, wmsgfiltermax: u32, wremovemsg: u32) -> BOOL;
        pub fn PostMessageW(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> BOOL;
        pub fn PostQuitMessage(nexitcode: i32);
        pub fn RegisterClassExW(wc: *const WNDCLASSEXW) -> u16;
        pub fn ReleaseCapture() -> BOOL;
        pub fn ScreenToClient(hwnd: HWND, lppoint: *mut POINT) -> BOOL;
        pub fn SendMessageTimeoutW(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, fuflags: SEND_MESSAGE_TIMEOUT_FLAGS, utimeout: u32, lpdwresult: *mut usize) -> LRESULT;
        pub fn SetCapture(hwnd: HWND) -> HWND;
        pub fn SetCaretPos(x: i32, y: i32) -> BOOL;
        pub fn SetClipboardData(uformat: u32, hmem: HANDLE) -> HANDLE;
        pub fn SetCursor(hcursor: HCURSOR) -> HCURSOR;
        pub fn SetForegroundWindow(hwnd: HWND) -> BOOL;
        pub fn SetLayeredWindowAttributes(hwnd: HWND, crkey: u32, balpha: u8, dwflags: u32) -> BOOL;
        pub fn SetProcessDpiAwarenessContext(value: DPI_AWARENESS_CONTEXT) -> BOOL;
        pub fn SetTimer(hwnd: HWND, nidevent: usize, uelapse: u32, lptimerfunc: TIMERPROC) -> usize;
        pub fn SetWindowLongPtrW(hwnd: HWND, nindex: WINDOW_LONG_PTR_INDEX, dwnewlong: isize) -> isize;
        pub fn SetWindowPlacement(hwnd: HWND, lpwndpl: *const WINDOWPLACEMENT) -> BOOL;
        pub fn SetWindowPos(hwnd: HWND, hwndinsertafter: HWND, x: i32, y: i32, cx: i32, cy: i32, uflags: SET_WINDOW_POS_FLAGS) -> BOOL;
        pub fn SetWindowTextW(hwnd: HWND, lpstring: PCWSTR) -> BOOL;
        pub fn ShowWindow(hwnd: HWND, ncmdshow: SHOW_WINDOW_CMD) -> BOOL;
        pub fn ShutdownBlockReasonCreate(hwnd: HWND, pwszreason: PCWSTR) -> BOOL;
        pub fn ShutdownBlockReasonDestroy(hwnd: HWND) -> BOOL;
        pub fn SystemParametersInfoW(uiaction: SYSTEM_PARAMETERS_INFO_ACTION, uiparam: u32, pvparam: *mut c_void, fwinini: u32) -> BOOL;
        pub fn TrackMouseEvent(lpeventtrack: *mut TRACKMOUSEEVENT) -> BOOL;
        pub fn TranslateMessage(lpmsg: *const MSG) -> BOOL;
        pub fn UnregisterClassW(lpclassname: PCWSTR, hinstance: HINSTANCE) -> BOOL;
        pub fn ValidateRect(hwnd: HWND, lprect: *const RECT) -> BOOL;
        pub fn WindowFromPoint(point: POINT) -> HWND;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        pub fn ConvertSidToStringSidW(sid: PSID, stringsid: *mut PWSTR) -> BOOL;
        pub fn GetTokenInformation(tokenhandle: HANDLE, tokeninformationclass: TOKEN_INFORMATION_CLASS, tokeninformation: *mut c_void, tokeninformationlength: u32, returnlength: *mut u32) -> BOOL;
        pub fn OpenProcessToken(processhandle: HANDLE, desiredaccess: u32, tokenhandle: *mut HANDLE) -> BOOL;
        pub fn RegGetValueW(hkey: HKEY, lpsubkey: PCWSTR, lpvalue: PCWSTR, dwflags: REG_ROUTINE_FLAGS, pdwtype: *mut u32, pvdata: *mut c_void, pcbdata: *mut u32) -> WIN32_ERROR;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        pub fn CoCreateInstance(rclsid: *const GUID, punkouter: *mut c_void, dwclscontext: u32, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT;
        pub fn CoInitializeEx(pvreserved: *const c_void, dwcoinit: u32) -> HRESULT;
        pub fn CoTaskMemFree(pv: *const c_void);
        pub fn CoUninitialize();
        pub fn OleInitialize(pvreserved: *const c_void) -> HRESULT;
        pub fn OleUninitialize();
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        pub fn DragAcceptFiles(hwnd: HWND, faccept: BOOL);
        pub fn DragFinish(hdrop: HDROP);
        pub fn DragQueryFileW(hdrop: HDROP, ifile: u32, lpszfile: PWSTR, cch: u32) -> u32;
        pub fn SHCreateItemFromParsingName(pszpath: PCWSTR, pbc: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT;
        pub fn SHGetKnownFolderItem(rfid: *const GUID, flags: i32, htoken: HANDLE, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT;
    }

    #[link(name = "imm32")]
    unsafe extern "system" {
        pub fn ImmGetCompositionStringW(himc: HIMC, flag: IME_COMPOSITION_STRING, lpbuf: *mut c_void, dwbuflen: u32) -> i32;
        pub fn ImmGetContext(hwnd: HWND) -> HIMC;
        pub fn ImmNotifyIME(himc: HIMC, dwaction: u32, dwindex: NOTIFY_IME_INDEX, dwvalue: u32) -> BOOL;
        pub fn ImmReleaseContext(hwnd: HWND, himc: HIMC) -> BOOL;
        pub fn ImmSetCandidateWindow(himc: HIMC, lpcandidate: *const CANDIDATEFORM) -> BOOL;
        pub fn ImmSetCompositionWindow(himc: HIMC, lpcompform: *const COMPOSITIONFORM) -> BOOL;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        pub fn DwmExtendFrameIntoClientArea(hwnd: HWND, pmarinset: *const MARGINS) -> HRESULT;
        pub fn DwmFlush() -> HRESULT;
        pub fn DwmGetWindowAttribute(hwnd: HWND, dwattribute: u32, pvattribute: *mut c_void, cbattribute: u32) -> HRESULT;
        pub fn DwmSetWindowAttribute(hwnd: HWND, dwattribute: u32, pvattribute: *const c_void, cbattribute: u32) -> HRESULT;
    }

    #[link(name = "d3d11")]
    unsafe extern "system" {
        pub fn D3D11CreateDevice(padapter: *mut c_void, drivertype: D3D_DRIVER_TYPE, software: HMODULE, flags: u32, pfeaturelevels: *const D3D_FEATURE_LEVEL, featurelevels: u32, sdkversion: u32, ppdevice: *mut *mut c_void, pfeaturelevel: *mut D3D_FEATURE_LEVEL, ppimmediatecontext: *mut *mut c_void) -> HRESULT;
    }

    #[link(name = "d2d1")]
    unsafe extern "system" {
        pub fn D2D1CreateFactory(factorytype: i32, riid: *const GUID, pfactoryoptions: *const c_void, ppifactory: *mut *mut c_void) -> HRESULT;
    }

    #[link(name = "dcomp")]
    unsafe extern "system" {
        pub fn DCompositionCreateDevice2(renderingdevice: *mut c_void, iid: *const GUID, dcompositiondevice: *mut *mut c_void) -> HRESULT;
    }

    #[link(name = "dwrite")]
    unsafe extern "system" {
        pub fn DWriteCreateFactory(factorytype: i32, iid: *const GUID, factory: *mut *mut c_void) -> HRESULT;
    }

    #[link(name = "shcore")]
    unsafe extern "system" {
        pub fn GetDpiForMonitor(hmonitor: HMONITOR, dpitype: i32, dpix: *mut u32, dpiy: *mut u32) -> HRESULT;
    }
}

pub use ffi::{
    ClientToScreen, CloseThreadpoolWork, CoUninitialize, DefWindowProcW,
    DispatchMessageW, DragFinish, EnumThreadWindows, EnumWindows, GetACP, GetActiveWindow,
    GetAsyncKeyState, GetCapture, GetCaretBlinkTime,
    GetCurrentProcess, GetCurrentThreadId, GetDoubleClickTime, GetDpiForWindow, GetFileType,
    GetFocus, GetKeyState, GetLastError, GetMessagePos, GetMessageTime, GetMonitorInfoW, GetSysColor,
    GetSystemMetrics,
    GetSystemMetricsForDpi, GetWindowLongPtrW, GetWindowLongW, GetWindowTextLengthW, GlobalLock,
    GlobalSize, ImmNotifyIME, ImmSetCandidateWindow, ImmSetCompositionWindow, IsIconic,
    IsWindowEnabled, IsWindowVisible, IsZoomed,
    MonitorFromPoint, MsgWaitForMultipleObjectsEx, OleUninitialize, PostQuitMessage, RegisterClassExW, ScreenToClient,
    SetCapture, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, SubmitThreadpoolWork,
    TranslateMessage, WindowFromPoint,
};

#[inline]
fn bool_ok(b: BOOL) -> Result<()> {
    if b.as_bool() { Ok(()) } else { Err(Error::from_thread()) }
}

pub unsafe fn CloseHandle(h: HANDLE) -> Result<()> { bool_ok(unsafe { ffi::CloseHandle(h) }) }
pub unsafe fn CreateEventW(manual_reset: bool, initial_state: bool, name: Option<PCWSTR>) -> Result<HANDLE> {
    let h = unsafe { ffi::CreateEventW(ptr::null(), BOOL::from(manual_reset), BOOL::from(initial_state), name.unwrap_or_default()) };
    if h.is_invalid() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn CreateFileW(filename: PCWSTR, access: u32, share: FILE_SHARE_MODE, disp: u32, flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<HANDLE> {
    let h = unsafe { ffi::CreateFileW(filename, access, share, ptr::null(), disp, flags, HANDLE::default()) };
    if h.is_invalid() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn CreateMutexW(owner: bool, name: PCWSTR) -> Result<HANDLE> {
    let h = unsafe { ffi::CreateMutexW(ptr::null(), BOOL::from(owner), name) };
    if h.is_invalid() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn CreateThreadpoolWork(cb: PTP_WORK_CALLBACK, ctx: Option<*mut c_void>, env: Option<*const c_void>) -> Result<PTP_WORK> {
    let w = unsafe { ffi::CreateThreadpoolWork(cb, ctx.unwrap_or(ptr::null_mut()), env.unwrap_or(ptr::null())) };
    if w.0.is_null() { Err(Error::from_thread()) } else { Ok(w) }
}
pub unsafe fn GetCPInfo(cp: u32, info: *mut CPINFO) -> Result<()> { bool_ok(unsafe { ffi::GetCPInfo(cp, info) }) }
pub unsafe fn GetDateFormatEx(locale: Option<PCWSTR>, flags: u32, date: Option<*const c_void>, fmt: Option<PCWSTR>, out: Option<&mut [u16]>, cal: Option<PCWSTR>) -> i32 {
    let (p, n) = match out {
        None => (PWSTR::null(), 0),
        Some([]) => return 0,
        Some(s) => (PWSTR(s.as_mut_ptr()), i32::try_from(s.len()).unwrap_or(i32::MAX)),
    };
    unsafe { ffi::GetDateFormatEx(locale.unwrap_or_default(), flags, date.unwrap_or(ptr::null()), fmt.unwrap_or_default(), p, n, cal.unwrap_or_default()) }
}
pub unsafe fn GetFileInformationByHandle(h: HANDLE, info: *mut BY_HANDLE_FILE_INFORMATION) -> Result<()> { bool_ok(unsafe { ffi::GetFileInformationByHandle(h, info) }) }
pub unsafe fn GetFinalPathNameByHandleW(h: HANDLE, out: &mut [u16], flags: GETFINALPATHNAMEBYHANDLE_FLAGS) -> u32 {
    let n = u32::try_from(out.len()).unwrap_or(u32::MAX);
    unsafe { ffi::GetFinalPathNameByHandleW(h, PWSTR(out.as_mut_ptr()), n, flags) }
}
pub unsafe fn GetModuleHandleW(name: Option<PCWSTR>) -> Result<HMODULE> {
    let h = unsafe { ffi::GetModuleHandleW(name.unwrap_or_default()) };
    if h.0.is_null() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn GetTimeFormatEx(locale: Option<PCWSTR>, flags: u32, time: Option<*const c_void>, fmt: Option<PCWSTR>, out: Option<&mut [u16]>) -> i32 {
    let (p, n) = match out {
        None => (PWSTR::null(), 0),
        Some([]) => return 0,
        Some(s) => (PWSTR(s.as_mut_ptr()), i32::try_from(s.len()).unwrap_or(i32::MAX)),
    };
    unsafe { ffi::GetTimeFormatEx(locale.unwrap_or_default(), flags, time.unwrap_or(ptr::null()), fmt.unwrap_or_default(), p, n) }
}
pub unsafe fn GlobalAlloc(flags: u32, bytes: usize) -> Result<HGLOBAL> {
    let h = unsafe { ffi::GlobalAlloc(flags, bytes) };
    if h.0.is_null() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn GlobalFree(hmem: Option<HGLOBAL>) -> Result<HGLOBAL> {
    let h = unsafe { ffi::GlobalFree(hmem.unwrap_or_default()) };
    if h.0.is_null() { Ok(h) } else { Err(Error::from_thread()) }
}
pub unsafe fn GlobalUnlock(hmem: HGLOBAL) -> Result<()> {
    // SAFETY: Clear thread last-error first; GlobalUnlock leaves it untouched when lock count hits 0.
    unsafe { ffi::SetLastError(ERROR_SUCCESS) };
    let ok = unsafe { ffi::GlobalUnlock(hmem) };
    if ok.as_bool() {
        Ok(())
    } else {
        let err = unsafe { ffi::GetLastError() };
        if err == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(Error(err.to_hresult()))
        }
    }
}
pub unsafe fn IsDBCSLeadByteEx(cp: u32, ch: u8) -> bool { unsafe { ffi::IsDBCSLeadByteEx(cp, ch) }.as_bool() }
pub unsafe fn LocalFree(hmem: Option<HLOCAL>) -> HLOCAL { unsafe { ffi::LocalFree(hmem.unwrap_or_default()) } }
pub unsafe fn MoveFileExW(existing: PCWSTR, new_name: PCWSTR, flags: u32) -> Result<()> { bool_ok(unsafe { ffi::MoveFileExW(existing, new_name, flags) }) }
pub unsafe fn MultiByteToWideChar(cp: u32, flags: u32, src: &[u8], dst: Option<&mut [u16]>) -> i32 {
    let Ok(src_len) = i32::try_from(src.len()) else {
        // SAFETY: Set thread last-error so callers inspecting GetLastError see ERROR_INVALID_PARAMETER.
        unsafe { ffi::SetLastError(ERROR_INVALID_PARAMETER) };
        return 0;
    };
    let (p, n) = match dst {
        None => (PWSTR::null(), 0),
        Some([]) => {
            // SAFETY: Prevent empty output slices from silently flipping Win32 into size-query mode.
            unsafe { ffi::SetLastError(ERROR_INSUFFICIENT_BUFFER) };
            return 0;
        }
        Some(s) => (PWSTR(s.as_mut_ptr()), i32::try_from(s.len()).unwrap_or(i32::MAX)),
    };
    unsafe { ffi::MultiByteToWideChar(cp, flags, src.as_ptr(), src_len, p, n) }
}
pub unsafe fn ReplaceFileW(replaced: PCWSTR, replacement: PCWSTR, backup: PCWSTR, flags: REPLACE_FILE_FLAGS) -> Result<()> {
    bool_ok(unsafe { ffi::ReplaceFileW(replaced, replacement, backup, flags, ptr::null(), ptr::null()) })
}
pub unsafe fn SetEvent(h: HANDLE) -> Result<()> { bool_ok(unsafe { ffi::SetEvent(h) }) }
pub unsafe fn SetFileAttributesW(name: PCWSTR, attrs: FILE_FLAGS_AND_ATTRIBUTES) -> Result<()> { bool_ok(unsafe { ffi::SetFileAttributesW(name, attrs) }) }
pub unsafe fn SetFileInformationByHandle(h: HANDLE, class: i32, info: *const c_void, len: u32) -> Result<()> { bool_ok(unsafe { ffi::SetFileInformationByHandle(h, class, info, len) }) }
pub unsafe fn TrySubmitThreadpoolCallback(cb: PTP_SIMPLE_CALLBACK, ctx: Option<*mut c_void>, env: Option<*const c_void>) -> Result<()> {
    bool_ok(unsafe { ffi::TrySubmitThreadpoolCallback(cb, ctx.unwrap_or(ptr::null_mut()), env.unwrap_or(ptr::null())) })
}
pub unsafe fn VirtualAlloc(addr: Option<*const c_void>, size: usize, ty: VIRTUAL_ALLOCATION_TYPE, prot: u32) -> *mut c_void {
    unsafe { ffi::VirtualAlloc(addr.unwrap_or(ptr::null()), size, ty, prot) }
}
pub unsafe fn VirtualFree(addr: *mut c_void, size: usize, ty: u32) -> Result<()> { bool_ok(unsafe { ffi::VirtualFree(addr, size, ty) }) }
pub unsafe fn WaitForThreadpoolWorkCallbacks(pwk: PTP_WORK, cancel: bool) { unsafe { ffi::WaitForThreadpoolWorkCallbacks(pwk, BOOL::from(cancel)) } }
pub unsafe fn WideCharToMultiByte(cp: u32, flags: u32, src: &[u16], dst: Option<&mut [u8]>, def: Option<*const u8>, used: Option<*mut BOOL>) -> i32 {
    let Ok(src_len) = i32::try_from(src.len()) else {
        // SAFETY: Set thread last-error so callers inspecting GetLastError see ERROR_INVALID_PARAMETER.
        unsafe { ffi::SetLastError(ERROR_INVALID_PARAMETER) };
        return 0;
    };
    let (p, n) = match dst {
        None => (ptr::null_mut(), 0),
        Some([]) => {
            // SAFETY: Prevent empty output slices from silently flipping Win32 into size-query mode.
            unsafe { ffi::SetLastError(ERROR_INSUFFICIENT_BUFFER) };
            return 0;
        }
        Some(s) => (s.as_mut_ptr(), i32::try_from(s.len()).unwrap_or(i32::MAX)),
    };
    unsafe { ffi::WideCharToMultiByte(cp, flags, PCWSTR(src.as_ptr()), src_len, p, n, def.unwrap_or(ptr::null()), used.unwrap_or(ptr::null_mut())) }
}

pub unsafe fn AllowSetForegroundWindow(pid: u32) -> Result<()> { bool_ok(unsafe { ffi::AllowSetForegroundWindow(pid) }) }
pub unsafe fn CloseClipboard() -> Result<()> { bool_ok(unsafe { ffi::CloseClipboard() }) }
pub unsafe fn CreateCaret(hwnd: HWND, hbm: Option<HBITMAP>, w: i32, h: i32) -> Result<()> { bool_ok(unsafe { ffi::CreateCaret(hwnd, hbm.unwrap_or_default(), w, h) }) }
pub unsafe fn CreateWindowExW(ex: WINDOW_EX_STYLE, cls: PCWSTR, name: PCWSTR, style: WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32, parent: Option<HWND>, menu: Option<HMENU>, hinst: Option<HINSTANCE>, param: Option<*const c_void>) -> Result<HWND> {
    let hwnd = unsafe { ffi::CreateWindowExW(ex, cls, name, style, x, y, w, h, parent.unwrap_or_default(), menu.unwrap_or_default(), hinst.unwrap_or_default(), param.unwrap_or(ptr::null())) };
    if hwnd.0.is_null() { Err(Error::from_thread()) } else { Ok(hwnd) }
}
pub unsafe fn DestroyCaret() -> Result<()> { bool_ok(unsafe { ffi::DestroyCaret() }) }
pub unsafe fn DestroyWindow(hwnd: HWND) -> Result<()> { bool_ok(unsafe { ffi::DestroyWindow(hwnd) }) }
pub unsafe fn EmptyClipboard() -> Result<()> { bool_ok(unsafe { ffi::EmptyClipboard() }) }
pub unsafe fn EnableWindow(hwnd: HWND, enable: bool) -> BOOL { unsafe { ffi::EnableWindow(hwnd, BOOL::from(enable)) } }
pub unsafe fn FindWindowExW(parent: Option<HWND>, after: Option<HWND>, cls: PCWSTR, win: PCWSTR) -> Result<HWND> {
    let h = unsafe { ffi::FindWindowExW(parent.unwrap_or_default(), after.unwrap_or_default(), cls, win) };
    if h.0.is_null() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn GetClientRect(hwnd: HWND, r: *mut RECT) -> Result<()> { bool_ok(unsafe { ffi::GetClientRect(hwnd, r) }) }
pub unsafe fn GetClipboardData(fmt: u32) -> Result<HANDLE> {
    let h = unsafe { ffi::GetClipboardData(fmt) };
    if h.0.is_null() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn GetCursorPos(pt: *mut POINT) -> Result<()> { bool_ok(unsafe { ffi::GetCursorPos(pt) }) }
pub unsafe fn GetGUIThreadInfo(tid: u32, info: *mut GUITHREADINFO) -> Result<()> { bool_ok(unsafe { ffi::GetGUIThreadInfo(tid, info) }) }
pub unsafe fn GetMessageW(msg: *mut MSG, hwnd: Option<HWND>, min: u32, max: u32) -> BOOL { unsafe { ffi::GetMessageW(msg, hwnd.unwrap_or_default(), min, max) } }
pub unsafe fn GetWindowPlacement(hwnd: HWND, wp: *mut WINDOWPLACEMENT) -> Result<()> { bool_ok(unsafe { ffi::GetWindowPlacement(hwnd, wp) }) }
pub unsafe fn GetWindowRect(hwnd: HWND, r: *mut RECT) -> Result<()> { bool_ok(unsafe { ffi::GetWindowRect(hwnd, r) }) }
pub unsafe fn GetWindowThreadProcessId(hwnd: HWND, pid: Option<*mut u32>) -> u32 { unsafe { ffi::GetWindowThreadProcessId(hwnd, pid.unwrap_or(ptr::null_mut())) } }
pub unsafe fn IsClipboardFormatAvailable(fmt: u32) -> bool { unsafe { ffi::IsClipboardFormatAvailable(fmt) }.as_bool() }
pub unsafe fn IsWindow(hwnd: Option<HWND>) -> BOOL { unsafe { ffi::IsWindow(hwnd.unwrap_or_default()) } }
pub unsafe fn KillTimer(hwnd: Option<HWND>, id: usize) -> Result<()> { bool_ok(unsafe { ffi::KillTimer(hwnd.unwrap_or_default(), id) }) }
pub unsafe fn LoadCursorW(hinst: Option<HINSTANCE>, name: PCWSTR) -> Result<HCURSOR> {
    let h = unsafe { ffi::LoadCursorW(hinst.unwrap_or_default(), name) };
    if h.0.is_null() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn LoadImageW(hinst: Option<HINSTANCE>, name: PCWSTR, kind: u32, cx: i32, cy: i32, flags: IMAGE_FLAGS) -> Result<HANDLE> {
    let h = unsafe { ffi::LoadImageW(hinst.unwrap_or_default(), name, kind, cx, cy, flags) };
    if h.0.is_null() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn MessageBoxW(hwnd: Option<HWND>, text: PCWSTR, cap: PCWSTR, style: MESSAGEBOX_STYLE) -> i32 { unsafe { ffi::MessageBoxW(hwnd.unwrap_or_default(), text, cap, style) } }
pub unsafe fn OpenClipboard(owner: Option<HWND>) -> Result<()> { bool_ok(unsafe { ffi::OpenClipboard(owner.unwrap_or_default()) }) }
pub unsafe fn PeekMessageW(msg: *mut MSG, hwnd: Option<HWND>, min: u32, max: u32, rem: u32) -> BOOL { unsafe { ffi::PeekMessageW(msg, hwnd.unwrap_or_default(), min, max, rem) } }
pub unsafe fn PostMessageW(hwnd: Option<HWND>, msg: u32, wp: WPARAM, lp: LPARAM) -> Result<()> { bool_ok(unsafe { ffi::PostMessageW(hwnd.unwrap_or_default(), msg, wp, lp) }) }
pub unsafe fn ReleaseCapture() -> Result<()> { bool_ok(unsafe { ffi::ReleaseCapture() }) }
pub unsafe fn SendMessageTimeoutW(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, flags: SEND_MESSAGE_TIMEOUT_FLAGS, timeout: u32, res: Option<*mut usize>) -> LRESULT {
    unsafe { ffi::SendMessageTimeoutW(hwnd, msg, wp, lp, flags, timeout, res.unwrap_or(ptr::null_mut())) }
}
pub unsafe fn SetCaretPos(x: i32, y: i32) -> Result<()> { bool_ok(unsafe { ffi::SetCaretPos(x, y) }) }
pub unsafe fn SetClipboardData(fmt: u32, hmem: Option<HANDLE>) -> Result<HANDLE> {
    let h = unsafe { ffi::SetClipboardData(fmt, hmem.unwrap_or_default()) };
    if h.0.is_null() { Err(Error::from_thread()) } else { Ok(h) }
}
pub unsafe fn SetCursor(c: Option<HCURSOR>) -> HCURSOR { unsafe { ffi::SetCursor(c.unwrap_or_default()) } }
pub unsafe fn SetLayeredWindowAttributes(hwnd: HWND, key: u32, alpha: u8, flags: u32) -> Result<()> { bool_ok(unsafe { ffi::SetLayeredWindowAttributes(hwnd, key, alpha, flags) }) }
pub unsafe fn SetProcessDpiAwarenessContext(v: DPI_AWARENESS_CONTEXT) -> Result<()> { bool_ok(unsafe { ffi::SetProcessDpiAwarenessContext(v) }) }
pub unsafe fn SetTimer(hwnd: Option<HWND>, id: usize, elapse: u32, cb: TIMERPROC) -> usize { unsafe { ffi::SetTimer(hwnd.unwrap_or_default(), id, elapse, cb) } }
pub unsafe fn SetWindowPlacement(hwnd: HWND, wp: *const WINDOWPLACEMENT) -> Result<()> { bool_ok(unsafe { ffi::SetWindowPlacement(hwnd, wp) }) }
pub unsafe fn SetWindowPos(hwnd: HWND, after: Option<HWND>, x: i32, y: i32, cx: i32, cy: i32, flags: SET_WINDOW_POS_FLAGS) -> Result<()> { bool_ok(unsafe { ffi::SetWindowPos(hwnd, after.unwrap_or_default(), x, y, cx, cy, flags) }) }
pub unsafe fn SetWindowTextW(hwnd: HWND, text: PCWSTR) -> Result<()> { bool_ok(unsafe { ffi::SetWindowTextW(hwnd, text) }) }
pub unsafe fn ShutdownBlockReasonCreate(hwnd: HWND, reason: PCWSTR) -> Result<()> { bool_ok(unsafe { ffi::ShutdownBlockReasonCreate(hwnd, reason) }) }
pub unsafe fn ShutdownBlockReasonDestroy(hwnd: HWND) -> Result<()> { bool_ok(unsafe { ffi::ShutdownBlockReasonDestroy(hwnd) }) }
pub unsafe fn SystemParametersInfoW(action: SYSTEM_PARAMETERS_INFO_ACTION, param: u32, pv: Option<*mut c_void>, ini: u32) -> Result<()> {
    bool_ok(unsafe { ffi::SystemParametersInfoW(action, param, pv.unwrap_or(ptr::null_mut()), ini) })
}
pub unsafe fn TrackMouseEvent(tme: *mut TRACKMOUSEEVENT) -> Result<()> { bool_ok(unsafe { ffi::TrackMouseEvent(tme) }) }
pub unsafe fn UnregisterClassW(cls: PCWSTR, hinst: Option<HINSTANCE>) -> Result<()> { bool_ok(unsafe { ffi::UnregisterClassW(cls, hinst.unwrap_or_default()) }) }
pub unsafe fn ValidateRect(hwnd: Option<HWND>, rect: Option<*const RECT>) -> BOOL { unsafe { ffi::ValidateRect(hwnd.unwrap_or_default(), rect.unwrap_or(ptr::null())) } }

pub unsafe fn ConvertSidToStringSidW(sid: PSID, out: *mut PWSTR) -> Result<()> { bool_ok(unsafe { ffi::ConvertSidToStringSidW(sid, out) }) }
pub unsafe fn GetTokenInformation(tok: HANDLE, cls: TOKEN_INFORMATION_CLASS, buf: Option<*mut c_void>, len: u32, ret: *mut u32) -> Result<()> {
    bool_ok(unsafe { ffi::GetTokenInformation(tok, cls, buf.unwrap_or(ptr::null_mut()), len, ret) })
}
pub unsafe fn OpenProcessToken(proc: HANDLE, access: u32, tok: *mut HANDLE) -> Result<()> { bool_ok(unsafe { ffi::OpenProcessToken(proc, access, tok) }) }
pub unsafe fn RegGetValueW(hkey: HKEY, sub: PCWSTR, val: PCWSTR, flags: REG_ROUTINE_FLAGS, ty: Option<*mut u32>, data: Option<*mut c_void>, len: Option<*mut u32>) -> WIN32_ERROR {
    unsafe { ffi::RegGetValueW(hkey, sub, val, flags, ty.unwrap_or(ptr::null_mut()), data.unwrap_or(ptr::null_mut()), len.unwrap_or(ptr::null_mut())) }
}

pub unsafe fn CoCreateInstance<T: ComInterface>(clsid: *const GUID, ctx: u32) -> Result<T> {
    let mut out = ptr::null_mut();
    unsafe { com_out(ffi::CoCreateInstance(clsid, ptr::null_mut(), ctx, &T::IID, &mut out), out) }
}
pub unsafe fn CoInitializeEx(res: Option<*const c_void>, coinit: u32) -> HRESULT { unsafe { ffi::CoInitializeEx(res.unwrap_or(ptr::null()), coinit) } }
pub unsafe fn CoTaskMemFree(pv: Option<*const c_void>) { unsafe { ffi::CoTaskMemFree(pv.unwrap_or(ptr::null())) } }
pub unsafe fn OleInitialize(res: Option<*const c_void>) -> Result<()> { unsafe { ffi::OleInitialize(res.unwrap_or(ptr::null())) }.ok() }

pub unsafe fn DragAcceptFiles(hwnd: HWND, accept: bool) { unsafe { ffi::DragAcceptFiles(hwnd, BOOL::from(accept)) } }
pub unsafe fn DragQueryFileW(hdrop: HDROP, idx: u32, buf: Option<&mut [u16]>) -> u32 {
    let (p, n) = match buf {
        None => (PWSTR::null(), 0),
        Some([]) => return 0,
        Some(s) => (PWSTR(s.as_mut_ptr()), u32::try_from(s.len()).unwrap_or(u32::MAX)),
    };
    unsafe { ffi::DragQueryFileW(hdrop, idx, p, n) }
}
pub unsafe fn SHCreateItemFromParsingName<T: ComInterface>(path: PCWSTR, pbc: Option<*mut c_void>) -> Result<T> {
    let mut out = ptr::null_mut();
    unsafe { com_out(ffi::SHCreateItemFromParsingName(path, pbc.unwrap_or(ptr::null_mut()), &T::IID, &mut out), out) }
}
pub unsafe fn SHGetKnownFolderItem<T: ComInterface>(rfid: *const GUID, flags: i32, tok: Option<HANDLE>) -> Result<T> {
    let mut out = ptr::null_mut();
    unsafe { com_out(ffi::SHGetKnownFolderItem(rfid, flags, tok.unwrap_or_default(), &T::IID, &mut out), out) }
}

pub unsafe fn ImmGetCompositionStringW(himc: HIMC, flag: IME_COMPOSITION_STRING, buf: Option<*mut c_void>, len: u32) -> i32 {
    unsafe { ffi::ImmGetCompositionStringW(himc, flag, buf.unwrap_or(ptr::null_mut()), len) }
}

pub unsafe fn DwmExtendFrameIntoClientArea(hwnd: HWND, m: *const MARGINS) -> Result<()> { unsafe { ffi::DwmExtendFrameIntoClientArea(hwnd, m) }.ok() }
pub unsafe fn DwmFlush() -> Result<()> { unsafe { ffi::DwmFlush() }.ok() }
pub unsafe fn dwm_get_attr<T: Default>(hwnd: HWND, attr: DWMWINDOWATTRIBUTE) -> Result<T> {
    let mut out = T::default();
    unsafe {
        ffi::DwmGetWindowAttribute(
            hwnd,
            attr.0 as u32,
            (&mut out as *mut T).cast(),
            size_of::<T>() as u32,
        )
    }
    .ok()?;
    Ok(out)
}
pub unsafe fn dwm_set_attr<T>(hwnd: HWND, attr: DWMWINDOWATTRIBUTE, val: &T) -> Result<()> {
    unsafe {
        ffi::DwmSetWindowAttribute(
            hwnd,
            attr.0 as u32,
            (val as *const T).cast(),
            size_of::<T>() as u32,
        )
    }
    .ok()
}

pub unsafe fn D3D11CreateDevice(driver: D3D_DRIVER_TYPE, flags: u32) -> Result<ID3D11Device> {
    const LEVELS: [D3D_FEATURE_LEVEL; 7] = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_9_3,
        D3D_FEATURE_LEVEL_9_2,
        D3D_FEATURE_LEVEL_9_1,
    ];
    let mut out = ptr::null_mut();
    let hr = unsafe {
        ffi::D3D11CreateDevice(
            ptr::null_mut(),
            driver,
            HMODULE::default(),
            flags,
            LEVELS.as_ptr(),
            LEVELS.len() as u32,
            D3D11_SDK_VERSION,
            &mut out,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    unsafe { com_out(hr, out) }
}

pub unsafe fn D2D1CreateFactory<T: ComInterface>(ty: i32) -> Result<T> {
    let mut out = ptr::null_mut();
    unsafe { com_out(ffi::D2D1CreateFactory(ty, &T::IID, ptr::null(), &mut out), out) }
}
pub unsafe fn DCompositionCreateDevice2<T: ComInterface>(d2d: &ID2D1Device) -> Result<T> {
    let mut out = ptr::null_mut();
    unsafe { com_out(ffi::DCompositionCreateDevice2(d2d.as_raw(), &T::IID, &mut out), out) }
}
pub unsafe fn DWriteCreateFactory<T: ComInterface>(ty: i32) -> Result<T> {
    let mut out = ptr::null_mut();
    unsafe { com_out(ffi::DWriteCreateFactory(ty, &T::IID, &mut out), out) }
}
pub unsafe fn GetDpiForMonitor(hmon: HMONITOR, ty: i32, dx: *mut u32, dy: *mut u32) -> Result<()> {
    unsafe { ffi::GetDpiForMonitor(hmon, ty, dx, dy) }.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_wide_nul(p: PCWSTR) -> Vec<u16> {
        let mut out = Vec::new();
        let mut i = 0usize;
        // SAFETY: `p` comes from a NUL-terminated static UTF-16 array built by `w!`.
        unsafe {
            loop {
                let u = *p.0.add(i);
                if u == 0 {
                    break;
                }
                out.push(u);
                i += 1;
            }
        }
        out
    }

    #[test]
    fn win32_wide_encoding_errors_handles_and_com_niche() {
        assert_eq!(read_wide_nul(w!("")), Vec::<u16>::new());
        assert_eq!(read_wide_nul(w!("Memo")), "Memo".encode_utf16().collect::<Vec<u16>>());
        assert_eq!(
            read_wide_nul(w!("café中")),
            "café中".encode_utf16().collect::<Vec<u16>>()
        );
        assert_eq!(
            read_wide_nul(w!("😀")),
            "😀".encode_utf16().collect::<Vec<u16>>()
        );

        assert_eq!(WIN32_ERROR(0).to_hresult(), HRESULT(0));
        assert_eq!(Error(HRESULT(0)).to_io_error().raw_os_error(), Some(0));
        assert_eq!(
            WIN32_ERROR(5).to_hresult(),
            HRESULT(0x8007_0005_u32 as i32)
        );
        assert_eq!(
            Error(WIN32_ERROR(5).to_hresult()).to_io_error().raw_os_error(),
            Some(5)
        );
        assert_eq!(
            Error(HRESULT(0x8007_0000_u32 as i32))
                .to_io_error()
                .raw_os_error(),
            Some(0x8007_0000_u32 as i32)
        );
        assert!(!ERROR_CANCELLED.to_hresult().is_ok());

        assert!(HANDLE::default().is_invalid());
        assert!(HANDLE(ptr::without_provenance_mut(usize::MAX)).is_invalid());
        assert!(!HANDLE(ptr::without_provenance_mut(1)).is_invalid());

        assert_eq!(size_of::<Option<ID2D1DeviceContext>>(), size_of::<usize>());
    }

    #[test]
    fn strip_os_error_handles_negative_codes() {
        assert_eq!(
            strip_os_error_code("Access is denied. (os error 5)"),
            "Access is denied."
        );
        assert_eq!(
            strip_os_error_code("Unspecified error (os error -2147467259)"),
            "Unspecified error"
        );
        assert_eq!(
            strip_os_error_code("Plain message (info)"),
            "Plain message (info)"
        );
    }
}
