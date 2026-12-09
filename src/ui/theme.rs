use crate::gfx::Color;
use crate::input::{HighContrastRgba, OsThemeRgba};
use crate::ui::fonts::UiFonts;

#[derive(Clone, Copy)]
pub(crate) struct Theme<'a> {
    pub pal: &'a Palette,
    pub fonts: &'a UiFonts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeMode {
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub(crate) fn toggle(self, currently_dark: bool) -> Self {
        if currently_dark {
            Self::Light
        } else {
            Self::Dark
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SurfaceColors {
    pub panel: Color,
    pub ctrl_rest: Color,
    pub ctrl_hover: Color,
    pub ctrl_press: Color,
    pub field_stroke: Color,
    pub field_bottom: Color,
    pub btn_stroke: Color,
    pub btn_bottom: Color,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Palette {
    pub is_dark: bool,
    pub high_contrast: bool,
    pub layer: Color,
    pub editor: Color,
    pub stroke: Color,
    pub divider: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_tertiary: Color,
    pub text_disabled: Color,
    pub caret: Color,
    pub selection: Color,
    pub subtle_hover: Color,
    pub subtle_press: Color,
    pub layer_hover: Color,
    pub caption_active: Color,
    pub caption_inactive: Color,
    pub caption_pressed: Color,
    pub close_hover: Color,
    pub close_press: Color,
    pub close_glyph_hover: Color,
    pub close_glyph_press: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub on_accent_press: Color,
    pub accent_bottom_weight: f32,
    pub smoke_scrim: Color,
    pub dialog_divider: Color,
    pub surface_stroke: Color,
    pub menu_fill: Color,
    pub menu_sep: Color,
    pub find_notice: Color,
    pub flyout_stroke: Color,
    pub acrylic_fallback: Color,
    pub acrylic_luminosity: Color,
    pub keytip_fill: Color,
    pub keytip_text: Color,
    pub focused_field_fill: Color,
    pub focus_outer: Color,
    pub focus_inner: Color,
    pub content: SurfaceColors,
    pub command: SurfaceColors,
    pub card: SurfaceColors,
}

impl Palette {
    fn light_with_accent(accent: Color) -> Self {
        Self {
            is_dark: false,
            high_contrast: false,
            layer: Color(0xFFFFFFB3),
            editor: Color(0xF9F9F9FF),
            stroke: Color(0x0000000F),
            divider: Color(0x0000000F),
            text_primary: Color(0x000000E4),
            text_secondary: Color(0x0000009E),
            text_tertiary: Color(0x00000072),
            text_disabled: Color(0x0000005C),
            caret: Color(0x060606FF),
            selection: Color(0x55A0FC4D),
            subtle_hover: Color(0x00000009),
            subtle_press: Color(0x00000006),
            layer_hover: Color(0x0000000A),
            caption_active: Color(0x000000FF),
            caption_inactive: Color(0x0000005C),
            caption_pressed: Color(0x0000009E),
            close_hover: Color(0xC42B1CFF),
            close_press: Color(0xC42B1CE6),
            close_glyph_hover: Color(0xFFFFFFFF),
            close_glyph_press: Color(0xFFFFFFB3),
            accent,
            on_accent: Color(0xFFFFFFFF),
            on_accent_press: Color(0xFFFFFFB3),
            accent_bottom_weight: 0.40,
            smoke_scrim: Color(0x0000004D),
            dialog_divider: Color(0xE5E5E5FF),
            surface_stroke: Color(0x75757566),
            menu_fill: Color(0xFCFCFCFF),
            menu_sep: Color(0xEDEDEDFF),
            find_notice: Color(0xF9F9F9FF),
            flyout_stroke: Color(0x0000000F),
            acrylic_fallback: Color(0xF9F9F9FF),
            acrylic_luminosity: Color(0xFCFCFCD9),
            keytip_fill: Color(0x767676FF),
            keytip_text: Color(0xFFFFFFFF),
            focused_field_fill: Color(0xFFFFFFFF),
            focus_outer: Color(0x1A1A1AFF),
            focus_inner: Color(0xFBFBFBFF),
            content: SurfaceColors {
                panel: Color(0xFFFFFFFF),
                ctrl_rest: Color(0xFFFFFFFF),
                ctrl_hover: Color(0xF9F9F9FF),
                ctrl_press: Color(0xF9F9F9FF),
                field_stroke: Color(0xF0F0F0FF),
                field_bottom: Color(0x8D8D8DFF),
                btn_stroke: Color(0xF0F0F0FF),
                btn_bottom: Color(0xD6D6D6FF),
            },
            command: SurfaceColors {
                panel: Color(0xF3F3F3FF),
                ctrl_rest: Color(0xFBFBFBFF),
                ctrl_hover: Color(0xF6F6F6FF),
                ctrl_press: Color(0xF5F5F5FF),
                field_stroke: Color(0xE5E5E5FF),
                field_bottom: Color(0x8D8D8DFF),
                btn_stroke: Color(0xE5E5E5FF),
                btn_bottom: Color(0xCCCCCCFF),
            },
            card: SurfaceColors {
                panel: Color(0xF9F9F9FF),
                ctrl_rest: Color(0xFDFDFDFF),
                ctrl_hover: Color(0xF9F9F9FF),
                ctrl_press: Color(0xF9F9F9FF),
                field_stroke: Color(0xEAEAEAFF),
                field_bottom: Color(0x8A8A8AFF),
                btn_stroke: Color(0xEAEAEAFF),
                btn_bottom: Color(0xD1D1D1FF),
            },
        }
    }

    fn dark_with_accent(accent: Color) -> Self {
        Self {
            is_dark: true,
            high_contrast: false,
            layer: Color(0x3A3A3A73),
            editor: Color(0x272727FF),
            stroke: Color(0x00000019),
            divider: Color(0xFFFFFF15),
            text_primary: Color(0xFFFFFFFF),
            text_secondary: Color(0xFFFFFFC5),
            text_tertiary: Color(0xFFFFFF87),
            text_disabled: Color(0xFFFFFF5D),
            caret: Color(0xFFFFFFFF),
            selection: Color(0x1D4ED84D),
            subtle_hover: Color(0xFFFFFF0F),
            subtle_press: Color(0xFFFFFF0A),
            layer_hover: Color(0xFFFFFF0F),
            caption_active: Color(0xFFFFFFFF),
            caption_inactive: Color(0xFFFFFF5D),
            caption_pressed: Color(0xFFFFFFC5),
            close_hover: Color(0xC42B1CFF),
            close_press: Color(0xC42B1CE6),
            close_glyph_hover: Color(0xFFFFFFFF),
            close_glyph_press: Color(0xFFFFFFB3),
            accent,
            on_accent: Color(0x000000FF),
            on_accent_press: Color(0x00000080),
            accent_bottom_weight: 0.14,
            smoke_scrim: Color(0x0000004D),
            dialog_divider: Color(0x1D1D1DFF),
            surface_stroke: Color(0x75757566),
            menu_fill: Color(0x2C2C2CFF),
            menu_sep: Color(0x3D3D3DFF),
            find_notice: Color(0x2D2D2DFF),
            flyout_stroke: Color(0x00000033),
            acrylic_fallback: Color(0x2C2C2CFF),
            acrylic_luminosity: Color(0x2C2C2CF5),
            keytip_fill: Color(0x767676FF),
            keytip_text: Color(0xFFFFFFFF),
            focused_field_fill: Color(0x1E1E1EB3),
            focus_outer: Color(0xFFFFFFFF),
            focus_inner: Color(0x0A0A0AFF),
            content: SurfaceColors {
                panel: Color(0x2B2B2BFF),
                ctrl_rest: Color(0x373737FF),
                ctrl_hover: Color(0x3C3C3CFF),
                ctrl_press: Color(0x313131FF),
                field_stroke: Color(0x3A3A3AFF),
                field_bottom: Color(0x9E9E9EFF),
                btn_stroke: Color(0x3C3C3CFF),
                btn_bottom: Color(0x353535FF),
            },
            command: SurfaceColors {
                panel: Color(0x202020FF),
                ctrl_rest: Color(0x2D2D2DFF),
                ctrl_hover: Color(0x323232FF),
                ctrl_press: Color(0x272727FF),
                field_stroke: Color(0x353535FF),
                field_bottom: Color(0x9A9A9AFF),
                btn_stroke: Color(0x353535FF),
                btn_bottom: Color(0x2F2F2FFF),
            },
            card: SurfaceColors {
                panel: Color(0x282828FF),
                ctrl_rest: Color(0x353535FF),
                ctrl_hover: Color(0x3A3A3AFF),
                ctrl_press: Color(0x2F2F2FFF),
                field_stroke: Color(0x373737FF),
                field_bottom: Color(0x9D9D9DFF),
                btn_stroke: Color(0x3C3C3CFF),
                btn_bottom: Color(0x373737FF),
            },
        }
    }

    pub(crate) fn resolve(mode: ThemeMode, os: OsThemeRgba) -> Self {
        if let Some(hc) = os.high_contrast {
            return Self::high_contrast(hc);
        }
        let is_dark = match mode {
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
            ThemeMode::System => os.system_dark,
        };
        let (light_accent, dark_accent) = os
            .accents
            .map_or((Color(0x005FB8FF), Color(0x60CDFFFF)), |(l, d)| {
                (Color(l), Color(d))
            });
        if is_dark {
            Self::dark_with_accent(dark_accent)
        } else {
            Self::light_with_accent(light_accent)
        }
    }

    fn high_contrast(hc: HighContrastRgba) -> Self {
        let window = Color(hc.window);
        let text = Color(hc.window_text);
        let gray = Color(hc.gray_text);
        let highlight = Color(hc.highlight);
        let highlight_text = Color(hc.highlight_text);
        let btn_face = Color(hc.btn_face);
        let btn_text = Color(hc.btn_text);
        let window_frame = Color(hc.window_frame);
        let hotlight = Color(hc.hotlight);
        let hc_surface = SurfaceColors {
            panel: window,
            ctrl_rest: btn_face,
            ctrl_hover: highlight,
            ctrl_press: highlight,
            field_stroke: window_frame,
            field_bottom: text,
            btn_stroke: btn_text,
            btn_bottom: btn_text,
        };

        Self {
            is_dark: is_color_dark(window),
            high_contrast: true,
            layer: window,
            editor: window,
            stroke: text,
            divider: text,
            text_primary: text,
            text_secondary: text,
            text_tertiary: text,
            text_disabled: gray,
            caret: text,
            selection: highlight.with_alpha_byte(0x8C),
            subtle_hover: highlight,
            subtle_press: highlight,
            layer_hover: highlight,
            caption_active: text,
            caption_inactive: gray,
            caption_pressed: highlight_text,
            close_hover: highlight,
            close_press: highlight,
            close_glyph_hover: highlight_text,
            close_glyph_press: highlight_text,
            accent: highlight,
            on_accent: highlight_text,
            on_accent_press: highlight_text,
            accent_bottom_weight: 1.0,
            smoke_scrim: Color(0x00000080),
            dialog_divider: text,
            surface_stroke: text,
            menu_fill: window,
            menu_sep: text,
            find_notice: window,
            flyout_stroke: text,
            acrylic_fallback: window,
            acrylic_luminosity: window,
            keytip_fill: highlight,
            keytip_text: highlight_text,
            focused_field_fill: window,
            focus_outer: hotlight,
            focus_inner: window,
            content: hc_surface,
            command: hc_surface,
            card: hc_surface,
        }
    }
}

fn is_color_dark(color: Color) -> bool {
    let r = (color.0 >> 24) & 0xFF;
    let g = (color.0 >> 16) & 0xFF;
    let b = (color.0 >> 8) & 0xFF;
    (r * 299 + g * 587 + b * 114) / 1000 < 128
}
