use std::time::{Duration, Instant};

use crate::geom::{Rect, clamp_f32, ease_out_cubic};
use crate::gfx::PaintCtx;
use crate::ui::theme::Palette;
use crate::ui::{AnimProgress, ControlId, HitList, ScrollbarAxis, WakeDemand};

pub(crate) const SB_TRACK: f32 = 16.0;
const SB_MIN_THUMB: f32 = 48.0;
const SB_OUTER_INSET: f32 = 3.0;
const SB_REST_W: f32 = 6.0;
const SB_HOVER_W: f32 = 8.0;
const SB_FADE_IN_MS: f32 = 120.0;
const SB_HOLD_MS: f32 = 2000.0;
const SB_FADE_OUT_MS: f32 = 200.0;
const SB_WIDEN_MS: f32 = 120.0;

#[derive(Clone, Copy, Debug)]
enum ScrollbarHit {
    None,
    Thumb(ScrollbarAxis),
    Track(ScrollbarAxis),
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct AxisGeom {
    shown: bool,
    track: Rect,
    thumb_hit: Rect,
    thumb_vis: Rect,
    margin: f32,
    max_scroll: f64,
    travel: f32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ScrollbarGeom {
    pub(super) axes: [AxisGeom; 2],
}

impl ScrollbarGeom {
    pub(crate) fn v_shown(&self) -> bool {
        self.axes[ScrollbarAxis::Vertical.idx()].shown
    }

    pub(crate) fn h_shown(&self) -> bool {
        self.axes[ScrollbarAxis::Horizontal.idx()].shown
    }

    pub(crate) fn any_shown(&self) -> bool {
        self.v_shown() || self.h_shown()
    }

    pub(crate) fn hover_tracks(&self, x: f32, y: f32) -> (bool, bool) {
        let v = self.axes[ScrollbarAxis::Vertical.idx()];
        let h = self.axes[ScrollbarAxis::Horizontal.idx()];
        (
            v.shown && v.track.contains(x, y),
            h.shown && h.track.contains(x, y),
        )
    }

    pub(crate) fn emit_hits(&self, hits: &mut HitList) {
        for axis in [ScrollbarAxis::Horizontal, ScrollbarAxis::Vertical] {
            let ag = self.axes[axis.idx()];
            if ag.shown {
                hits.push(ControlId::Scrollbar(axis), ag.track);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ScrollbarPress {
    None,
    ThumbDrag,
    TrackPage(ScrollbarAxis, f64),
}

#[derive(Clone, Copy)]
pub(super) struct AxisLayoutInput {
    pub vertical: bool,
    pub shown: bool,
    pub track: Rect,
    pub content_span: f64,
    pub viewport_span: f64,
    pub max_scroll: f64,
    pub scroll: f64,
    pub widen: f32,
}

pub(super) fn compute_axis_geom(input: AxisLayoutInput) -> AxisGeom {
    if !input.shown {
        return AxisGeom::default();
    }
    let track = input.track;
    let track_len = if input.vertical { track.h } else { track.w }.max(1.0);
    let margin = (track_len * 0.25).min(3.0);
    let slot = (track_len - 2.0 * margin).max(1.0);
    let ratio = (input.viewport_span / input.content_span.max(input.viewport_span).max(1.0))
        .max(0.0)
        .min(1.0) as f32;
    let thumb_len = clamp_f32(slot * ratio, SB_MIN_THUMB, slot);
    let travel = (slot - thumb_len).max(0.0);
    let frac = if input.max_scroll > 0.0 {
        (input.scroll / input.max_scroll).max(0.0).min(1.0) as f32
    } else {
        0.0
    };
    let pos = margin + travel * frac;
    let thick = SB_REST_W + (SB_HOVER_W - SB_REST_W) * clamp_f32(input.widen, 0.0, 1.0);
    let (thumb_hit, thumb_vis) = if input.vertical {
        (
            Rect::new(track.x, track.y + pos, track.w, thumb_len),
            Rect::new(
                track.right() - SB_OUTER_INSET - thick,
                track.y + pos,
                thick,
                thumb_len,
            ),
        )
    } else {
        (
            Rect::new(track.x + pos, track.y, thumb_len, track.h),
            Rect::new(
                track.x + pos,
                track.bottom() - SB_OUTER_INSET - thick,
                thumb_len,
                thick,
            ),
        )
    };
    AxisGeom {
        shown: true,
        track,
        thumb_hit,
        thumb_vis,
        margin,
        max_scroll: input.max_scroll,
        travel,
    }
}

#[derive(Clone, Copy, Default)]
struct AxisAnim {
    hover: bool,
    widen: f32,
    anim: Option<(Instant, f32, f32)>,
}

impl AxisAnim {
    fn retarget(&mut self, target: f32, now: Instant, reduce_motion: bool) -> bool {
        let cur_target = self.anim.map_or(self.widen, |a| a.2);
        if (cur_target - target).abs() <= 0.001 {
            return false;
        }
        if reduce_motion {
            self.widen = target;
            self.anim = None;
        } else {
            self.anim = Some((now, self.widen, target));
        }
        true
    }
}

#[derive(Clone, Copy, Default)]
enum FadePhase {
    #[default]
    Hidden,
    FadingIn {
        start: Instant,
        from: f32,
        dur_ms: f32,
    },
    Holding {
        until: Instant,
    },
    FadingOut {
        start: Instant,
        from: f32,
    },
}

#[derive(Default)]
pub(crate) struct ScrollbarState {
    opacity: f32,
    phase: FadePhase,
    axes: [AxisAnim; 2],
    drag: Option<(ScrollbarAxis, f32)>,
}

impl ScrollbarState {
    pub(crate) fn widen(&self) -> [f32; 2] {
        [
            self.axes[ScrollbarAxis::Vertical.idx()].widen,
            self.axes[ScrollbarAxis::Horizontal.idx()].widen,
        ]
    }

    pub(crate) fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.opacity > 0.001
    }

    pub(crate) fn paint(&self, ctx: &PaintCtx<'_>, g: &ScrollbarGeom, pal: &Palette, clip: Option<Rect>) {
        if !self.is_visible() {
            return;
        }
        let op = self.opacity;
        for axis in [ScrollbarAxis::Vertical, ScrollbarAxis::Horizontal] {
            let axis_idx = axis.idx();
            let ag = g.axes[axis_idx];
            if !ag.shown || !clip.is_none_or(|c| c.intersect(ag.thumb_vis).is_some()) {
                continue;
            }
            let dragging = self.drag.is_some_and(|(ax, _)| ax == axis);
            let base = if dragging {
                pal.text_primary
            } else if self.axes[axis_idx].hover {
                pal.text_secondary
            } else {
                pal.text_tertiary
            };
            ctx.fill_capsule(ag.thumb_vis, base.with_alpha(op));
        }
    }

    fn hit_test(&self, g: &ScrollbarGeom, x: f32, y: f32) -> ScrollbarHit {
        if !self.is_visible() {
            return ScrollbarHit::None;
        }
        for axis in [ScrollbarAxis::Vertical, ScrollbarAxis::Horizontal] {
            let ag = g.axes[axis.idx()];
            if ag.shown && ag.track.contains(x, y) {
                return if ag.thumb_hit.contains(x, y) {
                    ScrollbarHit::Thumb(axis)
                } else {
                    ScrollbarHit::Track(axis)
                };
            }
        }
        ScrollbarHit::None
    }

    pub(crate) fn begin_press(
        &mut self,
        g: &ScrollbarGeom,
        x: f32,
        y: f32,
        now: Instant,
        reduce_motion: bool,
    ) -> ScrollbarPress {
        let (axis, is_thumb) = match self.hit_test(g, x, y) {
            ScrollbarHit::Thumb(ax) => (ax, true),
            ScrollbarHit::Track(ax) => (ax, false),
            ScrollbarHit::None => return ScrollbarPress::None,
        };
        let ag = g.axes[axis.idx()];
        let ptr = if axis == ScrollbarAxis::Vertical { y } else { x };
        if is_thumb {
            let thumb_start = if axis == ScrollbarAxis::Vertical {
                ag.thumb_hit.y
            } else {
                ag.thumb_hit.x
            };
            self.drag = Some((axis, ptr - thumb_start));
            self.wake(now, reduce_motion);
            self.axes[axis.idx()].retarget(1.0, now, reduce_motion);
            return ScrollbarPress::ThumbDrag;
        }
        let (thumb_lo, thumb_hi) = if axis == ScrollbarAxis::Vertical {
            (ag.thumb_hit.y, ag.thumb_hit.bottom())
        } else {
            (ag.thumb_hit.x, ag.thumb_hit.right())
        };
        let dir = if ptr < thumb_lo {
            -1.0
        } else if ptr > thumb_hi {
            1.0
        } else {
            0.0
        };
        self.wake(now, reduce_motion);
        ScrollbarPress::TrackPage(axis, dir)
    }

    pub(crate) fn drag_target(&self, g: &ScrollbarGeom, x: f32, y: f32) -> Option<(ScrollbarAxis, f64)> {
        let (axis, grab_offset) = self.drag?;
        let ag = g.axes[axis.idx()];
        if !ag.shown || ag.travel <= 0.0 || ag.max_scroll <= 0.0 {
            return None;
        }
        let (ptr, track_origin) = if axis == ScrollbarAxis::Vertical {
            (y, ag.track.y)
        } else {
            (x, ag.track.x)
        };
        let t = clamp_f32(
            (ptr - grab_offset - (track_origin + ag.margin)) / ag.travel,
            0.0,
            1.0,
        );
        Some((axis, f64::from(t) * ag.max_scroll))
    }

    pub(crate) fn end_drag(
        &mut self,
        g: &ScrollbarGeom,
        x: f32,
        y: f32,
        now: Instant,
        reduce_motion: bool,
    ) -> Option<(ScrollbarAxis, f64)> {
        let (axis, _) = self.drag?;
        let final_target = self.drag_target(g, x, y);
        self.drag = None;
        let target = if self.axes[axis.idx()].hover {
            1.0
        } else {
            0.0
        };
        self.axes[axis.idx()].retarget(target, now, reduce_motion);
        if !self.any_hovered() && matches!(self.phase, FadePhase::Holding { .. }) {
            self.arm_hold(now);
        }
        final_target
    }

    fn any_hovered(&self) -> bool {
        self.axes[ScrollbarAxis::Vertical.idx()].hover
            || self.axes[ScrollbarAxis::Horizontal.idx()].hover
    }

    fn arm_hold(&mut self, now: Instant) {
        self.phase = FadePhase::Holding {
            until: now + Duration::from_millis(SB_HOLD_MS as u64),
        };
    }

    pub(crate) fn wake(&mut self, now: Instant, reduce_motion: bool) {
        if reduce_motion || self.opacity >= 0.999 {
            self.opacity = 1.0;
            self.arm_hold(now);
        } else if !matches!(self.phase, FadePhase::FadingIn { .. }) {
            let from = self.opacity;
            let dur_ms = SB_FADE_IN_MS * (1.0 - from).max(0.05);
            self.phase = FadePhase::FadingIn {
                start: now,
                from,
                dur_ms,
            };
        }
    }

    pub(crate) fn set_hover(&mut self, v: bool, h: bool, now: Instant, reduce_motion: bool) -> bool {
        let was_hovered = self.any_hovered();
        let hovered_pair = [v, h];
        let mut changed = false;
        for (i, &hovered) in hovered_pair.iter().enumerate() {
            let dragging_this = self.drag.is_some_and(|(ax, _)| ax.idx() == i);
            let target = if hovered || dragging_this { 1.0 } else { 0.0 };
            let slot = &mut self.axes[i];
            if slot.hover != hovered {
                slot.hover = hovered;
                changed = true;
            }
            changed |= slot.retarget(target, now, reduce_motion);
        }
        if v || h {
            if !matches!(self.phase, FadePhase::Holding { .. }) || self.opacity < 0.999 {
                changed = true;
            }
            self.wake(now, reduce_motion);
        } else if was_hovered
            && !self.is_dragging()
            && matches!(self.phase, FadePhase::Holding { .. })
        {
            self.arm_hold(now);
        }
        changed
    }

    pub(crate) fn reconcile_visibility(&mut self, any_shown: bool) -> bool {
        if !any_shown {
            let had_state = self.opacity > 0.0
                || !matches!(self.phase, FadePhase::Hidden)
                || self.drag.is_some()
                || self
                    .axes
                    .iter()
                    .any(|a| a.hover || a.widen > 0.0 || a.anim.is_some());
            self.opacity = 0.0;
            self.phase = FadePhase::Hidden;
            self.drag = None;
            for a in &mut self.axes {
                a.hover = false;
                a.widen = 0.0;
                a.anim = None;
            }
            return had_state;
        }
        false
    }

    pub(crate) fn wake_demand(&self, now: Instant, any_shown: bool) -> WakeDemand {
        if !any_shown {
            return WakeDemand::NONE;
        }
        let mut d = if self.axes.iter().any(|a| a.anim.is_some()) {
            WakeDemand::FRAME
        } else {
            WakeDemand::NONE
        };
        match self.phase {
            FadePhase::FadingIn { .. } | FadePhase::FadingOut { .. } => d.frame = true,
            FadePhase::Holding { until } if !self.any_hovered() && !self.is_dragging() => {
                if now >= until {
                    d.frame = true;
                } else {
                    d.merge(WakeDemand::at(until));
                }
            }
            FadePhase::Holding { .. } | FadePhase::Hidden => {}
        }
        d
    }

    pub(crate) fn tick(&mut self, now: Instant, reduce_motion: bool, any_shown: bool) -> bool {
        if !any_shown {
            return self.reconcile_visibility(false);
        }
        let mut dirty = false;
        match self.phase {
            FadePhase::Hidden => {}
            FadePhase::FadingIn {
                start,
                from,
                dur_ms,
            } => {
                let t = AnimProgress::new(start, dur_ms).linear(now);
                let next_op = if reduce_motion || t >= 1.0 {
                    1.0
                } else {
                    from + (1.0 - from) * t
                };
                if (next_op - self.opacity).abs() > 0.0005 {
                    dirty = true;
                }
                self.opacity = next_op;
                if next_op >= 0.999 {
                    self.opacity = 1.0;
                    self.arm_hold(now);
                }
            }
            FadePhase::Holding { until } => {
                if !self.any_hovered() && !self.is_dragging() && now >= until {
                    if reduce_motion {
                        self.opacity = 0.0;
                        self.phase = FadePhase::Hidden;
                        dirty = true;
                    } else {
                        self.phase = FadePhase::FadingOut {
                            start: now,
                            from: self.opacity,
                        };
                        dirty = true;
                    }
                }
            }
            FadePhase::FadingOut { start, from } => {
                let t = AnimProgress::new(start, SB_FADE_OUT_MS).linear(now);
                let ease = t * t * t;
                let next_op = if reduce_motion || t >= 1.0 {
                    0.0
                } else {
                    from * (1.0 - ease)
                };
                if (next_op - self.opacity).abs() > 0.0005 {
                    dirty = true;
                }
                self.opacity = next_op;
                if next_op <= 0.001 {
                    self.opacity = 0.0;
                    self.phase = FadePhase::Hidden;
                }
            }
        }
        for slot in &mut self.axes {
            if let Some((start, from, to)) = slot.anim {
                let raw = AnimProgress::new(start, SB_WIDEN_MS).linear(now);
                let ease = ease_out_cubic(raw);
                let next_w = if reduce_motion || raw >= 1.0 {
                    slot.anim = None;
                    to
                } else {
                    from + (to - from) * ease
                };
                if (next_w - slot.widen).abs() > 0.0005 {
                    dirty = true;
                }
                slot.widen = next_w;
            }
        }
        dirty
    }
}
