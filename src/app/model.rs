use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::geom::{ClientRect, PointPx, RectPx, clamp_dpi, clamp_f32};
use crate::gfx::{Gpu, PaintCtx, ResizePolicy, Result as GfxResult, WindowSurface};
use crate::io::{Encoding, LineEnding, LoadedFile, clean_display_path};
use crate::platform::core::WindowHandle;
use crate::platform::overlay::{hide_overlay, position_overlay};
use crate::ui::chrome::StatusSnapshot;
use crate::ui::editor::Editor;
use crate::ui::menu::KeyTipBadge;
use crate::ui::tabs::{DetachedSlot, TabEntry};

use super::workers::{JobId, ShellJobId};

pub(super) const DEFAULT_MIN_W_DIP: f32 = 320.0;
pub(super) const DEFAULT_MIN_H_DIP: f32 = 200.0;
pub(super) const DEFAULT_MAX_W_DIP: f32 = 2213.0;
pub(super) const DEFAULT_MAX_H_DIP: f32 = 1107.0;
pub(super) const TEAR_OFF_ENTER_MOVE_MS: u32 = 400;

pub(super) use crate::ui::TabId;

#[derive(Clone, Debug)]
pub(super) struct SaveTarget {
    pub path: PathBuf,
    pub encoding: Encoding,
    pub line_ending: LineEnding,
    pub allow_lossy: bool,
    pub force_lossy_prompt: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) enum SaveState {
    #[default]
    Idle,
    InFlight {
        id: JobId,
        version: u64,
        target: SaveTarget,
        resave: bool,
        close_after: bool,
    },
    AwaitingLossy {
        target: SaveTarget,
        canonical_key: Vec<u16>,
        display_path: String,
        close_after: bool,
    },
    ReadyToClose,
}

#[derive(Clone, Debug)]
pub(super) struct FileIdentity {
    pub resolved_path: PathBuf,
    pub canonical_key: Vec<u16>,
    display_name: String,
    window_title: String,
    tooltip_path: String,
}

impl FileIdentity {
    pub(super) fn new(resolved_path: PathBuf, canonical_key: Vec<u16>) -> Self {
        let clean = clean_display_path(&resolved_path);
        let name = resolved_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| clean.clone());
        let window_title = format!("{name} - Memo");
        Self {
            resolved_path,
            canonical_key,
            display_name: name,
            window_title,
            tooltip_path: clean,
        }
    }
}

pub(super) struct TabDoc {
    pub saved_version: u64,
    pub encoding: Encoding,
    pub line_ending: LineEnding,
    pub mixed_eol: bool,
    pub lossy_decoded: bool,
    pub save_state: SaveState,
    identity: Option<FileIdentity>,
}

impl TabDoc {
    pub(super) fn new(saved_version: u64) -> Self {
        Self {
            saved_version,
            encoding: Encoding::Utf8,
            line_ending: LineEnding::CrLf,
            mixed_eol: false,
            lossy_decoded: false,
            save_state: SaveState::Idle,
            identity: None,
        }
    }

    pub(super) fn has_pending_save(&self) -> bool {
        matches!(
            self.save_state,
            SaveState::InFlight { .. } | SaveState::AwaitingLossy { .. }
        )
    }

    pub(super) fn mark_close_when_saved(&mut self) -> bool {
        match &mut self.save_state {
            SaveState::InFlight { close_after, .. }
            | SaveState::AwaitingLossy { close_after, .. } => {
                *close_after = true;
                true
            }
            SaveState::Idle | SaveState::ReadyToClose => false,
        }
    }

    pub(super) fn clear_close_after(&mut self) {
        match &mut self.save_state {
            SaveState::InFlight { close_after, .. }
            | SaveState::AwaitingLossy { close_after, .. } => {
                *close_after = false;
            }
            SaveState::ReadyToClose => self.save_state = SaveState::Idle,
            SaveState::Idle => {}
        }
    }

    pub(super) fn file_path(&self) -> Option<&Path> {
        self.identity.as_ref().map(|i| i.resolved_path.as_path())
    }

    pub(super) fn canonical_key(&self) -> Option<&[u16]> {
        self.identity.as_ref().map(|i| i.canonical_key.as_slice())
    }

    pub(super) fn mark_saved(
        &mut self,
        saved_version: u64,
        resolved_path: PathBuf,
        canonical_key: Vec<u16>,
        encoding: Encoding,
        line_ending: LineEnding,
    ) {
        self.saved_version = saved_version;
        self.identity = Some(FileIdentity::new(resolved_path, canonical_key));
        self.encoding = encoding;
        self.line_ending = line_ending;
        self.mixed_eol = false;
        self.lossy_decoded = false;
    }

    pub(super) fn tab_tooltip_path(&self) -> &str {
        self.identity
            .as_ref()
            .map_or("Untitled", |i| i.tooltip_path.as_str())
    }

    pub(super) fn display_name(&self) -> &str {
        self.identity
            .as_ref()
            .map_or("Untitled", |i| i.display_name.as_str())
    }

    pub(super) fn window_title(&self) -> &str {
        self.identity
            .as_ref()
            .map_or("Untitled - Memo", |i| i.window_title.as_str())
    }

    pub(super) fn save_default_name(&self) -> String {
        if let Some(ref id) = self.identity {
            id.display_name.clone()
        } else {
            "Untitled.txt".to_owned()
        }
    }

    pub(super) fn initial_dir(&self) -> Option<PathBuf> {
        self.file_path()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    }
}

pub(super) type Tab = TabEntry<TabDoc>;

impl Tab {
    pub(super) fn untitled(id: TabId, editor: Editor) -> Self {
        let saved_version = editor.edit().current_version();
        TabEntry::new(id, editor, TabDoc::new(saved_version))
    }

    pub(super) fn is_dirty(&self) -> bool {
        let ed = self.editor.edit();
        if ed.is_composing() {
            return true;
        }
        let cur = ed.current_version();
        if self.doc.file_path().is_some() {
            cur != self.doc.saved_version
        } else {
            cur != self.doc.saved_version && !ed.is_empty()
        }
    }

    pub(super) fn is_blank_untitled(&self) -> bool {
        self.doc.file_path().is_none()
            && self.editor.edit().is_empty()
            && !self.is_dirty()
            && !self.doc.has_pending_save()
    }

    pub(super) fn load_document(&mut self, loaded: LoadedFile) {
        let saved_version = self.editor.load_rope(loaded.rope);
        self.doc.mark_saved(
            saved_version,
            loaded.resolved_path,
            loaded.canonical_key,
            loaded.encoding,
            loaded.line_ending,
        );
        self.doc.mixed_eol = loaded.mixed_eol;
        self.doc.lossy_decoded = loaded.lossy_decoded;
        self.doc.save_state = SaveState::Idle;
    }
}

pub(super) const fn encoding_label(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::Ansi => "ANSI",
        Encoding::Utf16Le => "UTF-16 LE",
        Encoding::Utf16Be => "UTF-16 BE",
        Encoding::Utf8 => "UTF-8",
        Encoding::Utf8Bom => "UTF-8 with BOM",
    }
}

pub(super) const fn line_ending_status_label(eol: LineEnding, mixed: bool) -> &'static str {
    match (eol, mixed) {
        (LineEnding::CrLf, false) => "Windows (CRLF)",
        (LineEnding::CrLf, true) => "Mixed (CRLF)",
        (LineEnding::Lf, false) => "Unix (LF)",
        (LineEnding::Lf, true) => "Mixed (LF)",
        (LineEnding::Cr, false) => "Macintosh (CR)",
        (LineEnding::Cr, true) => "Mixed (CR)",
    }
}

pub(super) fn editor_status_snapshot(tab: &Tab) -> StatusSnapshot {
    let ed = &tab.editor;
    StatusSnapshot {
        line_col: ed.status_line_col(),
        char_counts: ed.status_char_counts(),
        zoom_pct: ed.zoom_pct(),
        eol: line_ending_status_label(tab.doc.line_ending, tab.doc.mixed_eol),
        enc: encoding_label(tab.doc.encoding),
        line_height_dip: ed.line_height_dip(),
    }
}

// --- Workflow & Pending State ---

#[derive(Clone, Debug)]
pub(super) struct PendingOpen {
    pub job_id: JobId,
    pub target_hwnd: WindowHandle,
    pub path: PathBuf,
    pub lexical_key: Vec<u16>,
    pub activate_if_duplicate: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ShellPending {
    pub job_id: ShellJobId,
    pub tab: Option<TabId>,
    pub close_after: bool,
}

#[derive(Default)]
pub(super) enum WindowWorkflow {
    #[default]
    Idle,
    SaveAll {
        remaining: VecDeque<TabId>,
        then_close: bool,
    },
    CloseWindow {
        declined: Vec<(TabId, u64)>,
    },
}

impl WindowWorkflow {
    pub(super) fn is_closing(&self) -> bool {
        matches!(
            self,
            Self::CloseWindow { .. }
                | Self::SaveAll {
                    then_close: true,
                    ..
                }
        )
    }

    pub(super) fn start_close_window(&mut self) {
        match self {
            Self::Idle => {
                *self = Self::CloseWindow {
                    declined: Vec::new(),
                };
            }
            Self::SaveAll { then_close, .. } => {
                *then_close = true;
            }
            Self::CloseWindow { .. } => {}
        }
    }

    pub(super) fn forget_tab(&mut self, tab_id: TabId) {
        match self {
            Self::Idle => {}
            Self::SaveAll { remaining, .. } => {
                remaining.retain(|&id| id != tab_id);
            }
            Self::CloseWindow { declined } => {
                declined.retain(|&(id, _)| id != tab_id);
            }
        }
    }
}

// --- Tear-Off Model ---

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TabOrigin {
    pub hwnd: WindowHandle,
    pub idx: usize,
    pub client_rect: ClientRect,
    pub was_maximized: bool,
    pub was_lone_window: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum TearOffPhase {
    AwaitingMoveLoop {
        enter_move_deadline: Instant,
    },
    InMoveLoop {
        pending_dock_target: Option<WindowHandle>,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TabGrab {
    pub tab_id: TabId,
    pub origin: TabOrigin,
    pub grab_ratio: f32,
    pub grab_y: f32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TearOffSession {
    pub hwnd: WindowHandle,
    pub grab: TabGrab,
    pub phase: TearOffPhase,
}

impl TearOffSession {
    pub(super) fn is_awaiting_move(&self) -> bool {
        matches!(self.phase, TearOffPhase::AwaitingMoveLoop { .. })
    }

    pub(super) fn is_in_move_loop(&self) -> bool {
        matches!(self.phase, TearOffPhase::InMoveLoop { .. })
    }

    pub(super) fn awaiting_deadline(&self) -> Option<Instant> {
        match self.phase {
            TearOffPhase::AwaitingMoveLoop {
                enter_move_deadline,
            } => Some(enter_move_deadline),
            TearOffPhase::InMoveLoop { .. } => None,
        }
    }

    pub(super) fn pending_dock_target(&self) -> Option<WindowHandle> {
        match self.phase {
            TearOffPhase::InMoveLoop {
                pending_dock_target,
            } => pending_dock_target,
            TearOffPhase::AwaitingMoveLoop { .. } => None,
        }
    }

    pub(super) fn set_pending_dock_target(&mut self, target: Option<WindowHandle>) {
        if let TearOffPhase::InMoveLoop {
            ref mut pending_dock_target,
        } = self.phase
        {
            *pending_dock_target = target;
        }
    }
}

// --- Find / Replace State ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SearchKey {
    pub tab_id: TabId,
    pub rev: u64,
    pub query: String,
    pub from: usize,
    pub forward: bool,
    pub match_case: bool,
    pub wrap_around: bool,
    pub suppress_not_found: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ActiveSearch {
    pub job: JobId,
    pub tab_id: TabId,
    pub rev: u64,
    pub key: SearchKey,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ActiveReplace {
    pub job: JobId,
    pub tab_id: TabId,
    pub rev: u64,
}

#[derive(Default)]
pub(super) struct FindJobs {
    pub search: Option<ActiveSearch>,
    pub replace: Option<ActiveReplace>,
}

impl FindJobs {
    pub(super) fn has_any(&self) -> bool {
        self.search.is_some() || self.replace.is_some()
    }
}

// --- Window Lifecycle Specs ---

#[derive(Clone, Copy, Debug)]
pub(super) enum WindowCreateSpec {
    Default,
    Instant {
        client_x: f32,
        client_y: f32,
        client_w_dip: f32,
        client_h_dip: f32,
        dpi: u32,
        maximize_after: bool,
        detached_slot: Option<DetachedSlot>,
    },
}

pub(super) struct PendingDestroy {
    pub hwnd: WindowHandle,
    pub surface: Option<WindowSurface>,
    pub disable_transitions: bool,
    pub had_shutdown_block: bool,
}

impl PendingDestroy {
    pub(super) fn drop_surfaces(&mut self) {
        self.surface = None;
    }

    pub(super) fn has_surfaces(&self) -> bool {
        self.surface.is_some()
    }
}

// --- Overlay Popup & Tooltip Data ---

#[derive(Default)]
pub(super) struct OverlayPopup {
    hwnd: Option<WindowHandle>,
    surface: Option<WindowSurface>,
    os_visible: bool,
    last_rect_px: Option<RectPx>,
    last_dpi: u32,
    last_opacity: Option<f32>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum OverlayPresent {
    None,
    Hide(WindowHandle),
    ShowOrMove {
        hwnd: WindowHandle,
        rect_px: RectPx,
        show: bool,
    },
}

impl OverlayPresent {
    pub(super) fn apply(self) {
        match self {
            Self::None => {}
            Self::Hide(hwnd) => hide_overlay(hwnd),
            Self::ShowOrMove {
                hwnd,
                rect_px,
                show,
            } => position_overlay(hwnd, rect_px, show),
        }
    }
}

impl OverlayPopup {
    pub(super) fn hwnd(&self) -> Option<WindowHandle> {
        self.hwnd
    }

    pub(super) fn set_hwnd(&mut self, hwnd: WindowHandle) {
        self.hwnd = Some(hwnd);
    }

    pub(super) fn surface_gen(&self) -> u64 {
        self.surface.as_ref().map_or(0, WindowSurface::surface_gen)
    }

    pub(super) fn is_os_visible(&self) -> bool {
        self.os_visible
    }

    pub(super) fn prepare_present<P, F>(
        &mut self,
        gpu: &Gpu,
        rect_px: RectPx,
        dpi: u32,
        alpha: f32,
        needs_paint: P,
        draw: F,
    ) -> GfxResult<(Option<u64>, OverlayPresent)>
    where
        P: FnOnce(u64) -> bool,
        F: FnOnce(&PaintCtx<'_>),
    {
        let Some(hwnd) = self.hwnd else {
            return Ok((None, OverlayPresent::None));
        };
        let w_px = rect_px.width().max(1) as u32;
        let h_px = rect_px.height().max(1) as u32;
        let dpi = clamp_dpi(dpi);

        let prev_gen = self.surface_gen();
        gpu.resize_surface(&mut self.surface, hwnd, w_px, h_px, dpi, ResizePolicy::Exact)?;
        let surf_gen = self.surface_gen();
        if surf_gen != prev_gen {
            self.last_opacity = None;
        }
        let Some(surf) = self.surface.as_mut() else {
            return Ok((None, OverlayPresent::None));
        };

        if !surf.is_initialized() || self.last_dpi != dpi || needs_paint(surf_gen) {
            gpu.paint_surface(surf, None, draw)?;
        }

        let alpha = clamp_f32(alpha, 0.0, 1.0);
        let opacity_dirty = !self.os_visible
            || self
                .last_opacity
                .is_none_or(|prev| (prev - alpha).abs() > 0.0005);
        if opacity_dirty {
            // Commit DComp opacity before SWP_SHOWWINDOW to avoid a 1-frame opaque flash.
            gpu.set_surface_opacity(surf, alpha)?;
            self.last_opacity = Some(alpha);
        }

        let op = if !self.os_visible || self.last_rect_px != Some(rect_px) {
            let show = !self.os_visible;
            self.os_visible = true;
            self.last_rect_px = Some(rect_px);
            OverlayPresent::ShowOrMove {
                hwnd,
                rect_px,
                show,
            }
        } else {
            OverlayPresent::None
        };
        self.last_dpi = dpi;
        Ok((Some(surf_gen), op))
    }

    pub(super) fn take_hide_op(&mut self) -> OverlayPresent {
        let op = if self.os_visible {
            self.hwnd.map_or(OverlayPresent::None, OverlayPresent::Hide)
        } else {
            OverlayPresent::None
        };
        self.os_visible = false;
        self.last_rect_px = None;
        self.last_opacity = None;
        op
    }

    pub(super) fn drop_surface(&mut self) {
        self.surface = None;
        self.last_dpi = 0;
        self.last_opacity = None;
    }

    pub(super) fn take_hwnd_and_surface(&mut self) -> (Option<WindowHandle>, Option<WindowSurface>) {
        self.os_visible = false;
        self.last_rect_px = None;
        self.last_dpi = 0;
        self.last_opacity = None;
        (self.hwnd.take(), self.surface.take())
    }
}

pub(super) struct KeyTipsCache {
    pub owner_hwnd: WindowHandle,
    pub owner_origin_px: PointPx,
    pub owner_dpi: u32,
    pub palette_rev: u64,
    pub surface_gen: u64,
    pub badges: Vec<KeyTipBadge>,
}

#[derive(Default)]
pub(super) struct KeyTipsOverlay {
    pub overlay: OverlayPopup,
    pub(super) cache: Option<KeyTipsCache>,
}

impl KeyTipsOverlay {
    pub(super) fn new() -> Self {
        Self::default()
    }
}
