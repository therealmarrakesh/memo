use std::cell::RefCell;

use crate::geom::{ceil_dip, clamp_f32};
use crate::gfx::Result;
use crate::platform::win32::{
    BOOL, DWRITE_CLUSTER_METRICS, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_HIT_TEST_METRICS, DWRITE_LINE_METRICS, DWRITE_LINE_SPACING_METHOD_UNIFORM,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_EMERGENCY_BREAK,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory,
    ERROR_INSUFFICIENT_BUFFER, IDWriteFactory, IDWriteFontCollection, IDWriteTextFormat,
    IDWriteTextLayout, PCWSTR, w, wide_nul,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FontWeight {
    Regular,
    SemiBold,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WordWrap {
    NoWrap,
    Wrap,
    EmergencyBreak,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextAlign {
    Leading,
    Center,
    Trailing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParagraphAlign {
    Near,
    Center,
}

#[derive(Clone, Copy)]
pub(crate) struct TextFormatSpec<'a> {
    pub family: &'a str,
    pub weight: FontWeight,
    pub size_dip: f32,
    pub line_height_dip: f32,
    pub wrap: WordWrap,
    pub known_baseline: Option<f32>,
    pub ellipsis_trim: bool,
    pub h_align: TextAlign,
    pub v_align: ParagraphAlign,
    pub incremental_tab_stop: Option<f32>,
}

impl<'a> TextFormatSpec<'a> {
    pub(crate) const fn new(family: &'a str, size_dip: f32, line_height_dip: f32) -> Self {
        Self {
            family,
            weight: FontWeight::Regular,
            size_dip,
            line_height_dip,
            wrap: WordWrap::NoWrap,
            known_baseline: None,
            ellipsis_trim: false,
            h_align: TextAlign::Leading,
            v_align: ParagraphAlign::Near,
            incremental_tab_stop: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TextHitRect {
    pub left: f32,
    pub width: f32,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LineMetrics {
    pub u16_len: u32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FontProbeMetrics {
    pub baseline_dip: f32,
    pub space_width_dip: f32,
    pub is_mono_ascii: bool,
}

/// Immutable DirectWrite text format wrapper (safe to clone on the UI thread; `!Send + !Sync`).
#[derive(Clone)]
pub(crate) struct TextFormat(IDWriteTextFormat);

/// Non-clonable DirectWrite text layout wrapper (`!Clone + !Send + !Sync`).
///
/// Preventing `Clone` guarantees `&mut self` mutators (`set_max_width`, `set_max_size`) never alias
/// another handle to the same COM object.
pub(crate) struct TextLayout(IDWriteTextLayout);

impl TextLayout {
    pub(super) fn raw(&self) -> &IDWriteTextLayout {
        &self.0
    }

    pub(crate) fn set_max_width(&mut self, max_w: f32) -> bool {
        // SAFETY: Exclusive access to a live DirectWrite layout on the UI thread.
        unsafe { self.0.SetMaxWidth(max_w).is_ok() }
    }

    pub(crate) fn set_max_size(&mut self, max_w: f32, max_h: f32) {
        // SAFETY: Exclusive access to a live DirectWrite layout on the UI thread.
        unsafe {
            let _ = self.0.SetMaxWidth(max_w);
            let _ = self.0.SetMaxHeight(max_h);
        }
    }

    fn metrics(&self) -> Result<DWRITE_TEXT_METRICS> {
        let mut m = DWRITE_TEXT_METRICS::default();
        // SAFETY: Valid initialized layout and output metrics buffer.
        unsafe { self.0.GetMetrics(&mut m)? };
        Ok(m)
    }

    pub(crate) fn width(&self) -> f64 {
        self.metrics()
            .map_or(0.0, |m| f64::from(m.widthIncludingTrailingWhitespace))
    }

    pub(crate) fn line_metrics(&self, out: &mut Vec<LineMetrics>) -> usize {
        dwrite_collect::<DWRITE_LINE_METRICS, _, 32>(
            out,
            |buf, actual| {
                // SAFETY: Standard DirectWrite two-pass GetLineMetrics protocol.
                unsafe { self.0.GetLineMetrics(Some(buf), actual) }
            },
            |m| LineMetrics {
                u16_len: m.length,
                height: m.height,
            },
        );
        out.len()
    }

    pub(crate) fn pos_to_x(&self, u16_pos: usize) -> f32 {
        let mut x = 0.0f32;
        let mut y = 0.0f32;
        let mut htm = DWRITE_HIT_TEST_METRICS::default();
        let pos = u16_pos.min(u32::MAX as usize) as u32;
        // SAFETY: Valid DirectWrite layout and stack output pointers.
        let ok = unsafe { self.0.HitTestTextPosition(pos, false, &mut x, &mut y, &mut htm) }.is_ok();
        if ok { x } else { 0.0 }
    }

    pub(crate) fn x_to_u16(&self, x: f32, y: f32) -> Option<usize> {
        let mut trailing = BOOL(0);
        let mut inside = BOOL(0);
        let mut htm = DWRITE_HIT_TEST_METRICS::default();
        // SAFETY: Valid DirectWrite layout and stack output pointers.
        unsafe { self.0.HitTestPoint(x, y, &mut trailing, &mut inside, &mut htm) }.ok()?;
        Some(htm.textPosition as usize + if trailing.as_bool() { htm.length as usize } else { 0 })
    }

    pub(crate) fn hit_test_point_pos(&self, x: f32, y: f32) -> usize {
        let mut trailing = BOOL(0);
        let mut inside = BOOL(0);
        let mut htm = DWRITE_HIT_TEST_METRICS::default();
        // SAFETY: Valid DirectWrite layout and stack output pointers.
        unsafe {
            let _ = self.0.HitTestPoint(x, y, &mut trailing, &mut inside, &mut htm);
        }
        htm.textPosition as usize
    }

    pub(crate) fn hit_test_range(&self, u16_start: u32, u16_len: u32, out: &mut Vec<TextHitRect>) {
        out.clear();
        if u16_len == 0 {
            return;
        }
        dwrite_collect::<DWRITE_HIT_TEST_METRICS, _, 8>(
            out,
            |buf, actual| {
                // SAFETY: Standard DirectWrite two-pass HitTestTextRange protocol.
                unsafe {
                    self.0
                        .HitTestTextRange(u16_start, u16_len, 0.0, 0.0, Some(buf), actual)
                }
            },
            |m| TextHitRect {
                left: m.left,
                width: m.width,
            },
        );
    }
}

fn dwrite_collect<Raw: Copy + Default, Out, const N: usize>(
    out: &mut Vec<Out>,
    mut query: impl FnMut(&mut [Raw], &mut u32) -> crate::platform::win32::Result<()>,
    map: impl Fn(&Raw) -> Out,
) {
    out.clear();
    let mut stack = [Raw::default(); N];
    let mut actual = 0u32;
    match query(&mut stack, &mut actual) {
        Ok(()) => {
            let n = (actual as usize).min(stack.len());
            out.extend(stack[..n].iter().map(&map));
        }
        Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && actual as usize > N => {
            let mut heap = vec![Raw::default(); actual as usize];
            if query(&mut heap, &mut actual).is_ok() {
                let n = (actual as usize).min(heap.len());
                out.extend(heap[..n].iter().map(&map));
            }
        }
        Err(_) => {}
    }
}

pub(crate) fn encode_sanitized_utf16<'a>(chunks: impl IntoIterator<Item = &'a str>, out: &mut Vec<u16>) {
    out.clear();
    let mut buf = [0u16; 2];
    for s in chunks {
        for ch in s.chars() {
            // DirectWrite breaks lines on VT/FF/NEL/LS/PS even in single-row layouts; substitute a placeholder box.
            let mapped = match ch {
                '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}' => '\u{25A1}',
                other => other,
            };
            out.extend_from_slice(mapped.encode_utf16(&mut buf));
        }
    }
}

const MAX_SCRATCH_U16_CAP: usize = 32 * 1024;

pub(crate) struct TextEngine {
    factory: IDWriteFactory,
    u16_scratch: RefCell<Vec<u16>>,
}

impl Clone for TextEngine {
    fn clone(&self) -> Self {
        Self {
            factory: self.factory.clone(),
            u16_scratch: RefCell::new(Vec::new()),
        }
    }
}

impl TextEngine {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: DirectWrite shared factory is safe to create on the UI thread after COM init.
        let factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        Ok(Self {
            factory,
            u16_scratch: RefCell::new(Vec::new()),
        })
    }

    pub(crate) fn resolve_families<const N: usize>(
        &self,
        specs: [(&'static str, &'static str); N],
    ) -> Result<[&'static str; N]> {
        // SAFETY: `checkforupdates = false` avoids expensive registry rescans.
        let col = unsafe { self.factory.GetSystemFontCollection(false)? };
        Ok(specs.map(|(primary, fallback)| resolve_family(&col, primary, fallback)))
    }

    pub(crate) fn create_format(&self, spec: TextFormatSpec<'_>) -> Result<(TextFormat, f32)> {
        let fmt = create_raw_format(&self.factory, spec)?;
        let baseline = if let Some(b) = spec.known_baseline {
            b
        } else {
            const PROBE: [u16; 2] = [b'H' as u16, b'g' as u16];
            let fallback = {
                let top_pad = ((spec.line_height_dip - spec.size_dip.max(1.0)) * 0.5).max(0.0);
                clamp_f32(top_pad + spec.size_dip * 0.8, 1.0, spec.line_height_dip)
            };
            // SAFETY: Valid UTF-16 probe slice and text format before SetLineSpacing overrides metrics.
            match unsafe { self.factory.CreateTextLayout(&PROBE, &fmt, 1000.0, 1000.0) } {
                Ok(layout) => compute_centered_baseline(&layout, spec.line_height_dip, fallback),
                Err(_) => fallback,
            }
        };
        apply_format_options(&self.factory, &fmt, spec, baseline)?;
        Ok((TextFormat(fmt), baseline))
    }

    pub(crate) fn create_probed_format(
        &self,
        spec: TextFormatSpec<'_>,
        tab_stop_spaces: f32,
    ) -> Result<(TextFormat, FontProbeMetrics)> {
        const PROBE: [u16; 6] = [
            b'H' as u16,
            b'g' as u16,
            b' ' as u16,
            b'i' as u16,
            b'W' as u16,
            b'0' as u16,
        ];
        let fmt = create_raw_format(&self.factory, spec)?;
        let fallback_baseline =
            clamp_f32((spec.line_height_dip * 0.80).round(), 1.0, spec.line_height_dip);
        let fallback_space = (spec.size_dip * 0.55).max(1.0);

        // Query natural line and cluster metrics in one layout before SetLineSpacing overrides them.
        // SAFETY: Valid UTF-16 probe slice and stack DirectWrite metrics buffers.
        let (baseline_dip, space_width_dip, is_mono_ascii) =
            match unsafe { self.factory.CreateTextLayout(&PROBE, &fmt, 10_000.0, 1_000.0) } {
                Ok(layout) => {
                    let baseline =
                        compute_centered_baseline(&layout, spec.line_height_dip, fallback_baseline);
                    let mut cm = [DWRITE_CLUSTER_METRICS::default(); 8];
                    let mut cm_count = 0u32;
                    let cm_ok =
                        unsafe { layout.GetClusterMetrics(Some(&mut cm), &mut cm_count) }.is_ok();
                    let (space_w, mono) =
                        if cm_ok && cm_count == 6 && cm[2..6].iter().all(|c| c.length == 1) {
                            let sw = if cm[2].width > 0.0 {
                                cm[2].width.max(1.0)
                            } else {
                                fallback_space
                            };
                            let is_mono = [cm[3].width, cm[4].width, cm[5].width]
                                .iter()
                                .all(|&w| (w - sw).abs() < 0.05);
                            (sw, is_mono)
                        } else {
                            (fallback_space, false)
                        };
                    (baseline, space_w, mono)
                }
                Err(_) => (fallback_baseline, fallback_space, false),
            };

        let mut final_spec = spec;
        final_spec.incremental_tab_stop = Some(space_width_dip * tab_stop_spaces);
        apply_format_options(&self.factory, &fmt, final_spec, baseline_dip)?;
        Ok((
            TextFormat(fmt),
            FontProbeMetrics {
                baseline_dip,
                space_width_dip,
                is_mono_ascii,
            },
        ))
    }

    pub(crate) fn create_icon_format(&self, family: &str, size: f32) -> Result<TextFormat> {
        let family_w = wide_nul(family);
        // SAFETY: `family_w` is NUL-terminated UTF-16 valid across CreateTextFormat.
        unsafe {
            let fmt = self.factory.CreateTextFormat(
                PCWSTR(family_w.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT_REGULAR,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!(""),
            )?;
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            Ok(TextFormat(fmt))
        }
    }

    pub(crate) fn bake_glyph(&self, ch: char, fmt: &TextFormat) -> Result<TextLayout> {
        let mut units = [0u16; 2];
        let slice = ch.encode_utf16(&mut units);
        // SAFETY: Valid UTF-16 glyph slice in a fixed 64x64 centered layout box.
        let layout = unsafe { self.factory.CreateTextLayout(slice, &fmt.0, 64.0, 64.0)? };
        Ok(TextLayout(layout))
    }

    fn with_u16_scratch<R>(
        &self,
        fill: impl FnOnce(&mut Vec<u16>),
        use_buf: impl FnOnce(&[u16]) -> R,
    ) -> R {
        let mut wide = self.u16_scratch.borrow_mut();
        wide.clear();
        fill(&mut wide);
        let res = use_buf(&wide);
        if wide.capacity() > MAX_SCRATCH_U16_CAP {
            wide.clear();
            wide.shrink_to(MAX_SCRATCH_U16_CAP);
        }
        res
    }

    pub(crate) fn create_text_layout(
        &self,
        text: &str,
        fmt: &TextFormat,
        max_w: f32,
        max_h: f32,
    ) -> Option<TextLayout> {
        self.with_u16_scratch(
            |wide| wide.extend(text.encode_utf16()),
            |wide| {
                // SAFETY: Valid UTF-16 slice and live DirectWrite text format.
                unsafe {
                    self.factory
                        .CreateTextLayout(wide, &fmt.0, max_w, max_h)
                        .ok()
                        .map(TextLayout)
                }
            },
        )
    }

    pub(crate) fn create_layout_from_u16(
        &self,
        wide: &[u16],
        fmt: &TextFormat,
        max_w: f32,
        max_h: f32,
    ) -> Option<TextLayout> {
        // SAFETY: Valid UTF-16 slice and live DirectWrite text format.
        unsafe {
            self.factory
                .CreateTextLayout(wide, &fmt.0, max_w, max_h)
                .ok()
                .map(TextLayout)
        }
    }

    pub(crate) fn create_sanitized_layout<'a>(
        &self,
        chunks: impl IntoIterator<Item = &'a str>,
        fmt: &TextFormat,
        max_w: f32,
        max_h: f32,
    ) -> Option<TextLayout> {
        self.with_u16_scratch(
            |wide| encode_sanitized_utf16(chunks, wide),
            |wide| {
                // SAFETY: Valid UTF-16 slice and live DirectWrite text format.
                unsafe {
                    self.factory
                        .CreateTextLayout(wide, &fmt.0, max_w, max_h)
                        .ok()
                        .map(TextLayout)
                }
            },
        )
    }

    pub(crate) fn try_create_measured_layout(
        &self,
        text: &str,
        fmt: &TextFormat,
    ) -> Result<(TextLayout, f32)> {
        self.with_u16_scratch(
            |wide| wide.extend(text.encode_utf16()),
            |wide| {
                // SAFETY: `wide` slice and `fmt` are valid for layout creation.
                let layout = TextLayout(unsafe {
                    self.factory
                        .CreateTextLayout(wide, &fmt.0, 10_000.0, 1_000.0)?
                });
                let metrics = layout.metrics()?;
                Ok((layout, metrics.widthIncludingTrailingWhitespace))
            },
        )
    }

    pub(crate) fn create_measured_layout(&self, text: &str, fmt: &TextFormat) -> Option<(TextLayout, f32)> {
        self.try_create_measured_layout(text, fmt).ok()
    }

    pub(crate) fn measure_text_width(&self, text: &str, fmt: &TextFormat, scale: f32) -> f32 {
        let Some((_, raw)) = self.create_measured_layout(text, fmt) else {
            return 0.0;
        };
        ceil_dip(raw, scale)
    }

    pub(crate) fn create_wrapped_layout_measured(
        &self,
        text: &str,
        fmt: &TextFormat,
        max_w: f32,
        scale: f32,
    ) -> Option<(TextLayout, f32, f32)> {
        let layout = self.create_text_layout(text, fmt, max_w.max(1.0), 10_000.0)?;
        let metrics = layout.metrics().ok()?;
        Some((
            layout,
            ceil_dip(metrics.widthIncludingTrailingWhitespace, scale),
            ceil_dip(metrics.height, scale),
        ))
    }

    pub(crate) fn measure_wrapped_height(
        &self,
        text: &str,
        fmt: &TextFormat,
        max_w: f32,
        scale: f32,
    ) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        self.create_wrapped_layout_measured(text, fmt, max_w, scale)
            .map_or(0.0, |(_, _, h)| h)
    }
}

fn create_raw_format(factory: &IDWriteFactory, spec: TextFormatSpec<'_>) -> Result<IDWriteTextFormat> {
    let family_w = wide_nul(spec.family);
    let weight = match spec.weight {
        FontWeight::Regular => DWRITE_FONT_WEIGHT_REGULAR,
        FontWeight::SemiBold => DWRITE_FONT_WEIGHT_SEMI_BOLD,
    };
    let wrap = match spec.wrap {
        WordWrap::NoWrap => DWRITE_WORD_WRAPPING_NO_WRAP,
        WordWrap::Wrap => DWRITE_WORD_WRAPPING_WRAP,
        WordWrap::EmergencyBreak => DWRITE_WORD_WRAPPING_EMERGENCY_BREAK,
    };
    // SAFETY: `family_w` is NUL-terminated UTF-16 valid across CreateTextFormat.
    unsafe {
        let fmt = factory.CreateTextFormat(
            PCWSTR(family_w.as_ptr()),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            spec.size_dip,
            w!(""),
        )?;
        fmt.SetWordWrapping(wrap)?;
        Ok(fmt)
    }
}

fn compute_centered_baseline(
    layout: &IDWriteTextLayout,
    line_height_dip: f32,
    fallback_baseline: f32,
) -> f32 {
    let mut lm = [DWRITE_LINE_METRICS::default(); 2];
    let mut count = 0u32;
    // SAFETY: Valid layout and stack buffer following DirectWrite GetLineMetrics protocol.
    let res = unsafe { layout.GetLineMetrics(Some(&mut lm), &mut count) };
    let ok = res.is_ok()
        || res
            .as_ref()
            .err()
            .is_some_and(|e| e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult());
    if ok && count > 0 {
        let a = lm[0].baseline;
        let d = (lm[0].height - lm[0].baseline).max(0.0);
        let top_pad = ((line_height_dip - (a + d).max(1.0)) * 0.5).max(0.0);
        clamp_f32(top_pad + a, 1.0, line_height_dip)
    } else {
        fallback_baseline
    }
}

fn apply_format_options(
    factory: &IDWriteFactory,
    fmt: &IDWriteTextFormat,
    spec: TextFormatSpec<'_>,
    baseline: f32,
) -> Result<()> {
    // SAFETY: Live DirectWrite factory and text format with valid enum/numeric parameters.
    unsafe {
        fmt.SetLineSpacing(
            DWRITE_LINE_SPACING_METHOD_UNIFORM,
            spec.line_height_dip,
            baseline,
        )?;
        if let Some(tab_stop) = spec.incremental_tab_stop {
            fmt.SetIncrementalTabStop(tab_stop)?;
        }
        if spec.ellipsis_trim {
            let sign = factory.CreateEllipsisTrimmingSign(fmt)?;
            let trimming = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                ..Default::default()
            };
            fmt.SetTrimming(&trimming, Some(&sign))?;
        }
        match spec.h_align {
            TextAlign::Leading => {}
            TextAlign::Center => fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?,
            TextAlign::Trailing => fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?,
        }
        match spec.v_align {
            ParagraphAlign::Near => {}
            ParagraphAlign::Center => {
                fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?
            }
        }
        Ok(())
    }
}

fn resolve_family(
    col: &IDWriteFontCollection,
    primary: &'static str,
    fallback: &'static str,
) -> &'static str {
    let primary_w = wide_nul(primary);
    let mut index = 0u32;
    let mut exists = BOOL(0);
    // SAFETY: `primary_w` is NUL-terminated UTF-16 and output pointers are valid.
    let ok = unsafe { col.FindFamilyName(PCWSTR(primary_w.as_ptr()), &mut index, &mut exists) }
        .is_ok();
    if ok && exists.as_bool() {
        primary
    } else {
        fallback
    }
}
