use std::cell::RefCell;
use std::time::Instant;

use crate::geom::{Rect, clamp_f32};
use crate::gfx::{PaintCtx, TextLayout};
use crate::ui::editor::Editor;
use crate::ui::fonts::{UiFonts, UiGlyph};
use crate::ui::theme::Theme;
use crate::ui::{
    AnimProgress, ButtonState, ChromeMetrics, ControlId, HitList, ScrollDir, TabId, WakeDemand,
    control_btn_state, draw_subtle_icon_button,
};

const TAB_MIN_W: f32 = 80.0;
const TAB_MAX_W: f32 = 240.0;
const TAB_ARROW_SHOW_ROOM: f32 = 166.0;
const SCROLL_ARROW_W: f32 = 32.0;
const SCROLL_ARROW_H: f32 = 24.0;
const SCROLL_ARROW_Y: f32 = 16.0;
const NEW_TAB_H: f32 = 24.0;
const NEW_TAB_Y: f32 = 16.0;
const TAB_INDICATOR_MIN_W: f32 = 40.0;

const TAB_MOTION_MS: f32 = 200.0;
const TAB_MOTION_DEADBAND: f32 = 0.25;
const TAB_DRAG_THRESHOLD_DIP: f32 = 10.0;
pub(crate) const TAB_SCROLL_STEP_DIP: f32 = 50.0;
pub(crate) const TAB_SCROLL_REPEAT_INITIAL_MS: u32 = 250;
pub(crate) const TAB_SCROLL_REPEAT_MS: u32 = 100;
const TAB_EDGE_SCROLL_BAND_DIP: f32 = 24.0;

const OWN_DROP_TOP_MARGIN: f32 = 15.0;
const OWN_DROP_BOTTOM_MARGIN: f32 = 24.0;
pub(crate) const DOCK_TOP_MARGIN: f32 = 15.0;
pub(crate) const DOCK_BOTTOM_MARGIN: f32 = 15.0;

// Cubic Bezier (1/3, 2/3, 2/3, 1): B_x(u) == u identically, so B_y(t) = 2t - t^2.
fn tab_motion_ease(t: f32) -> f32 {
    let t = clamp_f32(t, 0.0, 1.0);
    clamp_f32(t * (2.0 - t), 0.0, 1.0)
}

fn motion_t(start: Instant, now: Instant) -> f32 {
    AnimProgress::new(start, TAB_MOTION_MS).linear(now)
}

#[derive(Clone, Copy, Debug, Default)]
struct AnimValue {
    from: f32,
    target: f32,
    start: Option<Instant>,
}

impl AnimValue {
    fn settled(v: f32) -> Self {
        Self {
            from: v,
            target: v,
            start: None,
        }
    }

    fn current(&self, now: Instant) -> f32 {
        let Some(start) = self.start else {
            return self.target;
        };
        let t = motion_t(start, now);
        if t >= 1.0 {
            self.target
        } else {
            self.from + (self.target - self.from) * tab_motion_ease(t)
        }
    }

    fn current_rounded(&self, now: Instant) -> f32 {
        self.current(now).round()
    }

    fn is_animating(&self) -> bool {
        self.start.is_some()
    }

    fn set_target(&mut self, next: f32, now: Instant, reduce_motion: bool) {
        if (next - self.target).abs() <= TAB_MOTION_DEADBAND {
            if self.start.is_none() {
                self.snap(next);
            }
            return;
        }
        let cur = self.current(now);
        if reduce_motion || (next - cur).abs() <= TAB_MOTION_DEADBAND {
            self.snap(next);
        } else {
            self.from = cur;
            self.target = next;
            self.start = Some(now);
        }
    }

    fn snap(&mut self, value: f32) {
        self.from = value;
        self.target = value;
        self.start = None;
    }

    fn tick(&mut self, now: Instant, reduce_motion: bool) -> bool {
        let Some(start) = self.start else {
            return false;
        };
        if reduce_motion || motion_t(start, now) >= 1.0 {
            self.from = self.target;
            self.start = None;
        }
        true
    }
}

struct CachedTabLabel {
    is_active: bool,
    title: String,
    max_w_bits: u32,
    layout: TextLayout,
}

struct TabSlot {
    x: AnimValue,
    w: AnimValue,
    label: RefCell<Option<CachedTabLabel>>,
}

impl TabSlot {
    fn settled(x: f32, w: f32) -> Self {
        Self {
            x: AnimValue::settled(x),
            w: AnimValue::settled(w),
            label: RefCell::new(None),
        }
    }
}

pub(crate) struct TabEntry<T> {
    pub id: TabId,
    pub editor: Editor,
    pub doc: T,
    slot: TabSlot,
}

impl<T> TabEntry<T> {
    pub(crate) fn new(id: TabId, editor: Editor, doc: T) -> Self {
        Self {
            id,
            editor,
            doc,
            slot: TabSlot::settled(0.0, 0.0),
        }
    }
}

#[derive(Clone, Debug)]
struct ClosingGhost {
    title: String,
    was_active: bool,
    from_x: f32,
    to_x: f32,
    from_w: f32,
    start: Instant,
}

impl ClosingGhost {
    fn current_bounds(&self, now: Instant) -> Option<(f32, f32)> {
        let p = tab_motion_ease(motion_t(self.start, now));
        let gx = (self.from_x + (self.to_x - self.from_x) * p).round();
        let gw = (self.from_w * (1.0 - p)).round().max(0.0);
        (gw > 0.5).then_some((gx, gw))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GhostLayout {
    pub rect: Rect,
    pub ghost_idx: usize,
    pub was_active: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DetachedSlot {
    pub x: f32,
    pub w: f32,
}

impl DetachedSlot {
    fn clamp_to_room(self, room: f32) -> Self {
        let w = self.w.min(room).max(0.0).round();
        let x = clamp_f32(self.x, 0.0, (room - w).max(0.0)).round();
        Self { x, w }
    }
}

#[derive(Clone, Copy, Debug)]
enum TabDragState {
    Armed {
        tab_id: TabId,
        origin_idx: usize,
        start_x: f32,
        start_y: f32,
        grab_ratio: f32,
        grab_y: f32,
    },
    InStrip {
        tab_id: TabId,
        grab_ratio: f32,
        grab_y: f32,
        drag_x: f32,
        last_client_x: f32,
        last_edge_scroll: Option<Instant>,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum TabDragOutcome {
    None,
    Moved,
    StartLoneTearOff {
        tab_id: TabId,
        origin_idx: usize,
        grab_ratio: f32,
        grab_y: f32,
    },
    LeaveStrip {
        tab_id: TabId,
        grab_ratio: f32,
        grab_y: f32,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TabDragStep {
    pub entered_origin_idx: Option<usize>,
    pub outcome: TabDragOutcome,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TabSlotLayout {
    pub tab_id: TabId,
    pub index: usize,
    pub rect: Rect,
    pub close_rect: Option<Rect>,
    pub is_active: bool,
    pub is_lifted: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TabStripLayout {
    pub list_rect: Rect,
    pub back_arrow: Option<Rect>,
    pub back_enabled: bool,
    pub fwd_arrow: Option<Rect>,
    pub fwd_enabled: bool,
    pub new_tab_rect: Rect,
    pub tab_w: f32,
    pub tabs: Vec<TabSlotLayout>,
    pub(crate) ghosts: Vec<GhostLayout>,
    pub lifted_occluder: Option<Rect>,
    pub own_drop_zone: Rect,
}

#[derive(Clone, Copy)]
pub(crate) struct TabStripPaint<'a> {
    pub hovered: Option<ControlId>,
    pub pressed: Option<ControlId>,
    pub theme: Theme<'a>,
}

impl TabStripLayout {
    pub(crate) fn tab_by_index(&self, idx: usize) -> Option<&TabSlotLayout> {
        self.tabs.get(idx)
    }

    pub(crate) fn is_in_own_drop_zone(&self, x: f32, y: f32) -> bool {
        x >= self.own_drop_zone.x
            && x <= self.own_drop_zone.right()
            && y >= self.own_drop_zone.y
            && y <= self.own_drop_zone.bottom()
    }

    pub(crate) fn is_in_strip_area(&self, x: f32, y: f32) -> bool {
        let strip_right = self.new_tab_rect.right();
        (ChromeMetrics::TAB_TOP..=ChromeMetrics::TITLE_BAR_H).contains(&y)
            && (5.0..=strip_right).contains(&x)
    }

    pub(crate) fn contains_interactive(&self, x: f32, y: f32) -> bool {
        let in_back = self.back_arrow.is_some_and(|r| r.contains(x, y));
        let in_fwd = self.fwd_arrow.is_some_and(|r| r.contains(x, y));
        let in_plus = self.new_tab_rect.contains(x, y);
        let in_tab = self.list_rect.contains(x, y)
            && self
                .tabs
                .iter()
                .any(|s| s.rect.w > 0.0 && s.rect.contains(x, y));
        in_back || in_fwd || in_plus || in_tab
    }

    fn top_tab_index(&self) -> Option<usize> {
        self.tabs
            .iter()
            .position(|s| s.is_lifted)
            .or_else(|| self.tabs.iter().position(|s| s.is_active))
    }
}

#[derive(Clone, Copy, Debug)]
struct StripMetrics {
    room: f32,
    list_x: f32,
    list_w: f32,
    overflowing: bool,
    show_arrows: bool,
    tab_w: f32,
    max_scroll: f32,
}

fn compute_strip_metrics(
    w_dip: f32,
    count: usize,
    frozen_width: Option<f32>,
    frozen_arrows: bool,
) -> StripMetrics {
    let room = (w_dip - ChromeMetrics::MIN_TITLE_BAR_W).max(0.0);
    let overflowing = count > 1 && room < count as f32 * TAB_MIN_W;
    let show_arrows = (overflowing || frozen_arrows) && room >= TAB_ARROW_SHOW_ROOM;
    let list_x = if show_arrows {
        52.0
    } else {
        ChromeMetrics::STRIP_LEFT_INSET
    };
    let list_w = if show_arrows {
        (room - 86.0).max(0.0)
    } else {
        room
    };

    let raw_w = if count == 0 {
        0.0
    } else if count == 1 {
        room.min(TAB_MAX_W)
    } else if overflowing {
        if room < TAB_ARROW_SHOW_ROOM {
            room.min(TAB_MAX_W)
        } else {
            TAB_MIN_W
        }
    } else {
        (room / count as f32).min(TAB_MAX_W)
    };

    let tab_w = if let Some(fw) = frozen_width {
        if show_arrows {
            fw.min(TAB_MIN_W)
        } else {
            fw.min(raw_w)
        }
    } else {
        raw_w
    };

    let total_w = (count as f32 * tab_w).round();
    let max_scroll = if overflowing || show_arrows {
        (total_w - list_w).max(0.0)
    } else {
        0.0
    };

    StripMetrics {
        room,
        list_x,
        list_w,
        overflowing,
        show_arrows,
        tab_w,
        max_scroll,
    }
}

fn slot_bounds(index: usize, tab_w: f32) -> (f32, f32) {
    let x0 = (index as f32 * tab_w).round();
    let x1 = ((index + 1) as f32 * tab_w).round();
    (x0, (x1 - x0).max(0.0))
}

pub(crate) fn compute_dock_insert_index(
    dst_w_dip: f32,
    dst_count: usize,
    dst_scroll_x: f32,
    client_x: f32,
) -> usize {
    let next_count = dst_count + 1;
    let m = compute_strip_metrics(dst_w_dip, next_count, None, false);
    if m.tab_w <= 0.5 {
        return dst_count;
    }
    let rel = client_x - m.list_x + dst_scroll_x;
    let raw = (rel / m.tab_w + 0.5).floor();
    if raw <= 0.0 {
        0
    } else {
        (raw as usize).min(dst_count)
    }
}

pub(crate) fn compute_single_tab_width(w_dip: f32) -> f32 {
    let room = (w_dip - ChromeMetrics::MIN_TITLE_BAR_W).max(0.0);
    room.min(TAB_MAX_W)
}

fn clamp_drag_x(m: StripMetrics, count: usize, client_x: f32, scroll: f32, grab_ratio: f32) -> f32 {
    let max_drag_x = if m.overflowing {
        (count.saturating_sub(1) as f32 * m.tab_w).max(0.0)
    } else {
        (m.room - m.tab_w).max(0.0)
    };
    clamp_f32(
        client_x - m.list_x + scroll - grab_ratio * m.tab_w,
        0.0,
        max_drag_x,
    )
}

pub(crate) struct TabInsertOpts {
    pub idx: usize,
    pub activate: bool,
    pub animate: bool,
    pub word_wrap: bool,
    pub w_dip: f32,
    pub editor_area: Rect,
    pub now: Instant,
    pub reduce_motion: bool,
}

pub(crate) struct TabRemoveOpts {
    pub idx: usize,
    pub word_wrap: bool,
    pub w_dip: f32,
    pub editor_area: Rect,
    pub now: Instant,
    pub reduce_motion: bool,
    pub spawn_ghost: bool,
    pub pointer_in_freeze_zone: bool,
}

pub(crate) struct DockDragOpts<O> {
    pub tab_id: TabId,
    pub origin: O,
    pub grab: (f32, f32),
    pub client_x: f32,
    pub w_dip: f32,
    pub now: Instant,
    pub reduce_motion: bool,
}

pub(crate) struct TabDeck<T, O> {
    entries: Vec<TabEntry<T>>,
    active: usize,
    ghosts: Vec<ClosingGhost>,
    scroll_x: AnimValue,
    extent: Option<AnimValue>,
    frozen_width: Option<f32>,
    frozen_arrows: bool,
    detached_slot: Option<DetachedSlot>,
    drag: Option<TabDragState>,
    drag_origin: Option<O>,
    settling_tab_id: Option<TabId>,
    cached_layout: TabStripLayout,
}

impl<T, O> TabDeck<T, O> {
    pub(crate) fn with_single_tab(
        mut entry: TabEntry<T>,
        detached_slot: Option<DetachedSlot>,
        w_dip: f32,
    ) -> Self {
        let mut deck = Self {
            entries: Vec::with_capacity(1),
            active: 0,
            ghosts: Vec::new(),
            scroll_x: AnimValue::default(),
            extent: None,
            frozen_width: None,
            frozen_arrows: false,
            detached_slot: None,
            drag: None,
            drag_origin: None,
            settling_tab_id: None,
            cached_layout: TabStripLayout::default(),
        };
        if let Some(slot) = detached_slot {
            let room = (w_dip - ChromeMetrics::MIN_TITLE_BAR_W).max(0.0);
            let slot = slot.clamp_to_room(room);
            deck.detached_slot = Some(slot);
            entry.slot = TabSlot::settled(slot.x, slot.w);
            deck.entries.push(entry);
        } else {
            entry.slot = TabSlot::settled(0.0, 0.0);
            deck.entries.push(entry);
            deck.snap_animations(w_dip);
        }
        deck
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn tabs(&self) -> &[TabEntry<T>] {
        &self.entries
    }

    pub(crate) fn tabs_mut(&mut self) -> &mut [TabEntry<T>] {
        &mut self.entries
    }

    pub(crate) fn tab_by_id(&self, id: TabId) -> Option<&TabEntry<T>> {
        self.entries.iter().find(|t| t.id == id)
    }

    pub(crate) fn tab_by_id_mut(&mut self, id: TabId) -> Option<&mut TabEntry<T>> {
        self.entries.iter_mut().find(|t| t.id == id)
    }

    pub(crate) fn get(&self, idx: usize) -> Option<&TabEntry<T>> {
        self.entries.get(idx)
    }

    pub(crate) fn get_mut(&mut self, idx: usize) -> Option<&mut TabEntry<T>> {
        self.entries.get_mut(idx)
    }

    pub(crate) fn active_index(&self) -> usize {
        self.active
    }

    pub(crate) fn active(&self) -> &TabEntry<T> {
        let idx = self.active.min(self.entries.len().saturating_sub(1));
        &self.entries[idx]
    }

    pub(crate) fn active_mut(&mut self) -> &mut TabEntry<T> {
        let idx = self.active.min(self.entries.len().saturating_sub(1));
        self.active = idx;
        &mut self.entries[idx]
    }

    pub(crate) fn active_editor(&self) -> &Editor {
        &self.active().editor
    }

    pub(crate) fn active_editor_mut(&mut self) -> &mut Editor {
        &mut self.active_mut().editor
    }

    pub(crate) fn index_of(&self, id: TabId) -> Option<usize> {
        self.entries.iter().position(|t| t.id == id)
    }

    pub(crate) fn into_entries(self) -> Vec<TabEntry<T>> {
        self.entries
    }

    pub(crate) fn set_active_index(&mut self, idx: usize, word_wrap: bool, editor_area: Rect) {
        let next = idx.min(self.entries.len() - 1);
        self.active = next;
        self.entries[next]
            .editor
            .sync_for_activation(word_wrap, editor_area);
    }

    pub(crate) fn set_drag_origin(&mut self, origin: O) {
        self.drag_origin = Some(origin);
    }

    pub(crate) fn in_strip_drag(&self) -> Option<(TabId, O, f32, f32)>
    where
        O: Copy,
    {
        debug_assert_eq!(self.is_dragging_in_strip(), self.drag_origin.is_some());
        let TabDragState::InStrip {
            tab_id,
            grab_ratio,
            grab_y,
            ..
        } = self.drag?
        else {
            return None;
        };
        Some((tab_id, self.drag_origin?, grab_ratio, grab_y))
    }

    fn metrics(&self, tab_count: usize, w_dip: f32) -> StripMetrics {
        compute_strip_metrics(w_dip, tab_count, self.frozen_width, self.frozen_arrows)
    }

    pub(crate) fn cached_layout(&self) -> &TabStripLayout {
        &self.cached_layout
    }

    fn with_tab_label_layout<R>(
        &self,
        idx: usize,
        title: &str,
        is_active: bool,
        label_w: f32,
        fonts: &UiFonts,
        f: impl FnOnce(&TextLayout) -> R,
    ) -> Option<R> {
        let slot = &self.entries.get(idx)?.slot;
        let max_w_bits = label_w.to_bits();
        let mut cached_slot = slot.label.borrow_mut();
        let hit = matches!(
            cached_slot.as_ref(),
            Some(c) if c.is_active == is_active && c.title == title
        );
        if !hit {
            let fmt = if is_active {
                &fonts.tab_active_fmt
            } else {
                fonts.tab_inactive_fmt()
            };
            *cached_slot = fonts
                .text
                .create_text_layout(title, fmt, label_w, 16.0)
                .map(|layout| CachedTabLabel {
                    is_active,
                    title: title.to_owned(),
                    max_w_bits,
                    layout,
                });
        } else if let Some(cached) = cached_slot.as_mut()
            && cached.max_w_bits != max_w_bits
            && cached.layout.set_max_width(label_w)
        {
            cached.max_w_bits = max_w_bits;
        }
        cached_slot.as_ref().map(|c| f(&c.layout))
    }

    fn ghost_title(&self, idx: usize) -> &str {
        self.ghosts.get(idx).map_or("", |g| g.title.as_str())
    }

    pub(crate) fn emit_hits(&self, hits: &mut HitList) {
        let strip = &self.cached_layout;
        let any_lifted = self.is_any_lifted();
        let emit_slot = |slot: &TabSlotLayout, hits: &mut HitList| {
            if let Some(tab_r) = slot.rect.intersect(strip.list_rect) {
                hits.push(ControlId::Tab(slot.tab_id), tab_r);
            }
            if !any_lifted
                && let Some(cr) = slot.close_rect
                && let Some(cr_clipped) = cr.intersect(strip.list_rect)
            {
                hits.push(ControlId::TabClose(slot.tab_id), cr_clipped);
            }
        };
        let top_idx = strip.top_tab_index();
        for slot in &strip.tabs {
            if Some(slot.index) != top_idx {
                emit_slot(slot, hits);
            }
        }
        if let Some(ti) = top_idx
            && let Some(slot) = strip.tabs.get(ti)
        {
            emit_slot(slot, hits);
        }

        hits.push(ControlId::NewTab, strip.new_tab_rect);
        if let Some(back) = strip.back_arrow {
            hits.push(ControlId::TabScroll(ScrollDir::Back), back);
        }
        if let Some(fwd) = strip.fwd_arrow {
            hits.push(ControlId::TabScroll(ScrollDir::Forward), fwd);
        }
    }

    pub(crate) fn paint(
        &self,
        ctx: &PaintCtx<'_>,
        p: TabStripPaint<'_>,
        tab_info: impl Fn(&TabEntry<T>) -> (&str, bool),
    ) {
        let theme = p.theme;
        let pal = theme.pal;
        let fonts = theme.fonts;
        let strip = &self.cached_layout;
        let any_lifted = self.is_any_lifted();
        let hovered_tab = p.hovered.and_then(ControlId::tab_id);
        let top_idx = strip.top_tab_index();

        // Back layer inside tab list: closing ghosts, inactive tabs, and dividers (occluded by active/lifted tab).
        with_tab_clip_subtract(ctx, strip.list_rect, strip.lifted_occluder, |sub_clip| {
            for g in &strip.ghosts {
                if g.rect.right() <= sub_clip.x || g.rect.x >= sub_clip.right() {
                    continue;
                }
                if g.was_active {
                    ctx.fill_top_rounded_rect(g.rect, 8.0, pal.layer);
                }
                let left_inset = if g.was_active { 9.0 } else { 8.0 };
                let label_w = (g.rect.w - left_inset - 8.0).max(0.0);
                if label_w > 0.0 {
                    let label_rect = Rect::new(
                        g.rect.x + left_inset,
                        g.rect.y + (g.rect.h - 16.0) * 0.5,
                        label_w,
                        16.0,
                    );
                    let (fmt, color) = if g.was_active {
                        (&fonts.tab_active_fmt, pal.text_primary)
                    } else {
                        (fonts.tab_inactive_fmt(), pal.text_secondary)
                    };
                    fonts.draw_text(ctx, self.ghost_title(g.ghost_idx), fmt, label_rect, color);
                }
            }

            for slot in &strip.tabs {
                let is_top = Some(slot.index) == top_idx;
                if !is_top
                    && slot.rect.w > 0.0
                    && slot.rect.right() > sub_clip.x
                    && slot.rect.x < sub_clip.right()
                {
                    let (title, is_dirty) = tab_info(&self.entries[slot.index]);
                    let is_slot_hovered = !any_lifted && hovered_tab == Some(slot.tab_id);
                    self.draw_tab_slot(ctx, p, slot, is_slot_hovered, title, is_dirty);
                }

                let div_x = slot.rect.right() - 1.0;
                if div_x + 1.0 <= sub_clip.x || div_x >= sub_clip.right() {
                    continue;
                }
                let this_suppress = slot.is_active
                    || slot.is_lifted
                    || (!any_lifted && hovered_tab == Some(slot.tab_id));
                let next_suppress = strip.tabs.get(slot.index + 1).is_some_and(|n| {
                    n.is_active || n.is_lifted || (!any_lifted && hovered_tab == Some(n.tab_id))
                });
                if !this_suppress && !next_suppress && slot.rect.w > 0.0 {
                    ctx.fill_hairline(Rect::new(div_x, slot.rect.y + 8.0, 1.0, 16.0), pal.divider);
                }
            }
        });

        // Top layer inside tab list: active or lifted tab drawn cleanly on top, styled by its own active state.
        if let Some(ti) = top_idx
            && let Some(slot) = strip.tabs.get(ti)
            && slot.rect.w > 0.0
        {
            let (title, is_dirty) = tab_info(&self.entries[slot.index]);
            let is_slot_hovered = !any_lifted && hovered_tab == Some(slot.tab_id);
            ctx.with_clip(strip.list_rect.snap(ctx.scale), || {
                self.draw_tab_slot(ctx, p, slot, is_slot_hovered, title, is_dirty);
            });
        }

        for (rect_opt, part, enabled, glyph) in [
            (
                strip.back_arrow,
                ControlId::TabScroll(ScrollDir::Back),
                strip.back_enabled,
                UiGlyph::ScrollBack,
            ),
            (
                strip.fwd_arrow,
                ControlId::TabScroll(ScrollDir::Forward),
                strip.fwd_enabled,
                UiGlyph::ScrollFwd,
            ),
            (
                Some(strip.new_tab_rect),
                ControlId::NewTab,
                true,
                UiGlyph::NewTab,
            ),
        ] {
            if let Some(rect) = rect_opt {
                let (h, pr) = control_btn_state(p.hovered, p.pressed, part);
                draw_subtle_icon_button(
                    ctx,
                    rect,
                    glyph,
                    theme,
                    pal.text_primary,
                    ButtonState {
                        hovered: h,
                        pressed: pr,
                        enabled,
                    },
                );
            }
        }
    }

    fn draw_tab_slot(
        &self,
        ctx: &PaintCtx<'_>,
        p: TabStripPaint<'_>,
        slot: &TabSlotLayout,
        is_slot_hovered: bool,
        title: &str,
        is_dirty: bool,
    ) {
        let theme = p.theme;
        let pal = theme.pal;
        let (is_hovered, left_inset, color) = if slot.is_active {
            ctx.draw_top_rounded_rect(slot.rect, 8.0, pal.layer, pal.stroke);
            (false, 9.0, pal.text_primary)
        } else {
            if is_slot_hovered {
                ctx.fill_top_rounded_rect(slot.rect, 8.0, pal.layer_hover);
            }
            let color = if pal.high_contrast && is_slot_hovered {
                pal.on_accent
            } else {
                pal.text_secondary
            };
            (is_slot_hovered, 8.0, color)
        };

        let show_close = slot.close_rect.is_some() && (is_slot_hovered || (slot.is_active && !is_dirty));
        let dot_rect = (slot.close_rect.is_some() && !show_close && is_dirty).then(|| {
            let off = if slot.is_active { 1.0 } else { 0.0 };
            Rect::new(slot.rect.right() - 25.0 - off, slot.rect.y + 13.0 - off, 6.0, 6.0)
        });

        let right_inset = if show_close || dot_rect.is_some() {
            44.0
        } else {
            8.0
        };
        let label_w = (slot.rect.w - left_inset - right_inset).max(0.0);
        if label_w > 0.0 {
            let label_rect = Rect::new(
                slot.rect.x + left_inset,
                slot.rect.y + (slot.rect.h - 16.0) * 0.5,
                label_w,
                16.0,
            );
            self.with_tab_label_layout(
                slot.index,
                title,
                slot.is_active,
                label_w,
                theme.fonts,
                |layout| ctx.draw_layout_clipped(layout, label_rect, color),
            );
        }

        if show_close
            && let Some(close_rect) = slot.close_rect
        {
            let (h, pr) =
                control_btn_state(p.hovered, p.pressed, ControlId::TabClose(slot.tab_id));
            let base = if pal.high_contrast && is_hovered {
                pal.on_accent
            } else {
                pal.text_secondary
            };
            draw_subtle_icon_button(
                ctx,
                close_rect,
                UiGlyph::TabClose,
                theme,
                base,
                ButtonState {
                    hovered: h,
                    pressed: pr,
                    enabled: true,
                },
            );
        } else if let Some(dot) = dot_rect {
            ctx.fill_capsule(dot, pal.text_tertiary);
        }
    }

    pub(crate) fn has_drag(&self) -> bool {
        self.drag.is_some()
    }

    pub(crate) fn clear_drag(&mut self) {
        self.drag = None;
        self.drag_origin = None;
    }

    pub(crate) fn is_dragging_in_strip(&self) -> bool {
        matches!(self.drag, Some(TabDragState::InStrip { .. }))
    }

    pub(crate) fn is_drag_armed(&self) -> bool {
        matches!(self.drag, Some(TabDragState::Armed { .. }))
    }

    pub(crate) fn is_any_lifted(&self) -> bool {
        self.is_dragging_in_strip() || self.settling_tab_id.is_some()
    }

    fn lifted_tab_id(&self) -> Option<TabId> {
        match self.drag {
            Some(TabDragState::InStrip { tab_id, .. }) => Some(tab_id),
            _ => self.settling_tab_id,
        }
    }

    pub(crate) fn scroll_x_current(&self, now: Instant) -> f32 {
        self.scroll_x.current(now)
    }

    pub(crate) fn wake_demand(&self, w_dip: f32, now: Instant) -> WakeDemand {
        if self.has_active_animation() || self.needs_drag_edge_scroll(w_dip, now) {
            WakeDemand::FRAME
        } else {
            WakeDemand::NONE
        }
    }

    pub(crate) fn has_active_animation(&self) -> bool {
        self.scroll_x.is_animating()
            || self.extent.is_some_and(|e| e.is_animating())
            || !self.ghosts.is_empty()
            || self.settling_tab_id.is_some()
            || self
                .entries
                .iter()
                .any(|e| e.slot.x.is_animating() || e.slot.w.is_animating())
    }

    pub(crate) fn thaw_and_retarget(&mut self, w_dip: f32, now: Instant, reduce_motion: bool) -> bool {
        if self.thaw() {
            self.retarget_visuals(w_dip, now, reduce_motion);
            true
        } else {
            false
        }
    }

    fn thaw(&mut self) -> bool {
        let was = self.frozen_width.is_some() || self.frozen_arrows;
        self.frozen_width = None;
        self.frozen_arrows = false;
        was
    }

    pub(crate) fn clear_detached_slot(&mut self, w_dip: f32, now: Instant, reduce_motion: bool) {
        if self.detached_slot.take().is_some()
            && let Some(entry) = self.entries.first_mut()
        {
            let target_w = compute_single_tab_width(w_dip).round();
            entry.slot.x.set_target(0.0, now, reduce_motion);
            entry.slot.w.set_target(target_w, now, reduce_motion);
        }
    }

    pub(crate) fn snap_animations(&mut self, w_dip: f32) {
        self.thaw();
        self.ghosts.clear();
        self.extent = None;
        self.settling_tab_id = None;
        let count = self.entries.len();
        let m = compute_strip_metrics(w_dip, count, None, false);
        let clamped_scroll = clamp_f32(self.scroll_x.target, 0.0, m.max_scroll);
        self.scroll_x.snap(clamped_scroll);

        if count == 1
            && let Some(ref mut slot) = self.detached_slot
        {
            *slot = slot.clamp_to_room(m.room);
        } else {
            self.detached_slot = None;
        }

        for (i, entry) in self.entries.iter_mut().enumerate() {
            if count == 1
                && let Some(slot) = self.detached_slot
            {
                entry.slot.x.snap(slot.x);
                entry.slot.w.snap(slot.w);
            } else {
                let (x0, w) = slot_bounds(i, m.tab_w);
                entry.slot.x.snap(x0);
                entry.slot.w.snap(w);
            }
        }
    }

    pub(crate) fn insert(&mut self, mut entry: TabEntry<T>, opts: TabInsertOpts) -> usize {
        self.thaw();
        self.detached_slot = None;
        let pos = opts.idx.min(self.entries.len());
        let new_count = self.entries.len() + 1;
        let m = compute_strip_metrics(opts.w_dip, new_count, None, false);
        if opts.reduce_motion {
            self.extent = None;
        }

        // Seed inserted tab at width 0 from the previous tab's trailing visual edge when animating open.
        let (init_x, init_w) = if opts.animate && !opts.reduce_motion {
            let seed_x = if pos > 0 {
                let prev = &self.entries[pos - 1].slot;
                (prev.x.current(opts.now) + prev.w.current(opts.now)).round()
            } else {
                0.0
            };
            (seed_x, 0.0)
        } else {
            slot_bounds(pos, m.tab_w)
        };

        entry.slot = TabSlot::settled(init_x, init_w);
        self.entries.insert(pos, entry);

        if opts.activate {
            self.set_active_index(pos, opts.word_wrap, opts.editor_area);
        } else if pos <= self.active && self.entries.len() > 1 {
            self.active += 1;
        }

        self.retarget_visuals(opts.w_dip, opts.now, opts.reduce_motion);
        pos
    }

    pub(crate) fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.entries.len() || to >= self.entries.len() {
            return;
        }
        let entry = self.entries.remove(from);
        self.entries.insert(to, entry);
        self.active = if self.active == from {
            to
        } else if from < self.active && self.active <= to {
            self.active - 1
        } else if to <= self.active && self.active < from {
            self.active + 1
        } else {
            self.active
        };
    }

    pub(crate) fn remove(
        &mut self,
        opts: TabRemoveOpts,
        title_of: impl FnOnce(&TabEntry<T>) -> &str,
    ) -> (TabEntry<T>, bool) {
        let TabRemoveOpts {
            idx,
            word_wrap,
            w_dip,
            editor_area,
            now,
            reduce_motion,
            spawn_ghost,
            pointer_in_freeze_zone,
        } = opts;
        let old_count = self.entries.len();
        let was_active = self.active == idx;
        let removed = self.entries.remove(idx);
        let new_count = self.entries.len();

        if self.entries.is_empty() {
            self.active = 0;
        } else {
            let next = if was_active {
                idx.min(self.entries.len() - 1)
            } else if idx < self.active {
                self.active - 1
            } else {
                self.active
            };
            self.active = next;
            if was_active {
                self.entries[next]
                    .editor
                    .sync_for_activation(word_wrap, editor_area);
            }
        }

        let old_m = compute_strip_metrics(w_dip, old_count, self.frozen_width, self.frozen_arrows);
        let old_vis = (removed.slot.x.current(now), removed.slot.w.current(now));

        let prev_trailing =
            if !reduce_motion && !spawn_ghost && !old_m.overflowing && !old_m.show_arrows {
                let mut tr = (old_count as f32 * old_m.tab_w).round();
                tr = tr.max((old_vis.0 + old_vis.1).round());
                for e in &self.entries {
                    tr = tr.max((e.slot.x.current(now) + e.slot.w.current(now)).round());
                }
                for g in &self.ghosts {
                    if let Some((gx, gw)) = g.current_bounds(now) {
                        tr = tr.max(gx + gw);
                    }
                }
                if let Some(ext) = self.extent {
                    tr = tr.max(ext.current_rounded(now));
                }
                Some(clamp_f32(tr, 0.0, old_m.list_w))
            } else {
                None
            };

        if self.settling_tab_id == Some(removed.id) {
            self.settling_tab_id = None;
        }
        if matches!(
            self.drag,
            Some(TabDragState::Armed { tab_id, .. } | TabDragState::InStrip { tab_id, .. })
            if tab_id == removed.id
        ) {
            self.clear_drag();
        }

        if spawn_ghost && pointer_in_freeze_zone && idx + 1 < old_count {
            if self.frozen_width.is_none() {
                self.frozen_width = Some(old_m.tab_w);
            }
            if old_m.show_arrows {
                self.frozen_arrows = true;
            }
        } else if !spawn_ghost {
            self.thaw();
        }

        let new_m = compute_strip_metrics(w_dip, new_count, self.frozen_width, self.frozen_arrows);

        if let Some(prev) = prev_trailing
            && !new_m.overflowing
            && !new_m.show_arrows
        {
            let new_base_right = (new_count as f32 * new_m.tab_w).round();
            if prev > new_base_right + TAB_MOTION_DEADBAND {
                let mut ext = AnimValue::settled(prev);
                ext.set_target(new_base_right, now, false);
                self.extent = Some(ext);
            }
        } else if reduce_motion || new_m.overflowing || new_m.show_arrows {
            self.extent = None;
        }

        if spawn_ghost && !reduce_motion && old_count > 1 {
            let (from_x, from_w) = old_vis;
            if from_w > 0.5 {
                let to_x = (idx as f32 * new_m.tab_w).round();
                self.ghosts.push(ClosingGhost {
                    title: title_of(&removed).to_owned(),
                    was_active,
                    from_x,
                    to_x,
                    from_w,
                    start: now,
                });
            }
        }

        self.retarget_visuals(w_dip, now, reduce_motion);
        (removed, was_active)
    }

    pub(crate) fn retarget_visuals(&mut self, w_dip: f32, now: Instant, reduce_motion: bool) {
        let count = self.entries.len();
        if count != 1 {
            self.detached_slot = None;
        }
        let m = self.metrics(count, w_dip);
        if m.overflowing || m.show_arrows {
            self.extent = None;
        }
        let dragged_id = match self.drag {
            Some(TabDragState::InStrip { tab_id, .. }) => Some(tab_id),
            _ => None,
        };

        for (i, entry) in self.entries.iter_mut().enumerate() {
            if Some(entry.id) == dragged_id {
                if let Some(TabDragState::InStrip { drag_x, .. }) = self.drag {
                    entry.slot.x.snap(drag_x);
                    entry
                        .slot
                        .w
                        .set_target(slot_bounds(i, m.tab_w).1, now, reduce_motion);
                }
                continue;
            }
            if count == 1
                && let Some(slot) = self.detached_slot
            {
                let slot = slot.clamp_to_room(m.room);
                entry.slot.x.snap(slot.x);
                entry.slot.w.snap(slot.w);
            } else {
                let (tx, tw) = slot_bounds(i, m.tab_w);
                entry.slot.x.set_target(tx, now, reduce_motion);
                entry.slot.w.set_target(tw, now, reduce_motion);
            }
        }

        let clamped_scroll = clamp_f32(self.scroll_x.target, 0.0, m.max_scroll);
        if (clamped_scroll - self.scroll_x.target).abs() > 0.5 || m.max_scroll <= 0.5 {
            self.scroll_x.set_target(clamped_scroll, now, reduce_motion);
        }
    }

    pub(crate) fn ensure_tab_visible(
        &mut self,
        tab_idx: usize,
        w_dip: f32,
        now: Instant,
        reduce_motion: bool,
    ) -> bool {
        let tab_count = self.entries.len();
        let m = self.metrics(tab_count, w_dip);
        if m.max_scroll <= 0.5 || tab_idx >= tab_count {
            return false;
        }
        let (x0, w) = slot_bounds(tab_idx, m.tab_w);
        let x1 = x0 + w;
        let cur_target = clamp_f32(self.scroll_x.target, 0.0, m.max_scroll);
        let next = clamp_f32(
            if x0 < cur_target {
                x0
            } else if x1 > cur_target + m.list_w {
                (x1 - m.list_w).max(0.0)
            } else {
                cur_target
            },
            0.0,
            m.max_scroll,
        );

        if (next - cur_target).abs() > 0.5 {
            self.scroll_x.set_target(next, now, reduce_motion);
            return true;
        }
        false
    }

    pub(crate) fn scroll_by_step(
        &mut self,
        delta: f32,
        w_dip: f32,
        now: Instant,
        reduce_motion: bool,
    ) -> bool {
        let m = self.metrics(self.entries.len(), w_dip);
        if m.max_scroll <= 0.5 {
            return false;
        }
        let cur = clamp_f32(self.scroll_x.target, 0.0, m.max_scroll);
        let next = clamp_f32(cur + delta, 0.0, m.max_scroll);
        if (next - cur).abs() > 0.5 {
            self.scroll_x.set_target(next, now, reduce_motion);
            return true;
        }
        false
    }

    pub(crate) fn scroll_by_wheel(
        &mut self,
        delta: (f32, f32),
        wheel_lines: u32,
        w_dip: f32,
        now: Instant,
        reduce_motion: bool,
    ) -> bool {
        let (dx, dy) = delta;
        let m = self.metrics(self.entries.len(), w_dip);
        if m.max_scroll <= 0.5 {
            return false;
        }
        let lines_per = if wheel_lines == u32::MAX {
            3.0
        } else {
            wheel_lines.max(1) as f32
        };
        let notches = if dy != 0.0 { -dy } else { dx };
        let delta = notches * lines_per * (m.list_w * 0.15).max(16.0);
        let cur = clamp_f32(self.scroll_x.target, 0.0, m.max_scroll);
        let next = clamp_f32(cur + delta, 0.0, m.max_scroll);
        self.scroll_x.set_target(next, now, reduce_motion);
        true
    }

    pub(crate) fn arm_drag(
        &mut self,
        tab_id: TabId,
        origin_idx: usize,
        tab_rect: Rect,
        client_x: f32,
        client_y: f32,
    ) {
        let grab_ratio = if tab_rect.w > 0.5 {
            clamp_f32((client_x - tab_rect.x) / tab_rect.w, 0.0, 1.0)
        } else {
            0.5
        };
        let grab_y = clamp_f32(client_y - tab_rect.y, 0.0, ChromeMetrics::TAB_H);
        self.drag = Some(TabDragState::Armed {
            tab_id,
            origin_idx,
            start_x: client_x,
            start_y: client_y,
            grab_ratio,
            grab_y,
        });
    }

    pub(crate) fn step_drag_move(
        &mut self,
        x: f32,
        y: f32,
        w_dip: f32,
        now: Instant,
        reduce_motion: bool,
    ) -> TabDragStep {
        let in_drop_zone = self.layout(w_dip, now).is_in_own_drop_zone(x, y);
        let mut entered_origin_idx = None;
        if let Some(TabDragState::Armed {
            tab_id,
            origin_idx,
            start_x,
            start_y,
            grab_ratio,
            grab_y,
        }) = self.drag
        {
            let dist = ((x - start_x).powi(2) + (y - start_y).powi(2)).sqrt();
            if dist < TAB_DRAG_THRESHOLD_DIP {
                return TabDragStep {
                    entered_origin_idx: None,
                    outcome: TabDragOutcome::None,
                };
            }
            if self.entries.len() <= 1 {
                return TabDragStep {
                    entered_origin_idx: None,
                    outcome: TabDragOutcome::StartLoneTearOff {
                        tab_id,
                        origin_idx,
                        grab_ratio,
                        grab_y,
                    },
                };
            }
            self.enter_in_strip_drag(tab_id, (grab_ratio, grab_y), x, w_dip, now, reduce_motion);
            entered_origin_idx = Some(origin_idx);
        }
        let outcome = if let Some(TabDragState::InStrip {
            tab_id,
            grab_ratio,
            grab_y,
            ..
        }) = self.drag
        {
            if in_drop_zone {
                self.step_in_strip_drag(x, w_dip, now, reduce_motion);
                TabDragOutcome::Moved
            } else {
                TabDragOutcome::LeaveStrip {
                    tab_id,
                    grab_ratio,
                    grab_y,
                }
            }
        } else {
            TabDragOutcome::None
        };
        TabDragStep {
            entered_origin_idx,
            outcome,
        }
    }

    fn enter_in_strip_drag(
        &mut self,
        tab_id: TabId,
        grab: (f32, f32),
        client_x: f32,
        w_dip: f32,
        now: Instant,
        reduce_motion: bool,
    ) {
        let (grab_ratio, grab_y) = grab;
        self.thaw();
        self.detached_slot = None;
        self.settling_tab_id = None;
        // Stop any ongoing tab-strip scroll animation at its current visual position.
        let cur_scroll = self.scroll_x.current(now);
        self.scroll_x.snap(cur_scroll);

        let count = self.entries.len();
        let m = compute_strip_metrics(w_dip, count, None, false);
        if m.overflowing || m.show_arrows {
            self.extent = None;
        }
        let drag_x = clamp_drag_x(m, count, client_x, cur_scroll, grab_ratio);
        self.drag = Some(TabDragState::InStrip {
            tab_id,
            grab_ratio,
            grab_y,
            drag_x,
            last_client_x: client_x,
            last_edge_scroll: None,
        });
        self.retarget_visuals(w_dip, now, reduce_motion);
    }

    pub(crate) fn enter_in_strip_drag_for_dock(&mut self, opts: DockDragOpts<O>) {
        self.drag_origin = Some(opts.origin);
        self.enter_in_strip_drag(
            opts.tab_id,
            opts.grab,
            opts.client_x,
            opts.w_dip,
            opts.now,
            opts.reduce_motion,
        );
        self.step_in_strip_drag(opts.client_x, opts.w_dip, opts.now, opts.reduce_motion);
    }

    fn update_in_strip_drag_pos(
        &mut self,
        client_x: f32,
        w_dip: f32,
        now: Instant,
    ) -> Option<(usize, usize)> {
        let Some(TabDragState::InStrip {
            tab_id,
            grab_ratio,
            ref mut drag_x,
            ref mut last_client_x,
            ..
        }) = self.drag
        else {
            return None;
        };
        *last_client_x = client_x;

        let count = self.entries.len();
        let m = compute_strip_metrics(w_dip, count, None, false);
        let cur_scroll = self.scroll_x.current(now);
        let cur_drag_x = clamp_drag_x(m, count, client_x, cur_scroll, grab_ratio);
        *drag_x = cur_drag_x;

        let cur_idx = self.entries.iter().position(|e| e.id == tab_id)?;
        self.entries[cur_idx].slot.x.snap(cur_drag_x);

        let new_idx = compute_drag_target_index(cur_idx, count, cur_drag_x, m.tab_w);
        (new_idx != cur_idx).then_some((cur_idx, new_idx))
    }

    fn step_drag_edge_scroll_and_reorder(
        &mut self,
        client_x: f32,
        w_dip: f32,
        now: Instant,
    ) -> (bool, bool) {
        if !self.step_drag_edge_scroll(w_dip, now) {
            return (false, false);
        }
        let swapped = if let Some((from, to)) = self.update_in_strip_drag_pos(client_x, w_dip, now) {
            self.move_tab(from, to);
            true
        } else {
            false
        };
        (true, swapped)
    }

    fn step_in_strip_drag(
        &mut self,
        client_x: f32,
        w_dip: f32,
        now: Instant,
        reduce_motion: bool,
    ) {
        let mut swapped = false;
        if let Some((from, to)) = self.update_in_strip_drag_pos(client_x, w_dip, now) {
            self.move_tab(from, to);
            swapped = true;
        }
        swapped |= self.step_drag_edge_scroll_and_reorder(client_x, w_dip, now).1;
        if swapped {
            self.retarget_visuals(w_dip, now, reduce_motion);
        }
    }

    fn drag_edge_scroll_vel(&self, w_dip: f32, now: Instant) -> Option<(f32, f32, f32)> {
        let Some(TabDragState::InStrip { last_client_x, .. }) = self.drag else {
            return None;
        };
        let m = compute_strip_metrics(w_dip, self.entries.len(), None, false);
        if !m.overflowing || m.max_scroll <= 0.5 {
            return None;
        }
        let band = (m.list_w * 0.5).min(TAB_EDGE_SCROLL_BAND_DIP);
        if band <= 0.0 {
            return None;
        }
        let left_band = m.list_x + band;
        let right_band = m.list_x + m.list_w - band;
        let pen = if last_client_x < left_band {
            -(left_band - last_client_x).min(band)
        } else if last_client_x > right_band {
            (last_client_x - right_band).min(band)
        } else {
            0.0
        };
        if pen == 0.0 {
            return None;
        }
        let cur = self.scroll_x.current(now);
        let has_headroom = (pen < 0.0 && cur > 0.01) || (pen > 0.0 && cur < m.max_scroll - 0.01);
        has_headroom.then_some((cur, m.max_scroll, pen * 60.0))
    }

    fn needs_drag_edge_scroll(&self, w_dip: f32, now: Instant) -> bool {
        self.drag_edge_scroll_vel(w_dip, now).is_some()
    }

    fn step_drag_edge_scroll(&mut self, w_dip: f32, now: Instant) -> bool {
        let Some((cur, max_scroll, vel)) = self.drag_edge_scroll_vel(w_dip, now) else {
            if let Some(TabDragState::InStrip {
                ref mut last_edge_scroll,
                ..
            }) = self.drag
            {
                *last_edge_scroll = None;
            }
            return false;
        };
        let prev = match self.drag {
            Some(TabDragState::InStrip {
                last_edge_scroll, ..
            }) => last_edge_scroll,
            _ => return false,
        };
        let dt = match prev {
            None => 1.0 / 60.0,
            Some(t) => now.saturating_duration_since(t).as_secs_f32().min(0.05),
        };
        if dt <= 0.0 {
            return false;
        }
        let next = clamp_f32(cur + vel * dt, 0.0, max_scroll);
        if (next - cur).abs() <= 0.01 {
            return false;
        }
        self.scroll_x.snap(next);
        if let Some(TabDragState::InStrip {
            ref mut last_edge_scroll,
            ..
        }) = self.drag
        {
            *last_edge_scroll = Some(now);
        }
        true
    }

    pub(crate) fn settle_drag(&mut self, w_dip: f32, now: Instant, reduce_motion: bool) -> bool {
        self.drag_origin = None;
        let Some(drag) = self.drag.take() else {
            return false;
        };
        if let TabDragState::InStrip { tab_id, .. } = drag {
            self.retarget_visuals(w_dip, now, reduce_motion);
            let still_animating = !reduce_motion
                && self
                    .entries
                    .iter()
                    .find(|e| e.id == tab_id)
                    .is_some_and(|e| e.slot.x.is_animating() || e.slot.w.is_animating());
            self.settling_tab_id = still_animating.then_some(tab_id);
            if !still_animating && !reduce_motion {
                let m = self.metrics(self.entries.len(), w_dip);
                if !m.overflowing && !m.show_arrows {
                    let base_right = (self.entries.len() as f32 * m.tab_w).round();
                    let cur_right = self.entries.iter().fold(0.0f32, |acc, e| {
                        acc.max(e.slot.x.current(now) + e.slot.w.current(now))
                    });
                    if base_right - cur_right > TAB_MOTION_DEADBAND {
                        self.extent = Some(AnimValue {
                            from: base_right,
                            target: base_right,
                            start: Some(now),
                        });
                    }
                }
            }
            return true;
        }
        false
    }

    pub(crate) fn tick_with_edge_scroll(
        &mut self,
        last_pointer_x: f32,
        w_dip: f32,
        now: Instant,
        reduce_motion: bool,
    ) -> bool {
        let mut changed = self.scroll_x.tick(now, reduce_motion);
        if let Some(ref mut ext) = self.extent {
            changed |= ext.tick(now, reduce_motion);
            if !ext.is_animating() {
                self.extent = None;
            }
        }
        for entry in &mut self.entries {
            changed |= entry.slot.x.tick(now, reduce_motion);
            changed |= entry.slot.w.tick(now, reduce_motion);
        }
        if let Some(sid) = self.settling_tab_id
            && (reduce_motion
                || !self.entries.iter().any(|e| {
                    e.id == sid && (e.slot.x.is_animating() || e.slot.w.is_animating())
                }))
        {
            self.settling_tab_id = None;
            changed = true;
        }
        if !self.ghosts.is_empty() {
            if reduce_motion {
                self.ghosts.clear();
            } else {
                self.ghosts.retain(|g| motion_t(g.start, now) < 1.0);
            }
            changed = true;
        }
        let (scrolled, swapped) =
            self.step_drag_edge_scroll_and_reorder(last_pointer_x, w_dip, now);
        if swapped {
            self.retarget_visuals(w_dip, now, reduce_motion);
        }
        changed |= scrolled;
        changed
    }

    pub(crate) fn layout(&mut self, w_dip: f32, now: Instant) -> &TabStripLayout {
        let tab_count = self.entries.len();
        let active_idx = self.active;
        let m = self.metrics(tab_count, w_dip);
        if m.overflowing || m.show_arrows {
            self.extent = None;
        }

        let cur_scroll = clamp_f32(self.scroll_x.current_rounded(now), 0.0, m.max_scroll);
        let any_lifted = self.is_any_lifted();
        let lifted_id = self.lifted_tab_id();

        self.cached_layout.tabs.clear();
        let mut max_visual_right = 0.0f32;
        let mut lifted_occluder: Option<Rect> = None;
        let mut active_rect_fallback: Option<Rect> = None;

        for (i, entry) in self.entries.iter().enumerate() {
            let tab_id = entry.id;
            let local_x = entry.slot.x.current_rounded(now);
            let w = entry.slot.w.current_rounded(now).max(0.0);
            max_visual_right = max_visual_right.max(local_x + w);

            let client_x = m.list_x + local_x - cur_scroll;
            let rect = Rect::new(client_x, ChromeMetrics::TAB_TOP, w, ChromeMetrics::TAB_H);
            let is_active = i == active_idx;
            let is_lifted = lifted_id == Some(tab_id);
            if is_lifted {
                lifted_occluder = Some(rect);
            }
            if is_active {
                active_rect_fallback = Some(rect);
            }

            let off = if is_active { 1.0 } else { 0.0 };
            let close_rect = (w >= TAB_INDICATOR_MIN_W)
                .then(|| Rect::new(rect.right() - 38.0 - off, rect.y + 5.0 - off, 32.0, 24.0));

            self.cached_layout.tabs.push(TabSlotLayout {
                tab_id,
                index: i,
                rect,
                close_rect,
                is_active,
                is_lifted,
            });
        }

        self.cached_layout.ghosts.clear();
        for (ghost_idx, g) in self.ghosts.iter().enumerate() {
            if let Some((gx, gw)) = g.current_bounds(now) {
                max_visual_right = max_visual_right.max(gx + gw);
                self.cached_layout.ghosts.push(GhostLayout {
                    rect: Rect::new(
                        m.list_x + gx - cur_scroll,
                        ChromeMetrics::TAB_TOP,
                        gw,
                        ChromeMetrics::TAB_H,
                    ),
                    ghost_idx,
                    was_active: g.was_active,
                });
            }
        }

        let list_rect = Rect::new(m.list_x, ChromeMetrics::TAB_TOP, m.list_w, ChromeMetrics::TAB_H);

        let (back_arrow, fwd_arrow, new_tab_x) = if m.show_arrows {
            let back = Rect::new(13.0, SCROLL_ARROW_Y, SCROLL_ARROW_W, SCROLL_ARROW_H);
            let fwd = Rect::new(
                m.list_x + m.list_w + 7.0,
                SCROLL_ARROW_Y,
                SCROLL_ARROW_W,
                SCROLL_ARROW_H,
            );
            (Some(back), Some(fwd), fwd.right() + 11.0)
        } else if m.overflowing {
            (None, None, m.list_x + m.list_w + 7.0)
        } else {
            let base_right = (tab_count as f32 * m.tab_w).round();
            let visual_right = if any_lifted {
                max_visual_right.max(base_right)
            } else {
                max_visual_right
            };
            let extent_cur = self.extent.map_or(0.0, |e| e.current_rounded(now));
            let trailing = clamp_f32(visual_right.max(extent_cur), 0.0, m.list_w);
            (
                None,
                None,
                (m.list_x + trailing + 9.0).min(m.list_x + m.list_w + 9.0),
            )
        };

        let caption_min_x = (w_dip - ChromeMetrics::CAPTION_TOTAL_W).max(0.0);
        let max_new_tab_x =
            (caption_min_x - ChromeMetrics::TITLE_DRAG_RESERVE - ChromeMetrics::NEW_TAB_W).max(9.0);
        let new_tab_x = new_tab_x.min(max_new_tab_x);
        let new_tab_rect = Rect::new(new_tab_x, NEW_TAB_Y, ChromeMetrics::NEW_TAB_W, NEW_TAB_H);

        // Clip occluder to list_rect so scrolled-away active tabs don't clip outside the list.
        let clipped_occ = lifted_occluder.or(active_rect_fallback).and_then(|r| {
            let x0 = r.x.max(list_rect.x);
            let x1 = r.right().min(list_rect.right());
            (x1 > x0).then(|| Rect::new(x0, r.y, x1 - x0, r.h))
        });

        self.cached_layout.list_rect = list_rect;
        self.cached_layout.back_arrow = back_arrow;
        self.cached_layout.back_enabled = cur_scroll > 0.5;
        self.cached_layout.fwd_arrow = fwd_arrow;
        self.cached_layout.fwd_enabled = cur_scroll + 0.5 < m.max_scroll;
        self.cached_layout.new_tab_rect = new_tab_rect;
        self.cached_layout.tab_w = m.tab_w;
        self.cached_layout.lifted_occluder = clipped_occ;
        self.cached_layout.own_drop_zone = Rect::new(
            0.0,
            -OWN_DROP_TOP_MARGIN,
            caption_min_x,
            ChromeMetrics::TITLE_BAR_H + OWN_DROP_TOP_MARGIN + OWN_DROP_BOTTOM_MARGIN,
        );
        &self.cached_layout
    }
}

fn with_tab_clip_subtract<F: FnMut(Rect)>(
    ctx: &PaintCtx<'_>,
    clip: Rect,
    occluder: Option<Rect>,
    mut draw: F,
) {
    if clip.w <= 0.0 || clip.h <= 0.0 {
        return;
    }
    let c = clip.snap(ctx.scale);
    let Some(occ) = occluder else {
        ctx.with_clip(c, || draw(c));
        return;
    };
    let o = occ.snap(ctx.scale);
    let left_w = (o.x.min(c.right()) - c.x).max(0.0);
    if left_w > 0.0 {
        let left = Rect::new(c.x, c.y, left_w, c.h);
        ctx.with_clip(left, || draw(left));
    }
    let right_x = o.right().max(c.x);
    let right_w = (c.right() - right_x).max(0.0);
    if right_w > 0.0 {
        let right = Rect::new(right_x, c.y, right_w, c.h);
        ctx.with_clip(right, || draw(right));
    }
}

fn compute_drag_target_index(cur_idx: usize, count: usize, drag_x: f32, tab_w: f32) -> usize {
    if count <= 1 || tab_w <= 0.5 {
        return cur_idx;
    }
    let hyst = 16.0f32.min(tab_w * 0.35);
    let mut idx = cur_idx;
    while idx + 1 < count {
        let threshold = (idx as f32 + 0.5) * tab_w + hyst;
        if drag_x > threshold {
            idx += 1;
        } else {
            break;
        }
    }
    while idx > 0 {
        let threshold = (idx as f32 - 0.5) * tab_w - hyst;
        if drag_x < threshold {
            idx -= 1;
        } else {
            break;
        }
    }
    idx
}
