#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod geom;
mod gfx;
mod input;
mod io;
mod platform;
mod text;
mod ui;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::app::{
    App, AppWake, clear_app, create_startup_window, handle_app_wake, init_app, open_paths,
    should_translate_keydown, shutdown_app, window_callbacks,
};
use crate::gfx::Gpu;
use crate::platform::core::{
    AppIdentity, AppInstance, ComGuard, set_dpi_awareness, show_error_dialog,
};
use crate::platform::instance::{self, HandoffWindow, InstanceLock, InstanceRole};
use crate::platform::overlay::OverlayClass;
use crate::platform::window::{AppClasses, run_message_loop};
use crate::ui::fonts::UiFonts;

const STARTUP_ERR: &str = "Memo couldn't start.";
const APP_IDENTITY: AppIdentity = AppIdentity {
    window_class: "MemoWindowClass",
    overlay_class: "MemoOverlayClass",
    icon_resource_id: 1,
};

static PANICKED: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_panicked() -> bool {
    PANICKED.load(Ordering::Relaxed)
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        if !PANICKED.swap(true, Ordering::SeqCst) {
            show_error_dialog(
                "Memo",
                &format!("Memo encountered an unexpected error and must close.\n\n{info}"),
            );
            std::process::abort();
        }
        // Park secondary panicking threads so aborting doesn't kill an active crash dialog.
        loop {
            std::thread::park();
        }
    }));
}

fn parse_cli_args() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for arg in std::env::args_os().skip(1) {
        if arg.is_empty() {
            continue;
        }
        let path = PathBuf::from(arg);
        // Resolve relative paths against the launching process's CWD before handoff.
        match std::path::absolute(&path) {
            Ok(abs) => paths.push(abs),
            Err(_) => paths.push(path),
        }
    }
    paths
}

struct AppSession {
    handoff_win: HandoffWindow,
    overlay_class: Option<OverlayClass>,
    classes: Option<AppClasses>,
    com: Option<ComGuard>,
    instance_lock: Option<InstanceLock>,
}

impl Drop for AppSession {
    fn drop(&mut self) {
        // Strict OS teardown order:
        // 1. Mark shutting down and clear handoff title so new WM_COPYDATA handoffs are rejected immediately.
        instance::mark_shutting_down();
        self.handoff_win.clear_title();
        // 2. Close STA Shell dialogs, stop workers, destroy leftover HWNDs & caret synchronously,
        //    then wait for any earlier offloaded drops before tearing down COM.
        platform::mem::without_drop_offload(shutdown_app);
        platform::mem::drain_offloaded_drops(500);
        // 3. Invalidate UiWaker and destroy message-only handoff window before dropping GPU/COM and unregistering classes.
        self.handoff_win.destroy();
        clear_app();
        drop(self.overlay_class.take());
        drop(self.classes.take());
        drop(self.com.take());
        if let Some(ref mut lock) = self.instance_lock {
            lock.release();
        }
    }
}

fn run() -> Result<(), (&'static str, String)> {
    let cli_paths = parse_cli_args();
    let (instance_lock, handoff_title) = match instance::acquire_or_handoff(&cli_paths) {
        InstanceRole::Primary(lock) => {
            let t = lock.handoff_title.clone();
            (Some(lock), Some(t))
        }
        InstanceRole::HandedOff => return Ok(()),
        InstanceRole::Isolated => (None, None),
    };

    let com = ComGuard::init().map_err(|e| (STARTUP_ERR, e.to_string()))?;
    set_dpi_awareness();

    let gpu = Gpu::new().map_err(|e| (STARTUP_ERR, e.to_string()))?;
    let fonts = UiFonts::new().map_err(|e| (STARTUP_ERR, e.to_string()))?;

    let app_instance = AppInstance::current().map_err(|e| (STARTUP_ERR, e.to_string()))?;
    let classes = AppClasses::register(app_instance, APP_IDENTITY, window_callbacks())
        .map_err(|e| (STARTUP_ERR, e.to_string()))?;
    let overlay_class = OverlayClass::register(app_instance, APP_IDENTITY.overlay_class)
        .map_err(|e| (STARTUP_ERR, e.to_string()))?;

    let handoff_win = HandoffWindow::create(
        app_instance,
        handoff_title.as_deref(),
        AppWake::Handoff.token(),
        handle_app_wake,
        is_panicked,
    )
    .map_err(|e| (STARTUP_ERR, e.to_string()))?;
    let waker = handoff_win.waker();

    init_app(App::new(app_instance, gpu, fonts, waker));
    let _session = AppSession {
        handoff_win,
        overlay_class: Some(overlay_class),
        classes: Some(classes),
        com: Some(com),
        instance_lock,
    };

    let main_hwnd =
        create_startup_window(app_instance).map_err(|err| ("Memo couldn't open a window.", err))?;

    if !cli_paths.is_empty() {
        open_paths(Some(main_hwnd), cli_paths, false);
    }

    {
        let _drop_offload = platform::mem::UiDropOffloadGuard::enter(true);
        run_message_loop(should_translate_keydown);
    }

    Ok(())
}

fn main() {
    install_panic_hook();
    if let Err((prefix, err)) = run() {
        show_error_dialog("Memo", &format!("{prefix}\n\n{err}"));
    }
}
