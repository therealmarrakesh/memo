use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::io::path::{canonicalize_on_disk, clean_display_path, ensure_extended_path};
use crate::io::{Encoding, LineEnding, SaveError, SaveErrorKind, SaveOutcome};
use crate::platform::codepage::{ActiveCodePage, AnsiScratch};
use crate::platform::fs::{self as pfs, FileAttrs, FileTargetProbe, ReplaceError};
use crate::platform::mem::PageBytes;
use crate::text::find_byte;
use crate::text::rope::{Rope, SLAB_BYTES};

const SAVE_SUBCHUNK_BYTES: usize = 32 * 1024;
const SAVE_SMALL_BUF_MAX: usize = 32 * 1024;
static SIBLING_SEQ: AtomicU64 = AtomicU64::new(0);

enum SaveBuf {
    Small(Vec<u8>),
    Slab(PageBytes),
}

impl SaveBuf {
    fn for_size_hint(hint_bytes: usize) -> Self {
        if hint_bytes > SAVE_SMALL_BUF_MAX
            && let Some(pb) = PageBytes::try_new(SLAB_BYTES)
        {
            return Self::Slab(pb);
        }
        let cap = hint_bytes
            .next_power_of_two()
            .clamp(4096, SAVE_SMALL_BUF_MAX);
        Self::Small(vec![0u8; cap])
    }

    fn cap(&self) -> usize {
        match self {
            Self::Small(v) => v.len(),
            Self::Slab(pb) => pb.cap(),
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Small(v) => v.as_slice(),
            Self::Slab(pb) => pb.as_slice(),
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Small(v) => v.as_mut_slice(),
            Self::Slab(pb) => pb.as_mut_slice(),
        }
    }
}

struct SaveWriter {
    file: File,
    buf: SaveBuf,
    pos: usize,
    bytes_written: u64,
}

impl SaveWriter {
    fn new(file: File, hint_bytes: usize) -> Self {
        Self {
            file,
            buf: SaveBuf::for_size_hint(hint_bytes),
            pos: 0,
            bytes_written: 0,
        }
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        if self.pos > 0 {
            self.file.write_all(&self.buf.as_slice()[..self.pos])?;
            self.pos = 0;
        }
        Ok(())
    }

    fn write_all(&mut self, mut data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.bytes_written += data.len() as u64;
        let cap = self.buf.cap();
        if self.pos == 0 && data.len() >= cap {
            return self.file.write_all(data);
        }
        while !data.is_empty() {
            let space = cap - self.pos;
            if data.len() <= space {
                self.buf.as_mut_slice()[self.pos..self.pos + data.len()].copy_from_slice(data);
                self.pos += data.len();
                if self.pos == cap {
                    self.flush_buf()?;
                }
                break;
            }
            if self.pos == 0 && data.len() >= cap {
                self.file.write_all(data)?;
                break;
            }
            self.buf.as_mut_slice()[self.pos..cap].copy_from_slice(&data[..space]);
            self.pos = cap;
            self.flush_buf()?;
            data = &data[space..];
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<(File, u64)> {
        self.flush_buf()?;
        Ok((self.file, self.bytes_written))
    }
}

fn preallocate_utf8_file(
    file: &File,
    rope: &Rope,
    encoding: Encoding,
    line_ending: LineEnding,
) -> io::Result<()> {
    let bom_len: u64 = match encoding {
        Encoding::Utf8 => 0,
        Encoding::Utf8Bom => 3,
        _ => return Ok(()),
    };
    let extra_cr: u64 = if line_ending == LineEnding::CrLf {
        rope.len_lines().saturating_sub(1) as u64
    } else {
        0
    };
    let exact_bytes = bom_len
        .saturating_add(rope.len_bytes() as u64)
        .saturating_add(extra_cr);
    if exact_bytes < 64 * 1024 {
        return Ok(());
    }
    pfs::preallocate_file(file, exact_bytes)
}

fn next_bounded_cut(s: &str, max_bytes: usize) -> usize {
    let i = s.floor_char_boundary(max_bytes);
    if i == 0 {
        s.chars().next().map_or(0, char::len_utf8)
    } else {
        i
    }
}

fn ansi_would_be_lossy(rope: &Rope, acp: ActiveCodePage) -> bool {
    let max_char_size = acp.max_char_size().clamp(1, 4);
    let mut ansi_scratch = AnsiScratch::default();
    for chunk in rope.chunks() {
        if chunk.is_ascii() {
            continue;
        }
        let mut rem = chunk;
        while !rem.is_empty() {
            let cut = next_bounded_cut(rem, SAVE_SUBCHUNK_BYTES);
            let sub = &rem[..cut];
            rem = &rem[cut..];
            if sub.is_ascii() {
                continue;
            }
            if !matches!(
                acp.encode(max_char_size, sub, true, &mut ansi_scratch),
                Ok((_, false))
            ) {
                return true;
            }
        }
    }
    false
}

fn write_bytes_eol(
    writer: &mut SaveWriter,
    bytes: &[u8],
    line_ending: LineEnding,
) -> io::Result<()> {
    let eol: &[u8] = match line_ending {
        LineEnding::CrLf => b"\r\n",
        LineEnding::Cr => b"\r",
        LineEnding::Lf => return writer.write_all(bytes),
    };
    let mut seg = 0usize;
    while let Some(rel) = find_byte(&bytes[seg..], b'\n') {
        let nl = seg + rel;
        if nl > seg {
            writer.write_all(&bytes[seg..nl])?;
        }
        writer.write_all(eol)?;
        seg = nl + 1;
    }
    if seg < bytes.len() {
        writer.write_all(&bytes[seg..])?;
    }
    Ok(())
}

fn push_ascii_as_utf16(bytes: &[u8], big_endian: bool, out: &mut Vec<u8>) {
    out.reserve(bytes.len() * 2);
    if big_endian {
        for &b in bytes {
            out.extend_from_slice(&[0, b]);
        }
    } else {
        for &b in bytes {
            out.extend_from_slice(&[b, 0]);
        }
    }
}

fn push_ascii_eol_as_utf16(
    bytes: &[u8],
    line_ending: LineEnding,
    big_endian: bool,
    out: &mut Vec<u8>,
) {
    let eol_bytes: &[u8] = match (line_ending, big_endian) {
        (LineEnding::Lf, _) => {
            push_ascii_as_utf16(bytes, big_endian, out);
            return;
        }
        (LineEnding::CrLf, false) => &[b'\r', 0, b'\n', 0],
        (LineEnding::CrLf, true) => &[0, b'\r', 0, b'\n'],
        (LineEnding::Cr, false) => &[b'\r', 0],
        (LineEnding::Cr, true) => &[0, b'\r'],
    };
    let mut seg = 0usize;
    while let Some(rel) = find_byte(&bytes[seg..], b'\n') {
        let nl = seg + rel;
        if nl > seg {
            push_ascii_as_utf16(&bytes[seg..nl], big_endian, out);
        }
        out.extend_from_slice(eol_bytes);
        seg = nl + 1;
    }
    if seg < bytes.len() {
        push_ascii_as_utf16(&bytes[seg..], big_endian, out);
    }
}

fn write_utf16_subslice(
    writer: &mut SaveWriter,
    sub: &str,
    line_ending: LineEnding,
    big_endian: bool,
    u16_bytes: &mut Vec<u8>,
) -> io::Result<()> {
    u16_bytes.clear();
    let bytes = sub.as_bytes();
    if sub.is_ascii() {
        push_ascii_eol_as_utf16(bytes, line_ending, big_endian, u16_bytes);
    } else {
        let mut i = 0usize;
        let mut enc = [0u16; 2];
        while i < bytes.len() {
            let run_start = i;
            while i < bytes.len() && bytes[i] < 0x80 {
                i += 1;
            }
            if i > run_start {
                push_ascii_eol_as_utf16(&bytes[run_start..i], line_ending, big_endian, u16_bytes);
            }
            if i < bytes.len() {
                let ch = sub[i..].chars().next().unwrap();
                for &u in ch.encode_utf16(&mut enc).iter() {
                    if big_endian {
                        u16_bytes.extend_from_slice(&u.to_be_bytes());
                    } else {
                        u16_bytes.extend_from_slice(&u.to_le_bytes());
                    }
                }
                i += ch.len_utf8();
            }
        }
    }
    writer.write_all(u16_bytes)
}

fn write_rope_encoded(
    writer: &mut SaveWriter,
    rope: &Rope,
    encoding: Encoding,
    line_ending: LineEnding,
    acp: ActiveCodePage,
) -> io::Result<()> {
    match encoding {
        Encoding::Utf8Bom => writer.write_all(&[0xEF, 0xBB, 0xBF])?,
        Encoding::Utf16Le => writer.write_all(&[0xFF, 0xFE])?,
        Encoding::Utf16Be => writer.write_all(&[0xFE, 0xFF])?,
        Encoding::Utf8 | Encoding::Ansi => {}
    }

    let max_char_size = if encoding == Encoding::Ansi {
        acp.max_char_size().clamp(1, 4)
    } else {
        1
    };
    let eol_str = match line_ending {
        LineEnding::CrLf => "\r\n",
        LineEnding::Lf => "\n",
        LineEnding::Cr => "\r",
    };

    let mut expanded = String::new();
    let mut u16_bytes: Vec<u8> = Vec::new();
    let mut ansi_scratch = AnsiScratch::default();
    for chunk in rope.chunks() {
        match encoding {
            Encoding::Utf8 | Encoding::Utf8Bom => {
                write_bytes_eol(writer, chunk.as_bytes(), line_ending)?;
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let big_endian = encoding == Encoding::Utf16Be;
                let mut rem = chunk;
                while !rem.is_empty() {
                    let cut = next_bounded_cut(rem, SAVE_SUBCHUNK_BYTES);
                    let sub = &rem[..cut];
                    rem = &rem[cut..];
                    write_utf16_subslice(writer, sub, line_ending, big_endian, &mut u16_bytes)?;
                }
            }
            Encoding::Ansi => {
                if chunk.is_ascii() {
                    write_bytes_eol(writer, chunk.as_bytes(), line_ending)?;
                } else {
                    let mut rem = chunk;
                    while !rem.is_empty() {
                        let cut = next_bounded_cut(rem, SAVE_SUBCHUNK_BYTES);
                        let sub = &rem[..cut];
                        rem = &rem[cut..];
                        if sub.is_ascii() {
                            write_bytes_eol(writer, sub.as_bytes(), line_ending)?;
                            continue;
                        }
                        let piece: &str = if line_ending == LineEnding::Lf
                            || find_byte(sub.as_bytes(), b'\n').is_none()
                        {
                            sub
                        } else {
                            expanded.clear();
                            let bytes = sub.as_bytes();
                            let mut seg = 0usize;
                            while let Some(rel) = find_byte(&bytes[seg..], b'\n') {
                                let nl = seg + rel;
                                expanded.push_str(&sub[seg..nl]);
                                expanded.push_str(eol_str);
                                seg = nl + 1;
                            }
                            if seg < sub.len() {
                                expanded.push_str(&sub[seg..]);
                            }
                            &expanded
                        };
                        let (bytes, _) =
                            acp.encode(max_char_size, piece, false, &mut ansi_scratch)?;
                        writer.write_all(bytes)?;
                    }
                }
            }
        }
    }
    Ok(())
}

// Clamp sibling filename to NTFS's 255 UTF-16 code-unit limit without splitting surrogate pairs.
fn clamped_sibling_filename(base_name: &OsStr, suffix: &str) -> OsString {
    const MAX_NTFS_UNITS: usize = 255;
    let suffix_units: Vec<u16> = suffix.encode_utf16().collect();
    let max_base = MAX_NTFS_UNITS.saturating_sub(suffix_units.len());
    let mut base_units: Vec<u16> = base_name.encode_wide().collect();
    if base_units.len() > max_base {
        base_units.truncate(max_base);
        if let Some(&last) = base_units.last()
            && (0xD800..=0xDBFF).contains(&last)
        {
            base_units.pop();
        }
    }
    base_units.extend_from_slice(&suffix_units);
    OsString::from_wide(&base_units)
}

fn sibling_path(target: &Path, suffix: &str) -> PathBuf {
    let base = target.file_name().unwrap_or_else(|| OsStr::new("memo"));
    let name = clamped_sibling_filename(base, suffix);
    match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(name),
        _ => PathBuf::from(name),
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }

    fn remove_now(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        self.remove_now();
    }
}

fn create_sibling_temp(target: &Path) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = SIBLING_SEQ.fetch_add(1, Ordering::Relaxed);
        let suffix = format!(".memo-save-{pid}-{seq}");
        let cand = ensure_extended_path(&sibling_path(target, &suffix));
        match OpenOptions::new().write(true).create_new(true).open(&cand) {
            Ok(f) => return Ok((cand, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Could not allocate a temporary save file.",
    ))
}

fn pick_sibling_backup(target: &Path) -> io::Result<PathBuf> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = SIBLING_SEQ.fetch_add(1, Ordering::Relaxed);
        let suffix = format!(".memo-bak-{pid}-{seq}");
        let cand = ensure_extended_path(&sibling_path(target, &suffix));
        if !cand.exists() {
            return Ok(cand);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Could not allocate a backup file name.",
    ))
}

fn write_in_place_file(
    file: File,
    rope: &Rope,
    encoding: Encoding,
    line_ending: LineEnding,
    acp: ActiveCodePage,
) -> io::Result<()> {
    let mut writer = SaveWriter::new(file, rope.len_bytes());
    write_rope_encoded(&mut writer, rope, encoding, line_ending, acp)?;
    let (file, written) = writer.finish()?;
    file.set_len(written)?;
    file.sync_all()
}

fn write_in_place(
    resolved_ext: &Path,
    rope: &Rope,
    encoding: Encoding,
    line_ending: LineEnding,
    acp: ActiveCodePage,
) -> io::Result<()> {
    // Win32 OPEN_EXISTING (no create/truncate) preserves HIDDEN/SYSTEM attributes and avoids early truncation.
    let file = OpenOptions::new().write(true).open(resolved_ext)?;
    write_in_place_file(file, rope, encoding, line_ending, acp)
}

pub(crate) struct SaveRequest<'a> {
    pub target_path: &'a Path,
    pub rope: &'a Rope,
    pub encoding: Encoding,
    pub line_ending: LineEnding,
    pub allow_lossy: bool,
    pub force_lossy_prompt: bool,
    pub excluded_keys: &'a [Vec<u16>],
    pub excluded_paths: &'a [PathBuf],
}

pub(crate) fn save_file_sync(req: SaveRequest<'_>) -> Result<SaveOutcome, SaveError> {
    let SaveRequest {
        target_path,
        rope,
        encoding,
        line_ending,
        allow_lossy,
        force_lossy_prompt,
        excluded_keys,
        excluded_paths,
    } = req;
    let (resolved, canonical_key) = canonicalize_on_disk(target_path);

    let is_excluded = excluded_keys.iter().any(|k| k == &canonical_key)
        || excluded_paths.iter().any(|p| {
            let (_, k) = canonicalize_on_disk(p);
            !k.is_empty() && k == canonical_key
        });
    if is_excluded {
        return Err(SaveError::new(resolved, SaveErrorKind::TargetBusy));
    }

    let resolved_ext = ensure_extended_path(&resolved);
    enum AtomicTarget {
        Missing,
        Existing { attrs: FileAttrs },
    }
    let atomic_target = match pfs::probe_file_target(&resolved_ext)
        .map_err(|e| SaveError::io(&resolved, e))?
    {
        FileTargetProbe::Directory => {
            return Err(SaveError::new(resolved, SaveErrorKind::IsDirectory));
        }
        FileTargetProbe::ReadOnly => {
            return Err(SaveError::new(resolved, SaveErrorKind::ReadOnly));
        }
        FileTargetProbe::Hardlink => None,
        FileTargetProbe::Missing => Some(AtomicTarget::Missing),
        FileTargetProbe::Existing { attrs } => Some(AtomicTarget::Existing { attrs }),
    };

    let acp = ActiveCodePage::active();
    let effective_encoding = if encoding == Encoding::Ansi {
        if acp.is_utf8() {
            if force_lossy_prompt && !allow_lossy {
                return Ok(SaveOutcome::NeedsLossyConfirm {
                    display_path: clean_display_path(&resolved),
                    canonical_key,
                });
            }
            Encoding::Utf8
        } else {
            if !allow_lossy && (force_lossy_prompt || ansi_would_be_lossy(rope, acp)) {
                return Ok(SaveOutcome::NeedsLossyConfirm {
                    display_path: clean_display_path(&resolved),
                    canonical_key,
                });
            }
            Encoding::Ansi
        }
    } else {
        encoding
    };

    let Some(atomic_target) = atomic_target else {
        write_in_place(&resolved_ext, rope, effective_encoding, line_ending, acp)
            .map_err(|e| SaveError::io(&resolved, e))?;
        return Ok(SaveOutcome::Saved {
            resolved_path: resolved,
            canonical_key,
            encoding: effective_encoding,
            line_ending,
        });
    };

    let (temp_path, temp_file) = match create_sibling_temp(&resolved) {
        Ok(pair) => pair,
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied
                && matches!(atomic_target, AtomicTarget::Existing { .. }) =>
        {
            write_in_place(&resolved_ext, rope, effective_encoding, line_ending, acp)
                .map_err(|e2| SaveError::io(&resolved, e2))?;
            return Ok(SaveOutcome::Saved {
                resolved_path: resolved,
                canonical_key,
                encoding: effective_encoding,
                line_ending,
            });
        }
        Err(e) => return Err(SaveError::io(&resolved, e)),
    };
    let mut temp_guard = TempFileGuard::new(temp_path.clone());

    let write_res: io::Result<()> = (|| {
        preallocate_utf8_file(&temp_file, rope, effective_encoding, line_ending)?;
        let mut writer = SaveWriter::new(temp_file, rope.len_bytes());
        write_rope_encoded(&mut writer, rope, effective_encoding, line_ending, acp)?;
        let (file, _) = writer.finish()?;
        file.sync_all()
    })();
    if let Err(e) = write_res {
        return Err(SaveError::io(&resolved, e));
    }

    if let AtomicTarget::Existing { attrs } = atomic_target
        && let Some(preserve_attrs) = attrs.preserved_hidden_system()
    {
        let _ = pfs::set_file_attributes(&temp_path, preserve_attrs);
    }

    match atomic_target {
        AtomicTarget::Missing => {
            pfs::move_file_replace(&temp_path, &resolved_ext)
                .map_err(|e| SaveError::io(&resolved, e))?;
            temp_guard.disarm();
            let (final_path, final_key) = canonicalize_on_disk(&resolved);
            Ok(SaveOutcome::Saved {
                resolved_path: final_path,
                canonical_key: final_key,
                encoding: effective_encoding,
                line_ending,
            })
        }
        AtomicTarget::Existing { .. } => {
            let backup_path =
                pick_sibling_backup(&resolved).map_err(|e| SaveError::io(&resolved, e))?;

            // Tier 1: ReplaceFileW (preserves NTFS metadata, ACLs, creation time, streams).
            let tier1_err = match pfs::replace_file_atomic(&resolved_ext, &temp_path, &backup_path) {
                Ok(()) => {
                    temp_guard.disarm();
                    let _ = fs::remove_file(&backup_path);
                    return Ok(SaveOutcome::Saved {
                        resolved_path: resolved,
                        canonical_key,
                        encoding: effective_encoding,
                        line_ending,
                    });
                }
                Err(ReplaceError::UnableToMoveReplacement {
                    err,
                    temp_path,
                    backup_path,
                }) => {
                    temp_guard.disarm();
                    return Err(SaveError::new(
                        resolved,
                        SaveErrorKind::ReplacePartial {
                            err,
                            temp_path,
                            backup_path,
                        },
                    ));
                }
                Err(ReplaceError::Other(err)) => err,
            };

            // Tier 2: Atomic MoveFileExW (handles WSL, FUSE/WinFsp, WebDAV, SMB, OneDrive).
            if pfs::move_file_replace(&temp_path, &resolved_ext).is_ok() {
                temp_guard.disarm();
                return Ok(SaveOutcome::Saved {
                    resolved_path: resolved,
                    canonical_key,
                    encoding: effective_encoding,
                    line_ending,
                });
            }

            // Tier 3: Probe writability first; delete temp before streaming in-place (zero orphans, zero double space).
            let Ok(in_place_file) = OpenOptions::new().write(true).open(&resolved_ext) else {
                return Err(SaveError::io(&resolved, tier1_err));
            };
            temp_guard.remove_now();
            write_in_place_file(in_place_file, rope, effective_encoding, line_ending, acp)
                .map_err(|e| SaveError::io(&resolved, e))?;
            Ok(SaveOutcome::Saved {
                resolved_path: resolved,
                canonical_key,
                encoding: effective_encoding,
                line_ending,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use super::clamped_sibling_filename;

    #[test]
    fn clamped_sibling_filename_respects_255_units_and_surrogates() {
        // 130 emoji = 260 UTF-16 code units; clamping must not leave a dangling high surrogate.
        let base: String = std::iter::repeat_n('😀', 130).collect();
        let out = clamped_sibling_filename(OsStr::new(&base), ".memo-save-1-0");
        let units: Vec<u16> = out.encode_wide().collect();
        assert!(units.len() <= 255);
        assert!(String::from_utf16(&units).is_ok());
    }
}
