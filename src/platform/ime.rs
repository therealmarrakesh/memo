use std::ffi::c_void;
use std::mem::size_of;

use crate::geom::PointPx;
use crate::input::{ImeAction, ImeComposition};
use crate::platform::win32::{
    ATTR_TARGET_CONVERTED, ATTR_TARGET_NOTCONVERTED, CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT,
    COMPOSITIONFORM, CPS_CANCEL, CPS_COMPLETE, GCS_COMPATTR, GCS_COMPCLAUSE, GCS_COMPSTR,
    GCS_CURSORPOS, GCS_RESULTSTR, HIMC, IME_COMPOSITION_STRING, ImmGetCompositionStringW,
    ImmNotifyIME, ImmSetCandidateWindow, ImmSetCompositionWindow, ImeContextGuard,
    NI_COMPOSITIONSTR, POINT,
};
use crate::platform::core::WindowHandle;

#[derive(Clone, Copy, Debug)]
pub(super) struct ImeCompFlags(isize);

impl ImeCompFlags {
    #[inline]
    pub(super) const fn from_lparam(raw: isize) -> Self {
        Self(raw)
    }
}

fn read_ime_utf16(himc: HIMC, flag: IME_COMPOSITION_STRING) -> Option<Vec<u16>> {
    // SAFETY: Query byte length then read UTF-16 code units from a live HIMC.
    unsafe {
        let bytes = ImmGetCompositionStringW(himc, flag, None, 0);
        if bytes < 0 {
            return None;
        }
        if bytes == 0 {
            return Some(Vec::new());
        }
        let units = (bytes as usize) / size_of::<u16>();
        let mut buf = vec![0u16; units];
        let copied = ImmGetCompositionStringW(
            himc,
            flag,
            Some(buf.as_mut_ptr() as *mut c_void),
            (units * size_of::<u16>()) as u32,
        );
        if copied < 0 {
            return None;
        }
        buf.truncate((copied as usize) / size_of::<u16>());
        Some(buf)
    }
}

fn read_ime_bytes(himc: HIMC, flag: IME_COMPOSITION_STRING) -> Vec<u8> {
    // SAFETY: Query byte length then read attribute/clause bytes from a live HIMC.
    unsafe {
        let bytes = ImmGetCompositionStringW(himc, flag, None, 0);
        if bytes <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; bytes as usize];
        let copied = ImmGetCompositionStringW(
            himc,
            flag,
            Some(buf.as_mut_ptr() as *mut c_void),
            buf.len() as u32,
        );
        if copied <= 0 {
            return Vec::new();
        }
        buf.truncate(copied as usize);
        buf
    }
}

pub(super) fn read_composition(hwnd: WindowHandle, flags: ImeCompFlags) -> Option<ImeComposition> {
    if flags.0 == 0 {
        return Some(ImeComposition {
            result: None,
            preedit: Some(String::new()),
            cursor_u16: Some(0),
            clauses_u16: Vec::new(),
        });
    }
    let flags = flags.0 as u32;
    let guard = ImeContextGuard::acquire(hwnd.to_hwnd())?;
    let himc = guard.raw();
    // SAFETY: `himc` is live for the scope of `guard` and released on Drop.
    unsafe {
        let has_result = (flags & GCS_RESULTSTR.0) != 0;
        let has_comp = (flags & GCS_COMPSTR.0) != 0;
        let has_cursor = (flags & GCS_CURSORPOS.0) != 0;

        let result = if has_result {
            read_ime_utf16(himc, GCS_RESULTSTR).map(|u| String::from_utf16_lossy(&u))
        } else {
            None
        };

        let mut preedit = None;
        let mut cursor_u16 = None;
        let mut clauses_u16 = Vec::new();

        if (has_comp || (has_cursor && !has_result))
            && let Some(u16_comp) = read_ime_utf16(himc, GCS_COMPSTR)
        {
            let text = String::from_utf16_lossy(&u16_comp);
            let cur_raw = ImmGetCompositionStringW(himc, GCS_CURSORPOS, None, 0);
            let u16_idx = if cur_raw < 0 {
                u16_comp.len()
            } else {
                (cur_raw as usize).min(u16_comp.len())
            };
            cursor_u16 = Some(u16_idx);
            preedit = Some(text);
            let attrs = read_ime_bytes(himc, GCS_COMPATTR);
            let raw_clauses = read_ime_bytes(himc, GCS_COMPCLAUSE);
            let bounds: Vec<u32> = raw_clauses
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| u32::from_ne_bytes(*chunk))
                .collect();
            for pair in bounds.windows(2) {
                let (u0, u1) = (pair[0], pair[1]);
                let attr = u32::from(attrs.get(u0 as usize).copied().unwrap_or(0));
                let target = attr == ATTR_TARGET_CONVERTED || attr == ATTR_TARGET_NOTCONVERTED;
                clauses_u16.push((u0, u1, target));
            }
        }

        Some(ImeComposition {
            result,
            preedit,
            cursor_u16,
            clauses_u16,
        })
    }
}

pub(crate) fn set_position(hwnd: WindowHandle, pt_client_px: PointPx) {
    let Some(guard) = ImeContextGuard::acquire(hwnd.to_hwnd()) else {
        return;
    };
    let himc = guard.raw();
    let pt = POINT {
        x: pt_client_px.x,
        y: pt_client_px.y,
    };
    let comp = COMPOSITIONFORM {
        dwStyle: CFS_POINT,
        ptCurrentPos: pt,
        ..Default::default()
    };
    let cand = CANDIDATEFORM {
        dwIndex: 0,
        dwStyle: CFS_CANDIDATEPOS,
        ptCurrentPos: pt,
        ..Default::default()
    };
    // SAFETY: `himc` is live for the scope of `guard`.
    unsafe {
        let _ = ImmSetCompositionWindow(himc, &comp);
        let _ = ImmSetCandidateWindow(himc, &cand);
    }
}

// ImmNotifyIME synchronously re-enters wndproc with WM_IME_COMPOSITION / WM_IME_ENDCOMPOSITION.
pub(super) fn notify(hwnd: WindowHandle, action: ImeAction) {
    let idx = match action {
        ImeAction::None => return,
        ImeAction::Complete => CPS_COMPLETE,
        ImeAction::Cancel => CPS_CANCEL,
    };
    let Some(guard) = ImeContextGuard::acquire(hwnd.to_hwnd()) else {
        return;
    };
    // SAFETY: Notify IME composition state on a live HWND; `guard` releases HIMC on Drop.
    unsafe {
        let _ = ImmNotifyIME(guard.raw(), NI_COMPOSITIONSTR, idx, 0);
    }
}
