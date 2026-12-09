use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use crate::geom::{PointPx, Rect, RectPx, clamp_f32, ease_out_cubic};
use crate::gfx::{Color, PaintCtx, ShadowElevation, TextLayout};
use crate::ui::fonts::UiFonts;
use crate::ui::menu::KeyTipBadge;
use crate::ui::theme::Theme;
use crate::ui::{AnimProgress, ControlId, WakeDemand};

const TOOLTIP_FADE_MS: f32 = 167.0;
const TOOLTIP_FAST_WINDOW_MS: u128 = 200;
const TOOLTIP_PAD_H: f32 = 9.0;
const TOOLTIP_PAD_TOP: f32 = 6.0;
const TOOLTIP_PAD_BOT: f32 = 8.0;
const TOOLTIP_MAX_W: f32 = 320.0;
const TOOLTIP_WRAP_W: f32 = 302.0;
const TOOLTIP_OFFSET_Y: f32 = 20.0;
const TOOLTIP_SHADOW_TOP: f32 = 4.0;
const TOOLTIP_SHADOW_RIGHT: f32 = 8.0;
const TOOLTIP_SHADOW_BOT: f32 = 12.0;
const TOOLTIP_SHADOW_LEFT: f32 = 8.0;

#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyTipsLayout {
    pub overlay_rect_px: RectPx,
    pub off_x_dip: f32,
    pub off_y_dip: f32,
}

pub(crate) fn compute_keytips_layout(
    badges: &[KeyTipBadge],
    origin: PointPx,
    scale: f32,
) -> Option<KeyTipsLayout> {
    if badges.is_empty() {
        return None;
    }
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for b in badges {
        let exp = b.rect_dip.expand(1.0);
        let l = origin.x + (exp.x * scale).floor() as i32;
        let t = origin.y + (exp.y * scale).floor() as i32;
        let r = origin.x + (exp.right() * scale).ceil() as i32;
        let bot = origin.y + (exp.bottom() * scale).ceil() as i32;
        min_x = min_x.min(l);
        min_y = min_y.min(t);
        max_x = max_x.max(r);
        max_y = max_y.max(bot);
    }
    if max_x <= min_x || max_y <= min_y {
        return None;
    }
    // Re-derive local DIP offset from exact integer pixel origin so badges never drift at fractional DPIs.
    Some(KeyTipsLayout {
        overlay_rect_px: RectPx {
            left: min_x,
            top: min_y,
            right: max_x,
            bottom: max_y,
        },
        off_x_dip: (min_x - origin.x) as f32 / scale,
        off_y_dip: (min_y - origin.y) as f32 / scale,
    })
}

pub(crate) fn paint_keytips(
    ctx: &PaintCtx<'_>,
    badges: &[KeyTipBadge],
    layout: KeyTipsLayout,
    theme: Theme<'_>,
) {
    let pal = theme.pal;
    let fonts = theme.fonts;
    ctx.clear(Color(0x00000000));
    for b in badges {
        let local = Rect::new(
            b.rect_dip.x - layout.off_x_dip,
            b.rect_dip.y - layout.off_y_dip,
            b.rect_dip.w,
            b.rect_dip.h,
        );
        ctx.fill_rect(local, pal.keytip_fill);
        let mut buf = [0u8; 4];
        let s = b.letter.encode_utf8(&mut buf);
        fonts.draw_text(ctx, s, fonts.keytip_fmt(), local, pal.keytip_text);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TooltipTick {
    Active,
    Finished,
}

#[derive(Clone, Copy)]
pub(crate) enum TooltipFade {
    FadingIn { start: Instant, from: f32 },
    Visible,
    FadingOut { start: Instant, from: f32 },
}

impl TooltipFade {
    pub(crate) fn enter(reduce_motion: bool, now: Instant) -> Self {
        if reduce_motion {
            Self::Visible
        } else {
            Self::FadingIn {
                start: now,
                from: 0.0,
            }
        }
    }

    pub(crate) fn is_animating(self) -> bool {
        !matches!(self, Self::Visible)
    }

    pub(crate) fn is_fading_out(self) -> bool {
        matches!(self, Self::FadingOut { .. })
    }

    pub(crate) fn alpha(self, now: Instant) -> f32 {
        let (start, from, fade_in) = match self {
            Self::Visible => return 1.0,
            Self::FadingIn { start, from } => (start, from, true),
            Self::FadingOut { start, from } => (start, from, false),
        };
        let t = AnimProgress::new(start, TOOLTIP_FADE_MS).linear(now);
        let ease = ease_out_cubic(t);
        if fade_in {
            from + (1.0 - from) * ease
        } else {
            from * (1.0 - ease)
        }
    }

    pub(crate) fn begin_fade_out(&mut self, now: Instant) {
        if !self.is_fading_out() {
            let from = self.alpha(now);
            *self = Self::FadingOut { start: now, from };
        }
    }

    pub(crate) fn tick(&mut self, now: Instant, reduce_motion: bool) -> TooltipTick {
        match *self {
            Self::FadingIn { start, .. }
                if reduce_motion || AnimProgress::new(start, TOOLTIP_FADE_MS).done(now) =>
            {
                *self = Self::Visible;
                TooltipTick::Active
            }
            Self::FadingOut { start, .. }
                if reduce_motion || AnimProgress::new(start, TOOLTIP_FADE_MS).done(now) =>
            {
                TooltipTick::Finished
            }
            _ => TooltipTick::Active,
        }
    }
}

pub(crate) struct TooltipLayout {
    pub overlay_rect_px: RectPx,
    pub local_card: Rect,
    pub text_rect: Rect,
    pub layout: TextLayout,
}

pub(crate) fn compute_tooltip_layout(
    text: &str,
    entry_px: PointPx,
    work: RectPx,
    scale: f32,
    fonts: &UiFonts,
) -> Option<TooltipLayout> {
    let (mut layout, tw, th) = fonts.text.create_wrapped_layout_measured(
        text,
        fonts.tooltip_fmt(),
        TOOLTIP_WRAP_W,
        scale,
    )?;
    let card_w = clamp_f32(tw + TOOLTIP_PAD_H * 2.0, 1.0, TOOLTIP_MAX_W);
    let card_h = (th + TOOLTIP_PAD_TOP + TOOLTIP_PAD_BOT).max(1.0);
    let card_w_px = (card_w * scale).ceil() as i32;
    let card_h_px = (card_h * scale).ceil() as i32;
    let off_y_px = (TOOLTIP_OFFSET_Y * scale).round() as i32;

    let mut card_x = entry_px.x - card_w_px / 2;
    let mut card_y = entry_px.y - off_y_px - card_h_px;
    if card_y < work.top {
        card_y = entry_px.y + off_y_px;
    }
    // Clamp card rect inside monitor work area before expanding by overlay shadow padding.
    card_x = card_x.clamp(work.left, (work.right - card_w_px).max(work.left));
    card_y = card_y.clamp(work.top, (work.bottom - card_h_px).max(work.top));

    let pad_l = (TOOLTIP_SHADOW_LEFT * scale).ceil() as i32;
    let pad_t = (TOOLTIP_SHADOW_TOP * scale).ceil() as i32;
    let pad_r = (TOOLTIP_SHADOW_RIGHT * scale).ceil() as i32;
    let pad_b = (TOOLTIP_SHADOW_BOT * scale).ceil() as i32;
    let overlay_rect_px = RectPx {
        left: card_x - pad_l,
        top: card_y - pad_t,
        right: card_x + card_w_px + pad_r,
        bottom: card_y + card_h_px + pad_b,
    };
    let local_card = Rect::new(
        pad_l as f32 / scale,
        pad_t as f32 / scale,
        card_w_px as f32 / scale,
        card_h_px as f32 / scale,
    );
    let text_rect = Rect::new(
        local_card.x + TOOLTIP_PAD_H,
        local_card.y + TOOLTIP_PAD_TOP,
        (local_card.w - TOOLTIP_PAD_H * 2.0).max(1.0),
        (local_card.h - TOOLTIP_PAD_TOP - TOOLTIP_PAD_BOT).max(1.0),
    );
    layout.set_max_size(text_rect.w, text_rect.h);
    Some(TooltipLayout {
        overlay_rect_px,
        local_card,
        text_rect,
        layout,
    })
}

pub(crate) fn paint_tooltip(ctx: &PaintCtx<'_>, layout: &TooltipLayout, theme: Theme<'_>) {
    let pal = theme.pal;
    ctx.clear(Color(0x00000000));
    ctx.draw_shadow(
        layout.local_card,
        ShadowElevation::Z16R4,
        pal.is_dark,
        pal.high_contrast,
    );
    ctx.fill_rounded_rect_inset(layout.local_card, 4.0, 1.0, pal.acrylic_fallback);
    if !pal.high_contrast {
        ctx.fill_rounded_rect_inset(layout.local_card, 4.0, 1.0, pal.acrylic_luminosity);
    }
    ctx.draw_rounded_stroke(layout.local_card, 4.0, 1.0, pal.flyout_stroke);
    ctx.draw_layout_clipped(&layout.layout, layout.text_rect, pal.text_primary);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct OverlayOwner(pub NonZeroU64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TooltipTarget {
    pub owner: OverlayOwner,
    pub id: ControlId,
}

pub(crate) struct CachedTooltipLayout {
    pub mon_dpi: u32,
    pub layout: TooltipLayout,
    pub rendered_key: Option<(u64, u64)>,
}

pub(crate) struct ActiveTooltip {
    pub target: TooltipTarget,
    pub owner_rect_dip: Rect,
    pub text: String,
    pub entry_px: PointPx,
    pub fade: TooltipFade,
    pub cached: Option<CachedTooltipLayout>,
}

#[derive(Clone, Copy)]
pub(crate) struct TooltipHoverParams<'a> {
    pub owner: OverlayOwner,
    pub blocked: bool,
    pub target: Option<ControlId>,
    pub owner_rect_dip: Rect,
    pub text: &'a str,
    pub cursor_screen_px: PointPx,
    pub hover_time_ms: u32,
    pub reduce_motion: bool,
    pub now: Instant,
}

#[derive(Default)]
pub(crate) struct TooltipController {
    hovered_target: Option<TooltipTarget>,
    hovered_rect_dip: Rect,
    hovered_text: String,
    waiting_entry_px: PointPx,
    delay_until: Option<Instant>,
    suppressed_target: Option<TooltipTarget>,
    pub active: Option<ActiveTooltip>,
    last_closed_at: Option<Instant>,
    ctrl_tap_armed: Option<OverlayOwner>,
}

impl TooltipController {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn has_active(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn active_owner(&self) -> Option<OverlayOwner> {
        self.active.as_ref().map(|a| a.target.owner)
    }

    fn hover_owner(&self) -> Option<OverlayOwner> {
        self.hovered_target.map(|t| t.owner)
    }

    pub(crate) fn wake_demand_for(&self, owner: OverlayOwner) -> WakeDemand {
        WakeDemand {
            frame: self.is_animating() && self.active_owner() == Some(owner),
            deadline: (self.hover_owner() == Some(owner))
                .then_some(self.delay_until)
                .flatten(),
        }
    }

    pub(crate) fn is_delay_due_for(&self, owner: OverlayOwner, now: Instant) -> bool {
        self.hover_owner() == Some(owner) && self.delay_until.is_some_and(|until| now >= until)
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.fade.is_animating())
    }

    pub(crate) fn arm_ctrl_tap(&mut self, owner: OverlayOwner) {
        self.ctrl_tap_armed = Some(owner);
    }

    pub(crate) fn cancel_ctrl_tap(&mut self) {
        self.ctrl_tap_armed = None;
    }

    pub(crate) fn on_ctrl_up(&mut self, owner: OverlayOwner, reduce_motion: bool, now: Instant) {
        if self.ctrl_tap_armed == Some(owner) {
            self.ctrl_tap_armed = None;
            self.suppress_for(owner, reduce_motion, now);
        }
    }

    fn arm_delay(&mut self, ms: u32, now: Instant) {
        self.delay_until = Some(now + Duration::from_millis(u64::from(ms)));
    }

    fn cancel_timer(&mut self) {
        self.delay_until = None;
    }

    fn delay_ms(&self, hover_time_ms: u32, now: Instant) -> u32 {
        let fast = self.active.is_some()
            || self
                .last_closed_at
                .is_some_and(|t| now.saturating_duration_since(t).as_millis() <= TOOLTIP_FAST_WINDOW_MS);
        if fast {
            ((hover_time_ms as f32) * 1.5).round() as u32
        } else {
            hover_time_ms.saturating_mul(2)
        }
    }

    fn begin_fade_out(&mut self, reduce_motion: bool, now: Instant) {
        let Some(ref mut act) = self.active else {
            return;
        };
        if act.fade.is_fading_out() {
            return;
        }
        if reduce_motion {
            self.active = None;
            self.last_closed_at = Some(now);
            return;
        }
        act.fade.begin_fade_out(now);
    }

    pub(crate) fn update_hover(&mut self, p: TooltipHoverParams<'_>) {
        fn set_str(dst: &mut String, src: &str) {
            if dst != src {
                dst.clear();
                dst.push_str(src);
            }
        }

        // Called only for the window currently under the pointer, so unscoped clears/fades below are safe.
        let target = p.target.map(|id| TooltipTarget {
            owner: p.owner,
            id,
        });
        if p.blocked {
            self.hovered_target = target;
            self.cancel_timer();
            self.begin_fade_out(p.reduce_motion, p.now);
            return;
        }
        let Some(target) = target.filter(|_| !p.text.is_empty()) else {
            self.suppressed_target = None;
            self.hovered_target = None;
            self.cancel_timer();
            self.begin_fade_out(p.reduce_motion, p.now);
            return;
        };

        if self.suppressed_target == Some(target) {
            self.hovered_target = Some(target);
            self.cancel_timer();
            self.begin_fade_out(p.reduce_motion, p.now);
            return;
        }
        self.suppressed_target = None;

        // If the currently active tooltip's owner rect moved/resized > 0.5 DIP, dismiss it.
        if let Some(ref mut act) = self.active
            && act.target == target
            && !act.fade.is_fading_out()
        {
            let moved = (act.owner_rect_dip.x - p.owner_rect_dip.x).abs() > 0.5
                || (act.owner_rect_dip.y - p.owner_rect_dip.y).abs() > 0.5
                || (act.owner_rect_dip.w - p.owner_rect_dip.w).abs() > 0.5
                || (act.owner_rect_dip.h - p.owner_rect_dip.h).abs() > 0.5;
            if !moved {
                if act.text != p.text {
                    set_str(&mut act.text, p.text);
                    act.cached = None;
                }
                return;
            }
            self.cancel_timer();
            self.begin_fade_out(p.reduce_motion, p.now);
            return;
        }

        // Same waiting target: refresh text/rect without restarting timer.
        if self.hovered_target == Some(target) && self.delay_until.is_some() {
            self.hovered_rect_dip = p.owner_rect_dip;
            set_str(&mut self.hovered_text, p.text);
            return;
        }

        // New target: fade out previous tooltip while timing the new one.
        let delay = self.delay_ms(p.hover_time_ms, p.now);
        self.begin_fade_out(p.reduce_motion, p.now);
        self.hovered_target = Some(target);
        self.hovered_rect_dip = p.owner_rect_dip;
        set_str(&mut self.hovered_text, p.text);
        self.waiting_entry_px = p.cursor_screen_px;
        self.arm_delay(delay, p.now);
    }

    pub(crate) fn on_timer_for(
        &mut self,
        owner: OverlayOwner,
        blocked: bool,
        reduce_motion: bool,
        now: Instant,
    ) {
        let Some(target) = self.hovered_target.filter(|t| t.owner == owner) else {
            return;
        };
        self.cancel_timer();
        if blocked || self.suppressed_target == Some(target) {
            return;
        }
        self.active = Some(ActiveTooltip {
            target,
            owner_rect_dip: self.hovered_rect_dip,
            text: self.hovered_text.clone(),
            entry_px: self.waiting_entry_px,
            fade: TooltipFade::enter(reduce_motion, now),
            cached: None,
        });
    }

    pub(crate) fn suppress_for(&mut self, owner: OverlayOwner, reduce_motion: bool, now: Instant) {
        if let Some(t) = self.hovered_target
            && t.owner == owner
        {
            self.suppressed_target = Some(t);
            self.cancel_timer();
        }
        if self.active_owner() == Some(owner) {
            self.begin_fade_out(reduce_motion, now);
        }
    }

    pub(crate) fn clear_hover_for(&mut self, owner: OverlayOwner, reduce_motion: bool, now: Instant) {
        if self.hover_owner() == Some(owner) {
            self.cancel_timer();
            self.hovered_target = None;
        }
        if self.suppressed_target.is_some_and(|t| t.owner == owner) {
            self.suppressed_target = None;
        }
        if self.active_owner() == Some(owner) {
            self.begin_fade_out(reduce_motion, now);
        }
    }

    pub(crate) fn hide_for_owner(&mut self, owner: OverlayOwner) {
        if self.active_owner() == Some(owner) {
            self.active = None;
        }
        if self.hover_owner() == Some(owner) {
            self.cancel_timer();
            self.hovered_target = None;
        }
        if self.suppressed_target.is_some_and(|t| t.owner == owner) {
            self.suppressed_target = None;
        }
        if self.ctrl_tap_armed == Some(owner) {
            self.ctrl_tap_armed = None;
        }
    }

    pub(crate) fn tick_for(&mut self, owner: OverlayOwner, now: Instant, reduce_motion: bool) {
        let Some(ref mut act) = self.active else {
            return;
        };
        if act.target.owner != owner {
            return;
        }
        if act.fade.tick(now, reduce_motion) == TooltipTick::Finished {
            self.active = None;
            self.last_closed_at = Some(now);
        }
    }
}
