use std::mem::{MaybeUninit, size_of};
use std::thread;
use std::time::Duration;

use crate::platform::win32::{
    CF_TEXT, CF_UNICODETEXT, CP_ACP, CloseClipboard, EmptyClipboard, GMEM_MOVEABLE,
    GetClipboardData, GlobalAlloc, GlobalFree, GlobalLock, GlobalSize, GlobalUnlock, HANDLE,
    HGLOBAL, IsClipboardFormatAvailable, MultiByteToWideChar, OpenClipboard, SetClipboardData,
};
use crate::platform::core::WindowHandle;

fn open_clipboard_retry(owner: WindowHandle) -> bool {
    for attempt in 0..5 {
        // SAFETY: Valid live owner HWND for clipboard ownership.
        if unsafe { OpenClipboard(Some(owner.to_hwnd())) }.is_ok() {
            return true;
        }
        if attempt + 1 < 5 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    false
}

pub(crate) fn is_clipboard_text_available() -> bool {
    // SAFETY: Lock-free probe of clipboard format availability.
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) || IsClipboardFormatAvailable(CF_TEXT) }
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with a successful OpenClipboard call on this thread.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

struct GlobalLockGuard(HGLOBAL);

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with a successful GlobalLock on this live HGLOBAL.
        unsafe {
            let _ = GlobalUnlock(self.0);
        }
    }
}

struct OwnedHGlobal(Option<HGLOBAL>);

impl OwnedHGlobal {
    fn handle(&self) -> HGLOBAL {
        self.0.unwrap()
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for OwnedHGlobal {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            // SAFETY: Unowned HGLOBAL allocated via GlobalAlloc and not handed to SetClipboardData.
            unsafe {
                let _ = GlobalFree(Some(h));
            }
        }
    }
}

fn count_clipboard_utf16_units(s: &str) -> usize {
    if s.is_ascii() {
        let mut units = s.len();
        for &b in s.as_bytes() {
            units += usize::from(b == b'\n');
        }
        return units;
    }
    let mut units = 0usize;
    for &b in s.as_bytes() {
        if b < 0x80 {
            units += 1 + usize::from(b == b'\n');
        } else if b >= 0xF0 {
            units += 2;
        } else if b >= 0xC0 {
            units += 1;
        }
    }
    units
}

fn encode_clipboard_utf16_into(s: &str, out: &mut [MaybeUninit<u16>]) -> usize {
    let mut pos = 0usize;
    if s.is_ascii() {
        for &b in s.as_bytes() {
            if b == b'\n' {
                out[pos].write(0x000D);
                out[pos + 1].write(0x000A);
                pos += 2;
            } else if b == 0 {
                // Replace embedded NUL so CF_UNICODETEXT does not silently truncate on paste.
                out[pos].write(0x0020);
                pos += 1;
            } else {
                out[pos].write(u16::from(b));
                pos += 1;
            }
        }
        return pos;
    }
    let mut tmp = [0u16; 2];
    for ch in s.chars() {
        match ch {
            '\n' => {
                out[pos].write(0x000D);
                out[pos + 1].write(0x000A);
                pos += 2;
            }
            '\0' => {
                out[pos].write(0x0020);
                pos += 1;
            }
            _ => {
                for &mut u in ch.encode_utf16(&mut tmp) {
                    out[pos].write(u);
                    pos += 1;
                }
            }
        }
    }
    pos
}

pub(crate) fn with_clipboard_utf16<R>(
    owner: WindowHandle,
    f: impl FnOnce(&[u16]) -> R,
) -> Option<R> {
    // SAFETY: Lock-free probe before contending on OpenClipboard.
    let has_unicode = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) };
    // SAFETY: Lock-free probe for legacy ANSI fallback format.
    let has_ansi = !has_unicode && unsafe { IsClipboardFormatAvailable(CF_TEXT) };
    if !has_unicode && !has_ansi {
        return None;
    }
    if !open_clipboard_retry(owner) {
        return None;
    }
    let clip_guard = ClipboardGuard;

    // SAFETY: Clipboard is open on this thread; HGLOBAL lock and size are bounded before reading.
    if let Ok(handle) = unsafe { GetClipboardData(CF_UNICODETEXT) } {
        let hglobal = HGLOBAL(handle.0);
        // SAFETY: `hglobal` is owned by the open clipboard.
        let max_units = unsafe { GlobalSize(hglobal) } / size_of::<u16>();
        if max_units == 0 {
            drop(clip_guard);
            return Some(f(&[]));
        }
        // SAFETY: Locking clipboard HGLOBAL while clipboard remains open.
        let raw_ptr = unsafe { GlobalLock(hglobal) };
        if !raw_ptr.is_null() {
            let _lock = GlobalLockGuard(hglobal);
            let ptr = raw_ptr.cast::<u16>();
            if ptr.is_aligned() {
                // SAFETY: `ptr` is non-null, 2-byte aligned, and bounded to GlobalSize / 2.
                let slice = unsafe { std::slice::from_raw_parts(ptr, max_units) };
                let nul = slice.iter().position(|&u| u == 0).unwrap_or(max_units);
                return Some(f(&slice[..nul]));
            }
            // SAFETY: Fallback for unaligned external HGLOBAL; bounded to `max_units * 2` bytes.
            let bytes = unsafe {
                std::slice::from_raw_parts(raw_ptr.cast::<u8>(), max_units * size_of::<u16>())
            };
            let mut wide = Vec::with_capacity(max_units);
            for &chunk in bytes.as_chunks::<2>().0 {
                let u = u16::from_ne_bytes(chunk);
                if u == 0 {
                    break;
                }
                wide.push(u);
            }
            drop(_lock);
            drop(clip_guard);
            return Some(f(&wide));
        }
    }

    // Fallback: decode CF_TEXT via CP_ACP when CF_UNICODETEXT is unavailable or lock failed.
    // SAFETY: Clipboard is open on this thread.
    let handle = unsafe { GetClipboardData(CF_TEXT) }.ok()?;
    let hglobal = HGLOBAL(handle.0);
    // SAFETY: `hglobal` is owned by the open clipboard.
    let max_bytes = unsafe { GlobalSize(hglobal) };
    if max_bytes == 0 {
        drop(clip_guard);
        return Some(f(&[]));
    }
    // SAFETY: Locking clipboard HGLOBAL while clipboard remains open.
    let ptr = unsafe { GlobalLock(hglobal) as *const u8 };
    if ptr.is_null() {
        return None;
    }
    let wide = {
        let _lock = GlobalLockGuard(hglobal);
        // SAFETY: Bound NUL scan strictly to GlobalSize.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, max_bytes) };
        let nul = bytes.iter().position(|&b| b == 0).unwrap_or(max_bytes);
        if nul == 0 {
            Vec::new()
        } else {
            let src = &bytes[..nul.min(i32::MAX as usize)];
            // SAFETY: Two-pass MultiByteToWideChar with valid slice and CP_ACP.
            let needed = unsafe { MultiByteToWideChar(CP_ACP, 0, src, None) };
            if needed <= 0 {
                return None;
            }
            let mut buf = vec![0u16; needed as usize];
            // SAFETY: `buf` was sized to `needed` UTF-16 code units.
            let written = unsafe { MultiByteToWideChar(CP_ACP, 0, src, Some(&mut buf)) };
            if written <= 0 {
                return None;
            }
            buf.truncate(written as usize);
            buf
        }
    };
    drop(clip_guard);
    Some(f(&wide))
}

pub(crate) fn write_clipboard_str_chunks<'a, I: Iterator<Item = &'a str>>(
    owner: WindowHandle,
    make_chunks: impl Fn() -> I,
) -> bool {
    let mut units = 0usize;
    for chunk in make_chunks() {
        let Some(next) = units.checked_add(count_clipboard_utf16_units(chunk)) else {
            return false;
        };
        units = next;
    }
    let Some(total_units) = units.checked_add(1) else {
        return false;
    };
    let Some(byte_len) = total_units.checked_mul(size_of::<u16>()) else {
        return false;
    };

    // SAFETY: Allocate, lock, and populate GMEM_MOVEABLE before OpenClipboard; OwnedHGlobal frees on failure.
    let Ok(hglobal) = (unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }) else {
        return false;
    };
    let mut owned = OwnedHGlobal(Some(hglobal));
    {
        // SAFETY: `hglobal` is uniquely owned here.
        let ptr = unsafe { GlobalLock(owned.handle()) as *mut u16 };
        if ptr.is_null() || !ptr.is_aligned() {
            return false;
        }
        let _lock = GlobalLockGuard(owned.handle());
        // SAFETY: `ptr` is aligned and points to `total_units` writable uninitialized u16 slots (`byte_len == total_units * 2`).
        let dst = unsafe {
            std::slice::from_raw_parts_mut(ptr.cast::<MaybeUninit<u16>>(), total_units)
        };
        let mut written = 0usize;
        for chunk in make_chunks() {
            written += encode_clipboard_utf16_into(chunk, &mut dst[written..]);
        }
        dst[written].write(0);
        debug_assert_eq!(written + 1, total_units);
    }

    if !open_clipboard_retry(owner) {
        return false;
    }
    let _clip = ClipboardGuard;
    // SAFETY: Clipboard is open and `owned.handle()` is unlocked and valid; disarm transfers ownership to OS.
    let ok = unsafe {
        EmptyClipboard().is_ok()
            && SetClipboardData(CF_UNICODETEXT, Some(HANDLE(owned.handle().0))).is_ok()
    };
    if ok {
        owned.disarm();
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_stream_utf16_encoding_roundtrip() {
        let chunks = ["hello\nworld\0!", " 世界 ", "🚀\nline2"];
        let total: usize = chunks.iter().map(|s| count_clipboard_utf16_units(s)).sum();
        let mut raw = vec![MaybeUninit::<u16>::uninit(); total + 1];
        let mut pos = 0;
        for s in chunks {
            pos += encode_clipboard_utf16_into(s, &mut raw[pos..]);
        }
        raw[pos].write(0);
        assert_eq!(pos, total);
        // SAFETY: All `total + 1` elements were written above.
        let wide: Vec<u16> = raw.into_iter().map(|u| unsafe { u.assume_init() }).collect();
        assert_eq!(wide[total], 0);
        let decoded = String::from_utf16(&wide[..total]).unwrap();
        assert_eq!(decoded, "hello\r\nworld ! 世界 🚀\r\nline2");
    }
}
