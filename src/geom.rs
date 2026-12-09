// Non-panicking clamp: if `lo > hi`, evaluates `v.max(lo).min(hi) == hi` (unlike `f32::clamp`).
#[inline]
pub(crate) fn clamp_f32(v: f32, lo: f32, hi: f32) -> f32 {
    v.max(lo).min(hi)
}

#[inline]
pub(crate) fn clamp_dpi(dpi: u32) -> u32 {
    dpi.max(96)
}

#[inline]
pub(crate) fn dpi_scale(dpi: u32) -> f32 {
    clamp_dpi(dpi) as f32 / 96.0
}

// Half-toward-zero rounding ensures 1.0 DIP strokes snap to 1 px at 100%/125%/150% DPI.
pub(crate) fn round_htz(v: f32) -> f32 {
    let mag = (v.abs() - 0.5).ceil();
    let out = if v < 0.0 { -mag } else { mag };
    if out == 0.0 { 0.0 } else { out }
}

pub(crate) fn snap_stroke(stroke: f32, scale: f32) -> f32 {
    round_htz(stroke * scale).max(1.0) / scale
}

pub(crate) fn ceil_dip(raw: f32, scale: f32) -> f32 {
    (raw * scale).ceil() / scale
}

// Cubic Bezier Decelerate (0, 0, 0, 1): x(u) = u^3 => u = cbrt(t), y(u) = 3u^2 - 2u^3.
pub(crate) fn decelerate(t: f32) -> f32 {
    let u = clamp_f32(t, 0.0, 1.0).cbrt();
    clamp_f32(u * u * (3.0 - 2.0 * u), 0.0, 1.0)
}

pub(crate) fn ease_out_cubic(t: f32) -> f32 {
    let t = clamp_f32(t, 0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub(crate) fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub(crate) fn right(self) -> f32 {
        self.x + self.w
    }

    pub(crate) fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub(crate) fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    pub(crate) fn snap(self, scale: f32) -> Self {
        let l = round_htz(self.x * scale) / scale;
        let t = round_htz(self.y * scale) / scale;
        let r = round_htz(self.right() * scale) / scale;
        let b = round_htz(self.bottom() * scale) / scale;
        Self {
            x: l,
            y: t,
            w: (r - l).max(0.0),
            h: (b - t).max(0.0),
        }
    }

    pub(crate) fn expand(self, d: f32) -> Self {
        Self::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }

    pub(crate) fn intersect(self, other: Self) -> Option<Self> {
        let l = self.x.max(other.x);
        let t = self.y.max(other.y);
        let r = self.right().min(other.right());
        let b = self.bottom().min(other.bottom());
        if r > l && b > t {
            Some(Self::new(l, t, r - l, b - t))
        } else {
            None
        }
    }

    pub(crate) fn union(self, other: Self) -> Self {
        let l = self.x.min(other.x);
        let t = self.y.min(other.y);
        let r = self.right().max(other.right());
        let b = self.bottom().max(other.bottom());
        Self::new(l, t, (r - l).max(0.0), (b - t).max(0.0))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PointPx {
    pub x: i32,
    pub y: i32,
}

impl PointPx {
    pub(crate) const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectPx {
    pub(crate) const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub(crate) const fn width(self) -> i32 {
        self.right - self.left
    }

    pub(crate) const fn height(self) -> i32 {
        self.bottom - self.top
    }

    pub(crate) const fn contains(self, pt: PointPx) -> bool {
        pt.x >= self.left && pt.x < self.right && pt.y >= self.top && pt.y < self.bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ClientRect {
    pub x_px: f32,
    pub y_px: f32,
    pub w_dip: f32,
    pub h_dip: f32,
    pub dpi: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_htz_handles_halves_and_negative_zero() {
        assert_eq!(round_htz(0.5), 0.0);
        assert!(round_htz(-0.5).is_sign_positive());
        assert_eq!(round_htz(1.5), 1.0);
        assert_eq!(round_htz(1.51), 2.0);
        assert_eq!(round_htz(1.25), 1.0);
        assert_eq!(round_htz(1.75), 2.0);
        assert_eq!(round_htz(-1.5), -1.0);
        assert_eq!(round_htz(-1.51), -2.0);
    }

    #[test]
    fn snap_stroke_is_one_px_up_to_150_and_two_px_at_175() {
        for dpi in [96u32, 120, 144] {
            let s = dpi_scale(dpi);
            assert!((snap_stroke(1.0, s) * s - 1.0).abs() < 1e-5);
        }
        for dpi in [168u32, 192] {
            let s = dpi_scale(dpi);
            assert!((snap_stroke(1.0, s) * s - 2.0).abs() < 1e-5);
        }
    }

    #[test]
    fn abutting_snapped_rects_have_zero_seams() {
        for dpi in [96u32, 120, 144, 168, 192] {
            let s = dpi_scale(dpi);
            let menu = Rect::new(0.0, 42.0, 800.0, 32.0).snap(s);
            let sep = Rect::new(0.0, 74.0, 800.0, 1.0).snap(s);
            let editor = Rect::new(0.0, 75.0, 800.0, 400.0).snap(s);
            assert!((menu.bottom() - sep.y).abs() < 1e-5);
            assert!((sep.bottom() - editor.y).abs() < 1e-5);
        }
    }
}
