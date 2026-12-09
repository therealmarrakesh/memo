use std::time::Instant;

use crate::geom::{PointPx, Rect, RectPx, clamp_dpi, dpi_scale, round_htz};
use crate::gfx::{Gpu, ResizePolicy, Result as GfxResult};
use crate::platform::core::WindowHandle;
use crate::platform::os::monitor_info_at_point;
use crate::ui::menu::KeyTipBadge;
use crate::ui::overlay::{
    CachedTooltipLayout, TooltipController, compute_keytips_layout, compute_tooltip_layout,
    paint_keytips, paint_tooltip,
};
use crate::ui::theme::Theme;
use crate::ui::window_ui::WindowPaintState;
use crate::ui::{ChromeMetrics, PaintDirty};

use super::model::{KeyTipsCache, KeyTipsOverlay, OverlayPopup, OverlayPresent};
use super::state::{App, AppCtx, Window};

enum PrepareOutcome {
    Ready { doc_caret_rect: Option<Rect> },
    Skip,
    DeviceLost,
}

// --- Overlay Popup GPU Presentation ---

pub(super) struct KeyTipsPresentParams<'a> {
    pub owner_hwnd: WindowHandle,
    pub badges: &'a [KeyTipBadge],
    pub origin: PointPx,
    pub owner_dpi: u32,
    pub gpu: &'a Gpu,
    pub theme: Theme<'a>,
    pub palette_rev: u64,
}

pub(super) fn prepare_keytips_gpu(
    kt: &mut KeyTipsOverlay,
    p: KeyTipsPresentParams<'_>,
) -> GfxResult<OverlayPresent> {
    if p.badges.is_empty() {
        return Ok(kt.overlay.take_hide_op());
    }
    let owner_dpi = clamp_dpi(p.owner_dpi);
    let cur_gen = kt.overlay.surface_gen();
    if kt.overlay.is_os_visible()
        && cur_gen != 0
        && let Some(ref c) = kt.cache
        && c.owner_hwnd == p.owner_hwnd
        && c.owner_origin_px == p.origin
        && c.owner_dpi == owner_dpi
        && c.palette_rev == p.palette_rev
        && c.surface_gen == cur_gen
        && c.badges == p.badges
    {
        return Ok(OverlayPresent::None);
    }

    let scale = dpi_scale(owner_dpi);
    let Some(layout) = compute_keytips_layout(p.badges, p.origin, scale) else {
        return Ok(kt.overlay.take_hide_op());
    };

    kt.cache = None;
    let (shown_gen, op) = kt.overlay.prepare_present(
        p.gpu,
        layout.overlay_rect_px,
        owner_dpi,
        1.0,
        |_| true,
        |ctx| paint_keytips(ctx, p.badges, layout, p.theme),
    )?;
    kt.cache = shown_gen.map(|surface_gen| KeyTipsCache {
        owner_hwnd: p.owner_hwnd,
        owner_origin_px: p.origin,
        owner_dpi,
        palette_rev: p.palette_rev,
        surface_gen,
        badges: p.badges.to_vec(),
    });
    Ok(op)
}

pub(super) fn prepare_tooltip_gpu(
    tt: &mut TooltipController,
    overlay: &mut OverlayPopup,
    gpu: &Gpu,
    theme: Theme<'_>,
    palette_rev: u64,
    now: Instant,
) -> GfxResult<OverlayPresent> {
    let Some(ref mut act) = tt.active else {
        return Ok(overlay.take_hide_op());
    };
    let alpha = act.fade.alpha(now);
    if alpha <= 0.001 {
        return Ok(overlay.take_hide_op());
    }

    // Measure & clamp using monitor_at(entry_px) DPI and work area.
    let mon = monitor_info_at_point(act.entry_px);
    let (work, mon_dpi) = (mon.work, mon.dpi);
    if act.cached.as_ref().is_none_or(|c| c.mon_dpi != mon_dpi) {
        let scale = dpi_scale(mon_dpi);
        let Some(layout) =
            compute_tooltip_layout(&act.text, act.entry_px, work, scale, theme.fonts)
        else {
            return Ok(OverlayPresent::None);
        };
        act.cached = Some(CachedTooltipLayout {
            mon_dpi,
            layout,
            rendered_key: None,
        });
    }
    let Some(ref mut cached) = act.cached else {
        return Ok(OverlayPresent::None);
    };
    let ov_rect = cached.layout.overlay_rect_px;
    let rendered_key = cached.rendered_key;
    let layout = &cached.layout;

    let (shown_gen, op) = overlay.prepare_present(
        gpu,
        ov_rect,
        mon_dpi,
        alpha,
        |surf_gen| rendered_key != Some((palette_rev, surf_gen)),
        |ctx| paint_tooltip(ctx, layout, theme),
    )?;
    if let Some(surf_gen) = shown_gen {
        cached.rendered_key = Some((palette_rev, surf_gen));
    }
    Ok(op)
}

// --- Main Window Painting & Device-Lost Recovery ---

pub(super) fn recover_gpu_all(app: &mut App, gpu_recovered: &mut bool) {
    let allow_recover = !std::mem::replace(gpu_recovered, true);
    // Drop all main, overlay, and deferred PendingDestroy GPU surfaces before recreating
    // the device. Never call DestroyWindow or drop PendingDestroy HWND records while APP is borrowed.
    for win in &mut app.windows {
        win.os.surface = None;
    }
    app.ctx.overlays.keytips.overlay.drop_surface();
    app.ctx.overlays.tooltip_overlay.drop_surface();
    for pd in &mut app.ctx.deferred_destroys {
        pd.drop_surfaces();
    }
    if allow_recover && app.ctx.res.gpu.recover().is_ok() {
        for win in &mut app.windows {
            win.os.painted_this_vsync = false;
            win.os.dirty.mark_paint();
        }
    }
}

pub(super) fn repaint_all_visible_no_recover(app: &mut App) {
    for win in &mut app.windows {
        if win.os.minimized {
            continue;
        }
        win.os.dirty = PaintDirty::None;
        let _ = paint_window_dirty(win, &mut app.ctx, PaintDirty::Full);
    }
}

fn commit_and_wait_in_app(app: &mut App, gpu_recovered: &mut bool) {
    if app.ctx.res.gpu.commit_and_wait().is_err() {
        let can_retry = !*gpu_recovered;
        recover_gpu_all(app, gpu_recovered);
        if can_retry {
            repaint_all_visible_no_recover(app);
            let _ = app.ctx.res.gpu.commit_and_wait();
        }
    }
}

pub(super) fn paint_and_commit_blocking(
    app: &mut App,
    hwnd: WindowHandle,
    gpu_recovered: &mut bool,
) {
    let lost = app
        .window_ctx_mut(hwnd)
        .is_some_and(|(win, ctx)| paint_window_dirty(win, ctx, PaintDirty::Full));
    if lost {
        recover_gpu_all(app, gpu_recovered);
        repaint_all_visible_no_recover(app);
    } else if *gpu_recovered {
        repaint_all_visible_no_recover(app);
    }
    commit_and_wait_in_app(app, gpu_recovered);
}

fn prepare_window(win: &mut Window, ctx: &mut AppCtx) -> PrepareOutcome {
    if win.os.minimized || win.os.width_px == 0 || win.os.height_px == 0 {
        return PrepareOutcome::Skip;
    }

    win.update_chrome_metrics(&ctx.res.fonts, ctx.prefs.show_status_bar);

    // Defer surface resize/bucket growth to prepare/paint time so resize is paired atomically with Commit().
    let policy = if win.os.in_modal_loop {
        ResizePolicy::Overallocate
    } else {
        ResizePolicy::Exact
    };
    let needs_resize = win.os.surface.as_ref().is_none_or(|s| {
        !ctx.res
            .gpu
            .surface_matches(s, win.os.width_px, win.os.height_px, win.os.dpi, policy)
    });
    if needs_resize {
        let w_dip = win.width_dip();
        win.tabs.snap_animations(w_dip);
        if let Err(err) = ctx.res.gpu.resize_surface(
            &mut win.os.surface,
            win.os.hwnd,
            win.os.width_px,
            win.os.height_px,
            win.os.dpi,
            policy,
        ) {
            return if ctx.res.gpu.is_device_lost(&err) {
                PrepareOutcome::DeviceLost
            } else {
                PrepareOutcome::Skip
            };
        }
    }

    let area = win.editor_area(ctx.prefs.show_status_bar);
    win.active_editor_mut().sync_viewport_resize(area);
    win.active_editor_mut().ensure_caret_wrapped();
    win.active_editor_mut().prepare_visible();
    win.sync_derived_visuals(ctx);

    let view = win.view_ctx(ctx);
    let doc_caret_rect = win
        .ui
        .prepare_for_paint(&view, win.tabs.active_editor_mut());

    PrepareOutcome::Ready { doc_caret_rect }
}

fn draw_window_surface(
    win: &mut Window,
    ctx: &AppCtx,
    partial: Option<(RectPx, Rect)>,
    doc_caret_rect: Option<Rect>,
) -> bool {
    let (dirty_px, clip_dip) = match partial {
        Some((px, dip)) => (Some(px), Some(dip)),
        None => (None, None),
    };
    let Some(mut surface) = win.os.surface.take() else {
        return false;
    };
    let view = win.view_ctx(ctx);
    let palette = ctx.prefs.palette;
    let theme = Theme {
        pal: &palette,
        fonts: &ctx.res.fonts,
    };
    let tabs = &win.tabs;
    let ui = &win.ui;
    let res = ctx.res.gpu.paint_surface(&mut surface, dirty_px, |paint_ctx| {
        ui.paint(
            paint_ctx,
            &view,
            tabs,
            WindowPaintState {
                theme,
                doc_caret_rect,
                clip: clip_dip,
            },
            |t| (t.doc.display_name(), t.is_dirty()),
        );
    });
    win.os.surface = Some(surface);
    res.is_err_and(|err| ctx.res.gpu.is_device_lost(&err))
}

fn paint_window_full(win: &mut Window, ctx: &mut AppCtx) -> bool {
    match prepare_window(win, ctx) {
        PrepareOutcome::Ready { doc_caret_rect } => {
            draw_window_surface(win, ctx, None, doc_caret_rect)
        }
        PrepareOutcome::Skip => false,
        PrepareOutcome::DeviceLost => true,
    }
}

/// Returns `true` if a GPU device-lost error occurred and recovery is needed.
pub(super) fn paint_window_dirty(win: &mut Window, ctx: &mut AppCtx, dirty: PaintDirty) -> bool {
    match dirty {
        PaintDirty::None => return false,
        PaintDirty::Full => return paint_window_full(win, ctx),
        PaintDirty::TitleBar | PaintDirty::CaretBlink => {}
    }

    if win.os.minimized || win.os.width_px == 0 || win.os.height_px == 0 {
        return false;
    }
    if win.ui.has_visible_dialog()
        || win.ui.has_visible_popup_menu()
        || !win.surface_ready(&ctx.res.gpu)
    {
        return paint_window_full(win, ctx);
    }

    let (dirty_px, clip_dip, doc_caret_rect) = match dirty {
        PaintDirty::TitleBar => {
            let w_dip = win.width_dip();
            win.tabs.layout(w_dip, ctx.now);
            let scale = dpi_scale(win.os.dpi);
            let w_px = win.os.width_px as i32;
            let h_px = win.os.height_px as i32;
            // Snap bottom to exact chrome pixel boundary matching Rect::snap(scale) so menu bar is untouched.
            let bottom = (round_htz(ChromeMetrics::TITLE_BAR_H * scale) as i32).clamp(1, h_px);
            let dirty_px = RectPx::new(0, 0, w_px, bottom);
            let clip_dip = Rect::new(0.0, 0.0, w_px as f32 / scale, bottom as f32 / scale);
            (dirty_px, clip_dip, None)
        }
        PaintDirty::CaretBlink => {
            if !win.ui.is_caret_in_editor(win.has_native_dialog()) {
                return paint_window_full(win, ctx);
            }
            let scale = dpi_scale(win.os.dpi);
            let w_px = win.os.width_px;
            let h_px = win.os.height_px;
            let Some((dirty_px, clip_dip, curr_caret_rect)) = win
                .active_editor_mut()
                .compute_caret_partial_dirty(
                    ctx.prefs.os_metrics.caret_width_px,
                    scale,
                    w_px,
                    h_px,
                )
            else {
                return false;
            };
            (dirty_px, clip_dip, Some(curr_caret_rect))
        }
        PaintDirty::None | PaintDirty::Full => return false,
    };

    draw_window_surface(win, ctx, Some((dirty_px, clip_dip)), doc_caret_rect)
}
