use std::cell::{Cell, OnceCell};
use std::ptr;
use std::rc::Rc;

use crate::geom::{RectPx, clamp_dpi, clamp_f32, dpi_scale};
use crate::gfx::{Error, Result};
use crate::platform::win32::{
    D2D1CreateFactory, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BITMAP_OPTIONS_NONE,
    D2D1_BITMAP_PROPERTIES1, D2D1_COLOR_F, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_PIXEL_FORMAT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
    D2D1_UNIT_MODE_DIPS, D2DERR_RECREATE_TARGET, D2D_RECT_F, D2D_SIZE_U, D3D11CreateDevice,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
    DCompositionCreateDevice2, DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_FORMAT_B8G8R8A8_UNORM, ID2D1Bitmap1, ID2D1Device,
    ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush, ID3D11Device,
    IDCompositionDesktopDevice, IDCompositionEffectGroup, IDCompositionSurface,
    IDCompositionTarget, IDCompositionVisual, IDXGIDevice, POINT, RECT,
};
use crate::platform::core::WindowHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShadowElevation {
    Z16R4 = 0,
    Z16R8 = 1,
    Z32R8 = 2,
    Z40R8 = 3,
    Z128R8 = 4,
}

impl ShadowElevation {
    const fn params(self) -> (f32, f32) {
        match self {
            Self::Z16R4 => (16.0, 4.0),
            Self::Z16R8 => (16.0, 8.0),
            Self::Z32R8 => (32.0, 8.0),
            Self::Z40R8 => (40.0, 8.0),
            Self::Z128R8 => (128.0, 8.0),
        }
    }

    const fn slot(self, is_dark: bool) -> usize {
        (self as usize) * 2 + is_dark as usize
    }
}

pub(super) struct Shadow9Slice {
    pub(super) bitmap: ID2D1Bitmap1,
    pub(super) tex_w: f32,
    pub(super) tex_h: f32,
    pub(super) pad_left: f32,
    pub(super) pad_top: f32,
    pub(super) pad_right: f32,
    pub(super) pad_bottom: f32,
    pub(super) inset_left: f32,
    pub(super) inset_top: f32,
    pub(super) inset_right: f32,
    pub(super) inset_bottom: f32,
}

fn rounded_rect_sdf(x: f32, y: f32, l: f32, t: f32, r: f32, b: f32, rad: f32) -> f32 {
    let cx = (l + r) * 0.5;
    let cy = (t + b) * 0.5;
    let hx = ((r - l) * 0.5 - rad).max(0.0);
    let hy = ((b - t) * 0.5 - rad).max(0.0);
    let qx = (x - cx).abs() - hx;
    let qy = (y - cy).abs() - hy;
    let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    out + inside - rad
}

fn gaussian_kernel(sigma: f32, radius: usize) -> Vec<f32> {
    let mut k = vec![0.0f32; radius * 2 + 1];
    let inv2s2 = 1.0 / (2.0 * sigma * sigma);
    let mut sum = 0.0f32;
    for (i, slot) in k.iter_mut().enumerate() {
        let d = i as f32 - radius as f32;
        let w = (-d * d * inv2s2).exp();
        *slot = w;
        sum += w;
    }
    if sum > 0.0 {
        for w in &mut k {
            *w /= sum;
        }
    }
    k
}

fn blur_separable(src: &[f32], w: usize, h: usize, sigma: f32, radius: usize) -> Vec<f32> {
    let kernel = gaussian_kernel(sigma, radius);
    let mut tmp = vec![0.0f32; w * h];
    let r = radius as isize;
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = 0.0f32;
            for (ki, &kw) in kernel.iter().enumerate() {
                let sx = x as isize + ki as isize - r;
                if sx >= 0 && sx < w as isize {
                    acc += src[row + sx as usize] * kw;
                }
            }
            tmp[row + x] = acc;
        }
    }
    let mut dst = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0f32;
            for (ki, &kw) in kernel.iter().enumerate() {
                let sy = y as isize + ki as isize - r;
                if sy >= 0 && sy < h as isize {
                    acc += tmp[sy as usize * w + x] * kw;
                }
            }
            dst[y * w + x] = acc;
        }
    }
    dst
}

fn build_shadow_9slice(d2d: &ID2D1DeviceContext, z: f32, radius: f32, is_dark: bool) -> Result<Shadow9Slice> {
    let e = (z * 0.5).min(64.0);
    let y1 = e * 0.5;
    let sigma1 = ((e + 1.0) / 6.0).max(0.5);
    let alpha1 = if e <= 16.0 {
        if is_dark { 0.26 } else { (e / 100.0 + 0.06).min(0.14) }
    } else if is_dark {
        0.37
    } else {
        0.19
    };
    let blur_r1 = (3.0 * sigma1).ceil() as usize;

    let has_contact = e > 16.0;
    let sigma2 = ((e / 3.0 + 1.0) / 6.0).max(0.5);
    let y2 = 2.0f32;
    let alpha2 = if is_dark { 0.37 } else { 0.15 };
    let blur_r2 = (3.0 * sigma2).ceil() as usize;

    let corner = radius.ceil() as usize;
    let core = 4usize;
    let card_w = corner * 2 + core;
    let card_h = corner * 2 + core;

    let pad_left = blur_r1 + 1;
    let pad_right = blur_r1 + 1;
    let pad_top_1 = (blur_r1 as isize - y1.floor() as isize).max(0) as usize;
    let pad_top_2 = if has_contact {
        (blur_r2 as isize - y2.floor() as isize).max(0) as usize
    } else {
        0
    };
    let pad_top = pad_top_1.max(pad_top_2) + 2;
    let pad_bottom = blur_r1 + y1.ceil() as usize + 1;

    let tex_w = pad_left + card_w + pad_right;
    let tex_h = pad_top + card_h + pad_bottom;

    let rasterize = |y_off: f32| -> Vec<f32> {
        let l = pad_left as f32 + 1.0;
        let t = pad_top as f32 + 1.0 + y_off;
        let r = (pad_left + card_w) as f32 - 1.0;
        let b = (pad_top + card_h) as f32 - 1.0 + y_off;
        let rad = (radius - 1.0).max(0.0);
        let mut buf = vec![0.0f32; tex_w * tex_h];
        for y in 0..tex_h {
            let py = y as f32 + 0.5;
            for x in 0..tex_w {
                let px = x as f32 + 0.5;
                let sd = rounded_rect_sdf(px, py, l, t, r, b, rad);
                buf[y * tex_w + x] = clamp_f32(0.5 - sd, 0.0, 1.0);
            }
        }
        buf
    };

    let l1 = blur_separable(&rasterize(y1), tex_w, tex_h, sigma1, blur_r1);
    let l2 = if has_contact {
        Some(blur_separable(&rasterize(y2), tex_w, tex_h, sigma2, blur_r2))
    } else {
        None
    };

    let mut pixels = vec![0u8; tex_w * tex_h * 4];
    for i in 0..(tex_w * tex_h) {
        let a1 = clamp_f32(l1[i] * alpha1, 0.0, 1.0);
        let a = if let Some(ref b2) = l2 {
            let a2 = clamp_f32(b2[i] * alpha2, 0.0, 1.0);
            1.0 - (1.0 - a1) * (1.0 - a2)
        } else {
            a1
        };
        // Premultiplied black: B=0, G=0, R=0, A=alpha.
        pixels[i * 4 + 3] = clamp_f32((a * 255.0).round(), 0.0, 255.0) as u8;
    }

    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    let size = D2D_SIZE_U {
        width: tex_w as u32,
        height: tex_h as u32,
    };
    // SAFETY: `pixels` holds `tex_w * tex_h * 4` premultiplied BGRA8 bytes matching `size` and pitch.
    let bitmap = unsafe {
        d2d.CreateBitmap(size, pixels.as_ptr().cast(), (tex_w * 4) as u32, &props)?
    };

    Ok(Shadow9Slice {
        bitmap,
        tex_w: tex_w as f32,
        tex_h: tex_h as f32,
        pad_left: pad_left as f32,
        pad_top: pad_top as f32,
        pad_right: pad_right as f32,
        pad_bottom: pad_bottom as f32,
        inset_left: (pad_left + corner) as f32,
        inset_top: (pad_top + corner) as f32,
        inset_right: (pad_right + corner) as f32,
        inset_bottom: (pad_bottom + corner) as f32,
    })
}

// Fields are ordered child-before-parent so Rust drops dependent COM objects before devices/factories.
pub(super) struct DeviceResources {
    shadows: [OnceCell<Option<Shadow9Slice>>; 10],
    brush: ID2D1SolidColorBrush,
    dcomp_device: IDCompositionDesktopDevice,
    d2d_resource_ctx: ID2D1DeviceContext,
    _d2d_device: ID2D1Device,
    _d2d_factory: ID2D1Factory1,
    d3d_device: ID3D11Device,
    max_bitmap_size: u32,
}

impl DeviceResources {
    pub(super) fn brush(&self) -> &ID2D1SolidColorBrush {
        &self.brush
    }

    pub(super) fn is_device_lost(&self, err: &Error) -> bool {
        // SAFETY: Querying device removal status on a live ID3D11Device is safe.
        if unsafe { self.d3d_device.GetDeviceRemovedReason() }.is_err() {
            return true;
        }
        matches!(
            err.win32_code(),
            D2DERR_RECREATE_TARGET | DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
        )
    }

    pub(super) fn shadow(
        &self,
        elevation: ShadowElevation,
        is_dark: bool,
    ) -> Result<Option<&Shadow9Slice>> {
        let cell = &self.shadows[elevation.slot(is_dark)];
        if let Some(cached) = cell.get() {
            return Ok(cached.as_ref());
        }
        let (z, radius) = elevation.params();
        match build_shadow_9slice(&self.d2d_resource_ctx, z, radius, is_dark) {
            Ok(sh) => {
                let _ = cell.set(Some(sh));
                Ok(cell.get().and_then(|o| o.as_ref()))
            }
            Err(err) if self.is_device_lost(&err) => Err(err),
            Err(_) => {
                let _ = cell.set(None);
                Ok(None)
            }
        }
    }

    fn new() -> Result<Self> {
        // SAFETY: Creating a D3D11 device on hardware with WARP software fallback.
        let d3d_device = unsafe {
            D3D11CreateDevice(D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_BGRA_SUPPORT)
                .or_else(|_| {
                    D3D11CreateDevice(D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT)
                })?
        };
        let dxgi_device: IDXGIDevice = d3d_device.cast()?;

        // SAFETY: Creating single-threaded D2D1.1 factory/device, helper resource context, DComp2 desktop device, and shared brush.
        let (d2d_factory, d2d_device, d2d_resource_ctx, dcomp_device, brush, max_bitmap_size) =
            unsafe {
                let d2d_factory: ID2D1Factory1 =
                    D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED)?;
                let d2d_device = d2d_factory.CreateDevice(&dxgi_device)?;
                let d2d_resource_ctx =
                    d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
                let max_bitmap_size = d2d_resource_ctx.GetMaximumBitmapSize().max(1);
                let dcomp_device: IDCompositionDesktopDevice =
                    DCompositionCreateDevice2(&d2d_device)?;
                let zero = D2D1_COLOR_F::default();
                let brush = d2d_resource_ctx.CreateSolidColorBrush(&zero, ptr::null())?;
                (
                    d2d_factory,
                    d2d_device,
                    d2d_resource_ctx,
                    dcomp_device,
                    brush,
                    max_bitmap_size,
                )
            };

        Ok(Self {
            d3d_device,
            _d2d_factory: d2d_factory,
            _d2d_device: d2d_device,
            d2d_resource_ctx,
            dcomp_device,
            brush,
            max_bitmap_size,
            shadows: [const { OnceCell::new() }; 10],
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResizePolicy {
    Exact,
    Overallocate,
}

pub(crate) struct WindowSurface {
    dcomp_target: IDCompositionTarget,
    dcomp_visual: IDCompositionVisual,
    surface: IDCompositionSurface,
    effect_group: Option<IDCompositionEffectGroup>,
    dcomp_dirty: Rc<Cell<bool>>,
    alloc_w: u32,
    alloc_h: u32,
    view_w: u32,
    view_h: u32,
    dpi: u32,
    initialized: bool,
    surface_gen: u64,
}

impl Drop for WindowSurface {
    fn drop(&mut self) {
        // SAFETY: Detach target/content/effect before releasing COM objects on the shared DComp device.
        unsafe {
            let _ = self.dcomp_target.SetRoot(None);
            let _ = self.dcomp_visual.SetContent(None);
            let _ = self.dcomp_visual.SetEffect(None);
        }
        self.dcomp_dirty.set(true);
    }
}

impl WindowSurface {
    pub(crate) fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub(crate) fn surface_gen(&self) -> u64 {
        self.surface_gen
    }
}

fn round_up_256(px: u32) -> u32 {
    px.checked_next_multiple_of(256).unwrap_or(u32::MAX)
}

pub(super) struct SurfaceDrawGuard<'a> {
    surface: &'a mut WindowSurface,
    d2d_ctx: Option<ID2D1DeviceContext>,
    scale: f32,
    base_offset: (f32, f32),
    full_surface: bool,
}

impl<'a> SurfaceDrawGuard<'a> {
    pub(super) fn ctx(&self) -> &ID2D1DeviceContext {
        self.d2d_ctx.as_ref().expect("d2d_ctx live before finish")
    }

    pub(super) fn scale(&self) -> f32 {
        self.scale
    }

    pub(super) fn base_offset(&self) -> (f32, f32) {
        self.base_offset
    }

    pub(super) fn finish(mut self, gpu: &Gpu) -> Result<()> {
        // Drop the transient ID2D1DeviceContext strictly BEFORE calling IDCompositionSurface::EndDraw.
        drop(self.d2d_ctx.take());
        // SAFETY: `d2d_ctx` has been released and BeginDraw succeeded on `self.surface`.
        unsafe { self.surface.surface.EndDraw()? };
        if self.full_surface {
            self.surface.initialized = true;
        }
        gpu.mark_dcomp_dirty();
        Ok(())
    }
}

impl Drop for SurfaceDrawGuard<'_> {
    fn drop(&mut self) {
        if self.d2d_ctx.take().is_some() {
            // SAFETY: Unwind cleanup drops `d2d_ctx` first, then closes the active BeginDraw bracket.
            let _ = unsafe { self.surface.surface.EndDraw() };
        }
    }
}

pub(crate) struct Gpu {
    dev: DeviceResources,
    next_surface_gen: Cell<u64>,
    dcomp_dirty: Rc<Cell<bool>>,
}

impl Gpu {
    pub(crate) fn new() -> Result<Self> {
        let dev = DeviceResources::new()?;
        Ok(Self {
            dev,
            next_surface_gen: Cell::new(1),
            dcomp_dirty: Rc::new(Cell::new(false)),
        })
    }

    fn alloc_surface_gen(&self) -> u64 {
        let id = self.next_surface_gen.get();
        self.next_surface_gen.set(id.wrapping_add(1).max(1));
        id
    }

    fn clamp_size(&self, width_px: u32, height_px: u32) -> (u32, u32) {
        let max_sz = self.dev.max_bitmap_size;
        (width_px.clamp(1, max_sz), height_px.clamp(1, max_sz))
    }

    pub(crate) fn surface_matches(
        &self,
        s: &WindowSurface,
        width_px: u32,
        height_px: u32,
        dpi: u32,
        policy: ResizePolicy,
    ) -> bool {
        let (w, h) = self.clamp_size(width_px, height_px);
        s.view_w == w
            && s.view_h == h
            && s.dpi == clamp_dpi(dpi)
            && (policy == ResizePolicy::Overallocate || (s.alloc_w == w && s.alloc_h == h))
    }

    pub(crate) fn create_surface(
        &self,
        hwnd: WindowHandle,
        width_px: u32,
        height_px: u32,
        dpi: u32,
    ) -> Result<WindowSurface> {
        let (w, h) = self.clamp_size(width_px, height_px);
        let dpi = clamp_dpi(dpi);

        // SAFETY: Stage DComp target/visual/surface on a live HWND without committing until Frame 0 is drawn.
        unsafe {
            let surface = self.dev.dcomp_device.CreateSurface(
                w,
                h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_ALPHA_MODE_PREMULTIPLIED,
            )?;
            let target = self
                .dev
                .dcomp_device
                .CreateTargetForHwnd(hwnd.to_hwnd(), true)?;
            let visual = self.dev.dcomp_device.CreateVisual()?;
            visual.SetContent(Some(&surface))?;
            target.SetRoot(Some(&visual))?;
            self.dcomp_dirty.set(true);

            Ok(WindowSurface {
                dcomp_target: target,
                dcomp_visual: visual,
                surface,
                effect_group: None,
                dcomp_dirty: Rc::clone(&self.dcomp_dirty),
                alloc_w: w,
                alloc_h: h,
                view_w: w,
                view_h: h,
                dpi,
                initialized: false,
                surface_gen: self.alloc_surface_gen(),
            })
        }
    }

    pub(crate) fn resize_surface(
        &self,
        surface: &mut Option<WindowSurface>,
        hwnd: WindowHandle,
        width_px: u32,
        height_px: u32,
        dpi: u32,
        policy: ResizePolicy,
    ) -> Result<()> {
        let (w, h) = self.clamp_size(width_px, height_px);
        let dpi = clamp_dpi(dpi);

        let Some(s) = surface.as_mut() else {
            *surface = Some(self.create_surface(hwnd, w, h, dpi)?);
            return Ok(());
        };
        if self.surface_matches(s, w, h, dpi, policy) {
            return Ok(());
        }

        let max_sz = self.dev.max_bitmap_size;
        let (target_alloc_w, target_alloc_h) = match policy {
            ResizePolicy::Overallocate => {
                if w <= s.alloc_w && h <= s.alloc_h {
                    (s.alloc_w, s.alloc_h)
                } else {
                    (round_up_256(w).min(max_sz), round_up_256(h).min(max_sz))
                }
            }
            ResizePolicy::Exact => (w, h),
        };

        // Stage reallocation locally so fields only commit after SetContent and clip calls succeed.
        let mut staged_new = None;
        // SAFETY: DirectComposition surface reallocation and visual clip update on the UI thread.
        let res: Result<()> = unsafe {
            if target_alloc_w != s.alloc_w || target_alloc_h != s.alloc_h {
                let new_surf = self.dev.dcomp_device.CreateSurface(
                    target_alloc_w,
                    target_alloc_h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_ALPHA_MODE_PREMULTIPLIED,
                )?;
                s.dcomp_visual.SetContent(Some(&new_surf))?;
                self.dcomp_dirty.set(true);
                staged_new = Some(new_surf);
            }
            if w < target_alloc_w || h < target_alloc_h {
                let clip = D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: w as f32,
                    bottom: h as f32,
                };
                s.dcomp_visual.SetClipRect(&clip)?;
            } else {
                s.dcomp_visual.ClearClip()?;
            }
            Ok(())
        };

        match res {
            Ok(()) => {
                if let Some(new_surf) = staged_new {
                    s.surface = new_surf;
                    s.alloc_w = target_alloc_w;
                    s.alloc_h = target_alloc_h;
                    s.initialized = false;
                    s.surface_gen = self.alloc_surface_gen();
                }
                s.view_w = w;
                s.view_h = h;
                s.dpi = dpi;
                self.dcomp_dirty.set(true);
                Ok(())
            }
            Err(err) if self.is_device_lost(&err) => Err(err),
            Err(_) => {
                if surface.take().is_some() {
                    // Commit old target teardown before creating a new target on the same HWND.
                    let _ = self.commit();
                }
                *surface = Some(self.create_surface(hwnd, w, h, dpi)?);
                Ok(())
            }
        }
    }

    pub(super) fn resources(&self) -> &DeviceResources {
        &self.dev
    }

    pub(super) fn mark_dcomp_dirty(&self) {
        self.dcomp_dirty.set(true);
    }

    pub(super) fn begin_draw<'a>(
        &self,
        surface: &'a mut WindowSurface,
        dirty_px: Option<RectPx>,
    ) -> Result<Option<SurfaceDrawGuard<'a>>> {
        // Non-virtual IDCompositionSurface requires the first BeginDraw to cover the full surface.
        let update_rect = dirty_px.or_else(|| {
            (surface.view_w < surface.alloc_w || surface.view_h < surface.alloc_h).then_some(
                RectPx::new(0, 0, surface.view_w as i32, surface.view_h as i32),
            )
        });
        let effective_rect = if !surface.initialized {
            None
        } else if let Some(r) = update_rect {
            let max_w = surface.alloc_w as i32;
            let max_h = surface.alloc_h as i32;
            let l = r.left.clamp(0, max_w);
            let t = r.top.clamp(0, max_h);
            let ri = r.right.clamp(0, max_w);
            let b = r.bottom.clamp(0, max_h);
            if ri <= l || b <= t {
                return Ok(None);
            }
            Some(RECT {
                left: l,
                top: t,
                right: ri,
                bottom: b,
            })
        } else {
            None
        };

        let mut offset = POINT::default();
        let rect_ptr = effective_rect.as_ref().map(|r| r as *const RECT);
        // SAFETY: BeginDraw begins D2D drawing on this surface; SurfaceDrawGuard guarantees d2d_ctx drops before EndDraw.
        let d2d_ctx: ID2D1DeviceContext =
            unsafe { surface.surface.BeginDraw(rect_ptr, &mut offset)? };
        let dpi_f = surface.dpi as f32;
        let scale = dpi_scale(surface.dpi);
        let (rect_l, rect_t) = effective_rect.map_or((0, 0), |r| (r.left, r.top));
        let base_offset = (
            (offset.x - rect_l) as f32 / scale,
            (offset.y - rect_t) as f32 / scale,
        );
        // SAFETY: Configure per-frame state on DComp's transient ID2D1DeviceContext (defaults reset each BeginDraw).
        unsafe {
            d2d_ctx.SetDpi(dpi_f, dpi_f);
            d2d_ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            d2d_ctx.SetUnitMode(D2D1_UNIT_MODE_DIPS);
        }

        Ok(Some(SurfaceDrawGuard {
            surface,
            d2d_ctx: Some(d2d_ctx),
            scale,
            base_offset,
            full_surface: effective_rect.is_none(),
        }))
    }

    pub(crate) fn set_surface_opacity(&self, surface: &mut WindowSurface, alpha: f32) -> Result<()> {
        let alpha = clamp_f32(alpha, 0.0, 1.0);
        if alpha >= 0.999 && surface.effect_group.is_none() {
            return Ok(());
        }
        // SAFETY: `effect_group` is owned inside `WindowSurface` alongside `dcomp_visual` on the same DComp device.
        unsafe {
            let group = match surface.effect_group {
                Some(ref g) => g,
                None => {
                    let g = self.dev.dcomp_device.CreateEffectGroup()?;
                    surface.dcomp_visual.SetEffect(Some(&g))?;
                    surface.effect_group.insert(g)
                }
            };
            group.SetOpacity(alpha)?;
        }
        self.dcomp_dirty.set(true);
        Ok(())
    }

    pub(crate) fn commit(&self) -> Result<()> {
        if !self.dcomp_dirty.replace(false) {
            return Ok(());
        }
        // SAFETY: Commits staged visual tree and IDCompositionSurface updates atomically.
        unsafe { Ok(self.dev.dcomp_device.Commit()?) }
    }

    pub(crate) fn commit_and_wait(&self) -> Result<()> {
        self.dcomp_dirty.set(false);
        // SAFETY: Commits staged updates and blocks until DWM ingests the batch.
        unsafe {
            self.dev.dcomp_device.Commit()?;
            Ok(self.dev.dcomp_device.WaitForCommitCompletion()?)
        }
    }

    pub(crate) fn is_device_lost(&self, err: &Error) -> bool {
        self.dev.is_device_lost(err)
    }

    // Caller must drop all WindowSurfaces before calling recover(). DirectWrite survives intact.
    pub(crate) fn recover(&mut self) -> Result<()> {
        self.dev = DeviceResources::new()?;
        self.dcomp_dirty = Rc::new(Cell::new(false));
        Ok(())
    }
}
