use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::platform::fs;

fn eq_ascii_ci(units: &[u16], ascii: &[u8]) -> bool {
    units.len() == ascii.len()
        && units.iter().zip(ascii.iter()).all(|(&u, &b)| {
            u <= 0x7F && (u as u8).eq_ignore_ascii_case(&b)
        })
}

pub(crate) fn clean_display_path(path: &Path) -> String {
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.len() >= 8 && eq_ascii_ci(&units[..8], b"\\\\?\\UNC\\") {
        let mut out = Vec::with_capacity(units.len() - 6);
        out.push(b'\\' as u16);
        out.push(b'\\' as u16);
        out.extend_from_slice(&units[8..]);
        return String::from_utf16_lossy(&out);
    }
    if units.len() >= 4 && eq_ascii_ci(&units[..4], b"\\\\?\\") {
        // Preserve \\?\Volume{...}\ verbatim; stripping \\?\ breaks volume GUID paths.
        if units.len() >= 11 && eq_ascii_ci(&units[4..11], b"Volume{") {
            return String::from_utf16_lossy(&units);
        }
        return String::from_utf16_lossy(&units[4..]);
    }
    String::from_utf16_lossy(&units)
}

// Locale-independent 1-to-1 BMP NTFS $UpCase fold (leaves surrogates and NTFS-invariant codepoints untouched).
fn ntfs_upcase_u16(u: u16) -> u16 {
    if !(0x0061..=0xFF5A).contains(&u) {
        return u;
    }
    if u <= 0x007A {
        return u - 32;
    }
    if matches!(
        u,
        0x00B5
            | 0x00DF
            | 0x0131
            | 0x017F
            | 0x03C2
            | 0x03D0
            | 0x03D1
            | 0x03D5
            | 0x03D6
            | 0x03F0
            | 0x03F1
            | 0x03F5
            | 0x1E9B
            | 0x1FBE
    ) {
        return u;
    }
    if let Some(ch) = char::from_u32(u32::from(u)) {
        let mut iter = ch.to_uppercase();
        if let Some(first) = iter.next()
            && iter.next().is_none()
            && (first as u32) <= 0xFFFF
        {
            return first as u16;
        }
    }
    u
}

pub(crate) fn lexical_key(path: &Path) -> Vec<u16> {
    let mut raw: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|u| if u == b'/' as u16 { b'\\' as u16 } else { u })
        .collect();

    if raw.is_empty() {
        return raw;
    }

    let mut prefix: Vec<u16> = Vec::new();
    let mut rest: &[u16] = &raw;
    let anchored: bool;
    let mut min_keep: usize = 0;

    if raw.len() >= 11
        && eq_ascii_ci(&raw[..4], b"\\\\?\\")
        && eq_ascii_ci(&raw[4..11], b"Volume{")
    {
        if let Some(close) = raw[11..].iter().position(|&u| u == b'}' as u16) {
            let end = 11 + close + 1;
            prefix.extend_from_slice(&raw[..end]);
            prefix.push(b'\\' as u16);
            rest = if end < raw.len() && raw[end] == b'\\' as u16 {
                &raw[end + 1..]
            } else {
                &raw[end..]
            };
            anchored = true;
        } else {
            prefix.extend_from_slice(&raw[..4]);
            rest = &raw[4..];
            anchored = true;
        }
    } else if raw.len() >= 4 && eq_ascii_ci(&raw[..4], b"\\\\.\\") {
        prefix.extend_from_slice(&raw[..4]);
        rest = &raw[4..];
        anchored = true;
    } else {
        // Strip \\?\UNC\ -> \\ and \\?\ -> bare path before classifying root.
        if raw.len() >= 8 && eq_ascii_ci(&raw[..8], b"\\\\?\\UNC\\") {
            let mut stripped = Vec::with_capacity(raw.len() - 6);
            stripped.push(b'\\' as u16);
            stripped.push(b'\\' as u16);
            stripped.extend_from_slice(&raw[8..]);
            raw = stripped;
            rest = &raw;
        } else if raw.len() >= 4 && eq_ascii_ci(&raw[..4], b"\\\\?\\") {
            raw.drain(..4);
            rest = &raw;
        }

        if rest.len() >= 2 && rest[0] == b'\\' as u16 && rest[1] == b'\\' as u16 {
            prefix.push(b'\\' as u16);
            prefix.push(b'\\' as u16);
            rest = &rest[2..];
            anchored = true;
            min_keep = 2;
        } else if rest.len() >= 2
            && rest[0] <= 0x7F
            && (rest[0] as u8).is_ascii_alphabetic()
            && rest[1] == b':' as u16
        {
            if rest.len() >= 3 && rest[2] == b'\\' as u16 {
                prefix.extend_from_slice(&rest[..3]);
                rest = &rest[3..];
                anchored = true;
            } else {
                prefix.extend_from_slice(&rest[..2]);
                rest = &rest[2..];
                anchored = false;
            }
        } else if !rest.is_empty() && rest[0] == b'\\' as u16 {
            prefix.push(b'\\' as u16);
            rest = &rest[1..];
            anchored = true;
        } else {
            anchored = false;
        }
    }

    let dot = [b'.' as u16];
    let dotdot = [b'.' as u16, b'.' as u16];
    let mut segments: Vec<&[u16]> = Vec::new();
    for seg in rest.split(|&u| u == b'\\' as u16) {
        if seg.is_empty() || seg == dot {
            continue;
        }
        if seg == dotdot {
            if segments.len() > min_keep && segments.last().copied() != Some(&dotdot[..]) {
                segments.pop();
            } else if !anchored {
                segments.push(seg);
            }
        } else {
            segments.push(seg);
        }
    }

    let mut out = prefix;
    for (i, seg) in segments.iter().enumerate() {
        if i > 0 {
            out.push(b'\\' as u16);
        }
        out.extend_from_slice(seg);
    }

    for u in &mut out {
        *u = ntfs_upcase_u16(*u);
    }
    out
}

fn has_win32_device_or_ext_prefix(units: &[u16]) -> bool {
    units.len() >= 4
        && units[0] == b'\\' as u16
        && units[1] == b'\\' as u16
        && (units[2] == b'?' as u16 || units[2] == b'.' as u16)
        && units[3] == b'\\' as u16
}

pub(super) fn ensure_extended_path(path: &Path) -> PathBuf {
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if has_win32_device_or_ext_prefix(&units) {
        return path.to_path_buf();
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut abs_units: Vec<u16> = abs.as_os_str().encode_wide().collect();
    if has_win32_device_or_ext_prefix(&abs_units) {
        return abs;
    }
    if abs_units.len() < 248 {
        return path.to_path_buf();
    }
    for u in &mut abs_units {
        if *u == b'/' as u16 {
            *u = b'\\' as u16;
        }
    }
    if abs_units.len() >= 2 && abs_units[0] == b'\\' as u16 && abs_units[1] == b'\\' as u16 {
        let mut out = Vec::with_capacity(abs_units.len() + 6);
        for &b in b"\\\\?\\UNC\\" {
            out.push(b as u16);
        }
        out.extend_from_slice(&abs_units[2..]);
        return PathBuf::from(OsString::from_wide(&out));
    }
    if abs_units.len() >= 3
        && abs_units[0] <= 0x7F
        && (abs_units[0] as u8).is_ascii_alphabetic()
        && abs_units[1] == b':' as u16
        && abs_units[2] == b'\\' as u16
    {
        let mut out = Vec::with_capacity(abs_units.len() + 4);
        for &b in b"\\\\?\\" {
            out.push(b as u16);
        }
        out.extend_from_slice(&abs_units);
        return PathBuf::from(OsString::from_wide(&out));
    }
    abs
}

fn final_path_for_existing(path: &Path) -> Option<PathBuf> {
    let ext = ensure_extended_path(path);
    fs::final_path_for_existing(&ext)
}

pub(super) fn canonicalize_on_disk(path: &Path) -> (PathBuf, Vec<u16>) {
    let resolved = if let Some(p) = final_path_for_existing(path) {
        p
    } else if let Some(file_name) = path.file_name() {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if let Some(canon_parent) = final_path_for_existing(parent) {
            canon_parent.join(file_name)
        } else {
            path.to_path_buf()
        }
    } else {
        path.to_path_buf()
    };
    let key = lexical_key(&resolved);
    (resolved, key)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn clean_display_preserves_device_and_volume_guid() {
        assert_eq!(
            clean_display_path(Path::new(r"\\?\C:\Users\test.txt")),
            r"C:\Users\test.txt"
        );
        assert_eq!(
            clean_display_path(Path::new(r"\\?\unc\Server\Share\a.txt")),
            r"\\Server\Share\a.txt"
        );
        assert_eq!(
            clean_display_path(Path::new(r"\\?\Volume{1234-5678}\dir\a.txt")),
            r"\\?\Volume{1234-5678}\dir\a.txt"
        );
        assert_eq!(
            clean_display_path(Path::new(r"\\.\C:\dir\a.txt")),
            r"\\.\C:\dir\a.txt"
        );
    }

    #[test]
    fn lexical_key_normalizes_unc_dots_and_ntfs_case() {
        let a = lexical_key(Path::new(r"\\?\UNC\Server\Share\sub\..\..\..\dir\file.txt"));
        let b = lexical_key(Path::new(r"\\server\SHARE\DIR\FILE.TXT\"));
        assert_eq!(a, b);
        assert_eq!(String::from_utf16_lossy(&a), r"\\SERVER\SHARE\DIR\FILE.TXT");

        // Unanchored paths keep leading `..`, anchored drop overflow `..`.
        let rel = lexical_key(Path::new(r"a\..\..\b"));
        assert_eq!(String::from_utf16_lossy(&rel), r"..\B");
        let abs = lexical_key(Path::new(r"c:\..\..\b"));
        assert_eq!(String::from_utf16_lossy(&abs), r"C:\B");

        // Volume GUID & device prefixes stay intact.
        let vol = lexical_key(Path::new(r"\\?\Volume{abc}\x\..\y"));
        assert_eq!(String::from_utf16_lossy(&vol), r"\\?\VOLUME{ABC}\Y");
        let dev = lexical_key(Path::new(r"\\.\pipe\foo"));
        assert_eq!(String::from_utf16_lossy(&dev), r"\\.\PIPE\FOO");

        // NTFS $UpCase invariants: Turkish-safe i->I, untouched ß/ς/ı/ſ.
        assert_eq!(ntfs_upcase_u16('i' as u16), 'I' as u16);
        assert_eq!(ntfs_upcase_u16('ß' as u16), 'ß' as u16);
        assert_eq!(ntfs_upcase_u16('ς' as u16), 'ς' as u16);
        assert_eq!(ntfs_upcase_u16('ı' as u16), 'ı' as u16);
        assert_eq!(ntfs_upcase_u16('ſ' as u16), 'ſ' as u16);
    }

    #[test]
    fn extended_path_and_clean_display_rules() {
        assert_eq!(
            ensure_extended_path(Path::new(r"C:\short\file.txt")),
            Path::new(r"C:\short\file.txt")
        );
        assert_eq!(
            ensure_extended_path(Path::new(r"\\.\NUL")),
            Path::new(r"\\.\NUL")
        );
        let long_drive = format!(r"C:\{}\file.txt", "a".repeat(250));
        let ext_drive = ensure_extended_path(Path::new(&long_drive));
        assert!(ext_drive.to_string_lossy().starts_with(r"\\?\C:\"));
        assert_eq!(clean_display_path(&ext_drive), long_drive);

        let long_unc = format!(r"\\server\share\{}\file.txt", "b".repeat(250));
        let ext_unc = ensure_extended_path(Path::new(&long_unc));
        assert!(ext_unc.to_string_lossy().starts_with(r"\\?\UNC\server\share\"));
        assert_eq!(clean_display_path(&ext_unc), long_unc);
    }
}
