use std::cell::Cell;
use std::ptr;

use crate::geom::{Rect, RectPx, clamp_f32, round_htz, snap_stroke};
use crate::gfx::Result;
use crate::gfx::device::{DeviceResources, Gpu, ShadowElevation, WindowSurface};
use crate::gfx::text::TextLayout;
use crate::platform::win32::{
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_COLOR_F,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_INTERPOLATION_MODE_LINEAR,
    D2D1_LAYER_OPTIONS1_NONE, D2D1_LAYER_PARAMETERS1, D2D1_ROUNDED_RECT, D2D_RECT_F,
    ID2D1DeviceContext, ID2D1SolidColorBrush, Matrix3x2, Vector2,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Color(pub u32);

impl Color {
    fn to_d2d(self) -> D2D1_COLOR_F {
        let r = ((self.0 >> 24) & 0xFF) as f32 / 255.0;
        let g = ((self.0 >> 16) & 0xFF) as f32 / 255.0;
        let b = ((self.0 >> 8) & 0xFF) as f32 / 255.0;
        let a = (self.0 & 0xFF) as f32 / 255.0;
        D2D1_COLOR_F { r, g, b, a }
    }

    pub(crate) const fn with_alpha_byte(self, alpha: u8) -> Self {
        Self((self.0 & 0xFFFF_FF00) | alpha as u32)
    }

    pub(crate) fn with_alpha(self, alpha_scale: f32) -> Self {
        let a = ((self.0 & 0xFF) as f32 * clamp_f32(alpha_scale, 0.0, 1.0)).round() as u32;
        Self((self.0 & 0xFFFF_FF00) | (a & 0xFF))
    }

    pub(crate) fn blend(self, other: Color, t: f32) -> Self {
        let t = clamp_f32(t, 0.0, 1.0);
        let mix = |a: u32, b: u32| -> u32 {
            clamp_f32((a as f32 + (b as f32 - a as f32) * t).round(), 0.0, 255.0) as u32
        };
        let r = mix((self.0 >> 24) & 0xFF, (other.0 >> 24) & 0xFF);
        let g = mix((self.0 >> 16) & 0xFF, (other.0 >> 16) & 0xFF);
        let b = mix((self.0 >> 8) & 0xFF, (other.0 >> 8) & 0xFF);
        let a = mix(self.0 & 0xFF, other.0 & 0xFF);
        Self((r << 24) | (g << 16) | (b << 8) | a)
    }
}

#[inline]
fn d2d_rect(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.x,
        top: r.y,
        right: r.right(),
        bottom: r.bottom(),
    }
}

#[inline]
fn inset_rounded_rect(s: Rect, radius: f32, inset: f32) -> D2D1_ROUNDED_RECT {
    let left = s.x + inset;
    let top = s.y + inset;
    let r = (radius - inset).max(0.0);
    D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left,
            top,
            right: (s.right() - inset).max(left),
            bottom: (s.bottom() - inset).max(top),
        },
        radiusX: r,
        radiusY: r,
    }
}

#[inline]
fn translate_matrix(dx: f32, dy: f32) -> Matrix3x2 {
    Matrix3x2 {
        m11: 1.0,
        m12: 0.0,
        m21: 0.0,
        m22: 1.0,
        m31: dx,
        m32: dy,
    }
}

#[inline]
fn mul_matrix(a: Matrix3x2, b: Matrix3x2) -> Matrix3x2 {
    Matrix3x2 {
        m11: a.m11 * b.m11 + a.m12 * b.m21,
        m12: a.m11 * b.m12 + a.m12 * b.m22,
        m21: a.m21 * b.m11 + a.m22 * b.m21,
        m22: a.m21 * b.m12 + a.m22 * b.m22,
        m31: a.m31 * b.m11 + a.m32 * b.m21 + b.m31,
        m32: a.m31 * b.m12 + a.m32 * b.m22 + b.m32,
    }
}

struct ClipGuard<'a>(&'a ID2D1DeviceContext);

impl Drop for ClipGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Paired with PushAxisAlignedClip inside PaintCtx::with_clip.
        unsafe { self.0.PopAxisAlignedClip() };
    }
}

struct LayerGuard<'a>(&'a ID2D1DeviceContext);

impl Drop for LayerGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Paired with PushLayer inside PaintCtx::with_opacity.
        unsafe { self.0.PopLayer() };
    }
}

struct TransformGuard<'a> {
    d2d: &'a ID2D1DeviceContext,
    slot: &'a Cell<Matrix3x2>,
    prev: Matrix3x2,
}

impl Drop for TransformGuard<'_> {
    fn drop(&mut self) {
        self.slot.set(self.prev);
        // SAFETY: Restores the previous transform within the active BeginDraw..EndDraw pass.
        unsafe { self.d2d.SetTransform(&self.prev) };
    }
}

impl Gpu {
    pub(crate) fn paint_surface<F>(
        &self,
        surface: &mut WindowSurface,
        dirty_px: Option<RectPx>,
        draw: F,
    ) -> Result<()>
    where
        F: FnOnce(&PaintCtx<'_>),
    {
        let Some(guard) = self.begin_draw(surface, dirty_px)? else {
            return Ok(());
        };
        let paint_err = {
            let dev = self.resources();
            let base = translate_matrix(guard.base_offset().0, guard.base_offset().1);
            let ctx = PaintCtx::new(dev, guard.ctx(), dev.brush(), guard.scale(), base);
            // SAFETY: Initializes the transient D2D context transform for this BeginDraw pass.
            unsafe { ctx.d2d.SetTransform(&base) };
            draw(&ctx);
            ctx.error.get()
        };
        guard.finish(self)?;
        if let Some(err) = paint_err {
            return Err(err);
        }
        Ok(())
    }
}

pub(crate) struct PaintCtx<'a> {
    dev: &'a DeviceResources,
    d2d: &'a ID2D1DeviceContext,
    brush: &'a ID2D1SolidColorBrush,
    pub scale: f32,
    transform: Cell<Matrix3x2>,
    error: Cell<Option<crate::gfx::Error>>,
}

impl<'a> PaintCtx<'a> {
    fn new(
        dev: &'a DeviceResources,
        d2d: &'a ID2D1DeviceContext,
        brush: &'a ID2D1SolidColorBrush,
        scale: f32,
        base: Matrix3x2,
    ) -> Self {
        Self {
            dev,
            d2d,
            brush,
            scale,
            transform: Cell::new(base),
            error: Cell::new(None),
        }
    }
    pub(crate) fn clear(&self, color: Color) {
        let c = color.to_d2d();
        // SAFETY: Called within an active BeginDraw..EndDraw pass.
        unsafe { self.d2d.Clear(&c) };
    }

    pub(crate) fn fill_rect(&self, rect: Rect, color: Color) {
        self.fill_rect_unsnapped(rect.snap(self.scale), color);
    }

    pub(crate) fn fill_hairline(&self, rect: Rect, color: Color) {
        let sw = snap_stroke(1.0, self.scale);
        let snapped = if rect.w <= rect.h {
            let x = round_htz(rect.x * self.scale) / self.scale;
            let y = round_htz(rect.y * self.scale) / self.scale;
            let b = round_htz(rect.bottom() * self.scale) / self.scale;
            Rect::new(x, y, sw, (b - y).max(0.0))
        } else {
            let x = round_htz(rect.x * self.scale) / self.scale;
            let y = round_htz(rect.y * self.scale) / self.scale;
            let r = round_htz(rect.right() * self.scale) / self.scale;
            Rect::new(x, y, (r - x).max(0.0), sw)
        };
        self.fill_rect_unsnapped(snapped, color);
    }

    pub(crate) fn fill_rounded_rect(&self, rect: Rect, radius: f32, color: Color) {
        let rr = D2D1_ROUNDED_RECT {
            rect: d2d_rect(rect.snap(self.scale)),
            radiusX: radius,
            radiusY: radius,
        };
        let c = color.to_d2d();
        // SAFETY: Called within an active BeginDraw..EndDraw pass.
        unsafe {
            self.brush.SetColor(&c);
            self.d2d.FillRoundedRectangle(&rr, self.brush);
        }
    }

    pub(crate) fn draw_top_rounded_rect(&self, rect: Rect, radius: f32, fill: Color, stroke: Color) {
        let clip = rect.snap(self.scale);
        let sw = snap_stroke(1.0, self.scale);
        // Extend downward by radius so bottom corners fall outside the clip, producing a bottom-open tab.
        let ext = Rect::new(clip.x, clip.y, clip.w, clip.h + radius);
        let fill_rr = inset_rounded_rect(ext, radius, sw);
        let stroke_rr = inset_rounded_rect(ext, radius, sw * 0.5);

        let fill_c = fill.to_d2d();
        let stroke_c = stroke.to_d2d();
        self.with_clip(clip, || {
            // SAFETY: Called within an active BeginDraw..EndDraw pass.
            unsafe {
                self.brush.SetColor(&fill_c);
                self.d2d.FillRoundedRectangle(&fill_rr, self.brush);
                self.brush.SetColor(&stroke_c);
                self.d2d.DrawRoundedRectangle(&stroke_rr, self.brush, sw, ptr::null_mut());
            }
        });
    }

    pub(crate) fn fill_top_rounded_rect(&self, rect: Rect, radius: f32, fill: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let clip = rect.snap(self.scale);
        let ext = Rect::new(clip.x, clip.y, clip.w, clip.h + radius);
        let fill_rr = D2D1_ROUNDED_RECT {
            rect: d2d_rect(ext),
            radiusX: radius,
            radiusY: radius,
        };
        let fill_c = fill.to_d2d();
        self.with_clip(clip, || {
            // SAFETY: Called within an active BeginDraw..EndDraw pass.
            unsafe {
                self.brush.SetColor(&fill_c);
                self.d2d.FillRoundedRectangle(&fill_rr, self.brush);
            }
        });
    }

    pub(crate) fn with_clip<R>(&self, rect: Rect, f: impl FnOnce() -> R) -> R {
        let r = d2d_rect(rect);
        // SAFETY: ClipGuard guarantees PopAxisAlignedClip runs on return or unwind.
        unsafe {
            self.d2d.PushAxisAlignedClip(&r, D2D1_ANTIALIAS_MODE_ALIASED);
        }
        let _guard = ClipGuard(self.d2d);
        f()
    }

    pub(crate) fn fill_rect_unsnapped(&self, rect: Rect, color: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let r = d2d_rect(rect);
        let c = color.to_d2d();
        // SAFETY: Called within an active BeginDraw..EndDraw pass.
        unsafe {
            self.brush.SetColor(&c);
            self.d2d.FillRectangle(&r, self.brush);
        }
    }

    pub(crate) fn fill_capsule(&self, rect: Rect, color: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let r = rect.w.min(rect.h) * 0.5;
        let rr = D2D1_ROUNDED_RECT {
            rect: d2d_rect(rect),
            radiusX: r,
            radiusY: r,
        };
        let c = color.to_d2d();
        // SAFETY: Called within an active BeginDraw..EndDraw pass.
        unsafe {
            self.brush.SetColor(&c);
            self.d2d.FillRoundedRectangle(&rr, self.brush);
        }
    }

    pub(crate) fn draw_layout(&self, origin_x: f32, origin_y: f32, layout: &TextLayout, color: Color) {
        let c = color.to_d2d();
        // SAFETY: Called within an active BeginDraw..EndDraw pass with a valid text layout.
        unsafe {
            self.brush.SetColor(&c);
            self.d2d.DrawTextLayout(
                Vector2 {
                    x: origin_x,
                    y: origin_y,
                },
                layout.raw(),
                self.brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
        }
    }

    pub(crate) fn draw_layout_clipped(&self, layout: &TextLayout, rect: Rect, color: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        self.with_clip(rect.snap(self.scale), || {
            self.draw_layout(rect.x, rect.y, layout, color);
        });
    }

    pub(crate) fn fill_rounded_rect_inset(
        &self,
        rect: Rect,
        radius: f32,
        inset_dip: f32,
        color: Color,
    ) {
        let inset = if inset_dip <= 0.0 {
            0.0
        } else {
            snap_stroke(inset_dip, self.scale)
        };
        let rr = inset_rounded_rect(rect.snap(self.scale), radius, inset);
        let c = color.to_d2d();
        // SAFETY: Called within an active BeginDraw..EndDraw pass.
        unsafe {
            self.brush.SetColor(&c);
            self.d2d.FillRoundedRectangle(&rr, self.brush);
        }
    }

    pub(crate) fn draw_rounded_stroke(&self, rect: Rect, radius: f32, stroke_w: f32, color: Color) {
        let sw = snap_stroke(stroke_w, self.scale);
        let rr = inset_rounded_rect(rect.snap(self.scale), radius, sw * 0.5);
        let c = color.to_d2d();
        // SAFETY: Called within an active BeginDraw..EndDraw pass.
        unsafe {
            self.brush.SetColor(&c);
            self.d2d.DrawRoundedRectangle(&rr, self.brush, sw, ptr::null_mut());
        }
    }

    pub(crate) fn draw_split_border_rounded_rect(
        &self,
        rect: Rect,
        radius: f32,
        top_sides: Color,
        bottom: Color,
        bottom_thick_dip: f32,
    ) {
        let s = rect.snap(self.scale);
        let sw = snap_stroke(1.0, self.scale);
        let ul_sw = snap_stroke(bottom_thick_dip, self.scale);
        let split_y = (s.bottom() - ul_sw).max(s.y);

        let top_clip = Rect::new(s.x, s.y, s.w, split_y - s.y);
        let bot_clip = Rect::new(s.x, split_y, s.w, (s.bottom() - split_y).max(0.0));
        let top_rr = inset_rounded_rect(s, radius, sw * 0.5);
        let bot_rr = inset_rounded_rect(s, radius, ul_sw * 0.5);

        let tc = top_sides.to_d2d();
        let bc = bottom.to_d2d();
        self.with_clip(top_clip, || {
            // SAFETY: Called within an active BeginDraw..EndDraw pass.
            unsafe {
                self.brush.SetColor(&tc);
                self.d2d.DrawRoundedRectangle(&top_rr, self.brush, sw, ptr::null_mut());
            }
        });
        self.with_clip(bot_clip, || {
            // SAFETY: Called within an active BeginDraw..EndDraw pass.
            unsafe {
                self.brush.SetColor(&bc);
                self.d2d
                    .DrawRoundedRectangle(&bot_rr, self.brush, ul_sw, ptr::null_mut());
            }
        });
    }

    pub(crate) fn draw_focus_ring(
        &self,
        outer_rect: Rect,
        outer_radius: f32,
        outer_color: Color,
        inner_color: Color,
    ) {
        let s = outer_rect.snap(self.scale);
        let ow = snap_stroke(2.0, self.scale);
        let iw = snap_stroke(1.0, self.scale);
        let outer_rr = inset_rounded_rect(s, outer_radius, ow * 0.5);
        let inner_rr = inset_rounded_rect(s, outer_radius, ow + iw * 0.5);
        let oc = outer_color.to_d2d();
        let ic = inner_color.to_d2d();
        // SAFETY: Called within an active BeginDraw..EndDraw pass.
        unsafe {
            self.brush.SetColor(&oc);
            self.d2d.DrawRoundedRectangle(&outer_rr, self.brush, ow, ptr::null_mut());
            self.brush.SetColor(&ic);
            self.d2d.DrawRoundedRectangle(&inner_rr, self.brush, iw, ptr::null_mut());
        }
    }

    pub(crate) fn with_opacity<R>(&self, bounds: Rect, opacity: f32, f: impl FnOnce() -> R) -> R {
        if opacity >= 0.999 {
            return f();
        }
        // Explicitly initialize maskTransform to identity (Default leaves zeros and breaks D2D 1.1 PushLayer).
        let params = D2D1_LAYER_PARAMETERS1 {
            contentBounds: d2d_rect(bounds),
            geometricMask: std::ptr::null_mut(),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: translate_matrix(0.0, 0.0),
            opacity: clamp_f32(opacity, 0.0, 1.0),
            opacityBrush: std::ptr::null_mut(),
            layerOptions: D2D1_LAYER_OPTIONS1_NONE,
        };
        // SAFETY: LayerGuard guarantees PopLayer runs on return or unwind.
        unsafe {
            self.d2d.PushLayer(&params, ptr::null_mut());
        }
        let _guard = LayerGuard(self.d2d);
        f()
    }

    fn with_local_transform<R>(&self, local: Matrix3x2, f: impl FnOnce() -> R) -> R {
        let prev = self.transform.get();
        let next = mul_matrix(local, prev);
        self.transform.set(next);
        // SAFETY: TransformGuard restores `prev` on return or unwind within BeginDraw..EndDraw.
        unsafe {
            self.d2d.SetTransform(&next);
        }
        let _guard = TransformGuard {
            d2d: self.d2d,
            slot: &self.transform,
            prev,
        };
        f()
    }

    pub(crate) fn with_scale_around<R>(&self, cx: f32, cy: f32, s: f32, f: impl FnOnce() -> R) -> R {
        self.with_scale_xy_around(cx, cy, s, s, f)
    }

    pub(crate) fn with_scale_xy_around<R>(
        &self,
        cx: f32,
        cy: f32,
        sx: f32,
        sy: f32,
        f: impl FnOnce() -> R,
    ) -> R {
        if (sx - 1.0).abs() <= 0.0005 && (sy - 1.0).abs() <= 0.0005 {
            return f();
        }
        let local = Matrix3x2 {
            m11: sx,
            m12: 0.0,
            m21: 0.0,
            m22: sy,
            m31: cx * (1.0 - sx),
            m32: cy * (1.0 - sy),
        };
        self.with_local_transform(local, f)
    }

    pub(crate) fn with_translate<R>(&self, dx: f32, dy: f32, f: impl FnOnce() -> R) -> R {
        if dx.abs() <= 0.01 && dy.abs() <= 0.01 {
            return f();
        }
        self.with_local_transform(translate_matrix(dx, dy), f)
    }

    pub(crate) fn draw_shadow(
        &self,
        card: Rect,
        elevation: ShadowElevation,
        is_dark: bool,
        high_contrast: bool,
    ) {
        if high_contrast || card.w <= 0.0 || card.h <= 0.0 {
            return;
        }
        let sh = match self.dev.shadow(elevation, is_dark) {
            Ok(Some(sh)) => sh,
            Ok(None) => return,
            Err(err) => {
                if self.error.get().is_none() {
                    self.error.set(Some(err));
                }
                return;
            }
        };

        let dst_x0 = card.x - sh.pad_left;
        let dst_y0 = card.y - sh.pad_top;
        let dst_x3 = card.right() + sh.pad_right;
        let dst_y3 = card.bottom() + sh.pad_bottom;

        // Scale insets proportionally when card dimensions are shorter than opposing corner insets.
        let scale_axis = |avail: f32, lo: f32, hi: f32| -> (f32, f32, f32, f32) {
            let sum = lo + hi;
            if avail < sum && sum > 0.0 {
                let ratio = avail / sum;
                let a = lo * ratio;
                (a, avail - a, lo * ratio, hi * ratio)
            } else {
                (lo, hi, lo, hi)
            }
        };
        let (left_i, right_i, src_left_i, src_right_i) =
            scale_axis((dst_x3 - dst_x0).max(0.0), sh.inset_left, sh.inset_right);
        let (top_i, bot_i, src_top_i, src_bot_i) =
            scale_axis((dst_y3 - dst_y0).max(0.0), sh.inset_top, sh.inset_bottom);
        let dst_x1 = dst_x0 + left_i;
        let dst_x2 = dst_x3 - right_i;
        let dst_y1 = dst_y0 + top_i;
        let dst_y2 = dst_y3 - bot_i;

        let src_x = [0.0, src_left_i, sh.tex_w - src_right_i, sh.tex_w];
        let src_y = [0.0, src_top_i, sh.tex_h - src_bot_i, sh.tex_h];
        let dst_x = [dst_x0, dst_x1, dst_x2, dst_x3];
        let dst_y = [dst_y0, dst_y1, dst_y2, dst_y3];

        // SAFETY: Draw 8 perimeter 9-slice cells skipping interior center cell (1, 1).
        unsafe {
            for row in 0..3 {
                for col in 0..3 {
                    if row == 1 && col == 1 {
                        continue;
                    }
                    let d = D2D_RECT_F {
                        left: dst_x[col],
                        top: dst_y[row],
                        right: dst_x[col + 1],
                        bottom: dst_y[row + 1],
                    };
                    let s = D2D_RECT_F {
                        left: src_x[col],
                        top: src_y[row],
                        right: src_x[col + 1],
                        bottom: src_y[row + 1],
                    };
                    if d.right > d.left && d.bottom > d.top && s.right > s.left && s.bottom > s.top {
                        self.d2d.DrawBitmap(
                            &sh.bitmap,
                            &d,
                            1.0,
                            D2D1_INTERPOLATION_MODE_LINEAR,
                            &s,
                            ptr::null(),
                        );
                    }
                }
            }
        }
    }
}
