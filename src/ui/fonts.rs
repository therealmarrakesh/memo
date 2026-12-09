use std::cell::OnceCell;

use crate::geom::Rect;
use crate::gfx::{
    Color, FontProbeMetrics, FontWeight, PaintCtx, ParagraphAlign, Result, TextAlign, TextEngine,
    TextFormat, TextFormatSpec, TextLayout, WordWrap,
};

const EDITOR_FONT_FAMILY: &str = "Consolas";
const EDITOR_FONT_PT: f32 = 11.0;
const EDITOR_LINE_HEIGHT_DIP: f32 = 20.0;
const EDITOR_CARET_HEIGHT_DIP: f32 = 18.0;
const EDITOR_TAB_STOP_SPACES: f32 = 8.0;

#[derive(Clone)]
pub(super) struct EditorFont {
    pub zoom_pct: u32,
    font_size_dip: f32,
    pub line_height_dip: f32,
    pub baseline_dip: f32,
    pub space_width_dip: f32,
    pub caret_height_dip: f32,
    pub is_mono_ascii: bool,
    pub nowrap_fmt: TextFormat,
    wrap_fmt: OnceCell<Option<TextFormat>>,
}

impl EditorFont {
    pub(super) fn new(engine: &TextEngine, zoom_pct: u32) -> Result<Self> {
        let zoom_pct = zoom_pct.clamp(10, 500);
        let z = zoom_pct as f32 / 100.0;
        let font_size_dip = (EDITOR_FONT_PT * 96.0 / 72.0) * z;
        let line_height_dip = (EDITOR_LINE_HEIGHT_DIP * z).round().max(1.0);
        let caret_height_dip = (EDITOR_CARET_HEIGHT_DIP * z).round().max(1.0);
        let (
            nowrap_fmt,
            FontProbeMetrics {
                baseline_dip,
                space_width_dip,
                is_mono_ascii,
            },
        ) = engine.create_probed_format(
            TextFormatSpec::new(EDITOR_FONT_FAMILY, font_size_dip, line_height_dip),
            EDITOR_TAB_STOP_SPACES,
        )?;
        Ok(Self {
            zoom_pct,
            font_size_dip,
            line_height_dip,
            baseline_dip,
            space_width_dip,
            caret_height_dip,
            is_mono_ascii,
            nowrap_fmt,
            wrap_fmt: OnceCell::new(),
        })
    }

    pub(super) fn wrap_fmt(&self, engine: &TextEngine) -> Option<&TextFormat> {
        self.wrap_fmt
            .get_or_init(|| {
                engine
                    .create_format(TextFormatSpec {
                        wrap: WordWrap::Wrap,
                        known_baseline: Some(self.baseline_dip),
                        incremental_tab_stop: Some(self.space_width_dip * EDITOR_TAB_STOP_SPACES),
                        ..TextFormatSpec::new(
                            EDITOR_FONT_FAMILY,
                            self.font_size_dip,
                            self.line_height_dip,
                        )
                    })
                    .ok()
                    .map(|(fmt, _)| fmt)
            })
            .as_ref()
    }
}

#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UiGlyph {
    ScrollBack = 0,
    ScrollFwd = 1,
    CaptionMin = 2,
    CaptionMax = 3,
    CaptionRestore = 4,
    CaptionClose = 5,
    NewTab = 6,
    TabClose = 7,
    FieldClear = 8,
    Search = 9,
    MenuCheck = 10,
    SubmenuChevron = 11,
    ChevronDown = 12,
    ChevronRight = 13,
    ThemeSun = 14,
    ThemeMoon = 15,
    FindNext = 16,
    FindPrev = 17,
    FindOptions = 18,
    FindClose = 19,
    CtxCut = 20,
    CtxCopy = 21,
    CtxPaste = 22,
    CtxSelectAll = 23,
    CtxDelete = 24,
    CtxUndo = 25,
}

impl UiGlyph {
    const COUNT: usize = 26;

    const fn spec(self) -> (char, usize) {
        match self {
            Self::ScrollBack => ('\u{EDD9}', 0),
            Self::ScrollFwd => ('\u{EDDA}', 0),
            Self::CaptionMin => ('\u{E921}', 1),
            Self::CaptionMax => ('\u{E922}', 1),
            Self::CaptionRestore => ('\u{E923}', 1),
            Self::CaptionClose => ('\u{E8BB}', 1),
            Self::NewTab => ('\u{E710}', 2),
            Self::TabClose => ('\u{E711}', 2),
            Self::FieldClear => ('\u{E894}', 2),
            Self::Search => ('\u{E721}', 2),
            Self::MenuCheck => ('\u{E73E}', 2),
            Self::SubmenuChevron => ('\u{E76C}', 2),
            Self::ChevronDown => ('\u{E70D}', 3),
            Self::ChevronRight => ('\u{E70E}', 3),
            Self::ThemeSun => ('\u{E706}', 4),
            Self::ThemeMoon => ('\u{E708}', 4),
            Self::FindNext => ('\u{E74B}', 4),
            Self::FindPrev => ('\u{E74A}', 4),
            Self::FindOptions => ('\u{E9E9}', 4),
            Self::FindClose => ('\u{E8BB}', 4),
            Self::CtxCut => ('\u{E8C6}', 4),
            Self::CtxCopy => ('\u{E8C8}', 4),
            Self::CtxPaste => ('\u{E77F}', 4),
            Self::CtxSelectAll => ('\u{E8B3}', 4),
            Self::CtxDelete => ('\u{E74D}', 4),
            Self::CtxUndo => ('\u{E7A7}', 4),
        }
    }
}

#[repr(usize)]
#[derive(Clone, Copy)]
enum LazyFmt {
    TabInactive = 0,
    DialogTitle = 1,
    DialogTitleNowrap = 2,
    DialogBody = 3,
    FindNotice = 4,
    Tooltip = 5,
    Shortcut = 6,
    ContextLabel = 7,
    Keytip = 8,
    Button = 9,
}

const ICON_SIZES: [f32; 5] = [8.0, 10.0, 12.0, 14.0, 16.0];

pub(crate) struct UiFonts {
    pub(super) text: TextEngine,
    body: &'static str,
    small: &'static str,
    display: &'static str,
    icons: &'static str,
    body_14_18_baseline: f32,
    small_12_16_baseline: f32,
    pub(super) menu_fmt: TextFormat,
    menu_labels: OnceCell<Vec<(TextLayout, f32)>>,
    pub(super) tab_active_fmt: TextFormat,
    pub(super) status_fmt: TextFormat,
    lazy_fmts: [OnceCell<Option<TextFormat>>; 10],
    field_fmt: OnceCell<Option<(TextFormat, f32)>>,
    icon_fmts: [OnceCell<Option<TextFormat>>; 5],
    ui_glyphs: [OnceCell<Option<TextLayout>>; UiGlyph::COUNT],
    default_editor_font: OnceCell<EditorFont>,
}

impl UiFonts {
    pub(crate) fn new() -> Result<Self> {
        let text = TextEngine::new()?;
        let [body, small, display, icons] = text.resolve_families([
            ("Segoe UI Variable Text", "Segoe UI"),
            ("Segoe UI Variable Small", "Segoe UI"),
            ("Segoe UI Variable Display", "Segoe UI"),
            ("Segoe Fluent Icons", "Segoe MDL2 Assets"),
        ])?;

        let (menu_fmt, body_14_18_baseline) =
            text.create_format(TextFormatSpec::new(body, 14.0, 18.0))?;
        let (tab_active_fmt, _) = text.create_format(TextFormatSpec {
            weight: FontWeight::SemiBold,
            ellipsis_trim: true,
            ..TextFormatSpec::new(small, 12.0, 16.0)
        })?;
        let (status_fmt, small_12_16_baseline) =
            text.create_format(TextFormatSpec::new(small, 12.0, 16.0))?;

        Ok(Self {
            text,
            body,
            small,
            display,
            icons,
            body_14_18_baseline,
            small_12_16_baseline,
            menu_fmt,
            menu_labels: OnceCell::new(),
            tab_active_fmt,
            status_fmt,
            lazy_fmts: [const { OnceCell::new() }; 10],
            field_fmt: OnceCell::new(),
            icon_fmts: [const { OnceCell::new() }; 5],
            ui_glyphs: [const { OnceCell::new() }; UiGlyph::COUNT],
            default_editor_font: OnceCell::new(),
        })
    }

    pub(super) fn menu_labels(&self, labels: &[&str]) -> &[(TextLayout, f32)] {
        self.menu_labels
            .get_or_init(|| {
                labels
                    .iter()
                    .filter_map(|label| self.text.create_measured_layout(label, &self.menu_fmt))
                    .collect()
            })
            .as_slice()
    }

    pub(super) fn default_editor_font(&self) -> Result<EditorFont> {
        if let Some(font) = self.default_editor_font.get() {
            return Ok(font.clone());
        }
        let font = EditorFont::new(&self.text, 100)?;
        let _ = self.default_editor_font.set(font.clone());
        Ok(font)
    }

    fn lazy_fmt(&self, slot: LazyFmt) -> &TextFormat {
        self.lazy_fmts[slot as usize]
            .get_or_init(|| self.build_lazy_fmt(slot).ok())
            .as_ref()
            .unwrap_or(&self.menu_fmt)
    }

    fn build_lazy_fmt(&self, slot: LazyFmt) -> Result<TextFormat> {
        let spec = match slot {
            LazyFmt::TabInactive => TextFormatSpec {
                known_baseline: Some(self.small_12_16_baseline),
                ellipsis_trim: true,
                ..TextFormatSpec::new(self.small, 12.0, 16.0)
            },
            LazyFmt::DialogTitle => TextFormatSpec {
                weight: FontWeight::SemiBold,
                wrap: WordWrap::EmergencyBreak,
                ..TextFormatSpec::new(self.display, 20.0, 28.0)
            },
            LazyFmt::DialogTitleNowrap => TextFormatSpec {
                weight: FontWeight::SemiBold,
                ellipsis_trim: true,
                ..TextFormatSpec::new(self.display, 20.0, 28.0)
            },
            LazyFmt::DialogBody => TextFormatSpec {
                wrap: WordWrap::EmergencyBreak,
                known_baseline: Some(self.body_14_18_baseline),
                ..TextFormatSpec::new(self.body, 14.0, 18.0)
            },
            LazyFmt::FindNotice => TextFormatSpec {
                wrap: WordWrap::EmergencyBreak,
                ..TextFormatSpec::new(self.body, 14.0, 20.0)
            },
            LazyFmt::Tooltip => TextFormatSpec {
                wrap: WordWrap::EmergencyBreak,
                known_baseline: Some(self.small_12_16_baseline),
                ..TextFormatSpec::new(self.small, 12.0, 16.0)
            },
            LazyFmt::Shortcut => TextFormatSpec {
                known_baseline: Some(self.small_12_16_baseline),
                h_align: TextAlign::Trailing,
                ..TextFormatSpec::new(self.small, 12.0, 16.0)
            },
            LazyFmt::ContextLabel => TextFormatSpec {
                known_baseline: Some(self.small_12_16_baseline),
                h_align: TextAlign::Center,
                ..TextFormatSpec::new(self.small, 12.0, 16.0)
            },
            LazyFmt::Keytip => TextFormatSpec {
                h_align: TextAlign::Center,
                v_align: ParagraphAlign::Center,
                ..TextFormatSpec::new("Segoe UI", 12.0, 16.0)
            },
            LazyFmt::Button => TextFormatSpec {
                known_baseline: Some(self.body_14_18_baseline),
                h_align: TextAlign::Center,
                v_align: ParagraphAlign::Center,
                ..TextFormatSpec::new(self.body, 14.0, 18.0)
            },
        };
        self.text.create_format(spec).map(|(fmt, _)| fmt)
    }

    fn field_entry(&self) -> Option<&(TextFormat, f32)> {
        self.field_fmt
            .get_or_init(|| {
                self.text
                    .create_format(TextFormatSpec {
                        v_align: ParagraphAlign::Center,
                        ..TextFormatSpec::new(self.body, 14.0, 20.0)
                    })
                    .ok()
            })
            .as_ref()
    }

    pub(super) fn tab_inactive_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::TabInactive)
    }

    pub(super) fn dialog_title_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::DialogTitle)
    }

    pub(super) fn dialog_title_nowrap_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::DialogTitleNowrap)
    }

    pub(super) fn dialog_body_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::DialogBody)
    }

    pub(super) fn find_notice_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::FindNotice)
    }

    pub(super) fn tooltip_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::Tooltip)
    }

    pub(super) fn shortcut_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::Shortcut)
    }

    pub(super) fn context_label_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::ContextLabel)
    }

    pub(super) fn keytip_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::Keytip)
    }

    pub(super) fn button_fmt(&self) -> &TextFormat {
        self.lazy_fmt(LazyFmt::Button)
    }

    pub(super) fn field_fmt(&self) -> &TextFormat {
        self.field_entry().map_or(&self.menu_fmt, |(f, _)| f)
    }

    pub(super) fn field_baseline_dip(&self) -> f32 {
        self.field_entry().map_or(16.0, |(_, b)| *b)
    }

    fn icon_fmt(&self, idx: usize) -> Option<&TextFormat> {
        self.icon_fmts[idx]
            .get_or_init(|| self.text.create_icon_format(self.icons, ICON_SIZES[idx]).ok())
            .as_ref()
    }

    pub(super) fn glyph_layout(&self, glyph: UiGlyph) -> Option<&TextLayout> {
        let idx = glyph as usize;
        self.ui_glyphs[idx]
            .get_or_init(|| {
                let (ch, size_idx) = glyph.spec();
                let fmt = self.icon_fmt(size_idx)?;
                self.text.bake_glyph(ch, fmt).ok()
            })
            .as_ref()
    }

    pub(super) fn draw_text(
        &self,
        ctx: &PaintCtx<'_>,
        text: &str,
        fmt: &TextFormat,
        rect: Rect,
        color: Color,
    ) {
        if rect.w <= 0.0 || rect.h <= 0.0 || text.is_empty() {
            return;
        }
        if let Some(layout) = self.text.create_text_layout(text, fmt, rect.w, rect.h) {
            ctx.draw_layout_clipped(&layout, rect, color);
        }
    }

    pub(super) fn draw_glyph(&self, ctx: &PaintCtx<'_>, glyph: UiGlyph, rect: Rect, color: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let Some(layout) = self.glyph_layout(glyph) else {
            return;
        };
        ctx.with_clip(rect.snap(ctx.scale), || {
            ctx.draw_layout(
                rect.x + rect.w * 0.5 - 32.0,
                rect.y + rect.h * 0.5 - 32.0,
                layout,
                color,
            );
        });
    }
}
