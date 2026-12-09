pub(crate) mod chrome;
pub(crate) mod dialog;
pub(crate) mod editor;
mod field;
pub(crate) mod find_bar;
pub(crate) mod fonts;
pub(crate) mod menu;
pub(crate) mod overlay;
mod scrollbar;
pub(crate) mod tabs;
pub(crate) mod theme;
pub(crate) mod window_ui;
mod wrap;

use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use crate::geom::{Rect, clamp_f32};
use crate::gfx::{Color, PaintCtx, ShadowElevation};
use crate::input::{CaptionBtn, MouseButton, OsMetrics};
use crate::text::edit::DragMode;
use crate::ui::fonts::{UiFonts, UiGlyph};
use crate::ui::theme::{Palette, SurfaceColors, Theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TabId(NonZeroU64);

impl TabId {
    pub(crate) fn next(counter: &mut u64) -> Self {
        let raw = (*counter).max(1);
        *counter = raw.wrapping_add(1).max(1);
        Self(NonZeroU64::new(raw).expect("tab id is non-zero"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollDir {
    Back,
    Forward,
}

impl ScrollDir {
    #[inline]
    pub(crate) const fn sign(self) -> f32 {
        match self {
            Self::Back => -1.0,
            Self::Forward => 1.0,
        }
    }
}

pub(crate) struct ChromeMetrics;

impl ChromeMetrics {
    pub(crate) const TAB_TOP: f32 = 10.0;
    pub(crate) const TAB_H: f32 = 32.0;
    pub(crate) const TITLE_BAR_H: f32 = Self::TAB_TOP + Self::TAB_H;
    pub(crate) const STRIP_LEFT_INSET: f32 = 9.0;
    pub(crate) const NEW_TAB_W: f32 = 32.0;
    pub(crate) const TITLE_DRAG_RESERVE: f32 = 43.0;
    pub(crate) const CAPTION_BTN_W: f32 = 46.0;
    pub(crate) const CAPTION_BTN_H: f32 = 30.0;
    pub(crate) const CAPTION_TOTAL_W: f32 = Self::CAPTION_BTN_W * 3.0;
    pub(crate) const MIN_TITLE_BAR_W: f32 = Self::STRIP_LEFT_INSET
        + 7.0
        + Self::NEW_TAB_W
        + Self::TITLE_DRAG_RESERVE
        + Self::CAPTION_TOTAL_W;
    pub(crate) const MENU_BAR_Y: f32 = Self::TITLE_BAR_H;
    pub(crate) const MENU_BAR_H: f32 = 32.0;
    pub(crate) const SEP_H: f32 = 1.0;
    pub(crate) const EDITOR_TOP: f32 = Self::MENU_BAR_Y + Self::MENU_BAR_H + Self::SEP_H;
    pub(crate) const STATUS_TOTAL_H: f32 = 32.0;

    pub(crate) fn editor_area(w_dip: f32, h_dip: f32, show_status_bar: bool) -> Rect {
        let status_h = if show_status_bar {
            Self::STATUS_TOTAL_H
        } else {
            0.0
        };
        let status_sep_y = (h_dip - status_h).max(Self::EDITOR_TOP);
        Rect::new(0.0, Self::EDITOR_TOP, w_dip, (status_sep_y - Self::EDITOR_TOP).max(1.0))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TooltipOp {
    #[default]
    None,
    ClearHover,
    Suppress,
    Hide,
}

impl TooltipOp {
    pub(crate) fn merge(&mut self, other: Self) {
        let rank = |t: Self| match t {
            Self::None => 0,
            Self::ClearHover => 1,
            Self::Suppress => 2,
            Self::Hide => 3,
        };
        if rank(other) > rank(*self) {
            *self = other;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CtrlTapOp {
    #[default]
    None,
    Arm,
    Cancel,
    Release,
}

impl CtrlTapOp {
    pub(crate) fn merge(&mut self, other: Self) {
        if other != Self::None {
            *self = other;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TooltipEffect {
    pub op: TooltipOp,
    pub ctrl_tap: CtrlTapOp,
}

impl TooltipEffect {
    pub(crate) fn merge(&mut self, other: Self) {
        self.op.merge(other.op);
        self.ctrl_tap.merge(other.ctrl_tap);
    }

    pub(crate) fn merge_op(&mut self, op: TooltipOp) {
        self.op.merge(op);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PaintDirty {
    #[default]
    None,
    CaretBlink,
    TitleBar,
    Full,
}

impl PaintDirty {
    pub(crate) fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, x) | (x, Self::None) => x,
            (a, b) if a == b => a,
            _ => Self::Full,
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        *self = self.join(other);
    }

    pub(crate) fn mark_paint(&mut self) {
        *self = Self::Full;
    }

    pub(crate) fn mark_caret_blink(&mut self) {
        *self = self.join(Self::CaretBlink);
    }

    pub(crate) fn mark_title_bar(&mut self) {
        *self = self.join(Self::TitleBar);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClickTracker {
    target: Option<ControlId>,
    count: u8,
    last_time: u32,
    last_px: (i32, i32),
}

impl ClickTracker {
    pub(crate) fn record(
        &mut self,
        target: ControlId,
        px: i32,
        py: i32,
        msg_time: u32,
        shift: bool,
        metrics: &OsMetrics,
    ) -> u8 {
        let same_target = self.target == Some(target);
        let within_time = msg_time.wrapping_sub(self.last_time) <= metrics.double_click_ms;
        let within_dist = (px - self.last_px.0).abs() <= metrics.double_click_dx
            && (py - self.last_px.1).abs() <= metrics.double_click_dy;
        self.count = if !shift && same_target && within_time && within_dist {
            (self.count % 3) + 1
        } else {
            1
        };
        self.target = Some(target);
        self.last_time = msg_time;
        self.last_px = (px, py);
        self.count
    }

    pub(crate) fn clear(&mut self) {
        self.target = None;
        self.count = 0;
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CaretBlink {
    pub visible: bool,
    last_activity: Instant,
    next_blink: Option<Instant>,
}

impl CaretBlink {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            visible: true,
            last_activity: now,
            next_blink: None,
        }
    }

    pub(crate) fn reset(&mut self, now: Instant) {
        self.visible = true;
        self.last_activity = now;
        self.next_blink = None;
    }

    pub(crate) fn deadline(&self, metrics: &OsMetrics, now: Instant) -> Option<Instant> {
        let blink = metrics.caret_blink_ms?;
        if let Some(timeout) = metrics.caret_timeout_ms
            && now
                .saturating_duration_since(self.last_activity)
                .as_millis()
                >= u128::from(timeout)
        {
            return None;
        }
        Some(
            self.next_blink
                .unwrap_or_else(|| self.last_activity + Duration::from_millis(u64::from(blink))),
        )
    }

    pub(crate) fn ensure_steady_if_expired(&mut self, metrics: &OsMetrics, now: Instant) -> bool {
        if self.deadline(metrics, now).is_none() {
            self.next_blink = None;
            if !self.visible {
                self.visible = true;
                return true;
            }
        }
        false
    }

    pub(crate) fn tick(&mut self, metrics: &OsMetrics, now: Instant) -> bool {
        match self.deadline(metrics, now) {
            None => {
                self.next_blink = None;
                if !self.visible {
                    self.visible = true;
                    return true;
                }
                false
            }
            Some(dl) if now >= dl => {
                self.visible = !self.visible;
                if let Some(blink) = metrics.caret_blink_ms {
                    self.next_blink = Some(now + Duration::from_millis(u64::from(blink)));
                }
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WakeDemand {
    pub frame: bool,
    pub deadline: Option<Instant>,
}

impl WakeDemand {
    pub(crate) const NONE: Self = Self {
        frame: false,
        deadline: None,
    };
    pub(crate) const FRAME: Self = Self {
        frame: true,
        deadline: None,
    };

    pub(crate) fn at(when: Instant) -> Self {
        Self {
            frame: false,
            deadline: Some(when),
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.frame |= other.frame;
        self.deadline = match (self.deadline, other.deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AnimProgress {
    start: Instant,
    dur_ms: f32,
}

impl AnimProgress {
    pub(crate) fn new(start: Instant, dur_ms: f32) -> Self {
        Self {
            start,
            dur_ms: dur_ms.max(1.0),
        }
    }

    pub(crate) fn elapsed_ms(self, now: Instant) -> f32 {
        now.saturating_duration_since(self.start).as_secs_f32() * 1000.0
    }

    pub(crate) fn linear(self, now: Instant) -> f32 {
        clamp_f32(self.elapsed_ms(now) / self.dur_ms, 0.0, 1.0)
    }

    pub(crate) fn done(self, now: Instant) -> bool {
        self.elapsed_ms(now) >= self.dur_ms
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollbarAxis {
    Vertical,
    Horizontal,
}

impl ScrollbarAxis {
    pub(crate) fn idx(self) -> usize {
        match self {
            Self::Vertical => 0,
            Self::Horizontal => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FindBtn {
    Chevron,
    QuerySearch,
    Prev,
    Next,
    Options,
    Close,
    ReplaceOne,
    ReplaceAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FieldId {
    FindQuery,
    FindReplace,
    DialogGoTo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControlId {
    Caption(CaptionBtn),
    Tab(TabId),
    TabClose(TabId),
    TabScroll(ScrollDir),
    NewTab,
    MenuTrigger(u8),
    ThemeToggle,
    Find(FindBtn),
    Field(FieldId),
    FieldClear(FieldId),
    FindCard,
    DialogBtn(u8),
    DialogScrim,
    Scrollbar(ScrollbarAxis),
    Editor,
}

impl ControlId {
    pub(crate) fn is_titlebar_only(self) -> bool {
        matches!(
            self,
            Self::Caption(_)
                | Self::Tab(_)
                | Self::TabClose(_)
                | Self::TabScroll(_)
                | Self::NewTab
        )
    }

    pub(crate) fn is_in_freeze_zone(self) -> bool {
        matches!(self, Self::Tab(_) | Self::TabClose(_) | Self::NewTab)
    }

    pub(crate) fn tab_id(self) -> Option<TabId> {
        match self {
            Self::Tab(id) | Self::TabClose(id) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn is_dialog(self) -> bool {
        matches!(
            self,
            Self::DialogBtn(_)
                | Self::DialogScrim
                | Self::Field(FieldId::DialogGoTo)
                | Self::FieldClear(FieldId::DialogGoTo)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Capture {
    Click {
        button: MouseButton,
        target: ControlId,
        anchor: Option<(f32, f32)>,
    },
    FieldDrag {
        field: FieldId,
        mode: DragMode,
    },
    TabScrollRepeat {
        dir: ScrollDir,
        next: Instant,
    },
    TabDrag,
    Scrollbar,
    EditorSelection {
        mode: DragMode,
        autoscroll_next: Option<Instant>,
    },
    MenuDrag,
}

impl Capture {
    pub(crate) fn button(self) -> MouseButton {
        match self {
            Self::Click { button, .. } => button,
            _ => MouseButton::Left,
        }
    }

    pub(crate) fn pressed_control(self) -> Option<ControlId> {
        match self {
            Self::Click {
                button: MouseButton::Left,
                target,
                ..
            } => Some(target),
            Self::TabScrollRepeat { dir, .. } => Some(ControlId::TabScroll(dir)),
            _ => None,
        }
    }

    pub(crate) fn is_dialog(self) -> bool {
        match self {
            Self::Click { target, .. } => target.is_dialog(),
            Self::FieldDrag {
                field: FieldId::DialogGoTo,
                ..
            } => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct UiCtx<'a> {
    pub fonts: &'a UiFonts,
    pub scale: f32,
    pub vp_w: f32,
    pub vp_h: f32,
    pub now: Instant,
    pub reduce_motion: bool,
}

#[derive(Default)]
pub(crate) struct HitList(Vec<(ControlId, Rect)>);

impl HitList {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn push(&mut self, id: ControlId, rect: Rect) {
        if rect.w > 0.0 && rect.h > 0.0 {
            self.0.push((id, rect));
        }
    }

    pub(crate) fn hit_test(&self, x: f32, y: f32) -> Option<(ControlId, Rect)> {
        self.0
            .iter()
            .rev()
            .find(|(_, r)| r.contains(x, y))
            .copied()
    }
}

pub(crate) fn control_btn_state(
    hovered: Option<ControlId>,
    pressed: Option<ControlId>,
    id: ControlId,
) -> (bool, bool) {
    (
        hovered == Some(id) && (pressed.is_none() || pressed == Some(id)),
        pressed == Some(id) && hovered == Some(id),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    NewTab,
    NewWindow,
    Open,
    Save,
    SaveAs,
    SaveAll,
    CloseTab,
    CloseWindow,
    Exit,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    Delete,
    Find,
    FindNext,
    FindPrev,
    Replace,
    GoTo,
    SelectAll,
    TimeDate,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ToggleStatusBar,
    ToggleWordWrap,
    ToggleMatchCase,
    ToggleWrapAround,
    ToggleTheme,
}

impl Command {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::NewTab => "New tab",
            Self::NewWindow => "New window",
            Self::Open => "Open",
            Self::Save => "Save",
            Self::SaveAs => "Save as",
            Self::SaveAll => "Save all",
            Self::CloseTab => "Close tab",
            Self::CloseWindow => "Close window",
            Self::Exit => "Exit",
            Self::Undo => "Undo",
            Self::Redo => "Redo",
            Self::Cut => "Cut",
            Self::Copy => "Copy",
            Self::Paste => "Paste",
            Self::Delete => "Delete",
            Self::Find => "Find",
            Self::FindNext => "Find next",
            Self::FindPrev => "Find previous",
            Self::Replace => "Replace",
            Self::GoTo => "Go to",
            Self::SelectAll => "Select all",
            Self::TimeDate => "Time/Date",
            Self::ZoomIn => "Zoom in",
            Self::ZoomOut => "Zoom out",
            Self::ZoomReset => "Restore default zoom",
            Self::ToggleStatusBar => "Status bar",
            Self::ToggleWordWrap => "Word wrap",
            Self::ToggleMatchCase => "Match case",
            Self::ToggleWrapAround => "Wrap around",
            Self::ToggleTheme => "Switch theme",
        }
    }

    pub(crate) const fn shortcut(self) -> &'static str {
        match self {
            Self::NewTab => "Ctrl+N",
            Self::NewWindow => "Ctrl+Shift+N",
            Self::Open => "Ctrl+O",
            Self::Save => "Ctrl+S",
            Self::SaveAs => "Ctrl+Shift+S",
            Self::SaveAll => "Ctrl+Alt+S",
            Self::CloseTab => "Ctrl+W",
            Self::CloseWindow => "Ctrl+Shift+W",
            Self::Undo => "Ctrl+Z",
            Self::Redo => "Ctrl+Y",
            Self::Cut => "Ctrl+X",
            Self::Copy => "Ctrl+C",
            Self::Paste => "Ctrl+V",
            Self::Delete => "Del",
            Self::Find => "Ctrl+F",
            Self::FindNext => "F3",
            Self::FindPrev => "Shift+F3",
            Self::Replace => "Ctrl+H",
            Self::GoTo => "Ctrl+G",
            Self::SelectAll => "Ctrl+A",
            Self::TimeDate => "F5",
            Self::ZoomIn => "Ctrl+Plus",
            Self::ZoomOut => "Ctrl+Minus",
            Self::ZoomReset => "Ctrl+0",
            Self::Exit
            | Self::ToggleStatusBar
            | Self::ToggleWordWrap
            | Self::ToggleMatchCase
            | Self::ToggleWrapAround
            | Self::ToggleTheme => "",
        }
    }

    pub(crate) const fn is_toggle(self) -> bool {
        match self {
            Self::ToggleStatusBar
            | Self::ToggleWordWrap
            | Self::ToggleMatchCase
            | Self::ToggleWrapAround => true,
            Self::NewTab
            | Self::NewWindow
            | Self::Open
            | Self::Save
            | Self::SaveAs
            | Self::SaveAll
            | Self::CloseTab
            | Self::CloseWindow
            | Self::Exit
            | Self::Undo
            | Self::Redo
            | Self::Cut
            | Self::Copy
            | Self::Paste
            | Self::Delete
            | Self::Find
            | Self::FindNext
            | Self::FindPrev
            | Self::Replace
            | Self::GoTo
            | Self::SelectAll
            | Self::TimeDate
            | Self::ZoomIn
            | Self::ZoomOut
            | Self::ZoomReset
            | Self::ToggleTheme => false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CmdState {
    pub can_undo: bool,
    pub can_redo: bool,
    pub has_sel: bool,
    pub has_clipboard: bool,
    pub doc_empty: bool,
    pub show_status_bar: bool,
    pub word_wrap: bool,
    pub match_case: bool,
    pub wrap_around: bool,
}

impl CmdState {
    pub(crate) const fn is_enabled(self, cmd: Command) -> bool {
        match cmd {
            Command::Undo => self.can_undo,
            Command::Redo => self.can_redo,
            Command::Cut | Command::Copy | Command::Delete => self.has_sel,
            Command::Paste => self.has_clipboard,
            Command::Find
            | Command::FindNext
            | Command::FindPrev
            | Command::Replace => !self.doc_empty,
            Command::NewTab
            | Command::NewWindow
            | Command::Open
            | Command::Save
            | Command::SaveAs
            | Command::SaveAll
            | Command::CloseTab
            | Command::CloseWindow
            | Command::Exit
            | Command::GoTo
            | Command::SelectAll
            | Command::TimeDate
            | Command::ZoomIn
            | Command::ZoomOut
            | Command::ZoomReset
            | Command::ToggleStatusBar
            | Command::ToggleWordWrap
            | Command::ToggleMatchCase
            | Command::ToggleWrapAround
            | Command::ToggleTheme => true,
        }
    }

    pub(crate) const fn is_checked(self, cmd: Command) -> bool {
        match cmd {
            Command::ToggleStatusBar => self.show_status_bar,
            Command::ToggleWordWrap => self.word_wrap,
            Command::ToggleMatchCase => self.match_case,
            Command::ToggleWrapAround => self.wrap_around,
            Command::NewTab
            | Command::NewWindow
            | Command::Open
            | Command::Save
            | Command::SaveAs
            | Command::SaveAll
            | Command::CloseTab
            | Command::CloseWindow
            | Command::Exit
            | Command::Undo
            | Command::Redo
            | Command::Cut
            | Command::Copy
            | Command::Paste
            | Command::Delete
            | Command::Find
            | Command::FindNext
            | Command::FindPrev
            | Command::Replace
            | Command::GoTo
            | Command::SelectAll
            | Command::TimeDate
            | Command::ZoomIn
            | Command::ZoomOut
            | Command::ZoomReset
            | Command::ToggleTheme => false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ButtonState {
    hovered: bool,
    pressed: bool,
    enabled: bool,
}

struct PushButtonStyle<'a> {
    theme: Theme<'a>,
    surface: &'a SurfaceColors,
    state: ButtonState,
    accented: bool,
    focus_ring: bool,
}

fn draw_flyout_card(
    ctx: &PaintCtx<'_>,
    rect: Rect,
    radius: f32,
    elevation: ShadowElevation,
    fill: Color,
    stroke: Color,
    pal: &Palette,
) {
    ctx.draw_shadow(rect, elevation, pal.is_dark, pal.high_contrast);
    ctx.fill_rounded_rect_inset(rect, radius, 1.0, fill);
    ctx.draw_rounded_stroke(rect, radius, 1.0, stroke);
}

fn draw_subtle_icon_button(
    ctx: &PaintCtx<'_>,
    rect: Rect,
    glyph: UiGlyph,
    theme: Theme<'_>,
    base_color: Color,
    state: ButtonState,
) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let pal = theme.pal;
    let is_pressed = state.enabled && state.pressed;
    let is_hovered = state.enabled && state.hovered;
    if is_pressed {
        ctx.fill_rounded_rect(rect, 4.0, pal.subtle_press);
    } else if is_hovered {
        ctx.fill_rounded_rect(rect, 4.0, pal.subtle_hover);
    }
    let color = if !state.enabled {
        pal.text_disabled
    } else if pal.high_contrast && (is_pressed || is_hovered) {
        pal.on_accent
    } else {
        base_color
    };
    theme.fonts.draw_glyph(ctx, glyph, rect, color);
}

fn draw_push_button(ctx: &PaintCtx<'_>, rect: Rect, label: &str, style: PushButtonStyle<'_>) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let PushButtonStyle {
        theme,
        surface,
        state: ButtonState {
            hovered,
            pressed,
            enabled,
        },
        accented,
        focus_ring,
    } = style;
    let pal = theme.pal;
    let fonts = theme.fonts;
    if !enabled {
        ctx.fill_rounded_rect_inset(rect, 4.0, 1.0, surface.ctrl_rest);
        ctx.draw_rounded_stroke(rect, 4.0, 1.0, surface.btn_stroke);
        fonts.draw_text(ctx, label, fonts.button_fmt(), rect, pal.text_disabled);
        return;
    }

    if accented && !pal.high_contrast {
        let face = if pressed {
            pal.accent.blend(surface.panel, 0.20)
        } else if hovered {
            pal.accent.blend(surface.panel, 0.10)
        } else {
            pal.accent
        };
        ctx.fill_rounded_rect_inset(rect, 4.0, 1.0, face);
        if pressed {
            ctx.draw_rounded_stroke(rect, 4.0, 1.0, face);
        } else {
            let top_border = face.blend(Color(0xFFFFFFFF), 0.08);
            let bot_border = face.blend(Color(0x000000FF), pal.accent_bottom_weight);
            ctx.draw_split_border_rounded_rect(rect, 4.0, top_border, bot_border, 1.0);
        }
        let text_c = if pressed {
            pal.on_accent_press
        } else {
            pal.on_accent
        };
        fonts.draw_text(ctx, label, fonts.button_fmt(), rect, text_c);
    } else {
        let face = if pressed {
            surface.ctrl_press
        } else if hovered {
            surface.ctrl_hover
        } else if accented && pal.high_contrast {
            pal.accent
        } else {
            surface.ctrl_rest
        };
        ctx.fill_rounded_rect_inset(rect, 4.0, 1.0, face);
        if pressed {
            ctx.draw_rounded_stroke(rect, 4.0, 1.0, surface.btn_stroke);
        } else {
            ctx.draw_split_border_rounded_rect(
                rect,
                4.0,
                surface.btn_stroke,
                surface.btn_bottom,
                1.0,
            );
        }
        let text_c = if pal.high_contrast && (hovered || pressed || accented) {
            pal.on_accent
        } else if pressed {
            pal.text_secondary
        } else {
            pal.text_primary
        };
        fonts.draw_text(ctx, label, fonts.button_fmt(), rect, text_c);
    }

    if focus_ring {
        ctx.draw_focus_ring(rect.expand(3.0), 7.0, pal.focus_outer, pal.focus_inner);
    }
}
