use std::ffi::c_void;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::platform::core::{WM_APP_VSYNC, WindowHandle};
use crate::platform::win32::{
    CloseThreadpoolWork, CreateThreadpoolWork, DwmFlush, LPARAM, PTP_CALLBACK_INSTANCE, PTP_WORK,
    PostMessageW, SubmitThreadpoolWork, WPARAM, WaitForThreadpoolWorkCallbacks,
};

struct VsyncState {
    targets: Vec<WindowHandle>,
    in_flight: Vec<WindowHandle>,
    pending: Vec<WindowHandle>,
    armed: bool,
    stop: bool,
    work: Option<PTP_WORK>,
}

pub(crate) struct VsyncPacer {
    state: Arc<Mutex<VsyncState>>,
}

impl Default for VsyncPacer {
    fn default() -> Self {
        Self::new()
    }
}

unsafe extern "system" fn vsync_work_cb(
    _inst: PTP_CALLBACK_INSTANCE,
    ctx: *mut c_void,
    _work: PTP_WORK,
) {
    // SAFETY: `ctx` is `Arc::as_ptr(&self.state)` valid until `WaitForThreadpoolWorkCallbacks` completes.
    let state = unsafe { &*(ctx as *const Mutex<VsyncState>) };
    loop {
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stop || guard.targets.is_empty() {
                guard.armed = false;
                return;
            }
            let st = &mut *guard;
            st.in_flight.clear();
            std::mem::swap(&mut st.in_flight, &mut st.targets);
        }

        // SAFETY: DwmFlush blocks until the next DWM composition frame; fallback to 16 ms sleep.
        if unsafe { DwmFlush() }.is_err() {
            thread::sleep(Duration::from_millis(16));
        }

        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stop {
                guard.in_flight.clear();
                guard.armed = false;
                return;
            }
            let st = &mut *guard;
            for target in st.in_flight.drain(..) {
                if !st.pending.contains(&target) {
                    // SAFETY: Non-blocking PostMessageW held under the state lock so `clear_pending` + `DestroyWindow` cannot race a recycled HWND.
                    if unsafe {
                        PostMessageW(Some(target.to_hwnd()), WM_APP_VSYNC, WPARAM(0), LPARAM(0))
                    }
                    .is_ok()
                    {
                        st.pending.push(target);
                    }
                }
            }
        }
    }
}

fn request_state(state: &Arc<Mutex<VsyncState>>, hwnd: WindowHandle) -> bool {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.stop {
        return false;
    }
    if !guard.targets.contains(&hwnd) {
        guard.targets.push(hwnd);
    }
    if guard.armed {
        return true;
    }
    let wk = match guard.work {
        Some(w) => w,
        None => {
            let ptr = Arc::as_ptr(state) as *mut c_void;
            // SAFETY: `state` stays pinned behind `Arc`; `stop()` waits for and closes `PTP_WORK` before drop.
            match unsafe { CreateThreadpoolWork(Some(vsync_work_cb), Some(ptr), None) } {
                Ok(w) => {
                    guard.work = Some(w);
                    w
                }
                Err(_) => {
                    guard.targets.retain(|&x| x != hwnd);
                    return false;
                }
            }
        }
    };
    guard.armed = true;
    // SAFETY: `wk` is a live `PTP_WORK` protected by `guard` so `stop()` cannot close it concurrently;
    // `SubmitThreadpoolWork` only enqueues asynchronously and cannot deadlock with `vsync_work_cb`.
    unsafe {
        SubmitThreadpoolWork(wk);
    }
    true
}

#[derive(Clone)]
pub(crate) struct VsyncAck {
    state: Arc<Mutex<VsyncState>>,
    // Pin to the UI thread so `VsyncAck` cannot race `VsyncPacer::stop` across threads.
    _local: PhantomData<*const ()>,
}

impl VsyncAck {
    pub(crate) fn ack_delivery(&self, hwnd: WindowHandle) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending.retain(|&x| x != hwnd);
    }

    pub(crate) fn request(&self, hwnd: WindowHandle) -> bool {
        request_state(&self.state, hwnd)
    }
}

impl VsyncPacer {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(VsyncState {
                targets: Vec::new(),
                in_flight: Vec::new(),
                pending: Vec::new(),
                armed: false,
                stop: false,
                work: None,
            })),
        }
    }

    pub(crate) fn ack_handle(&self) -> VsyncAck {
        VsyncAck {
            state: Arc::clone(&self.state),
            _local: PhantomData,
        }
    }

    pub(crate) fn request(&self, hwnd: WindowHandle) -> bool {
        request_state(&self.state, hwnd)
    }

    pub(crate) fn clear_pending(&self, hwnd: WindowHandle) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.targets.retain(|&x| x != hwnd);
        guard.in_flight.retain(|&x| x != hwnd);
        guard.pending.retain(|&x| x != hwnd);
    }

    pub(crate) fn stop(&mut self) {
        let wk = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop = true;
            guard.targets.clear();
            guard.in_flight.clear();
            guard.pending.clear();
            guard.work.take()
        };
        if let Some(wk) = wk {
            // SAFETY: Wait for any in-flight callback to finish and cancel queued ones before closing.
            unsafe {
                WaitForThreadpoolWorkCallbacks(wk, true);
                CloseThreadpoolWork(wk);
            }
        }
    }
}

impl Drop for VsyncPacer {
    fn drop(&mut self) {
        self.stop();
    }
}
