use std::cell::{Cell, RefCell};
use std::thread::LocalKey;
use std::time::Instant;

use crate::platform::core::WindowHandle;
use crate::platform::instance;
use crate::platform::vsync::VsyncAck;
use crate::platform::window::post_quit_message;

use super::state::App;

pub(super) const TIMER_WAKEUP: usize = 1;
pub(super) const SHUTDOWN_BLOCK_REASON: &str = "You have unsaved changes.";

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    // Kept outside APP RefCell so reentrant WM_APP_VSYNC never locks out future ticks.
    static VSYNC_ACK: RefCell<Option<VsyncAck>> = const { RefCell::new(None) };
    static FLUSH_DEPTH: Cell<u32> = const { Cell::new(0) };
    static SYNC_RESIZE_SUPPRESSED: Cell<bool> = const { Cell::new(false) };
    static APPLYING_EXACT_RECT: Cell<Option<WindowHandle>> = const { Cell::new(None) };
    // Kept outside APP RefCell so synchronous WM_QUERYENDSESSION never contends on borrows.
    static SHUTDOWN_BLOCKED: Cell<bool> = const { Cell::new(false) };
    // Guards run_end_session / shutdown_app against re-entrant WM_ENDSESSION during PeekMessageW.
    static TEARDOWN_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

struct CellGuard<T: Copy + 'static> {
    key: &'static LocalKey<Cell<T>>,
    prev: T,
}

impl<T: Copy + 'static> CellGuard<T> {
    fn set(key: &'static LocalKey<Cell<T>>, val: T) -> Self {
        let prev = key.with(|c| c.replace(val));
        Self { key, prev }
    }
}

impl<T: Copy + 'static> Drop for CellGuard<T> {
    fn drop(&mut self) {
        self.key.with(|c| c.set(self.prev));
    }
}

pub(super) struct FlushGuard {
    _depth: CellGuard<u32>,
}

impl FlushGuard {
    pub(super) fn enter() -> Self {
        let next = FLUSH_DEPTH.with(Cell::get) + 1;
        Self {
            _depth: CellGuard::set(&FLUSH_DEPTH, next),
        }
    }
}

pub(super) fn is_flushing() -> bool {
    FLUSH_DEPTH.with(Cell::get) > 0
}

pub(super) fn with_flush_suppressed<R>(f: impl FnOnce() -> R) -> R {
    let _g = FlushGuard::enter();
    f()
}

pub(super) fn with_exact_rect_guard<R>(hwnd: WindowHandle, f: impl FnOnce() -> R) -> R {
    let _g = CellGuard::set(&APPLYING_EXACT_RECT, Some(hwnd));
    f()
}

pub(super) fn with_sync_resize_suppressed<R>(f: impl FnOnce() -> R) -> R {
    let _g = CellGuard::set(&SYNC_RESIZE_SUPPRESSED, true);
    f()
}

pub(super) fn is_applying_exact_rect(hwnd: WindowHandle) -> bool {
    APPLYING_EXACT_RECT.with(Cell::get) == Some(hwnd)
}

pub(super) fn is_sync_resize_suppressed() -> bool {
    SYNC_RESIZE_SUPPRESSED.with(Cell::get)
}

pub(super) struct TeardownGuard {
    _active: CellGuard<bool>,
}

pub(super) fn try_enter_teardown() -> Option<TeardownGuard> {
    if TEARDOWN_ACTIVE.with(Cell::get) {
        return None;
    }
    Some(TeardownGuard {
        _active: CellGuard::set(&TEARDOWN_ACTIVE, true),
    })
}

pub(super) fn is_shutdown_blocked() -> bool {
    SHUTDOWN_BLOCKED.get()
}

pub(super) fn set_shutdown_blocked(blocked: bool) {
    SHUTDOWN_BLOCKED.set(blocked);
}

pub(crate) fn init_app(app: App) {
    let ack = app.ctx.res.vsync.ack_handle();
    VSYNC_ACK.with(|cell| {
        *cell.borrow_mut() = Some(ack);
    });
    APP.with(|cell| {
        *cell.borrow_mut() = Some(app);
    });
}

pub(crate) fn clear_app() {
    VSYNC_ACK.with(|cell| {
        *cell.borrow_mut() = None;
    });
    APP.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

pub(super) fn is_app_borrowed() -> bool {
    APP.with(|cell| cell.try_borrow_mut().is_err())
}

pub(super) fn ack_vsync_delivery(hwnd: WindowHandle) {
    VSYNC_ACK.with(|cell| {
        if let Some(ack) = cell.borrow().as_ref() {
            ack.ack_delivery(hwnd);
        }
    });
}

pub(super) fn re_request_vsync(hwnd: WindowHandle) {
    VSYNC_ACK.with(|cell| {
        if let Some(ack) = cell.borrow().as_ref() {
            let _ = ack.request(hwnd);
        }
    });
}

pub(super) fn shell_read<R>(f: impl FnOnce(&App) -> R) -> Option<R> {
    if crate::is_panicked() {
        return None;
    }
    APP.with(|cell| cell.try_borrow().ok().and_then(|g| g.as_ref().map(f)))
}

pub(super) fn shell_mut<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    if crate::is_panicked() {
        return None;
    }
    APP.with(|cell| {
        let Ok(mut g) = cell.try_borrow_mut() else {
            debug_assert!(false, "reentrant shell_mut while APP is borrowed");
            return None;
        };
        g.as_mut().map(f)
    })
}

pub(super) fn begin_turn<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    shell_mut(|app| {
        if !is_flushing() {
            app.ctx.now = Instant::now();
        }
        f(app)
    })
}

pub(super) fn stamp_turn_now() {
    begin_turn(|_| {});
}

pub(super) fn refresh_now() {
    shell_mut(|app| {
        app.ctx.now = Instant::now();
    });
}

pub(super) fn close_shell_dialogs_now() {
    if let Some(mut sd) = shell_mut(|app| app.ctx.workers.shell_dialogs.take()).flatten() {
        sd.close_and_join(500);
    }
}

pub(super) fn trigger_process_quit() {
    instance::mark_shutting_down();
    instance::clear_handoff_title();
    post_quit_message(0);
}
