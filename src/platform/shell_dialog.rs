use std::collections::VecDeque;
use std::ffi::{OsString, c_void};
use std::fmt;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::platform::core::{WakeHandle, WindowHandle};
use crate::platform::win32::{
    BOOL, CLSCTX_INPROC_SERVER, COMDLG_FILTERSPEC, CoCreateInstance, CoTaskMemFree, CreateEventW,
    DispatchMessageW, ERROR_CANCELLED, EnumThreadWindows, Error, FOLDERID_Documents,
    FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT,
    FOS_PATHMUSTEXIST, FileOpenDialog, FileSaveDialog, GetCurrentThreadId, HANDLE, HWND,
    IFileDialog, IFileDialogCustomize, IFileOpenDialog, IFileSaveDialog, INFINITE, IShellItem,
    IsWindow, IsWindowVisible, KF_FLAG_DEFAULT, LPARAM, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, OleInitialize, OleUninitialize, OwnedHandle, PCWSTR, PM_NOREMOVE,
    PM_REMOVE, PeekMessageW, PostMessageW, QS_ALLINPUT, SHCreateItemFromParsingName,
    SHGetKnownFolderItem, SIGDN_FILESYSPATH, SetEvent, TranslateMessage, WAIT_FAILED, WM_CLOSE,
    WM_QUIT, WPARAM, wide_nul, wide_ptr_to_slice,
};

const CTRL_GROUP_ENCODING: u32 = 1001;
const CTRL_COMBO_ENCODING: u32 = 1002;

#[derive(Clone, Copy)]
pub(crate) struct FileFilter {
    pub name: &'static str,
    pub spec: &'static str,
}

#[derive(Clone, Copy)]
pub(crate) struct DialogCombo {
    pub label: &'static str,
    pub items: &'static [&'static str],
    pub selected: usize,
}

pub(crate) struct ShellDialogRequest {
    pub id: u64,
    pub initial_dir: Option<String>,
    pub fallback_dir: Option<String>,
    pub filters: &'static [FileFilter],
    pub default_filter_index: u32,
    pub kind: ShellDialogKind,
}

pub(crate) enum ShellDialogKind {
    Open,
    Save {
        title: &'static str,
        default_name: String,
        default_ext: Option<&'static str>,
        combo: DialogCombo,
    },
}

#[derive(Debug)]
pub(crate) enum ShellDialogError {
    OleInitFailed,
    MissingPath,
    Com(String),
}

impl fmt::Display for ShellDialogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OleInitFailed => f.write_str("OLE initialization failed"),
            Self::MissingPath => f.write_str("shell item returned null path"),
            Self::Com(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ShellDialogError {}

impl From<Error> for ShellDialogError {
    fn from(e: Error) -> Self {
        Self::Com(e.message())
    }
}

pub(crate) struct ShellDialogResult {
    pub id: u64,
    pub outcome: ShellDialogOutcome,
}

pub(crate) enum ShellDialogOutcome {
    Open(Result<Vec<PathBuf>, ShellDialogError>),
    Save(Result<Option<(PathBuf, usize)>, ShellDialogError>),
}

struct EventHandle(OwnedHandle);

// SAFETY: Win32 auto-reset event handles are safe to signal (`SetEvent`) and wait on across threads.
unsafe impl Send for EventHandle {}
// SAFETY: Win32 auto-reset event handles are safe to signal (`SetEvent`) and wait on across threads.
unsafe impl Sync for EventHandle {}

impl EventHandle {
    fn new_auto_reset() -> Option<Self> {
        // SAFETY: Create an unnamed, initially unsignaled auto-reset event owned exclusively by OwnedHandle.
        let raw = unsafe { CreateEventW(false, false, None) }.ok()?;
        let owned = unsafe { OwnedHandle::from_raw(raw) }?;
        Some(Self(owned))
    }

    fn raw(&self) -> HANDLE {
        self.0.raw()
    }

    fn signal(&self) -> bool {
        // SAFETY: Handle remains valid for the lifetime of `self`.
        unsafe { SetEvent(self.0.raw()) }.is_ok()
    }
}

pub(crate) struct ShellDialogHost {
    wake: WakeHandle,
    queue: Arc<Mutex<VecDeque<(WindowHandle, ShellDialogRequest)>>>,
    wake_event: Option<Arc<EventHandle>>,
    results: Arc<Mutex<Vec<ShellDialogResult>>>,
    thread_id: Arc<AtomicU32>,
    closing: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl ShellDialogHost {
    pub(crate) fn new(wake: WakeHandle) -> Self {
        Self {
            wake,
            queue: Arc::new(Mutex::new(VecDeque::new())),
            wake_event: None,
            results: Arc::new(Mutex::new(Vec::new())),
            thread_id: Arc::new(AtomicU32::new(0)),
            closing: Arc::new(AtomicBool::new(false)),
            done: Arc::new((Mutex::new(false), Condvar::new())),
            handle: None,
        }
    }

    fn is_worker_exited(&self) -> bool {
        *self.done.0.lock().unwrap_or_else(|e| e.into_inner())
            || self.handle.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn ensure_started(&mut self) -> bool {
        if self.closing.load(Ordering::Acquire) {
            return false;
        }
        if self.wake_event.is_some() {
            if self.is_worker_exited() {
                self.wake_event = None;
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
                return false;
            }
            return true;
        }
        let Some(ev) = EventHandle::new_auto_reset().map(Arc::new) else {
            return false;
        };
        let queue_bg = Arc::clone(&self.queue);
        let ev_bg = Arc::clone(&ev);
        let wake_bg = self.wake.clone();
        let results_bg = Arc::clone(&self.results);
        let tid_bg = Arc::clone(&self.thread_id);
        let closing_bg = Arc::clone(&self.closing);
        let done_bg = Arc::clone(&self.done);
        match thread::Builder::new().spawn(move || {
            struct ShellExitGuard {
                done: Arc<(Mutex<bool>, Condvar)>,
                ole_ok: bool,
            }
            impl Drop for ShellExitGuard {
                fn drop(&mut self) {
                    if self.ole_ok {
                        // SAFETY: All COM interfaces created inside run_*_dialog have been dropped.
                        unsafe {
                            OleUninitialize();
                        }
                    }
                    let (lock, cv) = &*self.done;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cv.notify_all();
                }
            }
            // SAFETY: GetCurrentThreadId is always safe.
            tid_bg.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
            // SAFETY: Dedicated STA thread initializes OLE once and drops all COM objects before OleUninitialize.
            let ole_ok = unsafe { OleInitialize(None) }.is_ok();
            let _exit = ShellExitGuard {
                done: Arc::clone(&done_bg),
                ole_ok,
            };

            loop {
                if closing_bg.load(Ordering::Acquire) {
                    break;
                }
                let next = queue_bg
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front();
                if let Some((owner_handle, req)) = next {
                    let owner = owner_handle.to_hwnd();
                    let outcome = match req.kind {
                        ShellDialogKind::Open => ShellDialogOutcome::Open(if ole_ok {
                            run_open_dialog(
                                owner,
                                req.initial_dir.as_deref(),
                                req.fallback_dir.as_deref(),
                                req.filters,
                                req.default_filter_index,
                            )
                        } else {
                            Err(ShellDialogError::OleInitFailed)
                        }),
                        ShellDialogKind::Save {
                            title,
                            default_name,
                            default_ext,
                            combo,
                        } => ShellDialogOutcome::Save(if ole_ok {
                            run_save_dialog(
                                owner,
                                &SaveDialogArgs {
                                    initial_dir: req.initial_dir.as_deref(),
                                    fallback_dir: req.fallback_dir.as_deref(),
                                    filters: req.filters,
                                    default_filter_index: req.default_filter_index,
                                    title,
                                    default_name: &default_name,
                                    default_ext,
                                    combo,
                                },
                            )
                        } else {
                            Err(ShellDialogError::OleInitFailed)
                        }),
                    };
                    let res = ShellDialogResult {
                        id: req.id,
                        outcome,
                    };
                    {
                        results_bg
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(res);
                    }
                    let _ = wake_bg.wake();
                    continue;
                }

                // Drain STA/COM messages while idle so cross-apartment calls never deadlock.
                let mut quit_closing = false;
                // SAFETY: Pumping messages on our own STA thread.
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if msg.message == WM_QUIT {
                            if closing_bg.load(Ordering::Acquire) {
                                quit_closing = true;
                                break;
                            }
                            continue;
                        }
                        let _ = TranslateMessage(&msg);
                        let _ = DispatchMessageW(&msg);
                    }
                }
                if quit_closing || closing_bg.load(Ordering::Acquire) {
                    break;
                }

                let h = ev_bg.raw();
                // SAFETY: `h` is a valid event handle kept alive by `ev_bg`; MWMO_INPUTAVAILABLE avoids missed wakes.
                let wait = unsafe {
                    MsgWaitForMultipleObjectsEx(1, &h, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                };
                if wait == WAIT_FAILED {
                    break;
                }
            }
        }) {
            Ok(h) => {
                self.wake_event = Some(ev);
                self.handle = Some(h);
                true
            }
            Err(_) => false,
        }
    }

    pub(crate) fn request(&mut self, owner: WindowHandle, req: ShellDialogRequest) -> bool {
        if !self.ensure_started() {
            return false;
        }
        let Some(ev) = self.wake_event.as_ref() else {
            return false;
        };
        let req_id = req.id;
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_worker_exited() {
                return false;
            }
            q.push_back((owner, req));
        }
        if !ev.signal() {
            self.queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, r)| r.id != req_id);
            return false;
        }
        true
    }

    pub(crate) fn drain_results(&self) -> Vec<ShellDialogResult> {
        std::mem::take(&mut *self.results.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn close_and_join(&mut self, timeout_ms: u64) {
        self.closing.store(true, Ordering::Release);
        if let Some(ev) = self.wake_event.take() {
            let _ = ev.signal();
        }
        let Some(h) = self.handle.take() else {
            return;
        };
        unsafe extern "system" fn close_dialog_hwnd(hwnd: HWND, _: LPARAM) -> BOOL {
            // SAFETY: Close only visible Shell modal windows, skipping COM's hidden OleMainThreadWndClass.
            unsafe {
                if IsWindowVisible(hwnd).as_bool() {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            BOOL(1)
        }
        let (lock, cv) = &*self.done;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*guard {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                drop(guard);
                // SAFETY: Enumerate top-level windows belonging to our STA Shell dialog thread.
                unsafe {
                    let _ = EnumThreadWindows(tid, Some(close_dialog_hwnd), LPARAM(0));
                }
                // SAFETY: Dispatches incoming inter-thread SendMessages from STA dialog teardown without removing posted messages.
                unsafe {
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                }
                guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
            }
            let wait = rem.min(Duration::from_millis(10));
            let (g, _) = cv
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        let exited = *guard;
        drop(guard);
        if exited {
            let _ = h.join();
        }
    }
}

impl Drop for ShellDialogHost {
    fn drop(&mut self) {
        self.close_and_join(500);
    }
}

fn configure_initial_folder(
    dialog: &IFileDialog,
    initial_dir: Option<&str>,
    fallback_dir: Option<&str>,
) {
    // SAFETY: Shell item creation on STA thread with OLE initialized.
    unsafe {
        if let Some(dir) = initial_dir.filter(|p| Path::new(p).is_dir()) {
            let wide = wide_nul(dir);
            if let Ok(item) =
                SHCreateItemFromParsingName::<IShellItem>(PCWSTR(wide.as_ptr()), None)
            {
                let _ = dialog.SetFolder(&item);
                return;
            }
        }
        if let Ok(docs) = SHGetKnownFolderItem::<IShellItem>(
            &FOLDERID_Documents,
            KF_FLAG_DEFAULT,
            None,
        ) {
            let _ = dialog.SetFolder(&docs);
            return;
        }
        if let Some(dir) = fallback_dir {
            let wide = wide_nul(dir);
            if let Ok(item) =
                SHCreateItemFromParsingName::<IShellItem>(PCWSTR(wide.as_ptr()), None)
            {
                let _ = dialog.SetFolder(&item);
            }
        }
    }
}

fn configure_filters(dialog: &IFileDialog, filters: &[FileFilter], default_filter_index: u32) {
    if filters.is_empty() {
        return;
    }
    let wide_pairs: Vec<(Vec<u16>, Vec<u16>)> = filters
        .iter()
        .map(|f| (wide_nul(f.name), wide_nul(f.spec)))
        .collect();
    let specs: Vec<COMDLG_FILTERSPEC> = wide_pairs
        .iter()
        .map(|(name, spec)| COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(spec.as_ptr()),
        })
        .collect();
    // SAFETY: `wide_pairs` outlives `specs` and the synchronous `SetFileTypes` call.
    unsafe {
        let _ = dialog.SetFileTypes(&specs);
        let _ = dialog.SetFileTypeIndex(default_filter_index);
    }
}

fn shell_item_path(item: &IShellItem) -> Result<PathBuf, ShellDialogError> {
    struct CoTaskMemGuard(*mut c_void);
    impl Drop for CoTaskMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Pointer was allocated by COM CoTaskMemAlloc.
                unsafe {
                    CoTaskMemFree(Some(self.0 as *const c_void));
                }
            }
        }
    }

    // SAFETY: GetDisplayName returns a CoTaskMem-allocated NUL-terminated UTF-16 string.
    unsafe {
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let _guard = CoTaskMemGuard(pwstr.0 as *mut c_void);
        if pwstr.0.is_null() {
            return Err(ShellDialogError::MissingPath);
        }
        Ok(PathBuf::from(OsString::from_wide(wide_ptr_to_slice(pwstr.0))))
    }
}

fn is_cancelled(err: &Error) -> bool {
    err.code() == ERROR_CANCELLED.to_hresult()
}

fn run_open_dialog(
    owner: HWND,
    initial_dir: Option<&str>,
    fallback_dir: Option<&str>,
    filters: &[FileFilter],
    default_filter_index: u32,
) -> Result<Vec<PathBuf>, ShellDialogError> {
    // SAFETY: Check owner validity before displaying modal dialog.
    if !unsafe { IsWindow(Some(owner)) }.as_bool() {
        return Ok(Vec::new());
    }
    // SAFETY: STA thread with OLE initialized; all COM interfaces drop before returning.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, CLSCTX_INPROC_SERVER)?;
        let base: IFileDialog = dialog.cast()?;
        if let Ok(opts) = base.GetOptions() {
            let _ = base.SetOptions(
                opts | FOS_ALLOWMULTISELECT
                    | FOS_FILEMUSTEXIST
                    | FOS_FORCEFILESYSTEM
                    | FOS_PATHMUSTEXIST,
            );
        }
        configure_filters(&base, filters, default_filter_index);
        configure_initial_folder(&base, initial_dir, fallback_dir);
        match base.Show(owner) {
            Ok(()) => {
                let array = dialog.GetResults()?;
                let count = array.GetCount()?;
                let mut paths = Vec::with_capacity(count as usize);
                for i in 0..count {
                    let item = array.GetItemAt(i)?;
                    paths.push(shell_item_path(&item)?);
                }
                Ok(paths)
            }
            Err(e) if is_cancelled(&e) => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }
}

struct SaveDialogArgs<'a> {
    initial_dir: Option<&'a str>,
    fallback_dir: Option<&'a str>,
    filters: &'a [FileFilter],
    default_filter_index: u32,
    title: &'a str,
    default_name: &'a str,
    default_ext: Option<&'a str>,
    combo: DialogCombo,
}

fn run_save_dialog(
    owner: HWND,
    args: &SaveDialogArgs<'_>,
) -> Result<Option<(PathBuf, usize)>, ShellDialogError> {
    // SAFETY: Check owner validity before displaying modal dialog.
    if !unsafe { IsWindow(Some(owner)) }.as_bool() {
        return Ok(None);
    }
    // SAFETY: STA thread with OLE initialized; all COM interfaces drop before returning.
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, CLSCTX_INPROC_SERVER)?;
        let base: IFileDialog = dialog.cast()?;
        if let Ok(opts) = base.GetOptions() {
            let _ = base.SetOptions(
                opts | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_OVERWRITEPROMPT,
            );
        }
        let title_w = wide_nul(args.title);
        let _ = base.SetTitle(PCWSTR(title_w.as_ptr()));
        configure_filters(&base, args.filters, args.default_filter_index);
        if let Some(ext) = args.default_ext {
            let ext_w = wide_nul(ext);
            let _ = base.SetDefaultExtension(PCWSTR(ext_w.as_ptr()));
        }
        let default_w = wide_nul(args.default_name);
        let _ = base.SetFileName(PCWSTR(default_w.as_ptr()));
        configure_initial_folder(&base, args.initial_dir, args.fallback_dir);

        let customize: Option<IFileDialogCustomize> = dialog.cast().ok();
        if let Some(cust) = customize.as_ref() {
            let group_w = wide_nul(args.combo.label);
            if cust
                .StartVisualGroup(CTRL_GROUP_ENCODING, PCWSTR(group_w.as_ptr()))
                .is_ok()
            {
                if cust.AddComboBox(CTRL_COMBO_ENCODING).is_ok() {
                    for (i, label) in args.combo.items.iter().enumerate() {
                        let label_w = wide_nul(label);
                        let _ = cust.AddControlItem(
                            CTRL_COMBO_ENCODING,
                            (i + 1) as u32,
                            PCWSTR(label_w.as_ptr()),
                        );
                    }
                    let _ = cust.SetSelectedControlItem(
                        CTRL_COMBO_ENCODING,
                        (args.combo.selected + 1) as u32,
                    );
                }
                let _ = cust.EndVisualGroup();
            }
        }

        match base.Show(owner) {
            Ok(()) => {
                let item = base.GetResult()?;
                let path = shell_item_path(&item)?;
                let chosen = customize
                    .as_ref()
                    .and_then(|c| c.GetSelectedControlItem(CTRL_COMBO_ENCODING).ok())
                    .and_then(|id| id.checked_sub(1))
                    .map(|i| i as usize)
                    .filter(|&i| i < args.combo.items.len())
                    .unwrap_or(args.combo.selected);
                Ok(Some((path, chosen)))
            }
            Err(e) if is_cancelled(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}
