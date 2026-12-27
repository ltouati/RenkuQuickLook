// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Single-worker coalescing background preview loader with generation tracking,
//! immediate cancellation, and smooth indeterminate loading-bar kinematics.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

/// Grace delay before displaying the loading animation so fast (< 60 ms)
/// decodes flip directly to the preview without a 1-frame spinner flash.
pub const LOADING_REVEAL_DELAY: Duration = Duration::from_millis(60);

/// Hard RAM budget across prefetched static preview documents (32 MiB).
pub const MAX_PREFETCH_BYTES: usize = 32 * 1024 * 1024;
/// Maximum source file size eligible for idle background prefetching (16 MiB).
pub const MAX_PREFETCH_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum queued low-priority prefetch jobs awaiting idle worker slots.
const MAX_PREFETCH_QUEUE: usize = 4;
/// Bounded worker result channel capacity (`async-bounded-channel`).
const MAX_WORKER_OUT_CAP: usize = 16;

#[derive(Debug)]
pub struct LoadOutput<Res> {
    pub generation: u64,
    pub is_prefetch: bool,
    pub payload: Res,
}

struct PendingJob<Req> {
    generation: u64,
    is_prefetch: bool,
    request: Req,
    cancel: Arc<AtomicBool>,
}

struct MailboxState<Req> {
    pending_fg: Option<PendingJob<Req>>,
    prefetch_queue: VecDeque<PendingJob<Req>>,
    shutdown: bool,
}

struct LoaderMailbox<Req> {
    state: Mutex<MailboxState<Req>>,
    notify: Condvar,
}

/// Returns whether `path` is a safe static regular file eligible for idle
/// background prefetching (skips missing files, directories, FIFOs/devices,
/// files > 16 MiB, and all audio/video formats so prefetch never opens Media
/// Kit sessions, audio HW, or blocking special files).
pub fn is_prefetch_eligible_path(path: &Path) -> bool {
    let Ok(md) = std::fs::metadata(path) else {
        return false;
    };
    if !md.is_file() || md.len() > MAX_PREFETCH_FILE_BYTES {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    !matches!(
        ext.as_str(),
        "mp4"
            | "m4v"
            | "webm"
            | "mkv"
            | "mov"
            | "avi"
            | "mp3"
            | "flac"
            | "wav"
            | "ogg"
            | "opus"
            | "m4a"
            | "aac"
            | "aiff"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchKey {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub modified: Option<SystemTime>,
    pub page: usize,
    pub dark_mode: bool,
    pub render_dim: u32,
}

impl PrefetchKey {
    pub fn from_path(
        path: &Path,
        page: usize,
        dark_mode: bool,
        render_dim: u32,
    ) -> Option<Self> {
        let md = std::fs::metadata(path).ok()?;
        let size_bytes = if md.is_dir() { 0 } else { md.len() };
        let modified = md.modified().ok();
        Some(Self {
            path: path.to_path_buf(),
            size_bytes,
            modified,
            page,
            dark_mode,
            render_dim,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        path: &str,
        size_bytes: u64,
        page: usize,
        dark_mode: bool,
        render_dim: u32,
    ) -> Self {
        Self {
            path: PathBuf::from(path),
            size_bytes,
            modified: None,
            page,
            dark_mode,
            render_dim,
        }
    }
}

struct PrefetchEntry<V> {
    key: PrefetchKey,
    value: V,
    bytes: usize,
}

/// Byte-bounded LRU cache for silently pre-decoded static previews and PDF pages.
pub struct PrefetchCache<V: Clone> {
    max_bytes: usize,
    total_bytes: usize,
    entries: VecDeque<PrefetchEntry<V>>,
}

impl<V: Clone> PrefetchCache<V> {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            entries: VecDeque::new(),
        }
    }

    pub fn contains(&self, key: &PrefetchKey) -> bool {
        self.entries.iter().any(|e| &e.key == key)
    }

    pub fn get(&mut self, key: &PrefetchKey) -> Option<V> {
        let pos = self.entries.iter().position(|e| &e.key == key)?;
        let entry = self.entries.remove(pos)?;
        let out = entry.value.clone();
        self.entries.push_front(entry);
        Some(out)
    }

    pub fn insert(&mut self, key: PrefetchKey, value: V, bytes: usize) {
        let cost = bytes.max(1);
        if cost > self.max_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|e| e.key == key)
            && let Some(old) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        while self.total_bytes.saturating_add(cost) > self.max_bytes {
            let Some(evicted) = self.entries.pop_back() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(cost);
        self.entries.push_front(PrefetchEntry {
            key,
            value,
            bytes: cost,
        });
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

/// Runs preview decoding on a dedicated background worker thread backed by a
/// non-blocking latest-request mailbox so the GPUI UI thread NEVER blocks on
/// `submit()`, even under extreme key-repeat bursts while a slow decode is in
/// progress, and the worker exclusively owns `&mut` decoder state.
///
/// Burst submissions coalesce cleanly in O(1): any active decode is signalled
/// via its `AtomicBool` cancel flag, and superseded unstarted jobs are dropped
/// immediately without filling a blocking command channel.
pub struct AsyncLoader<Req, Res> {
    mailbox: Arc<LoaderMailbox<Req>>,
    active_cancel: Option<Arc<AtomicBool>>,
    prefetch_cancels: Vec<Arc<AtomicBool>>,
    shutdown: Arc<AtomicBool>,
    generation: u64,
    worker: Option<JoinHandle<()>>,
    _marker: std::marker::PhantomData<Res>,
}

impl<Req: Send + 'static, Res: Send + 'static> AsyncLoader<Req, Res> {
    pub fn new<F>(mut worker_fn: F) -> (Self, async_channel::Receiver<LoadOutput<Res>>)
    where
        F: FnMut(Req, &AtomicBool) -> Res + Send + 'static,
    {
        let (out_tx, out_rx) = async_channel::bounded(MAX_WORKER_OUT_CAP);
        let out_rx_evict = out_rx.clone();
        let mailbox = Arc::new(LoaderMailbox {
            state: Mutex::new(MailboxState {
                pending_fg: None,
                prefetch_queue: VecDeque::with_capacity(MAX_PREFETCH_QUEUE),
                shutdown: false,
            }),
            notify: Condvar::new(),
        });
        let mailbox_bg = Arc::clone(&mailbox);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);

        let worker = match std::thread::Builder::new()
            .name("ql-decode-worker".into())
            .spawn(move || {
                loop {
                    let job = {
                        let mut st = mailbox_bg.state.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if st.shutdown || shutdown_bg.load(Ordering::Acquire) {
                                return;
                            }
                            if let Some(fg) = st.pending_fg.take() {
                                break fg;
                            }
                            if let Some(pf) = st.prefetch_queue.pop_front() {
                                break pf;
                            }
                            st = mailbox_bg
                                .notify
                                .wait(st)
                                .unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    if job.cancel.load(Ordering::Acquire) || shutdown_bg.load(Ordering::Acquire) {
                        continue;
                    }

                    let payload = worker_fn(job.request, &job.cancel);
                    if !job.cancel.load(Ordering::Acquire) && !shutdown_bg.load(Ordering::Acquire) {
                        let mut msg = LoadOutput {
                            generation: job.generation,
                            is_prefetch: job.is_prefetch,
                            payload,
                        };
                        // Non-blocking delivery: if the bounded output queue is full for an
                        // active foreground result, evict one oldest unread entry instead of
                        // dropping the newest foreground frame (QL-H3).
                        for _ in 0..=MAX_WORKER_OUT_CAP {
                            match out_tx.try_send(msg) {
                                Ok(()) => break,
                                Err(async_channel::TrySendError::Full(returned)) => {
                                    if job.is_prefetch
                                        || job.cancel.load(Ordering::Acquire)
                                        || shutdown_bg.load(Ordering::Acquire)
                                    {
                                        break;
                                    }
                                    let _ = out_rx_evict.try_recv();
                                    msg = returned;
                                }
                                Err(async_channel::TrySendError::Closed(_)) => return,
                            }
                        }
                    }
                }
            }) {
            Ok(h) => Some(h),
            Err(err) => {
                eprintln!("[renku-quicklook] failed to spawn ql-decode-worker: {err}");
                None
            }
        };

        (
            Self {
                mailbox,
                active_cancel: None,
                prefetch_cancels: Vec::with_capacity(MAX_PREFETCH_QUEUE),
                shutdown,
                generation: 0,
                worker,
                _marker: std::marker::PhantomData,
            },
            out_rx,
        )
    }

    pub fn submit(&mut self, request: Req) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        let req_gen = self.generation;
        self.cancel_inflight_handles();
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(Arc::clone(&cancel));
        let mut st = self.mailbox.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.shutdown {
            if let Some(old) = st.pending_fg.replace(PendingJob {
                generation: req_gen,
                is_prefetch: false,
                request,
                cancel,
            }) {
                old.cancel.store(true, Ordering::Release);
            }
            for queued in st.prefetch_queue.drain(..) {
                queued.cancel.store(true, Ordering::Release);
            }
            self.mailbox.notify.notify_one();
        }
        req_gen
    }

    /// Enqueues a low-priority idle prefetch job that only runs when no
    /// foreground request is pending and is immediately preempted by `submit()`.
    pub fn submit_prefetch(&mut self, request: Req) {
        self.prefetch_cancels
            .retain(|c| !c.load(Ordering::Acquire) && Arc::strong_count(c) > 1);
        if self.prefetch_cancels.len() >= MAX_PREFETCH_QUEUE {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let mut st = self.mailbox.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown
            || st.pending_fg.is_some()
            || st.prefetch_queue.len() >= MAX_PREFETCH_QUEUE
        {
            return;
        }
        self.prefetch_cancels.push(Arc::clone(&cancel));
        st.prefetch_queue.push_back(PendingJob {
            generation: 0,
            is_prefetch: true,
            request,
            cancel,
        });
        self.mailbox.notify.notify_one();
    }

    pub fn active_generation(&self) -> u64 {
        self.generation
    }

    pub fn cancel_current(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.cancel_inflight_handles();
        let mut st = self.mailbox.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = st.pending_fg.take() {
            old.cancel.store(true, Ordering::Release);
        }
        for queued in st.prefetch_queue.drain(..) {
            queued.cancel.store(true, Ordering::Release);
        }
    }
}

impl<Req, Res> AsyncLoader<Req, Res> {
    fn cancel_inflight_handles(&mut self) {
        if let Some(active) = self.active_cancel.take() {
            active.store(true, Ordering::Release);
        }
        for flag in self.prefetch_cancels.drain(..) {
            flag.store(true, Ordering::Release);
        }
    }
}

impl<Req, Res> Drop for AsyncLoader<Req, Res> {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.cancel_inflight_handles();
        {
            let mut st = self.mailbox.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            st.pending_fg = None;
            st.prefetch_queue.clear();
        }
        self.mailbox.notify.notify_all();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Computes the horizontal pixel offset of an indeterminate sliding indicator
/// inside a track of width `track_width`, gliding back and forth with smooth
/// sinusoidal ease-in-out motion.
pub fn indeterminate_bar_offset(elapsed_secs: f32, track_width: f32, bar_width: f32) -> f32 {
    if !elapsed_secs.is_finite()
        || !track_width.is_finite()
        || !bar_width.is_finite()
        || elapsed_secs <= 0.0
        || track_width <= 0.0
        || bar_width >= track_width
    {
        return 0.0;
    }
    let travel = track_width - bar_width.max(0.0);
    // 1.4 rad/s * PI ≈ 1.43 s per full left-right-left cycle: calm, fluid desktop cadence.
    let phase = 0.5 - 0.5 * (elapsed_secs * std::f32::consts::PI * 1.4).cos();
    (phase * travel).clamp(0.0, travel)
}

/// Returns whether a load that has been running for `elapsed` should reveal
/// the loading animation in the viewport.
///
/// On initial launch (`has_existing_document == false`) the loading stage shows
/// immediately so Frame 1 never renders a blank empty viewport; when switching
/// away from an already-displayed preview (`has_existing_document == true`),
/// we wait `LOADING_REVEAL_DELAY` (60 ms) so fast files never flash a spinner.
pub fn should_reveal_loading_indicator(elapsed: Duration, has_existing_document: bool) -> bool {
    !has_existing_document || elapsed >= LOADING_REVEAL_DELAY
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, Mutex};

    #[test]
    fn delivers_decoded_result_on_worker_thread_with_matching_generation() {
        let caller_tid = std::thread::current().id();
        let (mut loader, rx) = AsyncLoader::new(move |val: u32, _cancel| {
            let worker_tid = std::thread::current().id();
            assert_ne!(worker_tid, caller_tid, "decode must run off the caller thread");
            val * 2
        });

        let req_gen = loader.submit(21);
        assert_eq!(req_gen, 1);
        assert_eq!(loader.active_generation(), 1);

        let out = rx.recv_blocking().expect("worker must send LoadOutput");
        assert_eq!(out.generation, req_gen);
        assert_eq!(out.payload, 42);
    }

    #[test]
    fn coalesces_burst_requests_and_cancels_in_flight_job() {
        let entered_first = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered_first);
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let saw_cancel_clone = Arc::clone(&saw_cancel);
        let started = Arc::new(Mutex::new(Vec::<u32>::new()));
        let started_clone = Arc::clone(&started);

        let (mut loader, rx) = AsyncLoader::new(move |id: u32, cancel| {
            started_clone.lock().unwrap().push(id);
            if id == 1 {
                entered_clone.wait();
                // Wait until cancelled by a newer submission (bounded timeout for test safety).
                for _ in 0..200 {
                    if cancel.load(Ordering::Acquire) {
                        saw_cancel_clone.store(true, Ordering::Release);
                        return 0;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            id * 10
        });

        let g1 = loader.submit(1);
        entered_first.wait();

        // While job 1 is running, burst jobs 2, 3, 4; only job 4 should run next.
        let _g2 = loader.submit(2);
        let _g3 = loader.submit(3);
        let g4 = loader.submit(4);
        assert!(g4 > g1);
        assert_eq!(loader.active_generation(), g4);

        // Drain until we receive g4 (cancelled job 1 must NOT produce a result).
        let out = rx.recv_blocking().expect("must receive final coalesced result");
        assert!(saw_cancel.load(Ordering::Acquire), "in-flight job must observe cancel");
        assert_eq!(out.generation, g4, "cancelled job must be suppressed");
        assert_eq!(out.payload, 40);

        let ran = started.lock().unwrap().clone();
        assert_eq!(ran, vec![1, 4], "intermediate queued requests must coalesce");
    }

    #[test]
    fn cancel_current_cancels_active_job_and_drop_shuts_down_cleanly() {
        let entered = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_clone = Arc::clone(&cancelled);

        let (mut loader, rx) = AsyncLoader::new(move |_: (), cancel| {
            entered_clone.wait();
            for _ in 0..200 {
                if cancel.load(Ordering::Acquire) {
                    cancelled_clone.store(true, Ordering::Release);
                    return 99u32;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            1u32
        });

        loader.submit(());
        entered.wait();
        loader.cancel_current();
        drop(loader);

        // Channel closes once worker thread exits after seeing stop + cancel.
        assert!(rx.recv_blocking().is_err(), "cancelled result must not be emitted");
        assert!(cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn indeterminate_bar_offset_oscillates_smoothly_within_bounds() {
        let track = 220.0;
        let bar = 72.0;
        let travel = track - bar;

        let at_0 = indeterminate_bar_offset(0.0, track, bar);
        assert!(at_0.abs() < 1e-3, "starts at left edge, got {at_0}");

        // Sample across 3 seconds; must stay strictly in [0, travel] and traverse both ends.
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        for step in 0..300 {
            let t = step as f32 * 0.01;
            let x = indeterminate_bar_offset(t, track, bar);
            assert!(
                (0.0..=travel + 1e-4).contains(&x),
                "offset {x} out of [0, {travel}] at t={t}"
            );
            min_x = min_x.min(x);
            max_x = max_x.max(x);
        }
        assert!(min_x < 1.0 && max_x > travel - 1.0, "must sweep full track");

        // Degenerate inputs never produce NaN or negative offsets.
        assert_eq!(indeterminate_bar_offset(f32::NAN, track, bar), 0.0);
        assert_eq!(indeterminate_bar_offset(-5.0, track, bar), 0.0);
        assert_eq!(indeterminate_bar_offset(0.5, 50.0, 80.0), 0.0);
        assert_eq!(indeterminate_bar_offset(0.5, 0.0, 20.0), 0.0);
    }

    #[test]
    fn reveal_delay_prevents_flash_on_fast_loads_and_shows_on_slow_loads() {
        // Switching away from an existing preview waits 60 ms to avoid flicker.
        assert!(!should_reveal_loading_indicator(Duration::from_millis(0), true));
        assert!(!should_reveal_loading_indicator(Duration::from_millis(30), true));
        assert!(!should_reveal_loading_indicator(Duration::from_millis(59), true));
        assert!(should_reveal_loading_indicator(Duration::from_millis(60), true));
        assert!(should_reveal_loading_indicator(Duration::from_millis(500), true));

        // Initial launch (no prior preview) shows the loading stage immediately.
        assert!(should_reveal_loading_indicator(Duration::from_millis(0), false));
    }

    #[test]
    fn prefetch_cache_enforces_byte_budget_and_lru_eviction() {
        let mut cache: PrefetchCache<u32> = PrefetchCache::new(100);
        let k1 = PrefetchKey::for_test("/a.png", 10, 0, false, 0);
        let k2 = PrefetchKey::for_test("/b.png", 20, 0, false, 0);
        let k3 = PrefetchKey::for_test("/c.png", 30, 0, false, 0);

        cache.insert(k1.clone(), 1, 45);
        cache.insert(k2.clone(), 2, 45);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 90);

        // Touch k1 so k2 becomes the LRU victim when k3 (45 B) arrives.
        assert_eq!(cache.get(&k1), Some(1));
        cache.insert(k3.clone(), 3, 45);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 90);
        assert_eq!(cache.get(&k2), None);
        assert_eq!(cache.get(&k1), Some(1));
        assert_eq!(cache.get(&k3), Some(3));

        // Oversized item (> max_bytes) is rejected without corrupting existing entries.
        let huge = PrefetchKey::for_test("/huge.raw", 999, 0, false, 0);
        cache.insert(huge.clone(), 9, 101);
        assert_eq!(cache.get(&huge), None);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn prefetch_eligibility_skips_directories_oversized_and_media_files() {
        let dir = std::env::temp_dir().join("renku_ql_prefetch_elig_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let subdir = dir.join("folder");
        std::fs::create_dir_all(&subdir).unwrap();
        let png = dir.join("photo.png");
        let pdf = dir.join("doc.PDF");
        let mp4 = dir.join("clip.mp4");
        let mp3 = dir.join("song.MP3");
        let webm = dir.join("movie.webm");
        std::fs::write(&png, b"png").unwrap();
        std::fs::write(&pdf, b"pdf").unwrap();
        std::fs::write(&mp4, b"mp4").unwrap();
        std::fs::write(&mp3, b"mp3").unwrap();
        std::fs::write(&webm, b"webm").unwrap();

        assert!(is_prefetch_eligible_path(&png));
        assert!(is_prefetch_eligible_path(&pdf));
        assert!(!is_prefetch_eligible_path(&subdir));
        assert!(!is_prefetch_eligible_path(&mp4));
        assert!(!is_prefetch_eligible_path(&mp3));
        assert!(!is_prefetch_eligible_path(&webm));
        assert!(!is_prefetch_eligible_path(&dir.join("missing.png")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreground_submission_preempts_and_cancels_idle_prefetch() {
        let entered_prefetch = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered_prefetch);
        let saw_prefetch_cancel = Arc::new(AtomicBool::new(false));
        let saw_clone = Arc::clone(&saw_prefetch_cancel);

        let (mut loader, rx) = AsyncLoader::new(move |id: u32, cancel| {
            if id == 100 {
                entered_clone.wait();
                for _ in 0..200 {
                    if cancel.load(Ordering::Acquire) {
                        saw_clone.store(true, Ordering::Release);
                        return 0;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            id
        });

        loader.submit_prefetch(100);
        loader.submit_prefetch(101);
        entered_prefetch.wait();

        // Foreground submission must cancel in-flight prefetch 100 and drop queued 101.
        let fg_gen = loader.submit(7);
        let out = rx.recv_blocking().expect("must receive foreground output");
        assert!(saw_prefetch_cancel.load(Ordering::Acquire));
        assert!(!out.is_prefetch);
        assert_eq!(out.generation, fg_gen);
        assert_eq!(out.payload, 7);

        // Ensure queued prefetch 101 was discarded and does not arrive afterwards.
        std::thread::sleep(Duration::from_millis(40));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn idle_prefetch_delivers_marked_outputs_in_fifo_order() {
        let (mut loader, rx) = AsyncLoader::new(move |id: u32, _cancel| id * 3);
        loader.submit_prefetch(2);
        loader.submit_prefetch(4);

        let o1 = rx.recv_blocking().expect("first prefetch");
        let o2 = rx.recv_blocking().expect("second prefetch");
        assert!(o1.is_prefetch && o1.generation == 0 && o1.payload == 6);
        assert!(o2.is_prefetch && o2.generation == 0 && o2.payload == 12);
    }

    #[test]
    fn worker_exclusively_owns_mutable_state_without_mutex() {
        let mut owned_sum = 0u32;
        let (mut loader, rx) = AsyncLoader::new(move |delta: u32, _cancel| {
            owned_sum += delta;
            owned_sum
        });
        let g1 = loader.submit(10);
        assert_eq!(rx.recv_blocking().unwrap().payload, 10);
        let g2 = loader.submit(5);
        let out2 = rx.recv_blocking().unwrap();
        assert!(g2 > g1);
        assert_eq!(out2.generation, g2);
        assert_eq!(out2.payload, 15);
    }

    #[test]
    fn rapid_burst_submit_never_blocks_caller_and_full_output_preserves_latest_foreground() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_bg = Arc::clone(&entered);
        let release_bg = Arc::clone(&release);

        let (mut loader, rx) = AsyncLoader::new(move |id: u32, _cancel| {
            if id == 1 {
                entered_bg.wait();
                release_bg.wait();
            }
            id
        });

        let _ = loader.submit(1);
        entered.wait();

        // Submit 200 requests (> previous sync_channel cap of 32) while worker is
        // blocked on job 1: must complete non-blockingly in milliseconds.
        let t0 = std::time::Instant::now();
        let mut last_gen = 0;
        for id in 2..=200 {
            last_gen = loader.submit(id);
        }
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "burst submit must never block the UI thread"
        );
        release.wait();

        let out = rx.recv_blocking().expect("latest coalesced result must arrive");
        assert_eq!(out.generation, last_gen);
        assert_eq!(out.payload, 200);

        // Now fill the output channel completely without draining, then submit a
        // new foreground job and verify the latest foreground result is NOT dropped.
        drop(loader);
        let (mut loader2, rx2) = AsyncLoader::new(move |id: u32, _cancel| id);
        let mut latest_gen = 0;
        for id in 1..=(MAX_WORKER_OUT_CAP as u32 + 8) {
            latest_gen = loader2.submit(id);
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(25));
        let mut received = Vec::new();
        while let Ok(item) = rx2.try_recv() {
            received.push(item);
        }
        let last = received.last().expect("must deliver latest foreground result");
        assert_eq!(last.generation, latest_gen);
        assert_eq!(last.payload, MAX_WORKER_OUT_CAP as u32 + 8);
    }
}
