use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::io::path::{canonicalize_on_disk, ensure_extended_path, lexical_key};
use crate::io::{Encoding, LineEnding, LoadError, LoadErrorKind, LoadedFile};
use crate::platform::codepage::ActiveCodePage;
use crate::platform::fs;
use crate::platform::mem::{PageBuf, PageBytes, Utf8PageResult};
use crate::text::rope::{Rope, RopeBuilder, SLAB_BYTES};
use crate::text::{MAX_DOCUMENT_BYTES, find_byte};

const LOAD_SUBCHUNK_BYTES: usize = 32 * 1024;
const EOL_STAGE_FLUSH_BYTES: usize = 16 * 1024;

enum DecodeFailure {
    Invalid,
    TooLarge(u64),
    Cancelled,
    Io(io::Error),
}

struct EolNormalizer {
    builder: RopeBuilder,
    stage: String,
    pending_cr: bool,
    first_eol: Option<LineEnding>,
    mixed_eol: bool,
}

impl EolNormalizer {
    fn new() -> Self {
        Self {
            builder: RopeBuilder::new(),
            stage: String::new(),
            pending_cr: false,
            first_eol: None,
            mixed_eol: false,
        }
    }

    #[inline]
    fn need_lf_scan(&self) -> bool {
        !self.mixed_eol && self.first_eol != Some(LineEnding::Lf)
    }

    fn record_eol(&mut self, eol: LineEnding) {
        match self.first_eol {
            None => self.first_eol = Some(eol),
            Some(first) if first != eol => self.mixed_eol = true,
            _ => {}
        }
    }

    fn flush_stage(&mut self) {
        if !self.stage.is_empty() {
            self.builder.append(&self.stage);
            self.stage.clear();
        }
    }

    fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let mut start = 0usize;
        if self.pending_cr {
            self.pending_cr = false;
            if s.as_bytes()[0] == b'\n' {
                self.record_eol(LineEnding::CrLf);
                self.builder.append("\n");
                start = 1;
            } else {
                self.record_eol(LineEnding::Cr);
                self.builder.append("\n");
            }
            if start == s.len() {
                return;
            }
        }

        let bytes = s.as_bytes();
        let Some(first_cr_rel) = find_byte(&bytes[start..], b'\r') else {
            if self.need_lf_scan() && find_byte(&bytes[start..], b'\n').is_some() {
                self.record_eol(LineEnding::Lf);
            }
            self.builder.append(&s[start..]);
            return;
        };

        let len = s.len();
        let mut seg_start = start;
        let mut cr_pos = start + first_cr_rel;
        loop {
            if self.need_lf_scan() && find_byte(&bytes[seg_start..cr_pos], b'\n').is_some() {
                self.record_eol(LineEnding::Lf);
            }
            if cr_pos > seg_start {
                let seg = &s[seg_start..cr_pos];
                if seg.len() >= EOL_STAGE_FLUSH_BYTES {
                    self.flush_stage();
                    self.builder.append(seg);
                } else {
                    if self.stage.len() + seg.len() > EOL_STAGE_FLUSH_BYTES {
                        self.flush_stage();
                    }
                    self.stage.push_str(seg);
                }
            }

            if cr_pos + 1 < len {
                if bytes[cr_pos + 1] == b'\n' {
                    self.record_eol(LineEnding::CrLf);
                    self.stage.push('\n');
                    seg_start = cr_pos + 2;
                } else {
                    self.record_eol(LineEnding::Cr);
                    self.stage.push('\n');
                    seg_start = cr_pos + 1;
                }
            } else {
                self.pending_cr = true;
                break;
            }

            if self.stage.len() >= EOL_STAGE_FLUSH_BYTES {
                self.flush_stage();
            }

            if seg_start >= len {
                break;
            }
            match find_byte(&bytes[seg_start..], b'\r') {
                Some(rel) => cr_pos = seg_start + rel,
                None => {
                    if self.need_lf_scan() && find_byte(&bytes[seg_start..], b'\n').is_some() {
                        self.record_eol(LineEnding::Lf);
                    }
                    self.flush_stage();
                    self.builder.append(&s[seg_start..len]);
                    break;
                }
            }
        }
        self.flush_stage();
    }

    fn try_push_direct_slab(&mut self, pb: PageBuf) -> Result<(), PageBuf> {
        let bytes = pb.as_str().as_bytes();
        if self.pending_cr
            || !self.builder.can_accept_direct_slab()
            || pb.len() < SLAB_BYTES - 8
            || find_byte(bytes, b'\r').is_some()
        {
            return Err(pb);
        }
        if self.need_lf_scan() && find_byte(bytes, b'\n').is_some() {
            self.record_eol(LineEnding::Lf);
        }
        self.builder.append_slab(pb);
        Ok(())
    }

    fn finish(mut self) -> (Rope, LineEnding, bool) {
        if self.pending_cr {
            self.pending_cr = false;
            self.record_eol(LineEnding::Cr);
            self.builder.append("\n");
        }
        let rope = self.builder.finish();
        (
            rope,
            self.first_eol.unwrap_or(LineEnding::CrLf),
            self.mixed_eol,
        )
    }
}

fn read_chunk_checked(
    file: &mut File,
    buf: &mut [u8],
    total_read: &mut u64,
    cancel: &AtomicBool,
) -> Result<usize, DecodeFailure> {
    if cancel.load(Ordering::Acquire) {
        return Err(DecodeFailure::Cancelled);
    }
    let n = file.read(buf).map_err(DecodeFailure::Io)?;
    if cancel.load(Ordering::Acquire) {
        return Err(DecodeFailure::Cancelled);
    }
    *total_read = total_read.saturating_add(n as u64);
    if *total_read > MAX_DOCUMENT_BYTES as u64 {
        return Err(DecodeFailure::TooLarge(*total_read));
    }
    Ok(n)
}

fn read_fill_checked(
    file: &mut File,
    buf: &mut [u8],
    total_read: &mut u64,
    cancel: &AtomicBool,
) -> Result<(usize, bool), DecodeFailure> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = read_chunk_checked(file, &mut buf[filled..], total_read, cancel)?;
        if n == 0 {
            return Ok((filled, true));
        }
        filled += n;
    }
    Ok((filled, false))
}

enum FirstChunk<'a> {
    Stack(&'a mut [u8], usize, bool),
    Page(PageBytes, usize, bool),
}

impl FirstChunk<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Stack(buf, len, _) => &buf[..*len],
            Self::Page(pb, len, _) => &pb.as_slice()[..*len],
        }
    }

    fn is_eof(&self) -> bool {
        match self {
            Self::Stack(_, _, eof) | Self::Page(_, _, eof) => *eof,
        }
    }

    fn strip_prefix_bytes(&mut self, skip: usize) {
        match self {
            Self::Stack(buf, len, _) => {
                buf.copy_within(skip..*len, 0);
                *len -= skip;
            }
            Self::Page(pb, len, _) => {
                pb.as_mut_slice().copy_within(skip..*len, 0);
                *len -= skip;
            }
        }
    }
}

fn alloc_slab() -> Result<PageBytes, DecodeFailure> {
    PageBytes::try_new(SLAB_BYTES).ok_or_else(|| {
        DecodeFailure::Io(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "Failed to allocate file decode buffer.",
        ))
    })
}

enum ActiveChunk<'a> {
    Stack(&'a [u8]),
    Page(PageBytes),
    Empty,
}

enum AnsiTail {
    Page { raw: PageBytes, len: usize },
    Vec(Vec<u8>),
}

struct AnsiContinue {
    norm: EolNormalizer,
    tail: AnsiTail,
    eof: bool,
    total_read: u64,
}

enum AnsiStart {
    Rewind,
    Continue(Box<AnsiContinue>),
}

enum Utf8DecodeOutcome {
    Done(Rope, LineEnding, bool),
    FallbackAnsi(AnsiStart),
}

fn commit_page_buf(norm: &mut EolNormalizer, pb: PageBuf) -> Option<PageBytes> {
    if pb.is_empty() {
        return Some(pb.into_page_bytes());
    }
    match norm.try_push_direct_slab(pb) {
        Ok(()) => None,
        Err(pb) => {
            norm.push_str(pb.as_str());
            Some(pb.into_page_bytes())
        }
    }
}

fn decode_utf8_stream(
    file: &mut File,
    first: FirstChunk<'_>,
    total_read: &mut u64,
    allow_ansi_fallback: bool,
    cancel: &AtomicBool,
) -> Result<Utf8DecodeOutcome, DecodeFailure> {
    let mut norm = EolNormalizer::new();
    let mut seen_non_ascii = false;
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;

    let (mut active, mut n, mut eof) = match first {
        FirstChunk::Stack(buf, len, eof) => (ActiveChunk::Stack(buf), len, eof),
        FirstChunk::Page(pb, len, eof) => (ActiveChunk::Page(pb), len, eof),
    };

    loop {
        if n > 0 {
            let track_ascii = allow_ansi_fallback && !seen_non_ascii;
            match std::mem::replace(&mut active, ActiveChunk::Empty) {
                ActiveChunk::Page(raw) => {
                    let raw = if track_ascii {
                        match raw.try_into_ascii_page_buf(n) {
                            Ok(buf) => {
                                if let Some(pb) = commit_page_buf(&mut norm, buf) {
                                    active = ActiveChunk::Page(pb);
                                }
                                None
                            }
                            Err(raw) => Some(raw),
                        }
                    } else {
                        Some(raw)
                    };
                    if let Some(raw) = raw {
                        match raw.try_into_utf8_page_buf(n, eof) {
                            Utf8PageResult::Valid(buf) => {
                                if track_ascii {
                                    seen_non_ascii = true;
                                }
                                if let Some(pb) = commit_page_buf(&mut norm, buf) {
                                    active = ActiveChunk::Page(pb);
                                }
                            }
                            Utf8PageResult::Incomplete {
                                buf,
                                carry: c,
                                carry_len: cl,
                            } => {
                                carry = c;
                                carry_len = cl;
                                if track_ascii && !buf.as_str().is_ascii() {
                                    seen_non_ascii = true;
                                }
                                if let Some(pb) = commit_page_buf(&mut norm, buf) {
                                    active = ActiveChunk::Page(pb);
                                }
                            }
                            Utf8PageResult::Invalid(mut raw) => {
                                if track_ascii {
                                    let first_hi = raw.as_slice()[..n]
                                        .iter()
                                        .position(|&b| b >= 0x80)
                                        .unwrap_or(0);
                                    if first_hi > 0 {
                                        let s = std::str::from_utf8(&raw.as_slice()[..first_hi])
                                            .expect("ASCII prefix is valid UTF-8");
                                        norm.push_str(s);
                                    }
                                    let tail_len = n - first_hi;
                                    raw.as_mut_slice().copy_within(first_hi..n, 0);
                                    return Ok(Utf8DecodeOutcome::FallbackAnsi(
                                        AnsiStart::Continue(Box::new(AnsiContinue {
                                            norm,
                                            tail: AnsiTail::Page { raw, len: tail_len },
                                            eof,
                                            total_read: *total_read,
                                        })),
                                    ));
                                }
                                if allow_ansi_fallback {
                                    return Ok(Utf8DecodeOutcome::FallbackAnsi(AnsiStart::Rewind));
                                }
                                return Err(DecodeFailure::Invalid);
                            }
                        }
                    }
                }
                ActiveChunk::Stack(buf) => match std::str::from_utf8(&buf[..n]) {
                    Ok(s) => {
                        if track_ascii && !s.is_ascii() {
                            seen_non_ascii = true;
                        }
                        norm.push_str(s);
                    }
                    Err(e) if e.error_len().is_none() && !eof => {
                        let valid_end = e.valid_up_to();
                        let rem = &buf[valid_end..n];
                        carry[..rem.len()].copy_from_slice(rem);
                        carry_len = rem.len();
                        if valid_end > 0 {
                            let s = std::str::from_utf8(&buf[..valid_end])
                                .expect("valid UTF-8 prefix");
                            if track_ascii && !s.is_ascii() {
                                seen_non_ascii = true;
                            }
                            norm.push_str(s);
                        }
                    }
                    Err(_) => {
                        if track_ascii {
                            let first_hi = buf[..n].iter().position(|&b| b >= 0x80).unwrap_or(0);
                            if first_hi > 0 {
                                let s = std::str::from_utf8(&buf[..first_hi])
                                    .expect("ASCII prefix is valid UTF-8");
                                norm.push_str(s);
                            }
                            let tail = buf[first_hi..n].to_vec();
                            return Ok(Utf8DecodeOutcome::FallbackAnsi(AnsiStart::Continue(
                                Box::new(AnsiContinue {
                                    norm,
                                    tail: AnsiTail::Vec(tail),
                                    eof,
                                    total_read: *total_read,
                                }),
                            )));
                        }
                        if allow_ansi_fallback {
                            return Ok(Utf8DecodeOutcome::FallbackAnsi(AnsiStart::Rewind));
                        }
                        return Err(DecodeFailure::Invalid);
                    }
                },
                ActiveChunk::Empty => {}
            }
        }

        if eof {
            debug_assert_eq!(carry_len, 0);
            let (rope, eol, mixed) = norm.finish();
            return Ok(Utf8DecodeOutcome::Done(rope, eol, mixed));
        }

        let mut pb = match std::mem::replace(&mut active, ActiveChunk::Empty) {
            ActiveChunk::Page(pb) => pb,
            ActiveChunk::Stack(_) | ActiveChunk::Empty => alloc_slab()?,
        };
        if carry_len > 0 {
            pb.as_mut_slice()[..carry_len].copy_from_slice(&carry[..carry_len]);
        }
        let (read_n, hit_eof) =
            read_fill_checked(file, &mut pb.as_mut_slice()[carry_len..], total_read, cancel)?;
        n = carry_len + read_n;
        carry_len = 0;
        eof = hit_eof;
        active = ActiveChunk::Page(pb);
    }
}

fn push_utf16_unit(
    u: u16,
    pending_high: &mut Option<u16>,
    out: &mut String,
) -> Result<(), DecodeFailure> {
    if let Some(hi) = pending_high.take() {
        if (0xDC00..=0xDFFF).contains(&u) {
            let cp = 0x10000 + (((hi as u32 - 0xD800) << 10) | (u as u32 - 0xDC00));
            let ch = char::from_u32(cp).ok_or(DecodeFailure::Invalid)?;
            out.push(ch);
            Ok(())
        } else {
            Err(DecodeFailure::Invalid)
        }
    } else if (0xD800..=0xDBFF).contains(&u) {
        *pending_high = Some(u);
        Ok(())
    } else if (0xDC00..=0xDFFF).contains(&u) {
        Err(DecodeFailure::Invalid)
    } else if u < 0x80 {
        out.push(u as u8 as char);
        Ok(())
    } else {
        let ch = char::from_u32(u as u32).ok_or(DecodeFailure::Invalid)?;
        out.push(ch);
        Ok(())
    }
}

fn push_utf16_ascii_run(
    units: &[u16],
    pending_high: &mut Option<u16>,
    out: &mut String,
) -> Result<(), DecodeFailure> {
    out.reserve(units.len());
    let mut i = 0usize;
    while i + 4 <= units.len() {
        if pending_high.is_none()
            && (units[i] | units[i + 1] | units[i + 2] | units[i + 3]) < 0x80
        {
            out.push(units[i] as u8 as char);
            out.push(units[i + 1] as u8 as char);
            out.push(units[i + 2] as u8 as char);
            out.push(units[i + 3] as u8 as char);
            i += 4;
            continue;
        }
        push_utf16_unit(units[i], pending_high, out)?;
        i += 1;
    }
    while i < units.len() {
        push_utf16_unit(units[i], pending_high, out)?;
        i += 1;
    }
    Ok(())
}

fn decode_utf16_bytes(
    data: &[u8],
    big_endian: bool,
    odd_byte: &mut Option<u8>,
    pending_high: &mut Option<u16>,
    chunk_buf: &mut String,
    norm: &mut EolNormalizer,
) -> Result<(), DecodeFailure> {
    let mut pos = 0usize;
    if let Some(b0) = odd_byte.take() {
        if data.is_empty() {
            *odd_byte = Some(b0);
            return Ok(());
        }
        chunk_buf.clear();
        let u = if big_endian {
            u16::from_be_bytes([b0, data[0]])
        } else {
            u16::from_le_bytes([b0, data[0]])
        };
        push_utf16_unit(u, pending_high, chunk_buf)?;
        if !chunk_buf.is_empty() {
            norm.push_str(chunk_buf.as_str());
        }
        pos = 1;
    }

    let even_end = pos + ((data.len() - pos) & !1);
    let mut u16_buf = [0u16; 1024];
    while pos < even_end {
        let sub_end = (pos + LOAD_SUBCHUNK_BYTES).min(even_end);
        chunk_buf.clear();
        let mut p = pos;
        while p < sub_end {
            let slice_end = (p + u16_buf.len() * 2).min(sub_end);
            let pairs = data[p..slice_end].as_chunks::<2>().0;
            if big_endian {
                for (dst, pair) in u16_buf.iter_mut().zip(pairs) {
                    *dst = u16::from_be_bytes(*pair);
                }
            } else {
                for (dst, pair) in u16_buf.iter_mut().zip(pairs) {
                    *dst = u16::from_le_bytes(*pair);
                }
            }
            push_utf16_ascii_run(&u16_buf[..pairs.len()], pending_high, chunk_buf)?;
            p = slice_end;
        }
        if !chunk_buf.is_empty() {
            norm.push_str(chunk_buf.as_str());
        }
        pos = sub_end;
    }

    if even_end < data.len() {
        *odd_byte = Some(data[even_end]);
    }
    Ok(())
}

fn decode_utf16_stream(
    file: &mut File,
    first_slice: &[u8],
    first_eof: bool,
    big_endian: bool,
    total_read: &mut u64,
    cancel: &AtomicBool,
) -> Result<(Rope, LineEnding, bool), DecodeFailure> {
    let mut odd_byte: Option<u8> = None;
    let mut pending_high: Option<u16> = None;
    let mut chunk_buf = String::with_capacity(LOAD_SUBCHUNK_BYTES);
    let mut norm = EolNormalizer::new();

    decode_utf16_bytes(
        first_slice,
        big_endian,
        &mut odd_byte,
        &mut pending_high,
        &mut chunk_buf,
        &mut norm,
    )?;

    if !first_eof {
        let mut raw = alloc_slab()?;
        loop {
            let (n, eof) = read_fill_checked(file, raw.as_mut_slice(), total_read, cancel)?;
            if n > 0 {
                decode_utf16_bytes(
                    &raw.as_slice()[..n],
                    big_endian,
                    &mut odd_byte,
                    &mut pending_high,
                    &mut chunk_buf,
                    &mut norm,
                )?;
            }
            if eof {
                break;
            }
        }
    }

    if odd_byte.is_some() || pending_high.is_some() {
        return Err(DecodeFailure::Invalid);
    }
    Ok(norm.finish())
}

const CP1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

fn build_cp1252_lut() -> [Option<char>; 128] {
    std::array::from_fn(|i| {
        if i < 32 {
            Some(CP1252_80_9F[i])
        } else {
            Some((0x80 + i) as u8 as char)
        }
    })
}

fn build_sbcs_lut(acp: ActiveCodePage) -> [Option<char>; 128] {
    std::array::from_fn(|i| acp.decode_sbcs_byte((0x80 + i) as u8))
}

fn decode_sbcs_slice(
    data: &[u8],
    lut: &[Option<char>; 128],
    chunk_buf: &mut String,
    norm: &mut EolNormalizer,
) -> Result<(), DecodeFailure> {
    let mut pos = 0usize;
    while pos < data.len() {
        let sub_end = (pos + LOAD_SUBCHUNK_BYTES).min(data.len());
        let sub = &data[pos..sub_end];
        chunk_buf.clear();
        let mut i = 0usize;
        while i < sub.len() {
            let run_start = i;
            while i < sub.len() && sub[i] < 0x80 {
                i += 1;
            }
            if i > run_start {
                let ascii = std::str::from_utf8(&sub[run_start..i]).expect("ASCII is valid UTF-8");
                chunk_buf.push_str(ascii);
            }
            if i < sub.len() {
                let ch = lut[(sub[i] - 0x80) as usize].ok_or(DecodeFailure::Invalid)?;
                chunk_buf.push(ch);
                i += 1;
            }
        }
        if !chunk_buf.is_empty() {
            norm.push_str(chunk_buf.as_str());
        }
        pos = sub_end;
    }
    Ok(())
}

fn decode_sbcs_stream(
    file: &mut File,
    start: AnsiStart,
    lut: &[Option<char>; 128],
    cancel: &AtomicBool,
) -> Result<(Rope, LineEnding, bool), DecodeFailure> {
    let mut chunk_buf = String::new();
    let (mut norm, mut raw_opt, mut eof, mut total_read) = match start {
        AnsiStart::Rewind => {
            file.seek(SeekFrom::Start(0)).map_err(DecodeFailure::Io)?;
            (EolNormalizer::new(), None, false, 0u64)
        }
        AnsiStart::Continue(cont) => {
            let AnsiContinue {
                mut norm,
                tail,
                eof,
                total_read,
            } = *cont;
            let raw = match tail {
                AnsiTail::Page { raw, len } => {
                    if len > 0 {
                        if raw.as_slice()[..len].is_ascii() {
                            let s = std::str::from_utf8(&raw.as_slice()[..len])
                                .expect("ASCII is valid UTF-8");
                            norm.push_str(s);
                        } else {
                            decode_sbcs_slice(
                                &raw.as_slice()[..len],
                                lut,
                                &mut chunk_buf,
                                &mut norm,
                            )?;
                        }
                    }
                    Some(raw)
                }
                AnsiTail::Vec(buf) => {
                    if !buf.is_empty() {
                        if buf.is_ascii() {
                            let s = std::str::from_utf8(&buf).expect("ASCII is valid UTF-8");
                            norm.push_str(s);
                        } else {
                            decode_sbcs_slice(&buf, lut, &mut chunk_buf, &mut norm)?;
                        }
                    }
                    None
                }
            };
            (norm, raw, eof, total_read)
        }
    };

    while !eof {
        let mut pb = match raw_opt.take() {
            Some(pb) => pb,
            None => alloc_slab()?,
        };
        let (n, hit_eof) = read_fill_checked(file, pb.as_mut_slice(), &mut total_read, cancel)?;
        eof = hit_eof;
        if n == 0 {
            break;
        }
        match pb.try_into_ascii_page_buf(n) {
            Ok(ascii_buf) => {
                raw_opt = commit_page_buf(&mut norm, ascii_buf);
            }
            Err(pb) => {
                decode_sbcs_slice(&pb.as_slice()[..n], lut, &mut chunk_buf, &mut norm)?;
                raw_opt = Some(pb);
            }
        }
    }
    Ok(norm.finish())
}

// Compute trailing incomplete GB18030 byte count (0..=3) by scanning valid 1/2/4-byte sequences.
fn gb18030_trailing_incomplete(data: &[u8]) -> usize {
    let mut i = 0usize;
    let len = data.len();
    while i < len {
        let b0 = data[i];
        if b0 <= 0x7F {
            i += 1;
        } else if (0x81..=0xFE).contains(&b0) {
            if i + 1 >= len {
                return len - i;
            }
            let b1 = data[i + 1];
            if (0x40..=0x7E).contains(&b1) || (0x80..=0xFE).contains(&b1) {
                i += 2;
            } else if (0x30..=0x39).contains(&b1) {
                if i + 2 >= len {
                    return len - i;
                }
                let b2 = data[i + 2];
                if (0x81..=0xFE).contains(&b2) {
                    if i + 3 >= len {
                        return len - i;
                    }
                    let b3 = data[i + 3];
                    if (0x30..=0x39).contains(&b3) {
                        i += 4;
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    0
}

fn ansi_trailing_holdback(acp: ActiveCodePage, data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    if acp.is_gb18030() {
        // No byte < 0x30 can appear inside a multi-byte GB18030 sequence, so scan only the short tail.
        let start = data
            .iter()
            .rposition(|&b| b < 0x30)
            .map_or(0, |pos| pos + 1);
        return gb18030_trailing_incomplete(&data[start..]);
    }
    let mut lead_run = 0usize;
    for &b in data.iter().rev() {
        if acp.is_dbcs_lead_byte(b) {
            lead_run += 1;
        } else {
            break;
        }
    }
    if lead_run % 2 == 1 { 1 } else { 0 }
}

fn decode_ansi_subslice(
    acp: ActiveCodePage,
    bytes: &[u8],
    out_buf: &mut String,
    wide_scratch: &mut Vec<u16>,
) -> Result<(), DecodeFailure> {
    if bytes.is_empty() {
        out_buf.clear();
        return Ok(());
    }
    let written = acp
        .decode_to_utf16(bytes, wide_scratch)
        .map_err(|_| DecodeFailure::Invalid)?;
    let units = &wide_scratch[..written];
    out_buf.clear();
    let mut pending_high: Option<u16> = None;
    push_utf16_ascii_run(units, &mut pending_high, out_buf)?;
    if pending_high.is_some() {
        return Err(DecodeFailure::Invalid);
    }
    Ok(())
}

fn decode_dbcs_slice(
    acp: ActiveCodePage,
    data: &[u8],
    wide_scratch: &mut Vec<u16>,
    chunk_buf: &mut String,
    norm: &mut EolNormalizer,
) -> Result<(), DecodeFailure> {
    if data.is_ascii() {
        let s = std::str::from_utf8(data).expect("ASCII is valid UTF-8");
        norm.push_str(s);
        return Ok(());
    }
    let mut pos = 0usize;
    while pos < data.len() {
        let limit = (pos + LOAD_SUBCHUNK_BYTES).min(data.len());
        let mut end = limit;
        if end < data.len() {
            let hold = ansi_trailing_holdback(acp, &data[pos..end]);
            if hold < end - pos {
                end -= hold;
            }
        }
        let sub = &data[pos..end];
        if sub.is_ascii() {
            let s = std::str::from_utf8(sub).expect("ASCII is valid UTF-8");
            norm.push_str(s);
        } else {
            decode_ansi_subslice(acp, sub, chunk_buf, wide_scratch)?;
            if !chunk_buf.is_empty() {
                norm.push_str(chunk_buf.as_str());
            }
        }
        pos = end;
    }
    Ok(())
}

fn decode_dbcs_stream(
    file: &mut File,
    start: AnsiStart,
    acp: ActiveCodePage,
    cancel: &AtomicBool,
) -> Result<(Rope, LineEnding, bool), DecodeFailure> {
    let mut wide_scratch: Vec<u16> = Vec::new();
    let mut chunk_buf = String::new();

    let (mut norm, mut raw, mut filled, mut eof, mut total_read) = match start {
        AnsiStart::Rewind => {
            file.seek(SeekFrom::Start(0)).map_err(DecodeFailure::Io)?;
            (EolNormalizer::new(), alloc_slab()?, 0usize, false, 0u64)
        }
        AnsiStart::Continue(cont) => {
            let AnsiContinue {
                norm,
                tail,
                eof,
                total_read,
            } = *cont;
            let (pb, filled) = match tail {
                AnsiTail::Page { raw, len } => (raw, len),
                AnsiTail::Vec(buf) => {
                    let mut pb = alloc_slab()?;
                    let len = buf.len();
                    if len > 0 {
                        pb.as_mut_slice()[..len].copy_from_slice(&buf);
                    }
                    (pb, len)
                }
            };
            (norm, pb, filled, eof, total_read)
        }
    };

    loop {
        if !eof && filled < raw.cap() {
            let (read_n, hit_eof) =
                read_fill_checked(file, &mut raw.as_mut_slice()[filled..], &mut total_read, cancel)?;
            filled += read_n;
            eof = hit_eof;
        }
        if filled == 0 {
            return Ok(norm.finish());
        }
        if eof {
            decode_dbcs_slice(
                acp,
                &raw.as_slice()[..filled],
                &mut wide_scratch,
                &mut chunk_buf,
                &mut norm,
            )?;
            return Ok(norm.finish());
        }
        let hold = ansi_trailing_holdback(acp, &raw.as_slice()[..filled]);
        let decode_len = filled - hold;
        if decode_len > 0 {
            decode_dbcs_slice(
                acp,
                &raw.as_slice()[..decode_len],
                &mut wide_scratch,
                &mut chunk_buf,
                &mut norm,
            )?;
        }
        if hold > 0 {
            raw.as_mut_slice().copy_within(decode_len..filled, 0);
        }
        filled = hold;
    }
}

fn detect_bomless_utf16(prefix: &[u8], file_len: u64) -> Option<bool> {
    if !file_len.is_multiple_of(2) || prefix.len() < 4 {
        return None;
    }
    let sample_len = prefix.len().min(64) & !1;
    let sample = &prefix[..sample_len];
    let pairs = sample_len / 2;
    let mut even_nuls = 0usize;
    let mut odd_nuls = 0usize;
    for chunk in sample.as_chunks::<2>().0 {
        if chunk[0] == 0 {
            even_nuls += 1;
        }
        if chunk[1] == 0 {
            odd_nuls += 1;
        }
    }
    if even_nuls == 0 && odd_nuls * 4 >= pairs * 3 {
        Some(false) // LE
    } else if odd_nuls == 0 && even_nuls * 4 >= pairs * 3 {
        Some(true) // BE
    } else {
        None
    }
}

fn map_decode_failure(path: &Path, err: DecodeFailure) -> LoadError {
    let kind = match err {
        DecodeFailure::Invalid => LoadErrorKind::Undecodable,
        DecodeFailure::TooLarge(bytes) => LoadErrorKind::TooLarge { bytes },
        DecodeFailure::Cancelled => LoadErrorKind::Cancelled,
        DecodeFailure::Io(e) => LoadErrorKind::Io(e),
    };
    LoadError::new(path, kind)
}

struct DecodedDocument {
    rope: Rope,
    encoding: Encoding,
    line_ending: LineEnding,
    mixed_eol: bool,
    lossy_decoded: bool,
}

fn decode_opened_file(
    file: &mut File,
    meta_len: u64,
    cancel: &AtomicBool,
) -> Result<DecodedDocument, DecodeFailure> {
    if meta_len > MAX_DOCUMENT_BYTES as u64 {
        return Err(DecodeFailure::TooLarge(meta_len));
    }

    let mut total_read = 0u64;
    let mut small_buf = [0u8; 4096];
    let mut first = if meta_len <= small_buf.len() as u64 {
        let (len, eof) = read_fill_checked(file, &mut small_buf, &mut total_read, cancel)?;
        FirstChunk::Stack(&mut small_buf, len, eof)
    } else {
        let mut pb = alloc_slab()?;
        let (len, eof) = read_fill_checked(file, pb.as_mut_slice(), &mut total_read, cancel)?;
        FirstChunk::Page(pb, len, eof)
    };

    let decoded = |rope, encoding, line_ending, mixed_eol, lossy_decoded| DecodedDocument {
        rope,
        encoding,
        line_ending,
        mixed_eol,
        lossy_decoded,
    };

    if first.as_slice().is_empty() {
        return Ok(decoded(Rope::new(), Encoding::Utf8, LineEnding::CrLf, false, false));
    }

    let p = first.as_slice();

    // 1. UTF-32 BOM (checked before 2-byte UTF-16 LE BOM).
    if p.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || p.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err(DecodeFailure::Invalid);
    }

    // 2. UTF-8 BOM — strict, no ANSI fallback.
    if p.starts_with(&[0xEF, 0xBB, 0xBF]) {
        first.strip_prefix_bytes(3);
        let Utf8DecodeOutcome::Done(rope, line_ending, mixed_eol) =
            decode_utf8_stream(file, first, &mut total_read, false, cancel)?
        else {
            return Err(DecodeFailure::Invalid);
        };
        return Ok(decoded(rope, Encoding::Utf8Bom, line_ending, mixed_eol, false));
    }

    // 3. UTF-16 LE / BE BOM — strict, no fallback.
    if p.starts_with(&[0xFF, 0xFE]) || p.starts_with(&[0xFE, 0xFF]) {
        let big_endian = p[0] == 0xFE;
        let first_eof = first.is_eof();
        let (rope, line_ending, mixed_eol) = decode_utf16_stream(
            file,
            &first.as_slice()[2..],
            first_eof,
            big_endian,
            &mut total_read,
            cancel,
        )?;
        let enc = if big_endian { Encoding::Utf16Be } else { Encoding::Utf16Le };
        return Ok(decoded(rope, enc, line_ending, mixed_eol, false));
    }

    // 4. BOM-less UTF-16 heuristic — decode failure falls through without re-reading chunk 0.
    if let Some(big_endian) = detect_bomless_utf16(p, meta_len) {
        let first_len = p.len() as u64;
        let first_eof = first.is_eof();
        match decode_utf16_stream(file, first.as_slice(), first_eof, big_endian, &mut total_read, cancel) {
            Ok((rope, line_ending, mixed_eol)) => {
                let enc = if big_endian { Encoding::Utf16Be } else { Encoding::Utf16Le };
                return Ok(decoded(rope, enc, line_ending, mixed_eol, false));
            }
            Err(DecodeFailure::Invalid) => {
                if !first_eof {
                    file.seek(SeekFrom::Start(first_len)).map_err(DecodeFailure::Io)?;
                    total_read = first_len;
                }
            }
            Err(e) => return Err(e),
        }
    }

    // 5. Plain UTF-8 — decode failure falls through to ANSI (continuing in-place when prefix was pure ASCII).
    let ansi_start = match decode_utf8_stream(file, first, &mut total_read, true, cancel)? {
        Utf8DecodeOutcome::Done(rope, line_ending, mixed_eol) => {
            return Ok(decoded(rope, Encoding::Utf8, line_ending, mixed_eol, false));
        }
        Utf8DecodeOutcome::FallbackAnsi(start) => start,
    };

    // 6. ANSI fallback.
    let acp = ActiveCodePage::active();
    let (rope, line_ending, mixed_eol, lossy_decoded) = if acp.is_utf8() {
        let lut = build_cp1252_lut();
        let (r, le, mix) = decode_sbcs_stream(file, ansi_start, &lut, cancel)?;
        (r, le, mix, true)
    } else if acp.max_char_size() == 1 {
        let lut = build_sbcs_lut(acp);
        let (r, le, mix) = decode_sbcs_stream(file, ansi_start, &lut, cancel)?;
        (r, le, mix, false)
    } else {
        let (r, le, mix) = decode_dbcs_stream(file, ansi_start, acp, cancel)?;
        (r, le, mix, false)
    };

    Ok(decoded(rope, Encoding::Ansi, line_ending, mixed_eol, lossy_decoded))
}

pub(crate) fn load_file_sync(path: &Path, cancel: &AtomicBool) -> Result<LoadedFile, LoadError> {
    if cancel.load(Ordering::Acquire) {
        return Err(LoadError::new(path, LoadErrorKind::Cancelled));
    }
    let open_path = ensure_extended_path(path);
    let mut file = fs::open_sequential_read(&open_path).map_err(|e| LoadError::io(path, e))?;
    // Reject non-disk handles (CON, NUL, pipes) before any read can block FileWorker.
    if !fs::is_disk_file(&file) {
        return Err(LoadError::new(path, LoadErrorKind::NotDiskFile));
    }

    let (resolved_path, canonical_key) = if let Some(p) = fs::final_path_for_file(&file) {
        let key = lexical_key(&p);
        (p, key)
    } else {
        canonicalize_on_disk(path)
    };

    let meta_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let doc = decode_opened_file(&mut file, meta_len, cancel)
        .map_err(|e| map_decode_failure(path, e))?;

    Ok(LoadedFile {
        rope: doc.rope,
        resolved_path,
        canonical_key,
        encoding: doc.encoding,
        line_ending: doc.line_ending,
        mixed_eol: doc.mixed_eol,
        lossy_decoded: doc.lossy_decoded,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::io::tests::TestTempDir;
    use crate::platform::codepage::{ActiveCodePage, AnsiScratch};

    #[test]
    fn eol_normalizer_handles_split_crlf_seam() {
        let mut norm = EolNormalizer::new();
        norm.push_str("hello\r");
        norm.push_str("\nworld\r");
        norm.push_str("\n");
        let (rope, eol, mixed) = norm.finish();
        assert_eq!(rope.to_string(), "hello\nworld\n");
        assert_eq!(eol, LineEnding::CrLf);
        assert!(!mixed);
    }

    #[test]
    fn eol_normalizer_staged_streaming_and_direct_slab_order() {
        let mut norm = EolNormalizer::new();
        // Force multiple >16 KiB stage flushes, mixed CRLF/CR/LF, a >=16 KiB single segment
        // bypassing `stage`, and a split trailing CR, padded to an exact SLAB_BYTES boundary.
        let mut big = String::new();
        for i in 0..4000 {
            big.push_str("line");
            big.push_str(&i.to_string());
            big.push_str("\r\n");
        }
        big.extend(std::iter::repeat_n('A', EOL_STAGE_FLUSH_BYTES + 128));
        big.push_str("\r\n");
        let mut expected = big.replace("\r\n", "\n");
        norm.push_str(&big);
        assert!(norm.stage.is_empty());

        norm.push_str("fast_lf\n");
        norm.push_str("lone_cr\r");
        norm.push_str("after_cr");
        assert!(norm.stage.is_empty());
        expected.push_str("fast_lf\nlone_cr\nafter_cr");

        // Pad to an exact SLAB_BYTES boundary so `can_accept_direct_slab()` is true.
        let pad_len = SLAB_BYTES - (expected.len() % SLAB_BYTES);
        let pad = "p".repeat(pad_len);
        norm.push_str(&pad);
        expected.push_str(&pad);
        assert!(norm.builder.can_accept_direct_slab());

        // Push a full LF-only direct slab and assert it takes the direct-slab fast path (`None`).
        let mut slab = PageBytes::try_new(SLAB_BYTES).unwrap();
        slab.as_mut_slice().fill(b'z');
        slab.as_mut_slice()[SLAB_BYTES - 1] = b'\n';
        let pb = slab
            .try_into_ascii_page_buf(SLAB_BYTES)
            .ok()
            .expect("ASCII slab");
        assert!(commit_page_buf(&mut norm, pb).is_none());
        expected.extend(std::iter::repeat_n('z', SLAB_BYTES - 1));
        expected.push('\n');

        // Interleave one more staged CRLF push after the direct slab to verify ordering.
        norm.push_str("tail\r\n");
        expected.push_str("tail\n");
        assert!(norm.stage.is_empty());

        let (rope, eol, mixed) = norm.finish();
        assert_eq!(rope.to_string(), expected);
        assert_eq!(eol, LineEnding::CrLf);
        assert!(mixed);
    }

    #[test]
    fn gb18030_trailing_incomplete_seam_detection() {
        // 4-byte sequence [0x81, 0x30, 0x81, 0x30] split at 1, 2, 3 bytes.
        assert_eq!(gb18030_trailing_incomplete(&[b'a', 0x81]), 1);
        assert_eq!(gb18030_trailing_incomplete(&[b'a', 0x81, 0x30]), 2);
        assert_eq!(gb18030_trailing_incomplete(&[b'a', 0x81, 0x30, 0x81]), 3);
        assert_eq!(gb18030_trailing_incomplete(&[b'a', 0x81, 0x30, 0x81, 0x30]), 0);
        // Complete 2-byte sequence [0x81, 0x40].
        assert_eq!(gb18030_trailing_incomplete(&[0x81, 0x40]), 0);
    }

    #[test]
    fn bomless_utf16_heuristic_and_utf32_rejection() {
        let le = b"H\0e\0l\0l\0o\0";
        assert_eq!(detect_bomless_utf16(le, le.len() as u64), Some(false));
        let be = b"\0H\0e\0l\0l\0o";
        assert_eq!(detect_bomless_utf16(be, be.len() as u64), Some(true));
        // Odd length cannot be UTF-16.
        assert_eq!(detect_bomless_utf16(le, 9), None);
    }

    #[test]
    fn load_rejects_non_disk_device() {
        let err = load_file_sync(Path::new(r"\\.\NUL"), &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(err.kind, LoadErrorKind::NotDiskFile));
    }

    #[test]
    fn load_in_place_crlf_compaction_across_512k_slab_seams() {
        let dir = TestTempDir::new("crlf_seam");
        let p1 = dir.0.join("split_crlf.txt");
        // Place '\r' at byte SLAB_BYTES - 1 and '\n' at SLAB_BYTES, crossing the 512 KiB seam.
        let mut raw = vec![b'x'; SLAB_BYTES - 1];
        raw.extend_from_slice(b"\r\n");
        let tail_line = b"hello world\r\n";
        for _ in 0..50_000 {
            raw.extend_from_slice(tail_line);
        }
        fs::write(&p1, &raw).unwrap();

        let loaded = load_file_sync(&p1, &AtomicBool::new(false)).unwrap();
        assert_eq!(loaded.encoding, Encoding::Utf8);
        assert_eq!(loaded.line_ending, LineEnding::CrLf);
        assert!(!loaded.mixed_eol);
        let mut expected = "x".repeat(SLAB_BYTES - 1);
        expected.push('\n');
        for _ in 0..50_000 {
            expected.push_str("hello world\n");
        }
        assert_eq!(loaded.rope.to_string(), expected);

        // Mixed CRLF + LF + CR spanning SLAB_BYTES.
        let p2 = dir.0.join("mixed_eol.txt");
        let mut raw2 = Vec::with_capacity(SLAB_BYTES + 100);
        raw2.extend_from_slice(b"first\r\n");
        raw2.resize(SLAB_BYTES - 1, b'a');
        raw2.extend_from_slice(b"\r\nmid\nlast\r");
        fs::write(&p2, &raw2).unwrap();

        let loaded2 = load_file_sync(&p2, &AtomicBool::new(false)).unwrap();
        assert_eq!(loaded2.encoding, Encoding::Utf8);
        assert_eq!(loaded2.line_ending, LineEnding::CrLf);
        assert!(loaded2.mixed_eol);
        let mut expected2 = String::from("first\n");
        expected2.push_str(&"a".repeat(SLAB_BYTES - 1 - 7));
        expected2.push_str("\nmid\nlast\n");
        assert_eq!(loaded2.rope.to_string(), expected2);
    }

    #[test]
    fn load_ascii_prefix_continuation_and_non_ascii_rewind() {
        let dir = TestTempDir::new("ansi_cont");
        let acp = ActiveCodePage::active();
        // Pick a valid non-ASCII byte sequence in the host ACP that is invalid UTF-8.
        let (bad_utf8_bytes, decoded_tail): (Vec<u8>, String) = if acp.is_utf8() {
            (vec![0xE9], "\u{00E9}".to_owned())
        } else if acp.max_char_size() == 1 {
            let lut = build_sbcs_lut(acp);
            let (idx, ch) = lut
                .iter()
                .enumerate()
                .find_map(|(i, c)| c.map(|ch| (i, ch)))
                .unwrap();
            (vec![(0x80 + idx) as u8], ch.to_string())
        } else {
            // DBCS / GB18030: encode a common CJK char '中' which is 2 valid DBCS bytes and invalid UTF-8.
            let mut s = AnsiScratch::default();
            let (b, _) = acp
                .encode(acp.max_char_size().clamp(1, 4), "中", false, &mut s)
                .unwrap();
            assert!(std::str::from_utf8(b).is_err());
            (b.to_vec(), "中".to_owned())
        };

        // (a) >600 KiB pure ASCII prefix + late ANSI sequence (zero-rewind continuation).
        let p_cont = dir.0.join("cont.txt");
        let line = b"pure ascii line 0123456789\r\n";
        let reps = (600 * 1024) / line.len() + 1;
        let mut raw = Vec::with_capacity(reps * line.len() + 32);
        for _ in 0..reps {
            raw.extend_from_slice(line);
        }
        raw.extend_from_slice(&bad_utf8_bytes);
        raw.extend_from_slice(b" tail\r\n");
        fs::write(&p_cont, &raw).unwrap();

        let loaded = load_file_sync(&p_cont, &AtomicBool::new(false)).unwrap();
        assert_eq!(loaded.encoding, Encoding::Ansi);
        assert_eq!(loaded.line_ending, LineEnding::CrLf);
        assert!(!loaded.mixed_eol);
        let mut expected = "pure ascii line 0123456789\n".repeat(reps);
        expected.push_str(&decoded_tail);
        expected.push_str(" tail\n");
        assert_eq!(loaded.rope.to_string(), expected);

        // (b) Single-byte invalid UTF-8 right on the 512 KiB slab seam (byte SLAB_BYTES - 1).
        if bad_utf8_bytes.len() == 1 {
            let p_seam = dir.0.join("seam.txt");
            let mut seam_raw = vec![b'z'; SLAB_BYTES - 1];
            seam_raw.push(bad_utf8_bytes[0]);
            seam_raw.extend_from_slice(b"end\n");
            fs::write(&p_seam, &seam_raw).unwrap();

            let loaded_s = load_file_sync(&p_seam, &AtomicBool::new(false)).unwrap();
            assert_eq!(loaded_s.encoding, Encoding::Ansi);
            assert_eq!(loaded_s.line_ending, LineEnding::Lf);
            let mut expected_s = "z".repeat(SLAB_BYTES - 1);
            expected_s.push_str(&decoded_tail);
            expected_s.push_str("end\n");
            assert_eq!(loaded_s.rope.to_string(), expected_s);
        }

        // (c) Valid multi-byte UTF-8 early + late invalid UTF-8 byte -> full rewind to ANSI.
        let p_rewind = dir.0.join("rewind.txt");
        let early_utf8 = "café\n".as_bytes();
        let mut raw_rw = Vec::with_capacity(600 * 1024 + 64);
        raw_rw.extend_from_slice(early_utf8);
        for _ in 0..reps {
            raw_rw.extend_from_slice(b"pure ascii line 0123456789\n");
        }
        raw_rw.extend_from_slice(&bad_utf8_bytes);
        raw_rw.push(b'\n');
        fs::write(&p_rewind, &raw_rw).unwrap();

        let loaded_rw = load_file_sync(&p_rewind, &AtomicBool::new(false)).unwrap();
        assert_eq!(loaded_rw.encoding, Encoding::Ansi);
        assert_eq!(loaded_rw.line_ending, LineEnding::Lf);
        // Verify early bytes were decoded as ANSI (NOT left as UTF-8 'é') after full rewind.
        let mut early_as_ansi = String::new();
        if acp.is_utf8() {
            let lut = build_cp1252_lut();
            for &b in early_utf8 {
                if b < 0x80 {
                    early_as_ansi.push(b as char);
                } else {
                    early_as_ansi.push(lut[(b - 0x80) as usize].unwrap());
                }
            }
        } else {
            let mut w = Vec::new();
            assert!(acp.decode_to_string(early_utf8, &mut early_as_ansi, &mut w).is_ok());
        }
        let mut expected_rw = early_as_ansi;
        expected_rw.push_str(&"pure ascii line 0123456789\n".repeat(reps));
        expected_rw.push_str(&decoded_tail);
        expected_rw.push('\n');
        assert_eq!(loaded_rw.rope.to_string(), expected_rw);
    }

    #[test]
    fn load_utf8_bom_with_split_4byte_char_at_slab_boundary() {
        let dir = TestTempDir::new("bom_split_4b");
        let emoji = "🚀";
        assert_eq!(emoji.len(), 4);

        // Test both valid_len = SLAB_BYTES - 5 (2 carry bytes) and SLAB_BYTES - 6 (3 carry bytes).
        for (case_idx, prefix_payload_len) in [SLAB_BYTES - 5, SLAB_BYTES - 6].into_iter().enumerate() {
            let path = dir.0.join(format!("bom_split_{case_idx}.txt"));
            let mut raw = Vec::with_capacity(SLAB_BYTES * 2 + 128);
            raw.extend_from_slice(&[0xEF, 0xBB, 0xBF]);

            let mut expected = String::with_capacity(SLAB_BYTES * 2 + 128);
            let mut rem = prefix_payload_len;
            while rem >= 64 {
                expected.push_str("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n");
                rem -= 64;
            }
            for _ in 0..rem {
                expected.push('a');
            }
            assert_eq!(expected.len(), prefix_payload_len);
            expected.push_str(emoji);
            let tail = "after-seam-line 🚀 日本語\n";
            while expected.len() < SLAB_BYTES * 2 + 4096 {
                expected.push_str(tail);
            }
            raw.extend_from_slice(expected.as_bytes());
            fs::write(&path, &raw).unwrap();

            let loaded = load_file_sync(&path, &AtomicBool::new(false)).unwrap();
            assert_eq!(loaded.encoding, Encoding::Utf8Bom);
            assert_eq!(loaded.line_ending, LineEnding::Lf);
            assert!(!loaded.mixed_eol);
            assert_eq!(loaded.rope.to_string(), expected);
        }
    }
}
