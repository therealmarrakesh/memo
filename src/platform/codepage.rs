use std::fmt;
use std::io;

use crate::platform::win32::{
    BOOL, CPINFO, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FLAGS, ERROR_INVALID_PARAMETER, GetACP,
    GetCPInfo, IsDBCSLeadByteEx, MB_ERR_INVALID_CHARS, MultiByteToWideChar, WC_NO_BEST_FIT_CHARS,
    WideCharToMultiByte,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AnsiDecodeError;

impl fmt::Display for AnsiDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid ANSI byte sequence")
    }
}

impl std::error::Error for AnsiDecodeError {}

#[derive(Default)]
pub(crate) struct AnsiScratch {
    wide: Vec<u16>,
    bytes: Vec<u8>,
    roundtrip: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActiveCodePage(u32);

impl ActiveCodePage {
    pub(crate) fn active() -> Self {
        // SAFETY: `GetACP` returns the process's active Windows ANSI code page.
        Self(unsafe { GetACP() })
    }

    pub(crate) const fn is_utf8(self) -> bool {
        self.0 == 65001
    }

    pub(crate) const fn is_gb18030(self) -> bool {
        self.0 == 54936
    }

    pub(crate) fn max_char_size(self) -> usize {
        let mut info = CPINFO::default();
        // SAFETY: Query code-page metadata for the active Windows ANSI code page.
        if unsafe { GetCPInfo(self.0, &mut info) }.is_ok() && info.MaxCharSize > 0 {
            info.MaxCharSize as usize
        } else {
            2
        }
    }

    pub(crate) fn is_dbcs_lead_byte(self, b: u8) -> bool {
        // SAFETY: Query DBCS lead-byte table for this code page.
        unsafe { IsDBCSLeadByteEx(self.0, b) }
    }

    pub(crate) fn decode_sbcs_byte(self, b: u8) -> Option<char> {
        let mut w = [0u16; 2];
        // SAFETY: Single-byte SBCS conversion into a 2-u16 stack buffer.
        let n = unsafe { MultiByteToWideChar(self.0, MB_ERR_INVALID_CHARS, &[b], Some(&mut w)) };
        if n == 1 {
            char::from_u32(u32::from(w[0]))
        } else {
            None
        }
    }

    pub(crate) fn decode_to_utf16(
        self,
        bytes: &[u8],
        wide_scratch: &mut Vec<u16>,
    ) -> Result<usize, AnsiDecodeError> {
        if bytes.is_empty() {
            wide_scratch.clear();
            return Ok(0);
        }
        wide_scratch.resize(bytes.len(), 0);
        // SAFETY: Single-pass MultiByteToWideChar into pre-sized UTF-16 buffer (falls back on insufficient buffer).
        let mut written = unsafe {
            MultiByteToWideChar(
                self.0,
                MB_ERR_INVALID_CHARS,
                bytes,
                Some(wide_scratch.as_mut_slice()),
            )
        };
        if written <= 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER.0 as i32) {
                return Err(AnsiDecodeError);
            }
            // SAFETY: Query exact required UTF-16 length and convert.
            let needed = unsafe { MultiByteToWideChar(self.0, MB_ERR_INVALID_CHARS, bytes, None) };
            if needed <= 0 {
                return Err(AnsiDecodeError);
            }
            wide_scratch.resize(needed as usize, 0);
            // SAFETY: `wide_scratch` has exact required capacity.
            written = unsafe {
                MultiByteToWideChar(
                    self.0,
                    MB_ERR_INVALID_CHARS,
                    bytes,
                    Some(wide_scratch.as_mut_slice()),
                )
            };
            if written <= 0 {
                return Err(AnsiDecodeError);
            }
        }
        let len = written as usize;
        wide_scratch.truncate(len);
        Ok(len)
    }

    pub(crate) fn decode_to_string(
        self,
        bytes: &[u8],
        out_str: &mut String,
        wide_scratch: &mut Vec<u16>,
    ) -> Result<(), AnsiDecodeError> {
        let len = self.decode_to_utf16(bytes, wide_scratch)?;
        out_str.clear();
        for ch in char::decode_utf16(wide_scratch[..len].iter().copied()) {
            out_str.push(ch.map_err(|_| AnsiDecodeError)?);
        }
        Ok(())
    }

    pub(crate) fn encode<'a>(
        self,
        max_char_size: usize,
        text: &str,
        check_lossy: bool,
        scratch: &'a mut AnsiScratch,
    ) -> io::Result<(&'a [u8], bool)> {
        if text.is_empty() {
            scratch.bytes.clear();
            return Ok((&scratch.bytes, false));
        }
        scratch.wide.clear();
        scratch.wide.extend(text.encode_utf16());
        if check_lossy {
            match wide_to_multibyte(
                self.0,
                WC_NO_BEST_FIT_CHARS,
                max_char_size,
                &scratch.wide,
                &mut scratch.bytes,
                true,
            ) {
                Ok(used_default) => return Ok((&scratch.bytes, used_default)),
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(code)
                            if code == ERROR_INVALID_PARAMETER.0 as i32
                                || code == ERROR_INVALID_FLAGS.0 as i32
                    ) =>
                {
                    // Code pages like GB18030 (CP54936) forbid WC_NO_BEST_FIT_CHARS / lpUsedDefaultChar:
                    // encode with flags = 0 and verify exact UTF-8 roundtrip equality.
                    wide_to_multibyte(
                        self.0,
                        0,
                        max_char_size,
                        &scratch.wide,
                        &mut scratch.bytes,
                        false,
                    )?;
                    let lossy = match self.decode_to_string(
                        &scratch.bytes,
                        &mut scratch.roundtrip,
                        &mut scratch.wide,
                    ) {
                        Ok(()) => scratch.roundtrip != text,
                        Err(_) => true,
                    };
                    return Ok((&scratch.bytes, lossy));
                }
                Err(err) => return Err(err),
            }
        }
        wide_to_multibyte(
            self.0,
            0,
            max_char_size,
            &scratch.wide,
            &mut scratch.bytes,
            false,
        )?;
        Ok((&scratch.bytes, false))
    }
}

fn wide_to_multibyte(
    cp: u32,
    flags: u32,
    max_char_size: usize,
    wide: &[u16],
    out: &mut Vec<u8>,
    track_default: bool,
) -> io::Result<bool> {
    if wide.is_empty() {
        out.clear();
        return Ok(false);
    }
    out.resize(wide.len().saturating_mul(max_char_size).max(1), 0);
    let mut used_default = BOOL(0);
    let used_ptr = track_default.then_some(&mut used_default as *mut BOOL);
    // SAFETY: Single-pass WideCharToMultiByte into pre-sized buffer.
    let mut written = unsafe {
        WideCharToMultiByte(cp, flags, wide, Some(out.as_mut_slice()), None, used_ptr)
    };
    if written <= 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER.0 as i32) {
            return Err(err);
        }
        used_default = BOOL(0);
        let used_ptr = track_default.then_some(&mut used_default as *mut BOOL);
        // SAFETY: Query exact required output length and convert.
        let len = unsafe { WideCharToMultiByte(cp, flags, wide, None, None, used_ptr) };
        if len <= 0 {
            return Err(io::Error::last_os_error());
        }
        out.resize(len as usize, 0);
        used_default = BOOL(0);
        let used_ptr = track_default.then_some(&mut used_default as *mut BOOL);
        // SAFETY: `out` has exact capacity from query pass.
        written = unsafe {
            WideCharToMultiByte(cp, flags, wide, Some(out.as_mut_slice()), None, used_ptr)
        };
        if written <= 0 {
            return Err(io::Error::last_os_error());
        }
    }
    out.truncate(written as usize);
    Ok(used_default.as_bool())
}
