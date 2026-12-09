use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::io::{
    Encoding, LineEnding, LoadError, LoadedFile, SaveError, SaveOutcome, SaveRequest,
    load_file_sync, save_file_sync,
};
use crate::platform::core::{WakeHandle, WakeToken, WindowHandle};
use crate::text::rope::Rope;
use crate::text::search::{
    ReplaceAllOutcome, SearchMatch, SearchOutcome, find_in_rope, replace_all_in_rope,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppWake {
    DeferredDestroy,
    Handoff,
    FileReady,
    ShellDialogReady,
    FindReady,
}

impl AppWake {
    pub(crate) const fn token(self) -> WakeToken {
        match self {
            Self::DeferredDestroy => WakeToken::new(0),
            Self::Handoff => WakeToken::new(1),
            Self::FileReady => WakeToken::new(2),
            Self::ShellDialogReady => WakeToken::new(3),
            Self::FindReady => WakeToken::new(4),
        }
    }

    pub(crate) const fn from_token(token: WakeToken) -> Option<Self> {
        match token.raw() {
            0 => Some(Self::DeferredDestroy),
            1 => Some(Self::Handoff),
            2 => Some(Self::FileReady),
            3 => Some(Self::ShellDialogReady),
            4 => Some(Self::FindReady),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct JobId(NonZeroU64);

impl JobId {
    #[inline]
    pub(super) const fn get(self) -> u64 {
        self.0.get()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct ShellJobId(NonZeroU64);

impl ShellJobId {
    pub(super) fn next(counter: &mut u64) -> Self {
        let raw = (*counter).max(1);
        *counter = raw.wrapping_add(1).max(1);
        Self(NonZeroU64::new(raw).expect("shell job id is non-zero"))
    }

    #[inline]
    pub(super) const fn get(self) -> u64 {
        self.0.get()
    }
}

fn next_job_id(counter: &mut u64) -> JobId {
    let raw = (*counter).max(1);
    *counter = raw.wrapping_add(1).max(1);
    JobId(NonZeroU64::new(raw).expect("job id is non-zero"))
}

// --- FileWorker ---

pub(super) enum FileJob {
    Open {
        path: PathBuf,
    },
    Save {
        path: PathBuf,
        rope: Rope,
        encoding: Encoding,
        line_ending: LineEnding,
        allow_lossy: bool,
        force_lossy_prompt: bool,
        excluded_keys: Vec<Vec<u16>>,
        excluded_paths: Vec<PathBuf>,
    },
}

pub(super) enum FileResult {
    Open {
        id: JobId,
        result: Result<LoadedFile, LoadError>,
    },
    Save {
        id: JobId,
        result: Result<SaveOutcome, SaveError>,
    },
}

#[derive(Default)]
struct FileResultsBuf {
    items: Vec<FileResult>,
    exited: bool,
    disconnect_reported: bool,
}

type FileResultsState = Arc<(Mutex<FileResultsBuf>, Condvar)>;

pub(super) struct FileWorker {
    wake: WakeHandle,
    tx: Option<mpsc::Sender<(JobId, FileJob)>>,
    results: FileResultsState,
    wake_pending: Arc<AtomicBool>,
    cancel_opens: Arc<AtomicBool>,
    next_id: u64,
    handle: Option<JoinHandle<()>>,
    closed: bool,
}

impl FileWorker {
    pub(super) fn new(wake: WakeHandle) -> Self {
        Self {
            wake,
            tx: None,
            results: Arc::new((Mutex::new(FileResultsBuf::default()), Condvar::new())),
            wake_pending: Arc::new(AtomicBool::new(false)),
            cancel_opens: Arc::new(AtomicBool::new(false)),
            next_id: 1,
            handle: None,
            closed: false,
        }
    }

    fn ensure_started(&mut self) -> bool {
        if self.closed {
            return false;
        }
        if self.tx.is_some() {
            return true;
        }
        let (tx, rx) = mpsc::channel::<(JobId, FileJob)>();
        let wake_bg = self.wake.clone();
        let results_bg = Arc::clone(&self.results);
        let wp = Arc::clone(&self.wake_pending);
        let cancel_opens_bg = Arc::clone(&self.cancel_opens);
        match thread::Builder::new().spawn(move || {
            struct ExitGuard(FileResultsState);
            impl Drop for ExitGuard {
                fn drop(&mut self) {
                    let (lock, cv) = &*self.0;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.exited = true;
                    cv.notify_all();
                }
            }
            let _exit = ExitGuard(Arc::clone(&results_bg));
            while let Ok((id, job)) = rx.recv() {
                let res = match job {
                    FileJob::Open { path } => {
                        if cancel_opens_bg.load(Ordering::Acquire) {
                            continue;
                        }
                        let result = load_file_sync(&path, &cancel_opens_bg);
                        if cancel_opens_bg.load(Ordering::Acquire) {
                            continue;
                        }
                        FileResult::Open { id, result }
                    }
                    FileJob::Save {
                        path,
                        rope,
                        encoding,
                        line_ending,
                        allow_lossy,
                        force_lossy_prompt,
                        excluded_keys,
                        excluded_paths,
                    } => FileResult::Save {
                        id,
                        result: save_file_sync(SaveRequest {
                            target_path: &path,
                            rope: &rope,
                            encoding,
                            line_ending,
                            allow_lossy,
                            force_lossy_prompt,
                            excluded_keys: &excluded_keys,
                            excluded_paths: &excluded_paths,
                        }),
                    },
                };
                {
                    let (lock, _) = &*results_bg;
                    lock.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .items
                        .push(res);
                }
                if !wp.swap(true, Ordering::SeqCst) && !wake_bg.wake() {
                    wp.store(false, Ordering::SeqCst);
                }
            }
        }) {
            Ok(h) => {
                self.tx = Some(tx);
                self.handle = Some(h);
                true
            }
            Err(_) => false,
        }
    }

    pub(super) fn submit(&mut self, job: FileJob) -> Option<JobId> {
        if !self.ensure_started() {
            return None;
        }
        let id = next_job_id(&mut self.next_id);
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send((id, job)).is_ok())
            .then_some(id)
    }

    pub(super) fn drain_results(&self) -> (Vec<FileResult>, bool) {
        // Clear wake_pending before locking results so a concurrent push cannot lose its wakeup.
        self.wake_pending.swap(false, Ordering::SeqCst);
        let (lock, _) = &*self.results;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let out = std::mem::take(&mut g.items);
        let disconnected = g.exited && !g.disconnect_reported;
        if disconnected {
            g.disconnect_reported = true;
        }
        (out, disconnected)
    }

    pub(super) fn drain_and_stop(&mut self, timeout_ms: u64) {
        self.cancel_opens.store(true, Ordering::Release);
        self.closed = true;
        self.tx = None;
        let Some(h) = self.handle.take() else {
            return;
        };
        let (lock, cv) = &*self.results;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.exited {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (g, res) = cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if res.timed_out() {
                break;
            }
        }
        let exited = guard.exited;
        drop(guard);
        if exited {
            let _ = h.join();
        }
    }
}

impl Drop for FileWorker {
    fn drop(&mut self) {
        self.drain_and_stop(5000);
    }
}

// --- FindWorker ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CancelScope {
    All,
    SearchOnly,
    ReplaceOnly,
}

impl CancelScope {
    const fn kinds(self) -> [bool; 2] {
        match self {
            Self::All => [true, true],
            Self::SearchOnly => [true, false],
            Self::ReplaceOnly => [false, true],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobKind {
    Search,
    Replace,
}

impl JobKind {
    #[inline]
    const fn idx(self) -> usize {
        match self {
            Self::Search => 0,
            Self::Replace => 1,
        }
    }
}

pub(super) struct FindJob {
    pub rope: Rope,
    pub query: String,
    pub op: FindOp,
}

pub(super) enum FindOp {
    Search {
        from: usize,
        forward: bool,
        match_case: bool,
        wrap_around: bool,
        suppress_not_found: bool,
    },
    ReplaceAll {
        replacement: String,
        orig_head: usize,
        match_case: bool,
    },
}

impl FindOp {
    fn kind(&self) -> JobKind {
        match self {
            Self::Search { .. } => JobKind::Search,
            Self::ReplaceAll { .. } => JobKind::Replace,
        }
    }
}

struct QueuedFindJob {
    id: JobId,
    hwnd: WindowHandle,
    job: FindJob,
}

impl QueuedFindJob {
    fn kind(&self) -> JobKind {
        self.job.op.kind()
    }
}

pub(super) struct FindResult {
    pub id: JobId,
    pub query: String,
    pub outcome: FindOutcome,
    hwnd: WindowHandle,
}

pub(super) enum FindOutcome {
    Search {
        forward: bool,
        suppress_not_found: bool,
        matched: Option<SearchMatch>,
    },
    ReplaceAll(ReplaceAllOutcome),
}

impl FindResult {
    pub(super) fn hwnd(&self) -> WindowHandle {
        self.hwnd
    }

    fn kind(&self) -> JobKind {
        match self.outcome {
            FindOutcome::Search { .. } => JobKind::Search,
            FindOutcome::ReplaceAll(_) => JobKind::Replace,
        }
    }
}

struct FindWorkerShared {
    queues: [VecDeque<QueuedFindJob>; 2],
    latest: [Vec<(WindowHandle, JobId)>; 2],
    results: Vec<FindResult>,
    active: Option<(JobKind, WindowHandle, JobId)>,
    next_id: u64,
    stop: bool,
    handle: Option<JoinHandle<()>>,
}

struct FindWorkerState {
    wake: WakeHandle,
    mu: Mutex<FindWorkerShared>,
    cv: Condvar,
    active_cancel: AtomicU64,
}

impl FindWorkerState {
    fn is_latest_locked(
        st: &FindWorkerShared,
        kind: JobKind,
        hwnd: WindowHandle,
        id: JobId,
    ) -> bool {
        st.latest[kind.idx()]
            .iter()
            .any(|&(h, latest_id)| h == hwnd && latest_id == id)
    }

    fn set_latest_locked(
        st: &mut FindWorkerShared,
        kind: JobKind,
        hwnd: WindowHandle,
        id: JobId,
    ) {
        if let Some(slot) = st.latest[kind.idx()].iter_mut().find(|(h, _)| *h == hwnd) {
            slot.1 = id;
        } else {
            st.latest[kind.idx()].push((hwnd, id));
        }
    }

    fn prune_locked(
        &self,
        st: &mut FindWorkerShared,
        hwnd: WindowHandle,
        kinds: [bool; 2],
        clear_latest: bool,
        dropped_jobs: &mut Vec<QueuedFindJob>,
        dropped_results: &mut Vec<FindResult>,
    ) {
        for (k, &do_kind) in kinds.iter().enumerate() {
            if !do_kind {
                continue;
            }
            if clear_latest {
                st.latest[k].retain(|&(h, _)| h != hwnd);
            }
            let mut kept = VecDeque::with_capacity(st.queues[k].len());
            for q in st.queues[k].drain(..) {
                if q.hwnd == hwnd {
                    dropped_jobs.push(q);
                } else {
                    kept.push_back(q);
                }
            }
            st.queues[k] = kept;
            if let Some((ak, ah, _)) = st.active
                && ak.idx() == k
                && ah == hwnd
            {
                self.active_cancel.store(0, Ordering::Relaxed);
            }
        }
        let mut kept_res = Vec::with_capacity(st.results.len());
        for res in st.results.drain(..) {
            if res.hwnd == hwnd && kinds[res.kind().idx()] {
                dropped_results.push(res);
            } else {
                kept_res.push(res);
            }
        }
        st.results = kept_res;
    }
}

fn find_worker_main(state: Arc<FindWorkerState>) {
    loop {
        let queued = {
            let mut st = state.mu.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.stop {
                    return;
                }
                if let Some(q) = st.queues[JobKind::Search.idx()]
                    .pop_front()
                    .or_else(|| st.queues[JobKind::Replace.idx()].pop_front())
                {
                    let kind = q.kind();
                    if !FindWorkerState::is_latest_locked(&st, kind, q.hwnd, q.id) {
                        drop(st);
                        drop(q);
                        st = state.mu.lock().unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    st.active = Some((kind, q.hwnd, q.id));
                    state.active_cancel.store(q.id.get(), Ordering::Release);
                    break q;
                }
                st = state.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };

        let QueuedFindJob { id, hwnd, job } = queued;
        let FindJob { rope, query, op } = job;
        let kind = op.kind();
        let cancel = Some((&state.active_cancel, id.get()));

        let outcome_opt = match op {
            FindOp::Search {
                from,
                forward,
                match_case,
                wrap_around,
                suppress_not_found,
            } => {
                let outcome =
                    find_in_rope(&rope, &query, from, forward, match_case, wrap_around, cancel);
                drop(rope);
                match outcome {
                    SearchOutcome::Cancelled => None,
                    SearchOutcome::Found(m) => Some(FindOutcome::Search {
                        forward,
                        suppress_not_found,
                        matched: Some(m),
                    }),
                    SearchOutcome::NotFound => Some(FindOutcome::Search {
                        forward,
                        suppress_not_found,
                        matched: None,
                    }),
                }
            }
            FindOp::ReplaceAll {
                replacement,
                orig_head,
                match_case,
            } => {
                let output =
                    replace_all_in_rope(&rope, &query, &replacement, orig_head, match_case, cancel);
                drop(rope);
                match output {
                    ReplaceAllOutcome::Cancelled => None,
                    other => Some(FindOutcome::ReplaceAll(other)),
                }
            }
        };

        let result_opt = outcome_opt.map(|outcome| FindResult {
            id,
            query,
            outcome,
            hwnd,
        });

        let mut discarded: Option<FindResult> = None;
        let mut wake = false;
        {
            let mut st = state.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.active = None;
            state.active_cancel.store(0, Ordering::Relaxed);
            if let Some(res) = result_opt {
                if !st.stop && FindWorkerState::is_latest_locked(&st, kind, hwnd, id) {
                    st.results.push(res);
                    wake = true;
                } else {
                    discarded = Some(res);
                }
            }
        }
        drop(discarded);
        if wake {
            let _ = state.wake.wake();
        }
    }
}

pub(super) struct FindWorker {
    state: Arc<FindWorkerState>,
}

impl FindWorker {
    pub(super) fn new(wake: WakeHandle) -> Self {
        Self {
            state: Arc::new(FindWorkerState {
                wake,
                mu: Mutex::new(FindWorkerShared {
                    queues: [VecDeque::new(), VecDeque::new()],
                    latest: [Vec::new(), Vec::new()],
                    results: Vec::new(),
                    active: None,
                    next_id: 1,
                    stop: false,
                    handle: None,
                }),
                cv: Condvar::new(),
                active_cancel: AtomicU64::new(0),
            }),
        }
    }

    pub(super) fn submit(&self, hwnd: WindowHandle, job: FindJob) -> Option<JobId> {
        let kind = job.op.kind();
        let mut dropped_jobs = Vec::new();
        let mut dropped_results = Vec::new();
        let id = {
            let mut st = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop {
                drop(st);
                drop(job);
                return None;
            }
            if st.handle.is_none() {
                let s = Arc::clone(&self.state);
                match thread::Builder::new()
                    .name("memo-find".to_owned())
                    .spawn(move || find_worker_main(s))
                {
                    Ok(h) => st.handle = Some(h),
                    Err(_) => {
                        drop(st);
                        drop(job);
                        return None;
                    }
                }
            }
            let id = next_job_id(&mut st.next_id);
            let mut kinds = [false; 2];
            kinds[kind.idx()] = true;
            self.state.prune_locked(
                &mut st,
                hwnd,
                kinds,
                false,
                &mut dropped_jobs,
                &mut dropped_results,
            );
            FindWorkerState::set_latest_locked(&mut st, kind, hwnd, id);
            st.queues[kind.idx()].push_back(QueuedFindJob { id, hwnd, job });
            self.state.cv.notify_one();
            Some(id)
        };
        drop((dropped_jobs, dropped_results));
        id
    }

    pub(super) fn cancel(&self, hwnd: WindowHandle, scope: CancelScope) {
        let mut dropped_jobs = Vec::new();
        let mut dropped_results = Vec::new();
        {
            let mut st = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
            self.state.prune_locked(
                &mut st,
                hwnd,
                scope.kinds(),
                true,
                &mut dropped_jobs,
                &mut dropped_results,
            );
        }
        drop((dropped_jobs, dropped_results));
    }

    pub(super) fn drain_results(&self) -> Vec<FindResult> {
        let mut st = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut st.results)
    }

    pub(super) fn stop(&mut self) {
        let (q0, q1, res, handle) = {
            let mut st = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            self.state.active_cancel.store(0, Ordering::Relaxed);
            st.latest[0].clear();
            st.latest[1].clear();
            let q0 = std::mem::take(&mut st.queues[0]);
            let q1 = std::mem::take(&mut st.queues[1]);
            let res = std::mem::take(&mut st.results);
            let handle = st.handle.take();
            self.state.cv.notify_all();
            (q0, q1, res, handle)
        };
        if let Some(h) = handle {
            let _ = h.join();
        }
        drop((q0, q1, res));
    }
}

impl Drop for FindWorker {
    fn drop(&mut self) {
        self.stop();
    }
}
