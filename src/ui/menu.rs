use std::time::{Duration, Instant};

use crate::geom::{Rect, ceil_dip, clamp_f32, decelerate, snap_stroke};
use crate::gfx::{Color, PaintCtx, ShadowElevation, TextLayout};
use crate::input::{Key, Modifiers};
use crate::ui::fonts::{UiFonts, UiGlyph};
use crate::ui::theme::{Palette, Theme};
use crate::ui::{
    AnimProgress, ChromeMetrics, CmdState, Command, UiCtx, WakeDemand, draw_flyout_card,
};

pub(crate) const BAR_MENU_COUNT: usize = 3;
const MENU_LEFT_PAD: f32 = 4.0;
pub(crate) const MENU_TRIGGER_PAD: f32 = 10.0;
pub(crate) const MENU_TRIGGER_GAP: f32 = 8.0;

const MENU_UNROLL_MS: f32 = 250.0;
const MENU_FADE_MS: f32 = 83.0;
const PANEL_PAD_V: f32 = 2.0;
const ROW_H_CMD: f32 = 33.0;
const ROW_H_TOGGLE: f32 = 32.0;
const ROW_H_SEP: f32 = 3.0;
const PILL_MARGIN_H: f32 = 4.0;
const PILL_MARGIN_V: f32 = 2.0;
const TEXT_INNER_PAD: f32 = 11.0;
const CHECK_COL_W: f32 = 28.0;
const SHORTCUT_GAP: f32 = 24.0;
const CHEVRON_W: f32 = 12.0;
const MIN_BAR_MENU_W: f32 = 232.0;
const MIN_FIND_OPTS_W: f32 = 198.0;
const CTX_W: f32 = 342.0;
const CTX_H: f32 = 106.0;
const CTX_TOP_H: f32 = 59.0;
const CTX_UNDO_H: f32 = 40.0;
const CTX_TOP_COUNT: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MenuCapture {
    #[default]
    None,
    Start,
    Release,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MenuOutcome {
    pub changed: bool,
    pub command: Option<Command>,
    pub capture: MenuCapture,
    pub pass_through: bool,
}

impl MenuOutcome {
    fn changed() -> Self {
        Self {
            changed: true,
            ..Default::default()
        }
    }
    fn if_changed(changed: bool) -> Self {
        Self {
            changed,
            ..Default::default()
        }
    }
    fn pass_through() -> Self {
        Self {
            pass_through: true,
            ..Default::default()
        }
    }
    fn capture(capture: MenuCapture) -> Self {
        Self {
            capture,
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct KeyTipBadge {
    pub rect_dip: Rect,
    pub letter: char,
}

#[derive(Clone, Copy)]
enum MenuItem {
    Cmd(Command, Option<char>),
    Ctx(Command, UiGlyph),
    Sub(&'static str, char, &'static [MenuItem]),
    Sep,
}

impl MenuItem {
    fn is_selectable(self, state: CmdState) -> bool {
        match self {
            Self::Cmd(c, _) | Self::Ctx(c, _) => state.is_enabled(c),
            Self::Sub(..) => true,
            Self::Sep => false,
        }
    }

    fn mnemonic(self) -> Option<char> {
        match self {
            Self::Cmd(_, m) => m,
            Self::Sub(_, m, _) => Some(m),
            Self::Ctx(..) | Self::Sep => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Cmd(c, _) | Self::Ctx(c, _) => c.label(),
            Self::Sub(l, _, _) => l,
            Self::Sep => "",
        }
    }

    fn shortcut(self) -> &'static str {
        match self {
            Self::Cmd(c, _) | Self::Ctx(c, _) => c.shortcut(),
            Self::Sub(..) | Self::Sep => "",
        }
    }

    fn row_height(self) -> f32 {
        match self {
            Self::Cmd(c, _) if !c.is_toggle() => ROW_H_CMD,
            Self::Cmd(..) | Self::Ctx(..) | Self::Sub(..) => ROW_H_TOGGLE,
            Self::Sep => ROW_H_SEP,
        }
    }
}

const FILE_ITEMS: &[MenuItem] = &[
    MenuItem::Cmd(Command::NewTab, Some('n')),
    MenuItem::Cmd(Command::NewWindow, Some('w')),
    MenuItem::Cmd(Command::Open, Some('o')),
    MenuItem::Cmd(Command::Save, Some('s')),
    MenuItem::Cmd(Command::SaveAs, Some('a')),
    MenuItem::Cmd(Command::SaveAll, Some('l')),
    MenuItem::Sep,
    MenuItem::Cmd(Command::CloseTab, Some('c')),
    MenuItem::Cmd(Command::CloseWindow, Some('e')),
    MenuItem::Cmd(Command::Exit, Some('x')),
];

const EDIT_ITEMS: &[MenuItem] = &[
    MenuItem::Cmd(Command::Undo, Some('u')),
    MenuItem::Cmd(Command::Redo, Some('y')),
    MenuItem::Sep,
    MenuItem::Cmd(Command::Cut, Some('t')),
    MenuItem::Cmd(Command::Copy, Some('c')),
    MenuItem::Cmd(Command::Paste, Some('p')),
    MenuItem::Cmd(Command::Delete, Some('l')),
    MenuItem::Sep,
    MenuItem::Cmd(Command::Find, Some('f')),
    MenuItem::Cmd(Command::FindNext, Some('n')),
    MenuItem::Cmd(Command::FindPrev, Some('v')),
    MenuItem::Cmd(Command::Replace, Some('r')),
    MenuItem::Cmd(Command::GoTo, Some('g')),
    MenuItem::Sep,
    MenuItem::Cmd(Command::SelectAll, Some('a')),
    MenuItem::Cmd(Command::TimeDate, Some('d')),
];

const ZOOM_ITEMS: &[MenuItem] = &[
    MenuItem::Cmd(Command::ZoomIn, Some('i')),
    MenuItem::Cmd(Command::ZoomOut, Some('o')),
    MenuItem::Cmd(Command::ZoomReset, Some('r')),
];

const VIEW_ITEMS: &[MenuItem] = &[
    MenuItem::Sub("Zoom", 'z', ZOOM_ITEMS),
    MenuItem::Cmd(Command::ToggleStatusBar, Some('s')),
    MenuItem::Cmd(Command::ToggleWordWrap, Some('w')),
];

const FIND_OPTS_ITEMS: &[MenuItem] = &[
    MenuItem::Cmd(Command::ToggleMatchCase, None),
    MenuItem::Cmd(Command::ToggleWrapAround, None),
];

struct BarMenuSpec {
    label: &'static str,
    mnemonic: char,
    items: &'static [MenuItem],
}

const BAR_MENUS: [BarMenuSpec; BAR_MENU_COUNT] = [
    BarMenuSpec {
        label: "File",
        mnemonic: 'f',
        items: FILE_ITEMS,
    },
    BarMenuSpec {
        label: "Edit",
        mnemonic: 'e',
        items: EDIT_ITEMS,
    },
    BarMenuSpec {
        label: "View",
        mnemonic: 'v',
        items: VIEW_ITEMS,
    },
];

const BAR_MENU_LABELS: [&str; BAR_MENU_COUNT] = [
    BAR_MENUS[0].label,
    BAR_MENUS[1].label,
    BAR_MENUS[2].label,
];

pub(crate) fn menu_labels(fonts: &UiFonts) -> &[(TextLayout, f32)] {
    fonts.menu_labels(&BAR_MENU_LABELS)
}

pub(crate) fn menu_trigger_rects(fonts: &UiFonts, scale: f32) -> [Rect; BAR_MENU_COUNT] {
    let mut rects = [Rect::default(); BAR_MENU_COUNT];
    let mut x = MENU_LEFT_PAD;
    for (slot, (_, raw_w)) in rects.iter_mut().zip(menu_labels(fonts)) {
        let tw = ceil_dip(*raw_w, scale);
        let item_w = tw + MENU_TRIGGER_PAD * 2.0;
        *slot = Rect::new(
            x,
            ChromeMetrics::MENU_BAR_Y,
            item_w,
            ChromeMetrics::MENU_BAR_H,
        );
        x += item_w + MENU_TRIGGER_GAP;
    }
    rects
}

const CTX_ITEMS: &[MenuItem] = &[
    MenuItem::Ctx(Command::Cut, UiGlyph::CtxCut),
    MenuItem::Ctx(Command::Copy, UiGlyph::CtxCopy),
    MenuItem::Ctx(Command::Paste, UiGlyph::CtxPaste),
    MenuItem::Ctx(Command::SelectAll, UiGlyph::CtxSelectAll),
    MenuItem::Ctx(Command::Delete, UiGlyph::CtxDelete),
    MenuItem::Ctx(Command::Undo, UiGlyph::CtxUndo),
];

pub(crate) fn is_bar_trigger_letter(ch: char) -> bool {
    bar_trigger_from_letter(ch).is_some()
}

fn items_has_check_col(items: &[MenuItem]) -> bool {
    items
        .iter()
        .any(|i| matches!(i, MenuItem::Cmd(c, _) if c.is_toggle()))
}

#[derive(Clone, Copy)]
struct PanelAnim {
    start: Instant,
    done: bool,
    min_unroll: f32,
    fade_in: bool,
}

impl PanelAnim {
    fn opening(rm: bool, min_unroll: f32, fade_in: bool, now: Instant) -> Self {
        Self {
            start: now,
            done: rm,
            min_unroll,
            fade_in,
        }
    }

    fn progress(&self, now: Instant) -> (f32, f32) {
        if self.done {
            return (1.0, 1.0);
        }
        let unroll = AnimProgress::new(self.start, MENU_UNROLL_MS).linear(now);
        let h_frac = self.min_unroll + (1.0 - self.min_unroll) * decelerate(unroll);
        let opacity = if self.fade_in {
            AnimProgress::new(self.start, MENU_FADE_MS).linear(now)
        } else {
            1.0
        };
        (h_frac, opacity)
    }

    fn tick(&mut self, now: Instant, rm: bool) -> bool {
        if self.done {
            return false;
        }
        if rm || AnimProgress::new(self.start, MENU_UNROLL_MS).done(now) {
            self.done = true;
        }
        true
    }
}

#[derive(Clone, Copy)]
enum PopupKind {
    List { check_col: bool },
    Context,
}

struct Popup {
    items: &'static [MenuItem],
    kind: PopupKind,
    rect: Rect,
    state: CmdState,
    selected: Option<usize>,
    anim: PanelAnim,
}

impl Popup {
    fn list(items: &'static [MenuItem], state: CmdState, rect: Rect, anim: PanelAnim) -> Self {
        Self {
            items,
            kind: PopupKind::List {
                check_col: items_has_check_col(items),
            },
            rect,
            state,
            selected: None,
            anim,
        }
    }

    fn context(state: CmdState, rect: Rect, anim: PanelAnim) -> Self {
        let mut p = Self {
            items: CTX_ITEMS,
            kind: PopupKind::Context,
            rect,
            state,
            selected: None,
            anim,
        };
        p.selected = p.first_selectable();
        p
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn is_selectable(&self, idx: usize) -> bool {
        self.items.get(idx).is_some_and(|i| i.is_selectable(self.state))
    }

    fn command_at(&self, idx: usize) -> Option<Command> {
        match self.items.get(idx) {
            Some(&MenuItem::Cmd(c, _) | &MenuItem::Ctx(c, _)) if self.state.is_enabled(c) => {
                Some(c)
            }
            _ => None,
        }
    }

    fn sub_items_at(&self, idx: usize) -> Option<&'static [MenuItem]> {
        match self.items.get(idx) {
            Some(&MenuItem::Sub(_, _, sub)) => Some(sub),
            _ => None,
        }
    }

    fn focus(&self, ring: bool) -> Option<usize> {
        ring.then_some(self.selected).flatten()
    }

    fn first_selectable(&self) -> Option<usize> {
        (0..self.len()).find(|&i| self.is_selectable(i))
    }

    fn for_each_item_rect(&self, mut f: impl FnMut(usize, Rect)) {
        match self.kind {
            PopupKind::List { .. } => {
                let mut y = self.rect.y + PANEL_PAD_V;
                for (i, item) in self.items.iter().enumerate() {
                    let rh = item.row_height();
                    f(i, Rect::new(self.rect.x, y, self.rect.w, rh));
                    y += rh;
                }
            }
            PopupKind::Context => {
                for (i, r) in context_cell_rects(self.rect).into_iter().enumerate() {
                    f(i, r);
                }
            }
        }
    }

    fn item_rect(&self, idx: usize) -> Option<Rect> {
        let mut found = None;
        self.for_each_item_rect(|i, r| {
            if i == idx {
                found = Some(r);
            }
        });
        found
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<usize> {
        if !self.rect.contains(x, y) {
            return None;
        }
        let mut hit = None;
        self.for_each_item_rect(|i, r| {
            if hit.is_none() && r.contains(x, y) {
                hit = self.is_selectable(i).then_some(i);
            }
        });
        hit
    }

    fn nav_key(&mut self, key: Key) {
        let ok = |i: usize| self.is_selectable(i);
        self.selected = match (self.kind, key) {
            (PopupKind::Context, Key::Left) => self.step_context_horizontal(-1),
            (PopupKind::Context, Key::Right) => self.step_context_horizontal(1),
            (_, Key::Up) => step_cyclic(self.len(), self.selected, -1, ok),
            (_, Key::Down) => step_cyclic(self.len(), self.selected, 1, ok),
            (_, Key::Home) => step_cyclic(self.len(), None, 1, ok),
            (_, Key::End) => step_cyclic(self.len(), None, -1, ok),
            _ => self.selected,
        };
    }

    fn step_context_horizontal(&self, dir: i32) -> Option<usize> {
        let Some(idx) = self.selected else {
            return (0..CTX_TOP_COUNT).find(|&i| self.is_selectable(i));
        };
        if idx >= CTX_TOP_COUNT {
            return Some(idx);
        }
        let mut next = idx as i32 + dir;
        while (0..CTX_TOP_COUNT as i32).contains(&next) {
            if self.is_selectable(next as usize) {
                return Some(next as usize);
            }
            next += dir;
        }
        Some(idx)
    }

    fn find_mnemonic(&self, ch: char) -> Option<usize> {
        self.items
            .iter()
            .position(|i| i.is_selectable(self.state) && i.mnemonic() == Some(ch))
    }

    fn has_mnemonic(&self) -> bool {
        self.items
            .iter()
            .any(|i| i.is_selectable(self.state) && i.mnemonic().is_some())
    }

    fn open_sub(&self, parent_row: usize, focus_first: bool, ui: UiCtx<'_>) -> Option<Self> {
        let sub_items = self.sub_items_at(parent_row)?;
        let rect = compute_submenu_rect(self, parent_row, sub_items, ui);
        let anim = PanelAnim::opening(ui.reduce_motion, 1.0 / 3.0, false, ui.now);
        let mut sub = Self::list(sub_items, self.state, rect, anim);
        if focus_first {
            sub.selected = sub.first_selectable();
        }
        Some(sub)
    }

    fn collect_keytips(
        &self,
        badges: &mut Vec<KeyTipBadge>,
        right_side: bool,
        badge_w: &impl Fn(char) -> f32,
    ) {
        if !matches!(self.kind, PopupKind::List { .. }) {
            return;
        }
        self.for_each_item_rect(|i, row| {
            let item = self.items[i];
            if item.is_selectable(self.state)
                && let Some(ch) = item.mnemonic()
            {
                let up = ch.to_ascii_uppercase();
                let w = badge_w(up);
                let x = if right_side {
                    self.rect.right() - 3.0
                } else {
                    self.rect.x + 3.0 - w
                };
                badges.push(KeyTipBadge {
                    rect_dip: Rect::new(x, row.y + (row.h - 24.0) * 0.5, w, 24.0),
                    letter: up,
                });
            }
        });
    }

    fn paint(&self, ctx: &PaintCtx<'_>, theme: Theme<'_>, frame: PopupPaint) {
        let pal = theme.pal;
        let fonts = theme.fonts;
        let r = self.rect;
        let active_row = frame.active_row;
        let focus_row = frame.focus_row;
        // Editor Context Menu keeps its top icon bar stationary while clipping + fading in.
        let translate_unroll = matches!(self.kind, PopupKind::List { .. });
        paint_popup_frame(ctx, pal, r, frame, translate_unroll, || {
            match self.kind {
                PopupKind::List { check_col } => {
                    let check_x = r.x + PILL_MARGIN_H + TEXT_INNER_PAD;
                    let text_x = check_x + if check_col { CHECK_COL_W } else { 0.0 };
                    let right_edge = r.right() - PILL_MARGIN_H - TEXT_INNER_PAD;
                    let text_w = (right_edge - text_x).max(0.0);

                    self.for_each_item_rect(|i, row| {
                        let item = self.items[i];
                        if matches!(item, MenuItem::Sep) {
                            let sep = Rect::new(r.x + 1.0, row.y + 1.0, (r.w - 2.0).max(0.0), 1.0);
                            ctx.fill_hairline(sep, pal.menu_sep);
                            return;
                        }
                        let pill = Rect::new(
                            r.x + PILL_MARGIN_H,
                            row.y + PILL_MARGIN_V,
                            (r.w - PILL_MARGIN_H * 2.0).max(0.0),
                            (row.h - PILL_MARGIN_V * 2.0).max(0.0),
                        );
                        let enabled = item.is_selectable(self.state);
                        let is_active = active_row == Some(i) && enabled;
                        if is_active {
                            ctx.fill_rounded_rect(pill, 4.0, pal.subtle_hover);
                        }

                        let (label_color, sec_color) = item_colors(pal, enabled, is_active);
                        if matches!(item, MenuItem::Cmd(c, _) if self.state.is_checked(c)) {
                            let ck = Rect::new(check_x, row.y + (row.h - 16.0) * 0.5, 16.0, 16.0);
                            fonts.draw_glyph(ctx, UiGlyph::MenuCheck, ck, label_color);
                        }
                        let lr = Rect::new(text_x, row.y + (row.h - 18.0) * 0.5, text_w, 18.0);
                        fonts.draw_text(ctx, item.label(), &fonts.menu_fmt, lr, label_color);

                        let sc = item.shortcut();
                        if !sc.is_empty() {
                            let sr = Rect::new(text_x, row.y + (row.h - 16.0) * 0.5, text_w, 16.0);
                            fonts.draw_text(ctx, sc, fonts.shortcut_fmt(), sr, sec_color);
                        } else if matches!(item, MenuItem::Sub(..)) {
                            let cy = row.y + (row.h - 16.0) * 0.5;
                            let cr = Rect::new(right_edge - CHEVRON_W, cy, CHEVRON_W, 16.0);
                            fonts.draw_glyph(ctx, UiGlyph::SubmenuChevron, cr, sec_color);
                        }

                        if focus_row == Some(i) && enabled {
                            ctx.draw_focus_ring(pill, 4.0, pal.focus_outer, pal.focus_inner);
                        }
                    });
                }
                PopupKind::Context => {
                    let sep_y = r.y + PANEL_PAD_V + CTX_TOP_H + 1.0;
                    let sep = Rect::new(r.x + 1.0, sep_y, (r.w - 2.0).max(0.0), 1.0);
                    ctx.fill_hairline(sep, pal.menu_sep);

                    self.for_each_item_rect(|i, cell| {
                        let MenuItem::Ctx(cmd, glyph) = self.items[i] else {
                            return;
                        };
                        let enabled = self.is_selectable(i);
                        let is_active = active_row == Some(i) && enabled;
                        if is_active {
                            ctx.fill_rounded_rect(cell, 4.0, pal.subtle_hover);
                        }
                        let (c, sc) = item_colors(pal, enabled, is_active);
                        if i < CTX_TOP_COUNT {
                            fonts.draw_glyph(
                                ctx,
                                glyph,
                                Rect::new(cell.x, cell.y + 8.0, cell.w, 20.0),
                                c,
                            );
                            let lr = Rect::new(cell.x, cell.y + 31.0, cell.w, 16.0);
                            fonts.draw_text(ctx, cmd.label(), fonts.context_label_fmt(), lr, c);
                        } else {
                            let ir =
                                Rect::new(cell.x + 11.0, cell.y + (cell.h - 20.0) * 0.5, 20.0, 20.0);
                            let lr = Rect::new(
                                cell.x + 42.0,
                                cell.y + (cell.h - 18.0) * 0.5,
                                160.0,
                                18.0,
                            );
                            let sw = (cell.w - 53.0).max(0.0);
                            let sr =
                                Rect::new(cell.x + 42.0, cell.y + (cell.h - 16.0) * 0.5, sw, 16.0);
                            fonts.draw_glyph(ctx, glyph, ir, c);
                            fonts.draw_text(ctx, cmd.label(), &fonts.menu_fmt, lr, c);
                            fonts.draw_text(ctx, cmd.shortcut(), fonts.shortcut_fmt(), sr, sc);
                        }
                        if focus_row == Some(i) && enabled {
                            ctx.draw_focus_ring(cell, 4.0, pal.focus_outer, pal.focus_inner);
                        }
                    });
                }
            }
        });
    }
}

struct ClosingPanel {
    popup: Popup,
    start: Instant,
    from_opacity: f32,
}

impl ClosingPanel {
    fn opacity(&self, now: Instant) -> f32 {
        self.from_opacity * (1.0 - AnimProgress::new(self.start, MENU_FADE_MS).linear(now))
    }

    fn is_done(&self, now: Instant, rm: bool) -> bool {
        rm || AnimProgress::new(self.start, MENU_FADE_MS).done(now)
    }
}

#[derive(Clone, Copy)]
struct PopupPaint {
    active_row: Option<usize>,
    focus_row: Option<usize>,
    shadow: ShadowElevation,
    h_frac: f32,
    opacity: f32,
}

#[derive(Clone, Copy)]
enum BarOpen {
    Click,
    Hover,
    Key(bool),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubmenuTimer {
    Open(usize),
    Close,
}

#[derive(Clone, Copy)]
enum FlyoutKind {
    Context,
    FindOptions { anchor: Rect },
}

struct BarPopup {
    trigger: usize,
    keytips: bool,
    focus_ring: bool,
    root: Box<Popup>,
    sub: Option<(usize, Box<Popup>)>,
    submenu_timer: Option<(SubmenuTimer, Instant)>,
}

enum MenuState {
    Closed,
    BarFocus {
        trigger: usize,
        keytips: bool,
        focus_ring: bool,
    },
    BarOpen(BarPopup),
    Flyout {
        kind: FlyoutKind,
        root: Box<Popup>,
        focus_ring: bool,
    },
}

pub(crate) struct MenuManager {
    state: MenuState,
    closing_root: Option<ClosingPanel>,
    closing_sub: Option<ClosingPanel>,
    alt_tap_armed: bool,
}

impl Default for MenuManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MenuManager {
    pub(crate) fn new() -> Self {
        Self {
            state: MenuState::Closed,
            closing_root: None,
            closing_sub: None,
            alt_tap_armed: false,
        }
    }

    pub(crate) fn hits_bar_trigger(ui: UiCtx<'_>, x: f32, y: f32) -> bool {
        hit_bar_trigger(ui, x, y).is_some()
    }

    fn submenu_deadline(&self) -> Option<Instant> {
        match &self.state {
            MenuState::BarOpen(bar) => bar.submenu_timer.map(|(_, until)| until),
            _ => None,
        }
    }

    pub(crate) fn wake_demand(&self) -> WakeDemand {
        WakeDemand {
            frame: self.is_animating(),
            deadline: self.submenu_deadline(),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        !matches!(self.state, MenuState::Closed)
    }

    pub(crate) fn is_bar_active(&self) -> bool {
        matches!(self.state, MenuState::BarFocus { .. } | MenuState::BarOpen(_))
    }

    pub(crate) fn has_open_popup(&self) -> bool {
        matches!(self.state, MenuState::BarOpen(_) | MenuState::Flyout { .. })
    }

    pub(crate) fn has_visible_popup(&self) -> bool {
        self.has_open_popup() || self.closing_root.is_some() || self.closing_sub.is_some()
    }

    pub(crate) fn is_find_options_open(&self) -> bool {
        matches!(
            self.state,
            MenuState::Flyout {
                kind: FlyoutKind::FindOptions { .. },
                ..
            }
        )
    }

    pub(crate) fn open_bar_trigger(&self) -> Option<usize> {
        match &self.state {
            MenuState::BarOpen(bar) => Some(bar.trigger),
            _ => None,
        }
    }

    pub(crate) fn focused_bar_trigger(&self) -> Option<(usize, bool)> {
        match self.state {
            MenuState::BarFocus {
                trigger,
                focus_ring,
                ..
            } => Some((trigger, focus_ring)),
            _ => None,
        }
    }

    fn is_animating(&self) -> bool {
        if self.closing_root.is_some() || self.closing_sub.is_some() {
            return true;
        }
        match &self.state {
            MenuState::Closed | MenuState::BarFocus { .. } => false,
            MenuState::BarOpen(bar) => {
                !bar.root.anim.done || bar.sub.as_ref().is_some_and(|(_, s)| !s.anim.done)
            }
            MenuState::Flyout { root, .. } => !root.anim.done,
        }
    }

    pub(crate) fn cancel_alt_tap(&mut self) {
        self.alt_tap_armed = false;
    }

    pub(crate) fn cancel_submenu_timer(&mut self) {
        if let MenuState::BarOpen(bar) = &mut self.state {
            bar.submenu_timer = None;
        }
    }

    fn open_bar(
        &mut self,
        trigger: usize,
        kind: BarOpen,
        state: CmdState,
        ui: UiCtx<'_>,
    ) -> MenuOutcome {
        self.alt_tap_armed = false;
        self.closing_sub = None;
        let prev_kt = matches!(&self.state, MenuState::BarOpen(bar) if bar.keytips);
        let (keytips, focus_ring, capture) = match kind {
            BarOpen::Click => (false, false, MenuCapture::Start),
            BarOpen::Hover => (prev_kt, false, MenuCapture::None),
            BarOpen::Key(kt) => (kt, true, MenuCapture::Release),
        };
        let items = BAR_MENUS[trigger].items;
        let triggers = menu_trigger_rects(ui.fonts, ui.scale);
        let rect = compute_bar_panel_rect(triggers[trigger], items, ui);
        let anim = PanelAnim::opening(ui.reduce_motion, 0.5, false, ui.now);
        let mut root = Popup::list(items, state, rect, anim);
        if matches!(kind, BarOpen::Key(_)) {
            root.selected = root.first_selectable();
        }
        self.state = MenuState::BarOpen(BarPopup {
            trigger,
            keytips,
            focus_ring,
            root: Box::new(root),
            sub: None,
            submenu_timer: None,
        });
        MenuOutcome {
            changed: true,
            capture,
            ..Default::default()
        }
    }

    pub(crate) fn open_context_menu(
        &mut self,
        anchor: (f32, f32),
        state: CmdState,
        show_focus_ring: bool,
        ui: UiCtx<'_>,
    ) -> MenuOutcome {
        self.alt_tap_armed = false;
        self.closing_sub = None;
        let rect = compute_context_rect(anchor, ui.vp_w, ui.vp_h);
        let anim = PanelAnim::opening(ui.reduce_motion, 0.5, true, ui.now);
        self.state = MenuState::Flyout {
            kind: FlyoutKind::Context,
            root: Box::new(Popup::context(state, rect, anim)),
            focus_ring: show_focus_ring,
        };
        MenuOutcome::changed()
    }

    pub(crate) fn open_find_options(
        &mut self,
        anchor: Rect,
        state: CmdState,
        ui: UiCtx<'_>,
    ) -> MenuOutcome {
        self.alt_tap_armed = false;
        self.closing_sub = None;
        let rect = compute_find_options_rect(anchor, FIND_OPTS_ITEMS, ui);
        let anim = PanelAnim::opening(ui.reduce_motion, 0.5, false, ui.now);
        self.state = MenuState::Flyout {
            kind: FlyoutKind::FindOptions { anchor },
            root: Box::new(Popup::list(FIND_OPTS_ITEMS, state, rect, anim)),
            focus_ring: false,
        };
        MenuOutcome::changed()
    }

    fn fade_bar_panels(
        &mut self,
        root: Popup,
        sub: Option<(usize, Box<Popup>)>,
        now: Instant,
        rm: bool,
    ) {
        close_popup(&mut self.closing_root, root, now, rm);
        if let Some((_, s)) = sub {
            close_popup(&mut self.closing_sub, *s, now, rm);
        } else if rm {
            self.closing_sub = None;
        }
    }

    fn open_bar_submenu(&mut self, row: usize, focus_first: bool, ui: UiCtx<'_>) -> bool {
        let MenuState::BarOpen(bar) = &mut self.state else {
            return false;
        };
        let Some(opened) = bar.root.open_sub(row, focus_first, ui) else {
            return false;
        };
        self.closing_sub = None;
        bar.sub = Some((row, Box::new(opened)));
        bar.submenu_timer = None;
        true
    }

    pub(crate) fn dismiss(&mut self, now: Instant, reduce_motion: bool) -> MenuOutcome {
        self.alt_tap_armed = false;
        let rm = reduce_motion;
        match std::mem::replace(&mut self.state, MenuState::Closed) {
            MenuState::Closed => return MenuOutcome::default(),
            MenuState::BarFocus { .. } => {
                if rm {
                    self.closing_root = None;
                    self.closing_sub = None;
                }
            }
            MenuState::BarOpen(bar) => self.fade_bar_panels(*bar.root, bar.sub, now, rm),
            MenuState::Flyout { root, .. } => {
                close_popup(&mut self.closing_root, *root, now, rm);
                self.closing_sub = None;
            }
        }
        MenuOutcome {
            changed: true,
            capture: MenuCapture::Release,
            ..Default::default()
        }
    }

    fn dismiss_cmd(&mut self, cmd: Option<Command>, now: Instant, rm: bool) -> MenuOutcome {
        let mut out = self.dismiss(now, rm);
        out.command = cmd;
        out
    }

    fn dismiss_pass_through(&mut self, now: Instant, rm: bool) -> MenuOutcome {
        let mut out = self.dismiss(now, rm);
        out.pass_through = true;
        out
    }

    fn collapse_bar_open(&mut self, focus_ring: bool, now: Instant, rm: bool) -> MenuOutcome {
        let MenuState::BarOpen(bar) = std::mem::replace(&mut self.state, MenuState::Closed) else {
            return MenuOutcome::default();
        };
        self.fade_bar_panels(*bar.root, bar.sub, now, rm);
        self.state = MenuState::BarFocus {
            trigger: bar.trigger,
            keytips: bar.keytips,
            focus_ring,
        };
        MenuOutcome {
            changed: true,
            capture: MenuCapture::Release,
            ..Default::default()
        }
    }

    pub(crate) fn dismiss_immediate(&mut self) -> bool {
        self.alt_tap_armed = false;
        let was = !matches!(self.state, MenuState::Closed)
            || self.closing_root.is_some()
            || self.closing_sub.is_some();
        self.state = MenuState::Closed;
        self.closing_root = None;
        self.closing_sub = None;
        was
    }

    pub(crate) fn on_alt_down(
        &mut self,
        is_repeat: bool,
        now: Instant,
        reduce_motion: bool,
    ) -> MenuOutcome {
        if is_repeat {
            return MenuOutcome::default();
        }
        if matches!(self.state, MenuState::Flyout { .. }) {
            return self.dismiss(now, reduce_motion);
        }
        self.alt_tap_armed = true;
        MenuOutcome::default()
    }

    fn toggle_bar_focus(&mut self, toggle_open_keytips: bool) -> MenuOutcome {
        match &mut self.state {
            MenuState::Closed => {
                self.state = MenuState::BarFocus {
                    trigger: 0,
                    keytips: true,
                    focus_ring: true,
                };
                MenuOutcome::changed()
            }
            MenuState::BarFocus { keytips, .. } => {
                if *keytips {
                    self.state = MenuState::Closed;
                    MenuOutcome::changed()
                } else {
                    *keytips = true;
                    MenuOutcome::changed()
                }
            }
            MenuState::BarOpen(bar) if toggle_open_keytips => {
                bar.keytips = !bar.keytips;
                MenuOutcome::changed()
            }
            _ => MenuOutcome::default(),
        }
    }

    pub(crate) fn on_alt_up(&mut self) -> MenuOutcome {
        if !self.alt_tap_armed {
            return MenuOutcome::default();
        }
        self.alt_tap_armed = false;
        self.toggle_bar_focus(true)
    }

    pub(crate) fn on_f10_down(&mut self, is_repeat: bool) -> MenuOutcome {
        if is_repeat {
            return MenuOutcome::default();
        }
        self.alt_tap_armed = false;
        self.toggle_bar_focus(false)
    }

    pub(crate) fn handle_keydown(
        &mut self,
        key: Key,
        m: Modifiers,
        state: CmdState,
        ui: UiCtx<'_>,
    ) -> MenuOutcome {
        self.alt_tap_armed = false;
        let rm = ui.reduce_motion;
        let is_ctrl = m.ctrl;
        let no_other_mods = !m.ctrl && !m.win && !m.alt_gr && !m.shift;
        let alt_letter = (no_other_mods && m.alt)
            .then_some(key)
            .and_then(|k| match k {
                Key::Letter(ch) => Some(ch),
                _ => None,
            });
        let plain_key = (no_other_mods && !m.alt).then_some(key);

        if let Some(ch) = alt_letter
            && !matches!(self.state, MenuState::BarOpen(_))
            && let Some(t) = bar_trigger_from_letter(ch)
        {
            return self.open_bar(t, BarOpen::Key(true), state, ui);
        }

        match &mut self.state {
            MenuState::Closed => MenuOutcome::default(),

            MenuState::BarFocus {
                trigger,
                keytips,
                focus_ring,
            } => {
                if is_ctrl && !*keytips {
                    self.state = MenuState::Closed;
                    return MenuOutcome {
                        changed: true,
                        pass_through: true,
                        ..Default::default()
                    };
                }
                match plain_key {
                    Some(Key::Escape) => {
                        self.state = MenuState::Closed;
                        MenuOutcome::changed()
                    }
                    Some(
                        k @ (Key::Left
                        | Key::Right
                        | Key::Home
                        | Key::End
                        | Key::Tab
                        | Key::Up),
                    ) => {
                        let n = BAR_MENUS.len();
                        *trigger = match k {
                            Key::Left => (*trigger + n - 1) % n,
                            Key::Right => (*trigger + 1) % n,
                            Key::Home => 0,
                            Key::End => n - 1,
                            _ => *trigger,
                        };
                        *keytips = false;
                        *focus_ring = true;
                        MenuOutcome::changed()
                    }
                    Some(Key::Down | Key::Enter | Key::Space) => {
                        let t = *trigger;
                        self.open_bar(t, BarOpen::Key(false), state, ui)
                    }
                    Some(Key::Letter(ch)) if *keytips => {
                        if let Some(t) = bar_trigger_from_letter(ch) {
                            self.open_bar(t, BarOpen::Key(true), state, ui)
                        } else {
                            MenuOutcome::default()
                        }
                    }
                    _ => MenuOutcome::default(),
                }
            }

            MenuState::BarOpen(_) => self.handle_bar_open_keydown(alt_letter, plain_key, state, ui),

            MenuState::Flyout {
                kind,
                root,
                focus_ring,
            } => {
                let is_ctx = matches!(kind, FlyoutKind::Context);
                match plain_key {
                    Some(Key::Escape) => self.dismiss(ui.now, rm),
                    Some(k @ (Key::Up | Key::Down | Key::Home | Key::End)) => {
                        *focus_ring = true;
                        root.nav_key(k);
                        MenuOutcome::changed()
                    }
                    Some(k @ (Key::Left | Key::Right)) if is_ctx => {
                        *focus_ring = true;
                        root.nav_key(k);
                        MenuOutcome::changed()
                    }
                    Some(Key::Enter | Key::Space) => {
                        let cmd = root.selected.and_then(|i| root.command_at(i));
                        self.dismiss_cmd(cmd, ui.now, rm)
                    }
                    _ => MenuOutcome::default(),
                }
            }
        }
    }

    fn handle_bar_open_keydown(
        &mut self,
        alt_letter: Option<char>,
        plain_key: Option<Key>,
        state: CmdState,
        ui: UiCtx<'_>,
    ) -> MenuOutcome {
        let rm = ui.reduce_motion;
        let MenuState::BarOpen(bar) = &mut self.state else {
            return MenuOutcome::default();
        };

        // Bare or Alt-modified letters check open submenu first, then fall back to root.
        let letter = alt_letter.or(match plain_key {
            Some(Key::Letter(ch)) => Some(ch),
            _ => None,
        });
        if let Some(ch) = letter {
            if let Some((_, s)) = bar.sub.as_ref()
                && let Some(idx) = s.find_mnemonic(ch)
                && let Some(cmd) = s.command_at(idx)
            {
                return self.dismiss_cmd(Some(cmd), ui.now, rm);
            }
            if let Some(idx) = bar.root.find_mnemonic(ch) {
                if let Some(cmd) = bar.root.command_at(idx) {
                    return self.dismiss_cmd(Some(cmd), ui.now, rm);
                }
                if bar.root.sub_items_at(idx).is_some() {
                    bar.root.selected = Some(idx);
                    bar.focus_ring = true;
                    if let Some((pr, s)) = bar.sub.as_mut()
                        && *pr == idx
                    {
                        s.selected = s.selected.or_else(|| s.first_selectable());
                        bar.submenu_timer = None;
                    } else {
                        self.open_bar_submenu(idx, true, ui);
                    }
                    return MenuOutcome::changed();
                }
            }
            if alt_letter.is_some()
                && let Some(t) = bar_trigger_from_letter(ch)
            {
                return self.open_bar(t, BarOpen::Key(true), state, ui);
            }
            return MenuOutcome::default();
        }

        match plain_key {
            Some(k @ (Key::Escape | Key::Left)) => {
                if let Some((parent_row, s)) = bar.sub.take() {
                    close_popup(&mut self.closing_sub, *s, ui.now, rm);
                    if k == Key::Left {
                        bar.keytips = false;
                    }
                    bar.root.selected = Some(parent_row);
                    bar.focus_ring = true;
                    bar.submenu_timer = None;
                    return MenuOutcome::changed();
                }
                if k == Key::Escape {
                    self.collapse_bar_open(true, ui.now, rm)
                } else {
                    let prev_t = (bar.trigger + BAR_MENUS.len() - 1) % BAR_MENUS.len();
                    self.open_bar(prev_t, BarOpen::Key(false), state, ui)
                }
            }
            Some(k @ (Key::Up | Key::Down | Key::Home | Key::End)) => {
                bar.keytips = false;
                bar.focus_ring = true;
                if submenu_owns_keys(&bar.root, bar.sub.as_ref(), bar.submenu_timer)
                    && let Some((_, s)) = bar.sub.as_mut()
                {
                    s.nav_key(k);
                } else {
                    if let Some((_, s)) = bar.sub.take() {
                        close_popup(&mut self.closing_sub, *s, ui.now, rm);
                    }
                    bar.root.nav_key(k);
                }
                bar.submenu_timer = None;
                MenuOutcome::changed()
            }
            Some(Key::Right) => {
                let next_t = (bar.trigger + 1) % BAR_MENUS.len();
                if bar.sub.is_none()
                    && let Some(idx) = bar.root.selected
                    && bar.root.sub_items_at(idx).is_some()
                {
                    bar.keytips = false;
                    bar.focus_ring = true;
                    self.open_bar_submenu(idx, true, ui);
                    return MenuOutcome::changed();
                }
                self.open_bar(next_t, BarOpen::Key(false), state, ui)
            }
            Some(Key::Enter | Key::Space) => {
                if submenu_owns_keys(&bar.root, bar.sub.as_ref(), bar.submenu_timer)
                    && let Some((_, s)) = bar.sub.as_ref()
                {
                    let cmd = s.selected.and_then(|i| s.command_at(i));
                    return if cmd.is_some() {
                        self.dismiss_cmd(cmd, ui.now, rm)
                    } else {
                        MenuOutcome::default()
                    };
                }
                let Some(idx) = bar.root.selected else {
                    return MenuOutcome::default();
                };
                if let Some(cmd) = bar.root.command_at(idx) {
                    return self.dismiss_cmd(Some(cmd), ui.now, rm);
                }
                if bar.root.sub_items_at(idx).is_some() {
                    bar.keytips = false;
                    bar.focus_ring = true;
                    self.open_bar_submenu(idx, true, ui);
                    return MenuOutcome::changed();
                }
                MenuOutcome::default()
            }
            _ => MenuOutcome::default(),
        }
    }

    pub(crate) fn handle_mouse_move(
        &mut self,
        pt: (f32, f32),
        state: CmdState,
        menu_show_delay_ms: u32,
        ui: UiCtx<'_>,
    ) -> MenuOutcome {
        let (x, y) = pt;
        let rm = ui.reduce_motion;
        match &mut self.state {
            MenuState::Closed | MenuState::BarFocus { .. } => MenuOutcome::default(),

            MenuState::BarOpen(bar) => {
                if let Some(i) = hit_bar_trigger(ui, x, y) {
                    if i != bar.trigger {
                        return self.open_bar(i, BarOpen::Hover, state, ui);
                    }
                    let mut changed = false;
                    if let Some((_, s)) = bar.sub.take() {
                        close_popup(&mut self.closing_sub, *s, ui.now, rm);
                        changed = true;
                    }
                    bar.submenu_timer = None;
                    return MenuOutcome::if_changed(changed);
                }

                // Hit-test open submenu before root so the 4 DIP overlap belongs to submenu.
                if let Some((parent_row, s)) = bar.sub.as_mut()
                    && s.rect.contains(x, y)
                {
                    let ring_changed = std::mem::replace(&mut bar.focus_ring, false);
                    let hit = s.hit_test(x, y);
                    let changed =
                        ring_changed || s.selected != hit || bar.root.selected != Some(*parent_row);
                    s.selected = hit;
                    bar.root.selected = Some(*parent_row);
                    bar.submenu_timer = None;
                    return MenuOutcome::if_changed(changed);
                }

                if bar.root.rect.contains(x, y) {
                    let ring_changed = std::mem::replace(&mut bar.focus_ring, false);
                    let hit = bar.root.hit_test(x, y);
                    let changed = ring_changed || bar.root.selected != hit;
                    bar.root.selected = hit;

                    let cur_timer = bar.submenu_timer.map(|(k, _)| k);
                    if let Some(row_idx) = hit
                        && bar.root.sub_items_at(row_idx).is_some()
                    {
                        if bar.sub.as_ref().is_none_or(|(pr, _)| *pr != row_idx) {
                            if cur_timer != Some(SubmenuTimer::Open(row_idx)) {
                                bar.submenu_timer = Some((
                                    SubmenuTimer::Open(row_idx),
                                    ui.now + Duration::from_millis(u64::from(menu_show_delay_ms)),
                                ));
                            }
                        } else {
                            bar.submenu_timer = None;
                        }
                    } else if bar.sub.is_some() {
                        // Arm close delay only once so crossing rows does not reset the countdown.
                        if cur_timer != Some(SubmenuTimer::Close) {
                            bar.submenu_timer = Some((
                                SubmenuTimer::Close,
                                ui.now + Duration::from_millis(u64::from(menu_show_delay_ms)),
                            ));
                        }
                    } else {
                        bar.submenu_timer = None;
                    }

                    return MenuOutcome::if_changed(changed);
                }

                bar.submenu_timer = None;
                MenuOutcome::default()
            }

            MenuState::Flyout {
                root, focus_ring, ..
            } => {
                let Some(hit) = root.hit_test(x, y) else {
                    return MenuOutcome::default();
                };
                let ring_changed = std::mem::replace(focus_ring, false);
                let changed = ring_changed || root.selected != Some(hit);
                root.selected = Some(hit);
                MenuOutcome::if_changed(changed)
            }
        }
    }

    fn on_submenu_timer(&mut self, ui: UiCtx<'_>) -> bool {
        let timer = match &mut self.state {
            MenuState::BarOpen(bar) if bar.submenu_timer.is_some_and(|(_, u)| ui.now >= u) => {
                bar.submenu_timer.take().map(|(k, _)| k)
            }
            _ => None,
        };
        let Some(timer) = timer else {
            return false;
        };
        match timer {
            SubmenuTimer::Open(row_idx) => {
                if matches!(
                    &self.state,
                    MenuState::BarOpen(BarPopup { sub: Some((pr, _)), .. }) if *pr == row_idx
                ) {
                    return false;
                }
                self.open_bar_submenu(row_idx, false, ui)
            }
            SubmenuTimer::Close => {
                if let MenuState::BarOpen(bar) = &mut self.state
                    && let Some((_, s)) = bar.sub.take()
                {
                    close_popup(&mut self.closing_sub, *s, ui.now, ui.reduce_motion);
                    return true;
                }
                false
            }
        }
    }

    pub(crate) fn handle_lbutton_down(
        &mut self,
        pt: (f32, f32),
        state: CmdState,
        ui: UiCtx<'_>,
    ) -> MenuOutcome {
        let (x, y) = pt;
        let rm = ui.reduce_motion;
        self.alt_tap_armed = false;

        match &mut self.state {
            MenuState::Closed | MenuState::BarFocus { .. } => {
                if let Some(i) = hit_bar_trigger(ui, x, y) {
                    return self.open_bar(i, BarOpen::Click, state, ui);
                }
                if matches!(self.state, MenuState::Closed) {
                    return MenuOutcome::pass_through();
                }
                self.state = MenuState::Closed;
                MenuOutcome {
                    changed: true,
                    pass_through: true,
                    ..Default::default()
                }
            }

            MenuState::BarOpen(bar) => {
                if let Some(i) = hit_bar_trigger(ui, x, y) {
                    return if i == bar.trigger {
                        self.dismiss(ui.now, rm)
                    } else {
                        self.open_bar(i, BarOpen::Click, state, ui)
                    };
                }

                let in_sub = bar.sub.as_ref().is_some_and(|(_, s)| s.rect.contains(x, y));
                if in_sub || bar.root.rect.contains(x, y) {
                    let kt_changed = std::mem::replace(&mut bar.keytips, false);
                    let ring_changed = std::mem::replace(&mut bar.focus_ring, false);
                    return MenuOutcome {
                        changed: kt_changed || ring_changed,
                        capture: MenuCapture::Start,
                        ..Default::default()
                    };
                }

                if bar.keytips {
                    return self.collapse_bar_open(false, ui.now, rm);
                }
                self.dismiss_pass_through(ui.now, rm)
            }

            MenuState::Flyout {
                kind: FlyoutKind::FindOptions { anchor },
                ..
            } if anchor.contains(x, y) => self.dismiss(ui.now, rm),

            MenuState::Flyout {
                root, focus_ring, ..
            } => {
                if root.rect.contains(x, y) {
                    return MenuOutcome {
                        changed: std::mem::replace(focus_ring, false),
                        capture: MenuCapture::Start,
                        ..Default::default()
                    };
                }
                self.dismiss_pass_through(ui.now, rm)
            }
        }
    }

    pub(crate) fn handle_lbutton_up(&mut self, pt: (f32, f32), ui: UiCtx<'_>) -> MenuOutcome {
        let (x, y) = pt;
        let rm = ui.reduce_motion;
        match &mut self.state {
            MenuState::BarOpen(bar) => {
                if hit_bar_trigger(ui, x, y).is_some() {
                    return MenuOutcome::capture(MenuCapture::Release);
                }

                if let Some((_, s)) = bar.sub.as_ref()
                    && s.rect.contains(x, y)
                {
                    if let Some(row) = s.hit_test(x, y)
                        && let Some(cmd) = s.command_at(row)
                    {
                        return self.dismiss_cmd(Some(cmd), ui.now, rm);
                    }
                    return MenuOutcome::capture(MenuCapture::Release);
                }

                if bar.root.rect.contains(x, y) {
                    if let Some(row) = bar.root.hit_test(x, y) {
                        if let Some(cmd) = bar.root.command_at(row) {
                            return self.dismiss_cmd(Some(cmd), ui.now, rm);
                        }
                        if bar.root.sub_items_at(row).is_some() {
                            if bar.sub.as_ref().is_some_and(|(pr, _)| *pr == row) {
                                bar.submenu_timer = None;
                                return MenuOutcome::capture(MenuCapture::Release);
                            }
                            bar.root.selected = Some(row);
                            self.open_bar_submenu(row, false, ui);
                            return MenuOutcome {
                                changed: true,
                                capture: MenuCapture::Release,
                                ..Default::default()
                            };
                        }
                    }
                    return MenuOutcome::capture(MenuCapture::Release);
                }

                self.dismiss(ui.now, rm)
            }

            MenuState::Flyout { root, .. } => {
                let inside = root.rect.contains(x, y);
                let cmd = root.hit_test(x, y).and_then(|i| root.command_at(i));
                if inside && cmd.is_none() {
                    MenuOutcome::capture(MenuCapture::Release)
                } else {
                    self.dismiss_cmd(cmd, ui.now, rm)
                }
            }

            MenuState::Closed | MenuState::BarFocus { .. } => MenuOutcome::default(),
        }
    }

    pub(crate) fn tick(&mut self, ui: UiCtx<'_>) -> bool {
        let now = ui.now;
        let rm = ui.reduce_motion;
        let mut changed = false;
        for slot in [&mut self.closing_root, &mut self.closing_sub] {
            if let Some(c) = slot.as_ref() {
                changed = true;
                if c.is_done(now, rm) {
                    *slot = None;
                }
            }
        }
        match &mut self.state {
            MenuState::BarOpen(bar) => {
                changed |= bar.root.anim.tick(now, rm);
                if let Some((_, s)) = &mut bar.sub {
                    changed |= s.anim.tick(now, rm);
                }
            }
            MenuState::Flyout { root, .. } => {
                changed |= root.anim.tick(now, rm);
            }
            MenuState::Closed | MenuState::BarFocus { .. } => {}
        }
        if self.submenu_deadline().is_some_and(|u| now >= u) {
            changed |= self.on_submenu_timer(ui);
        }
        changed
    }

    pub(crate) fn has_visible_keytips(&self) -> bool {
        match &self.state {
            MenuState::BarFocus { keytips: true, .. } => true,
            MenuState::BarOpen(bar) if bar.keytips && bar.root.anim.done => match bar.sub.as_ref() {
                Some((_, s)) => s.anim.done && s.has_mnemonic(),
                None => bar.root.has_mnemonic(),
            },
            _ => false,
        }
    }

    pub(crate) fn collect_keytips(&self, ui: UiCtx<'_>) -> Vec<KeyTipBadge> {
        let mut badges = Vec::new();
        let badge_w = |ch: char| -> f32 {
            let mut buf = [0u8; 4];
            let s = ch.to_ascii_uppercase().encode_utf8(&mut buf);
            let cw = ui
                .fonts
                .text
                .measure_text_width(s, ui.fonts.keytip_fmt(), ui.scale);
            ceil_dip(cw + 8.0, ui.scale).max(14.0)
        };
        match &self.state {
            MenuState::BarFocus { keytips: true, .. } => {
                let triggers = menu_trigger_rects(ui.fonts, ui.scale);
                for (tr, spec) in triggers.iter().zip(&BAR_MENUS) {
                    let letter = spec.mnemonic.to_ascii_uppercase();
                    let w = badge_w(letter);
                    badges.push(KeyTipBadge {
                        rect_dip: Rect::new(tr.x + (tr.w - w) * 0.5, tr.bottom() + 1.0, w, 24.0),
                        letter,
                    });
                }
            }
            MenuState::BarOpen(bar) if bar.keytips && bar.root.anim.done => match bar.sub.as_ref() {
                Some((_, s)) if s.anim.done => s.collect_keytips(&mut badges, true, &badge_w),
                None => bar.root.collect_keytips(&mut badges, false, &badge_w),
                _ => {}
            },
            _ => {}
        }
        badges
    }

    pub(crate) fn paint(&self, ctx: &PaintCtx<'_>, theme: Theme<'_>, now: Instant) {
        if let Some(ref c) = self.closing_root {
            paint_closing(ctx, theme, c, ShadowElevation::Z32R8, now);
        }

        let root_view = match &self.state {
            MenuState::BarOpen(bar) => Some((&*bar.root, bar.focus_ring, bar.sub.as_ref())),
            MenuState::Flyout {
                root, focus_ring, ..
            } => Some((&**root, *focus_ring, None)),
            MenuState::Closed | MenuState::BarFocus { .. } => None,
        };
        if let Some((root, focus_ring, sub)) = root_view {
            let (h_frac, op) = root.anim.progress(now);
            let active = sub.map(|(pr, _)| *pr).or(root.selected);
            let focus = root.focus(focus_ring && sub.is_none());
            root.paint(
                ctx,
                theme,
                PopupPaint {
                    active_row: active,
                    focus_row: focus,
                    shadow: ShadowElevation::Z32R8,
                    h_frac,
                    opacity: op,
                },
            );
        }

        if let Some(ref c) = self.closing_sub {
            paint_closing(ctx, theme, c, ShadowElevation::Z40R8, now);
        }

        if let MenuState::BarOpen(BarPopup {
            sub: Some((_, s)),
            focus_ring,
            ..
        }) = &self.state
        {
            let (sh, sop) = s.anim.progress(now);
            s.paint(
                ctx,
                theme,
                PopupPaint {
                    active_row: s.selected,
                    focus_row: s.focus(*focus_ring),
                    shadow: ShadowElevation::Z40R8,
                    h_frac: sh,
                    opacity: sop,
                },
            );
        }
    }
}

fn submenu_owns_keys(
    root: &Popup,
    sub: Option<&(usize, Box<Popup>)>,
    timer: Option<(SubmenuTimer, Instant)>,
) -> bool {
    sub.is_some_and(|(pr, _)| {
        timer.map(|(k, _)| k) != Some(SubmenuTimer::Close) && root.selected == Some(*pr)
    })
}

fn step_cyclic(
    len: usize,
    cur: Option<usize>,
    dir: i32,
    ok: impl Fn(usize) -> bool,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let Some(start) = cur else {
        return if dir > 0 {
            (0..len).find(|&i| ok(i))
        } else {
            (0..len).rev().find(|&i| ok(i))
        };
    };
    (1..=len)
        .map(|s| {
            if dir > 0 {
                (start + s) % len
            } else {
                (start + len - (s % len)) % len
            }
        })
        .find(|&i| ok(i))
}

fn close_popup(slot: &mut Option<ClosingPanel>, popup: Popup, now: Instant, rm: bool) {
    if rm {
        *slot = None;
        return;
    }
    let (_, op) = popup.anim.progress(now);
    *slot = Some(ClosingPanel {
        popup,
        start: now,
        from_opacity: op,
    });
}

fn paint_closing(
    ctx: &PaintCtx<'_>,
    theme: Theme<'_>,
    c: &ClosingPanel,
    shadow: ShadowElevation,
    now: Instant,
) {
    let op = c.opacity(now);
    if op > 0.001 {
        c.popup.paint(
            ctx,
            theme,
            PopupPaint {
                active_row: None,
                focus_row: None,
                shadow,
                h_frac: 1.0,
                opacity: op,
            },
        );
    }
}

fn item_colors(pal: &Palette, enabled: bool, is_active: bool) -> (Color, Color) {
    if !enabled {
        (pal.text_disabled, pal.text_disabled)
    } else if pal.high_contrast && is_active {
        (pal.on_accent, pal.on_accent)
    } else {
        (pal.text_primary, pal.text_secondary)
    }
}

fn paint_popup_frame(
    ctx: &PaintCtx<'_>,
    pal: &Palette,
    full_rect: Rect,
    frame: PopupPaint,
    translate_unroll: bool,
    draw_body: impl FnOnce(),
) {
    let vis_h = (full_rect.h * frame.h_frac).max(1.0);
    let vis_rect = Rect::new(full_rect.x, full_rect.y, full_rect.w, vis_h);

    ctx.with_opacity(vis_rect.expand(64.0), frame.opacity, || {
        let sw = snap_stroke(1.0, ctx.scale);
        draw_flyout_card(
            ctx,
            vis_rect,
            8.0,
            frame.shadow,
            pal.menu_fill,
            pal.flyout_stroke,
            pal,
        );

        let inner_clip = Rect::new(
            vis_rect.x + sw,
            vis_rect.y + sw,
            (vis_rect.w - sw * 2.0).max(0.0),
            (vis_rect.h - sw * 2.0).max(0.0),
        );
        let shift_y = if translate_unroll {
            vis_h - full_rect.h
        } else {
            0.0
        };
        ctx.with_clip(inner_clip, || {
            ctx.with_translate(0.0, shift_y, draw_body);
        });
    });
}

fn hit_bar_trigger(ui: UiCtx<'_>, x: f32, y: f32) -> Option<usize> {
    if !(ChromeMetrics::MENU_BAR_Y..ChromeMetrics::MENU_BAR_Y + ChromeMetrics::MENU_BAR_H)
        .contains(&y)
    {
        return None;
    }
    menu_trigger_rects(ui.fonts, ui.scale)
        .iter()
        .position(|r| r.contains(x, y))
}

fn bar_trigger_from_letter(ch: char) -> Option<usize> {
    BAR_MENUS.iter().position(|spec| spec.mnemonic == ch)
}

fn measure_list_panel_size(
    items: &[MenuItem],
    min_w: f32,
    text_res: &UiFonts,
    scale: f32,
) -> (f32, f32) {
    let has_check_col = items_has_check_col(items);
    let left_pad = PILL_MARGIN_H + TEXT_INNER_PAD + if has_check_col { CHECK_COL_W } else { 0.0 };
    let right_pad = PILL_MARGIN_H + TEXT_INNER_PAD;
    let mut max_w = min_w;
    let mut total_h = PANEL_PAD_V * 2.0;
    for &item in items {
        total_h += item.row_height();
        if matches!(item, MenuItem::Sep) {
            continue;
        }
        let lw = text_res.text.measure_text_width(item.label(), &text_res.menu_fmt, scale);
        let sc = item.shortcut();
        let trail = if !sc.is_empty() {
            SHORTCUT_GAP
                + text_res
                    .text
                    .measure_text_width(sc, text_res.shortcut_fmt(), scale)
        } else if matches!(item, MenuItem::Sub(..)) {
            SHORTCUT_GAP + CHEVRON_W
        } else {
            0.0
        };
        max_w = max_w.max(left_pad + lw + trail + right_pad);
    }
    (max_w, total_h)
}

fn compute_bar_panel_rect(trigger_rect: Rect, items: &[MenuItem], ui: UiCtx<'_>) -> Rect {
    let (w, h) = measure_list_panel_size(items, MIN_BAR_MENU_W, ui.fonts, ui.scale);
    let w = w.min(ui.vp_w.max(1.0));
    let x = clamp_f32(trigger_rect.x, 0.0, (ui.vp_w - w).max(0.0));
    let y = clamp_f32(trigger_rect.bottom() + 1.0, 0.0, (ui.vp_h - h).max(0.0));
    Rect::new(x, y, w, h)
}

fn compute_submenu_rect(
    root: &Popup,
    parent_row: usize,
    sub_items: &[MenuItem],
    ui: UiCtx<'_>,
) -> Rect {
    let (w, h) = measure_list_panel_size(sub_items, MIN_BAR_MENU_W, ui.fonts, ui.scale);
    let w = w.min(ui.vp_w.max(1.0));
    let row_y = root
        .item_rect(parent_row)
        .map_or(root.rect.y + PANEL_PAD_V, |r| r.y);
    let y = clamp_f32(row_y - PANEL_PAD_V, 0.0, (ui.vp_h - h).max(0.0));
    let right_x = root.rect.right() - 4.0;
    let x = if right_x + w <= ui.vp_w {
        right_x
    } else {
        (root.rect.x - w + 4.0).max(0.0)
    };
    Rect::new(x, y, w, h)
}

fn compute_find_options_rect(anchor_btn: Rect, items: &[MenuItem], ui: UiCtx<'_>) -> Rect {
    let (w, h) = measure_list_panel_size(items, MIN_FIND_OPTS_W, ui.fonts, ui.scale);
    let w = w.min(ui.vp_w.max(1.0));
    let x = clamp_f32(
        anchor_btn.x + (anchor_btn.w - w) * 0.5,
        0.0,
        (ui.vp_w - w).max(0.0),
    );
    let above_y = anchor_btn.y - 3.0 - h;
    let y = if above_y >= ChromeMetrics::EDITOR_TOP {
        above_y
    } else {
        clamp_f32(anchor_btn.bottom() + 3.0, 0.0, (ui.vp_h - h).max(0.0))
    };
    Rect::new(x, y, w, h)
}

fn compute_context_rect(anchor: (f32, f32), vp_w: f32, vp_h: f32) -> Rect {
    let w = CTX_W.min(vp_w.max(1.0));
    let h = CTX_H.min(vp_h.max(1.0));
    let x = if anchor.0 + w <= vp_w {
        anchor.0.max(0.0)
    } else {
        clamp_f32(anchor.0 - w, 0.0, (vp_w - w).max(0.0))
    };
    let y = if anchor.1 + h <= vp_h {
        anchor.1.max(0.0)
    } else {
        clamp_f32(anchor.1 - h, 0.0, (vp_h - h).max(0.0))
    };
    Rect::new(x, y, w, h)
}

fn context_cell_rects(panel: Rect) -> [Rect; 6] {
    let top_bar = Rect::new(
        panel.x + PILL_MARGIN_H,
        panel.y + PANEL_PAD_V + PILL_MARGIN_V,
        (panel.w - PILL_MARGIN_H * 2.0).max(1.0),
        CTX_TOP_H - PILL_MARGIN_V * 2.0,
    );
    let cell_w = top_bar.w / CTX_TOP_COUNT as f32;
    let undo_y = panel.y + PANEL_PAD_V + CTX_TOP_H + ROW_H_SEP;
    let undo = Rect::new(
        panel.x + PILL_MARGIN_H,
        undo_y + PILL_MARGIN_V,
        (panel.w - PILL_MARGIN_H * 2.0).max(1.0),
        CTX_UNDO_H - PILL_MARGIN_V * 2.0,
    );
    [
        Rect::new(top_bar.x, top_bar.y, cell_w, top_bar.h),
        Rect::new(top_bar.x + cell_w, top_bar.y, cell_w, top_bar.h),
        Rect::new(top_bar.x + cell_w * 2.0, top_bar.y, cell_w, top_bar.h),
        Rect::new(top_bar.x + cell_w * 3.0, top_bar.y, cell_w, top_bar.h),
        Rect::new(top_bar.x + cell_w * 4.0, top_bar.y, cell_w, top_bar.h),
        undo,
    ]
}
