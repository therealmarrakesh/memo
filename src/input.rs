#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Letter(char),
    Digit(u8),
    Escape,
    Tab,
    Enter,
    Space,
    Backspace,
    Delete,
    Insert,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    F3,
    F4,
    F5,
    F10,
    Apps,
    Plus,
    Minus,
    BracketLeft,
    BracketRight,
    Ctrl,
    Alt,
    Shift,
    Win,
    Other,
}

impl Key {
    pub(crate) const fn is_modifier(self) -> bool {
        matches!(self, Self::Ctrl | Self::Alt | Self::Shift | Self::Win)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub alt_gr: bool,
    pub win: bool,
}

impl Modifiers {
    pub(crate) const fn plain(self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.win && !self.alt_gr
    }

    pub(crate) const fn ctrl_only(self) -> bool {
        self.ctrl && !self.alt && !self.shift && !self.win && !self.alt_gr
    }

    pub(crate) const fn shift_only(self) -> bool {
        self.shift && !self.ctrl && !self.alt && !self.win && !self.alt_gr
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseButton {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PointerButtons {
    pub left: bool,
    pub middle: bool,
    pub right: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorKind {
    Arrow,
    IBeam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptionBtn {
    Minimize,
    Maximize,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NcHit {
    Client,
    Caption,
    Button(CaptionBtn),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerZone {
    Client,
    Caption,
    Button(CaptionBtn),
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ImeAction {
    #[default]
    None,
    Complete,
    Cancel,
}

impl ImeAction {
    pub(crate) fn merge(&mut self, other: Self) {
        if other != Self::None {
            *self = other;
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ImeComposition {
    pub result: Option<String>,
    pub preedit: Option<String>,
    pub cursor_u16: Option<usize>,
    pub clauses_u16: Vec<(u32, u32, bool)>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct OsMetrics {
    pub reduce_motion: bool,
    pub caret_blink_ms: Option<u32>,
    pub caret_timeout_ms: Option<u32>,
    pub caret_width_px: u32,
    pub wheel_scroll_lines: u32,
    pub wheel_scroll_chars: u32,
    pub double_click_ms: u32,
    pub double_click_dx: i32,
    pub double_click_dy: i32,
    pub hover_time_ms: u32,
    pub menu_show_delay_ms: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct HighContrastRgba {
    pub window: u32,
    pub window_text: u32,
    pub gray_text: u32,
    pub highlight: u32,
    pub highlight_text: u32,
    pub btn_face: u32,
    pub btn_text: u32,
    pub window_frame: u32,
    pub hotlight: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct OsThemeRgba {
    pub system_dark: bool,
    pub accents: Option<(u32, u32)>,
    pub high_contrast: Option<HighContrastRgba>,
}
