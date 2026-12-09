use std::cell::Cell;
use std::ffi::c_void;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::platform::win32::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, PTP_CALLBACK_INSTANCE,
    TrySubmitThreadpoolCallback, VirtualAlloc, VirtualFree,
};

pub(crate) const OFFLOAD_DROP_BYTES: usize = 256 * 1024;

static IN_FLIGHT_OFFLOADS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct InFlightGuard;

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut count = IN_FLIGHT_OFFLOADS.0.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            IN_FLIGHT_OFFLOADS.1.notify_all();
        }
    }
}

pub(crate) fn drain_offloaded_drops(timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut count = IN_FLIGHT_OFFLOADS.0.lock().unwrap_or_else(|e| e.into_inner());
    while *count > 0 {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (g, wait) = IN_FLIGHT_OFFLOADS
            .1
            .wait_timeout(count, rem)
            .unwrap_or_else(|e| e.into_inner());
        count = g;
        if wait.timed_out() {
            break;
        }
    }
}

thread_local! {
    static UI_DROP_OFFLOAD: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn should_offload_drop() -> bool {
    UI_DROP_OFFLOAD.with(Cell::get)
}

pub(crate) struct UiDropOffloadGuard {
    prev: bool,
}

impl UiDropOffloadGuard {
    pub(crate) fn enter(enabled: bool) -> Self {
        let prev = UI_DROP_OFFLOAD.with(|flag| flag.replace(enabled));
        Self { prev }
    }
}

impl Drop for UiDropOffloadGuard {
    fn drop(&mut self) {
        UI_DROP_OFFLOAD.with(|flag| flag.set(self.prev));
    }
}

pub(crate) fn without_drop_offload<R>(f: impl FnOnce() -> R) -> R {
    let _guard = UiDropOffloadGuard::enter(false);
    f()
}

pub(crate) fn offload_drop<T: Send + 'static>(val: T) {
    unsafe extern "system" fn drop_cb<T>(_inst: PTP_CALLBACK_INSTANCE, ctx: *mut c_void) {
        let _done = InFlightGuard;
        // SAFETY: `ctx` was produced by `Box::into_raw` in `offload_drop` and is reclaimed exactly once.
        unsafe {
            drop(Box::from_raw(ctx.cast::<T>()));
        }
    }
    let raw = Box::into_raw(Box::new(val));
    {
        let mut count = IN_FLIGHT_OFFLOADS.0.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
    }
    // SAFETY: `drop_cb::<T>` reclaims `raw` on success; on failure we decrement IN_FLIGHT and reclaim inline without recursion.
    if unsafe { TrySubmitThreadpoolCallback(Some(drop_cb::<T>), Some(raw.cast()), None) }.is_err() {
        let _done = InFlightGuard;
        without_drop_offload(|| {
            // SAFETY: Callback was not scheduled, so `raw` is still uniquely owned here.
            unsafe {
                drop(Box::from_raw(raw));
            }
        });
    }
}

struct RawPages(std::ptr::NonNull<u8>);

// SAFETY: RawPages uniquely owns its committed VirtualAlloc region.
unsafe impl Send for RawPages {}
// SAFETY: Shared references only expose immutable views into the uniquely owned region.
unsafe impl Sync for RawPages {}

impl Drop for RawPages {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated with VirtualAlloc(MEM_RESERVE | MEM_COMMIT) and is uniquely owned.
        unsafe {
            let _ = VirtualFree(self.0.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}

pub(crate) enum Utf8PageResult {
    Valid(PageBuf),
    Incomplete {
        buf: PageBuf,
        carry: [u8; 4],
        carry_len: usize,
    },
    Invalid(PageBytes),
}

pub(crate) struct PageBytes {
    pages: Option<RawPages>,
    cap: usize,
}

impl PageBytes {
    pub(crate) fn try_new(cap_bytes: usize) -> Option<Self> {
        if cap_bytes == 0 {
            return None;
        }
        let cap = cap_bytes.checked_next_multiple_of(4096)?;
        if cap > isize::MAX as usize {
            return None;
        }
        // SAFETY: Reserving and committing `cap` zero-initialized read-write bytes from the OS.
        let raw = unsafe { VirtualAlloc(None, cap, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let ptr = std::ptr::NonNull::new(raw.cast::<u8>())?;
        Some(Self {
            pages: Some(RawPages(ptr)),
            cap,
        })
    }

    pub(crate) fn new(cap_bytes: usize) -> Self {
        Self::try_new(cap_bytes).expect("VirtualAlloc failed")
    }

    #[inline]
    fn as_ptr(&self) -> *mut u8 {
        self.pages.as_ref().expect("live PageBytes").0.as_ptr()
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: VirtualAlloc zero-initializes all committed pages in `[ptr..ptr+cap)`.
        unsafe { std::slice::from_raw_parts(self.as_ptr(), self.cap) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: Unique `&mut self` access to zero-initialized committed region `[ptr..ptr+cap)`.
        unsafe { std::slice::from_raw_parts_mut(self.as_ptr(), self.cap) }
    }

    pub(crate) fn cap(&self) -> usize {
        self.cap
    }

    pub(crate) fn try_into_ascii_page_buf(self, len: usize) -> Result<PageBuf, Self> {
        assert!(len <= self.cap);
        if self.as_slice()[..len].is_ascii() {
            Ok(PageBuf { raw: self, len })
        } else {
            Err(self)
        }
    }

    pub(crate) fn try_into_utf8_page_buf(self, len: usize, eof: bool) -> Utf8PageResult {
        assert!(len <= self.cap);
        let slice = &self.as_slice()[..len];
        match std::str::from_utf8(slice) {
            Ok(_) => Utf8PageResult::Valid(PageBuf { raw: self, len }),
            Err(e) if e.error_len().is_none() && !eof => {
                let valid_end = e.valid_up_to();
                let rem = &slice[valid_end..len];
                let mut carry = [0u8; 4];
                carry[..rem.len()].copy_from_slice(rem);
                let carry_len = rem.len();
                Utf8PageResult::Incomplete {
                    buf: PageBuf {
                        raw: self,
                        len: valid_end,
                    },
                    carry,
                    carry_len,
                }
            }
            Err(_) => Utf8PageResult::Invalid(self),
        }
    }
}

impl Drop for PageBytes {
    fn drop(&mut self) {
        if self.cap >= OFFLOAD_DROP_BYTES
            && should_offload_drop()
            && let Some(pages) = self.pages.take()
        {
            offload_drop(pages);
        }
    }
}

pub(crate) struct PageBuf {
    raw: PageBytes,
    len: usize,
}

impl PageBuf {
    pub(crate) fn new(cap_bytes: usize) -> Self {
        Self {
            raw: PageBytes::new(cap_bytes),
            len: 0,
        }
    }

    pub(crate) fn from_str_exact(s: &str) -> Self {
        let mut buf = Self::new(s.len());
        buf.push_str(s);
        buf
    }

    pub(crate) fn push_str(&mut self, s: &str) {
        self.raw.as_mut_slice()[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
    }

    pub(crate) fn cap(&self) -> usize {
        self.raw.cap()
    }

    pub(crate) fn remaining(&self) -> usize {
        self.raw.cap() - self.len
    }

    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: Only valid UTF-8 slices have been written into `raw[..len]`.
        unsafe { std::str::from_utf8_unchecked(&self.raw.as_slice()[..self.len]) }
    }

    pub(crate) fn into_page_bytes(self) -> PageBytes {
        self.raw
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }
}

pub(crate) struct PageBox<T: Copy> {
    raw: Option<PageBytes>,
    len: usize,
    _marker: std::marker::PhantomData<[T]>,
}

impl<T: Copy> PageBox<T> {
    pub(crate) fn from_slice(src: &[T]) -> Self {
        let size = std::mem::size_of::<T>();
        assert!(size > 0 && std::mem::align_of::<T>() <= 4096);
        if src.is_empty() {
            return Self {
                raw: None,
                len: 0,
                _marker: std::marker::PhantomData,
            };
        }
        let bytes = src.len().checked_mul(size).expect("PageBox size overflow");
        let raw = PageBytes::new(bytes);
        // SAFETY: VirtualAlloc returns a 64 KiB-aligned region >= `bytes` wide, non-overlapping with `src`.
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), raw.as_ptr().cast::<T>(), src.len());
        }
        Self {
            raw: Some(raw),
            len: src.len(),
            _marker: std::marker::PhantomData,
        }
    }

    pub(crate) fn as_slice(&self) -> &[T] {
        let Some(ref raw) = self.raw else {
            return &[];
        };
        // SAFETY: `raw` is 64 KiB-aligned and initialized with `self.len` valid `T` values in `from_slice`.
        unsafe { std::slice::from_raw_parts(raw.as_ptr().cast::<T>(), self.len) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_box_round_trips_and_drops_cleanly() {
        let src: Vec<u32> = (0..10_000).map(|i| i * 3 + 1).collect();
        let pb = PageBox::from_slice(&src);
        assert_eq!(pb.as_slice(), src.as_slice());
    }

    #[test]
    fn page_bytes_into_page_buf_preserves_utf8_and_releases_cleanly() {
        let mut raw = PageBytes::try_new(64 * 1024).unwrap();
        assert!(raw.cap() >= 64 * 1024);
        assert_eq!(raw.cap() % 4096, 0);
        let sample = "hello\nworld\n🚀";
        let len = sample.len();
        raw.as_mut_slice()[..len].copy_from_slice(sample.as_bytes());
        let Utf8PageResult::Valid(buf) = raw.try_into_utf8_page_buf(len, true) else {
            panic!("expected valid UTF-8");
        };
        assert!(!buf.as_str().is_ascii());
        assert_eq!(buf.len(), len);
        assert_eq!(buf.as_str(), sample);
        assert_eq!(buf.remaining(), buf.cap() - len);
        drop(buf);
    }
}
