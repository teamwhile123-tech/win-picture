//! Bounded prefetch decode pool.
//!
//! [`AssetPool`] owns a fixed number of decode worker threads and a sliding
//! "window" of paths around the image the user is currently looking at. Every
//! time the window moves ([`AssetPool::set_window`]) the pool:
//!
//! 1. keeps already-cached and already-failed paths out of the queue,
//! 2. cancels queued tasks that left the window and drops them from the queue,
//! 3. marks running tasks that left the window as cancelled (their result is
//!    discarded and never written to the LRU or the failure cache),
//! 4. keeps running tasks that are still inside the window and re-tags them with
//!    the new generation, and
//! 5. enqueues the paths of the new window that are neither cached, failed nor
//!    already being decoded, ordered by distance from the center:
//!    `N, N+1, N-1, N+2, N-2, ...`.
//!
//! Workers decode with [`crate::decoder::decode_asset_file`] and never hold the
//! pool lock while decoding or while invoking the `on_event` callback. A
//! successful result is stored in the byte-budget LRU ([`ByteLru`]) keyed by
//! path and reported as [`CacheEvent::Ready`]; decode failures are reported as
//! `Ready` with `Err(Display)`, are not cached, and are remembered in a
//! negative cache so that a broken image is not decoded again and again (see
//! [`AssetPool::get_failure`] / [`AssetPool::clear_failures`]). Assets larger
//! than the whole cache capacity are reported as `Ready` but never cached (the
//! caller still receives the `Arc` and can display it).
//!
//! # Task identity and deduplication
//!
//! There is at most one task per path. A task is identified by a monotonically
//! increasing `seq`; queue entries are validated against the task table when
//! popped, so removing or re-prioritising a queued task never requires a linear
//! scan of the heap. When a path leaves the window while it is being decoded,
//! the task stays registered as `Running` (with its cancel flag set) until the
//! decoder returns, so the path cannot be decoded twice concurrently. If the
//! path comes back into the window before that decode finishes, the task is kept
//! and its generation is updated; if it comes back after the result was
//! discarded, a fresh task is enqueued.
//!
//! # Event ordering
//!
//! `on_event` is invoked on a worker thread after the pool lock has been
//! released, so the callback must be quick and non-blocking (post a message to
//! the UI event loop). The callback may call back into the pool (for example
//! `set_window`) without deadlocking; calling [`shutdown`](AssetPool::shutdown)
//! from inside the callback is safe too (the calling worker is detached rather
//! than joined with itself). The generation/index carried by a [`ReadyAsset`]
//! are read under the lock at the moment the result is accepted; a window change
//! that happens after that moment (but before the callback runs) can therefore
//! make the event stale, and the receiver is expected to ignore events whose
//! generation is not current. Likewise, if the caller [`insert`](AssetPool::insert)s
//! an asset for a path whose decode is being accepted at the same time, a
//! `Ready(Err)` for that path may still be delivered after the insert; receivers
//! should prefer the cached asset when both exist.
//!
//! # Path keys
//!
//! Cache entries, failure records, tasks and the window index are keyed by a
//! normalized [`PathKey`], so on Windows `d:\pics\photo.JPG`,
//! `D:/pics/Photo.jpg` and `D:\pics\photo.jpg\` all denote the same entry:
//!
//! * `/` is folded to `\`;
//! * redundant trailing `\` are removed, except for a drive root such as `C:\`
//!   (the same rule as `fs::paths_equal`);
//! * the path is lower-cased with Unicode full case mapping
//!   ([`char::to_lowercase`]).
//!
//! The fold is lexical: `.`/`..`, short (8.3) names and symlinks are not
//! resolved, and it is not locale-aware. `fs::paths_equal` uses
//! `CompareStringOrdinal(..., ignoreCase = TRUE)`, which compares UTF-16 code
//! units with a simple 1:1 case mapping; Unicode lower-casing expands a few
//! characters differently (for example `İ` becomes `i` plus a combining dot,
//! and Greek sigma is context-sensitive), so exotic names can fold differently
//! from `paths_equal`. For ordinary names (ASCII, CJK, ...) both agree. On
//! other platforms paths are used exactly as given (case-sensitive).
//!
//! Decoding and [`ReadyAsset::path`] keep the original spelling from the
//! window listing; only the internal keys are normalized. The public
//! [`AssetPool`] methods accept any spelling of a path.

use std::borrow::Borrow;
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashMap};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::decoder::{ImageAsset, decode_asset_file};
use crate::trace;

use super::lru::ByteLru;

/// Default ceiling for the estimated decoded bytes of concurrently running
/// decodes (1 GiB). See [`PoolConfig::max_in_flight_bytes`].
pub const DEFAULT_MAX_IN_FLIGHT_BYTES: u64 = 1024 * 1024 * 1024;

/// Configuration for an [`AssetPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolConfig {
    /// Number of decode worker threads. `0` is treated as `1`.
    pub workers: usize,
    /// Byte budget of the decoded-asset LRU; see [`AssetPool::capacity_bytes`].
    pub capacity_bytes: u64,
    /// Ceiling for the summed estimated decoded size of the decodes running
    /// right now. The estimate is the current image's decoded size handed to
    /// [`AssetPool::set_window_extent`] with the window; when it is `0`
    /// (unknown) or this limit is `0`, workers are bounded only by their
    /// count. With a ~517 MiB estimate and the 1 GiB default at most one
    /// oversized decode runs at a time, so four workers can never decode
    /// four oversized images (and their transient second buffers) at once.
    pub max_in_flight_bytes: u64,
}

impl Default for PoolConfig {
    /// `workers` is `available_parallelism() - 1` clamped to `2..=4`, further
    /// limited by the available physical memory (see
    /// [`crate::memory::decode_worker_limit`]); the cache budget is derived
    /// from the physical memory as well (see
    /// [`crate::memory::cache_capacity_bytes`], twice the per-image decode
    /// budget, capped at 512 MiB); the in-flight estimate ceiling defaults to
    /// [`DEFAULT_MAX_IN_FLIGHT_BYTES`].
    fn default() -> Self {
        let cores = thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(2);
        let core_workers = cores.saturating_sub(1).clamp(2, 4);
        Self {
            workers: crate::memory::decode_worker_limit(core_workers),
            capacity_bytes: crate::memory::cache_capacity_bytes(),
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
        }
    }
}

/// A finished task delivered to the [`AssetPool`] callback.
///
/// `generation` and `index` describe the window at the time the result was
/// accepted (see the module docs on event ordering). `result` is `Ok` for a
/// decoded asset and `Err` with the decoder's `Display` message otherwise;
/// `decode_time` measures only the decode call, not the queue wait.
#[derive(Clone)]
pub struct ReadyAsset {
    /// Generation of the window the task belongs to.
    pub generation: u64,
    /// Index of `path` in that window.
    pub index: usize,
    /// Path as spelled by the window listing when the result was accepted (the
    /// decode itself may have used another spelling of the same file on
    /// Windows).
    pub path: PathBuf,
    /// Decoded asset, or the decoder's error message.
    pub result: Result<Arc<ImageAsset>, String>,
    /// Wall-clock time spent inside the decoder.
    pub decode_time: Duration,
}

/// Event delivered by [`AssetPool`]'s callback.
#[derive(Clone)]
pub enum CacheEvent {
    /// A task finished and its result is still wanted.
    Ready(ReadyAsset),
}

/// Decoded-asset LRU, failure (negative) cache and a fixed-size decode worker
/// pool with a prefetch window.
///
/// See the [module documentation](self) for the scheduling and caching rules.
pub struct AssetPool {
    shared: Arc<Shared>,
    /// Joined worker handles; empty once [`shutdown`](AssetPool::shutdown) ran.
    handles: Mutex<Vec<JoinHandle<()>>>,
    capacity: u64,
}

impl AssetPool {
    /// Creates the pool and spawns its worker threads (`winpic-decode-0`, ...).
    ///
    /// If a worker thread cannot be spawned the pool continues with the workers
    /// that did start (logged through [`crate::trace`]); it never panics.
    pub fn new(config: PoolConfig, on_event: impl Fn(CacheEvent) + Send + Sync + 'static) -> Self {
        let workers = config.workers.max(1);
        let (tx, rx) = mpsc::channel::<()>();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                lru: ByteLru::new(config.capacity_bytes),
                failures: HashMap::new(),
                decode_times: HashMap::new(),
                prune_large_above_bytes: crate::session::PREFETCH_NORMAL_MAX_BYTES,
                window: Window::empty(0),
                tasks: HashMap::new(),
                queue: BinaryHeap::new(),
                next_seq: 0,
                shutdown: false,
                running_estimated_bytes: 0,
            }),
            dispatch: Mutex::new(rx),
            tx: Mutex::new(tx),
            on_event: Arc::new(on_event),
            in_flight: AtomicUsize::new(0),
            max_in_flight_bytes: config.max_in_flight_bytes,
        });

        let mut handles = Vec::with_capacity(workers);
        for index in 0..workers {
            let worker_shared = Arc::clone(&shared);
            let spawned = thread::Builder::new()
                .name(format!("winpic-decode-{index}"))
                .spawn(move || worker_loop(worker_shared));
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(err) => trace::log(format!(
                    "cache: failed to spawn decode worker {index}: {err}"
                )),
            }
        }
        if handles.is_empty() {
            trace::log("cache: no decode worker could be spawned; prefetch is disabled");
        }

        Self {
            shared,
            handles: Mutex::new(handles),
            capacity: config.capacity_bytes,
        }
    }

    /// Updates the current directory / center index / prefetch radius.
    ///
    /// `paths` is the full listing and `center` the index of the image on
    /// display; the window covers every index within `radius` of `center`
    /// (clamped to the listing). Queued tasks that left the window are cancelled
    /// and removed, running tasks that left the window get their cancel flag set,
    /// tasks that are still in the window are kept (a running task gets the new
    /// `generation`; a queued one also gets its priority recomputed), and the
    /// remaining window paths that are neither cached, remembered as failed nor
    /// already being decoded are enqueued in the order
    /// `N, N+1, N-1, N+2, N-2, ...`.
    ///
    /// A task whose decode was cancelled is dropped even if its path is in the
    /// new window again; a fresh task is enqueued for it instead (or the running
    /// task is simply kept if it had not finished yet).
    ///
    /// Paths are compared through their normalized keys (see the module docs):
    /// on Windows entries that differ only in case or separator style are the
    /// same path and are decoded once, at the index closest to the center.
    pub fn set_window(&self, generation: u64, paths: Arc<[PathBuf]>, center: usize, radius: usize) {
        self.set_window_extent(generation, paths, center, radius, radius, 0);
    }

    /// Like [`set_window`](AssetPool::set_window) but with an asymmetric
    /// window: `backward` neighbours before `center` and `forward`
    /// neighbours after it (each clamped to the listing).
    ///
    /// `estimated_asset_bytes` is the caller's best estimate of one decoded
    /// asset's RGBA8 size in this window (typically the current image's
    /// size, `0` when unknown). It drives the in-flight ceiling from
    /// [`PoolConfig::max_in_flight_bytes`]: a queued job is only started
    /// while the summed estimates of the running jobs stay below the
    /// ceiling, so several workers cannot decode several oversized images
    /// (each with a transient second buffer) at the same time.
    pub fn set_window_extent(
        &self,
        generation: u64,
        paths: Arc<[PathBuf]>,
        center: usize,
        backward: usize,
        forward: usize,
        estimated_asset_bytes: u64,
    ) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.shutdown {
            return;
        }
        let window = Window::new(
            generation,
            paths,
            center,
            backward,
            forward,
            estimated_asset_bytes,
        );

        // Reconcile tasks that already exist. A running task whose path is
        // already in the LRU (for example because the caller inserted the
        // asset while the decode was running) stays cancelled: its result is no
        // longer needed and must not replace the inserted asset.
        let State { lru, tasks, .. } = &mut *state;
        let mut removed = Vec::new();
        for (key, task) in tasks.iter_mut() {
            match window.index_of(key) {
                Some(index) => {
                    task.generation = generation;
                    // Keep the original spelling in sync with the listing; the
                    // key itself never changes.
                    task.path = window.paths[index].clone();
                    if task.state == TaskState::Queued {
                        task.prio = priority(window.center, index);
                    } else if !lru.contains(key.as_path()) {
                        // Still wanted: let the in-flight decode deliver its
                        // result under the new generation.
                        task.cancel.store(false, AtomicOrdering::Release);
                    } else {
                        task.cancel.store(true, AtomicOrdering::Release);
                    }
                }
                None => {
                    task.cancel.store(true, AtomicOrdering::Release);
                    if task.state == TaskState::Queued {
                        removed.push(key.clone());
                    }
                }
            }
        }
        for key in removed {
            state.tasks.remove(&key);
        }

        // Rebuild the queue from the queued tasks so the new priorities and
        // cancelled entries take effect immediately.
        state.queue.clear();
        let queued: Vec<(PathKey, u64, u64)> = state
            .tasks
            .iter()
            .filter(|(_, task)| task.state == TaskState::Queued)
            .map(|(key, task)| (key.clone(), task.prio, task.seq))
            .collect();
        for (key, prio, seq) in queued {
            state.queue.push(QueueEntry { prio, seq, key });
        }

        let order = window.priority_order();
        state.window = window;

        // Immediately evict large cached assets (above the normal-image
        // threshold) that fell outside the new window so their pixel buffers
        // are freed without waiting for LRU pressure. Normal images keep
        // regular LRU behaviour.
        let prune_threshold = state.prune_large_above_bytes;
        let evicted = {
            let State { lru, window, .. } = &mut *state;
            lru.retain(|key, asset| {
                asset.rgba_bytes() <= prune_threshold || window.index_of(key).is_some()
            })
        };
        for (evicted_key, _) in evicted {
            state.decode_times.remove(&evicted_key);
        }

        let mut new_jobs = 0usize;
        for index in order {
            let path = state.window.paths[index].clone();
            let key = PathKey::new(&path);
            if enqueue_path(&mut state, &key, &path) {
                new_jobs += 1;
            }
        }
        drop(state);

        wake(&self.shared, new_jobs);
    }

    /// Synchronous LRU lookup; a hit refreshes the entry's recency.
    ///
    /// Never triggers a decode. Works after [`shutdown`](AssetPool::shutdown)
    /// (the cache content is still readable). On Windows any spelling of the
    /// same path (case, `/` versus `\`, redundant trailing `\`) hits.
    pub fn get_cached(&self, path: &Path) -> Option<Arc<ImageAsset>> {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = PathKey::new(path);
        state.lru.get(key.as_path()).cloned()
    }

    /// Places an already-decoded asset into the LRU, replacing any entry for the
    /// same path.
    ///
    /// Any queued task for `path` is cancelled and removed, and any running
    /// task is cancelled (its result will be discarded). A previous failure
    /// record for `path` is removed (a successful decode supersedes it). An
    /// asset larger than the cache capacity is not cached and leaves decode
    /// tasks untouched, but its failure record is still cleared. After
    /// [`shutdown`](AssetPool::shutdown) this is a no-op. On Windows `path` may
    /// be any spelling of the file; the entry is shared with every other
    /// spelling.
    pub fn insert(&self, path: PathBuf, asset: Arc<ImageAsset>) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.shutdown {
            return;
        }
        let key = PathKey::new(&path);
        state.failures.remove(&key);
        let size = asset.byte_size();
        if size > state.lru.capacity() {
            // Can never fit; do not disturb the cache or the decode tasks.
            return;
        }
        let mut drop_queued = false;
        if let Some(task) = state.tasks.get(&key) {
            task.cancel.store(true, AtomicOrdering::Release);
            drop_queued = task.state == TaskState::Queued;
        }
        if drop_queued {
            state.tasks.remove(&key);
        }
        let evicted = state.lru.insert(key.clone(), asset, size);
        for (evicted_key, _) in evicted {
            state.decode_times.remove(&evicted_key);
        }
        state.decode_times.remove(&key);
    }

    /// Removes `path` from the LRU (and forgets its recorded decode time),
    /// returning true when an entry was present. Used when an oversized
    /// image's CPU copy is released after its GPU upload completed: the
    /// caller still holds (or drops) its own `Arc`, this only drops the
    /// pool's cache reference. Never triggers a decode.
    pub fn evict(&self, path: &Path) -> bool {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = PathKey::new(path);
        let removed = state.lru.remove(key.as_path()).is_some();
        if removed {
            state.decode_times.remove(&key);
        }
        removed
    }

    /// Real decode duration recorded for `path` when its asset was decoded by
    /// this pool and entered the LRU, so a cache hit can report the true
    /// decode cost instead of `0`. `None` when the asset was inserted from
    /// outside or has since been evicted. On Windows any spelling hits.
    pub fn decode_time(&self, path: &Path) -> Option<Duration> {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = PathKey::new(path);
        state.decode_times.get(&key).copied()
    }

    /// Returns the remembered error message for `path`, if its last decode
    /// attempt failed.
    ///
    /// Failed paths are not decoded again until [`clear_failures`](AssetPool::clear_failures)
    /// is called or an asset is [`insert`](AssetPool::insert)ed for the path.
    /// On Windows `path` may be any spelling of the failed file.
    pub fn get_failure(&self, path: &Path) -> Option<String> {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = PathKey::new(path);
        state.failures.get(&key).map(|message| message.to_string())
    }

    /// Forgets every remembered decode failure and retries the failed paths
    /// that are still inside the current window (and not cached or already
    /// being decoded).
    ///
    /// Call this when the directory is re-scanned or the files may have changed
    /// on disk; callers usually follow it with a [`set_window`](AssetPool::set_window)
    /// for the refreshed listing. No-op after [`shutdown`](AssetPool::shutdown).
    pub fn clear_failures(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.shutdown || state.failures.is_empty() {
            return;
        }
        state.failures.clear();
        let order = state.window.priority_order();
        let paths = Arc::clone(&state.window.paths);
        let mut new_jobs = 0usize;
        for index in order {
            let path = paths[index].clone();
            let key = PathKey::new(&path);
            if enqueue_path(&mut state, &key, &path) {
                new_jobs += 1;
            }
        }
        drop(state);
        wake(&self.shared, new_jobs);
    }

    /// Cancels every queued and running task and empties the window.
    ///
    /// The LRU and the failure cache are kept (quick navigation within the same
    /// directory still benefits from both; call [`clear_failures`](AssetPool::clear_failures)
    /// when the files may have changed). Running decodes finish on their worker
    /// thread but their results are discarded. Queued tasks are removed
    /// immediately. The pool remains usable: a later
    /// [`set_window`](AssetPool::set_window) enqueues tasks again.
    pub fn cancel_all(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.shutdown {
            return;
        }
        let mut removed = Vec::new();
        for (key, task) in &state.tasks {
            task.cancel.store(true, AtomicOrdering::Release);
            if task.state == TaskState::Queued {
                removed.push(key.clone());
            }
        }
        for key in removed {
            state.tasks.remove(&key);
        }
        state.queue.clear();
        state.window = Window::empty(state.window.generation);
    }

    /// Total size in bytes of the assets currently held in the LRU.
    pub fn cached_bytes(&self) -> u64 {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.lru.bytes()
    }

    /// Number of assets currently held in the LRU.
    pub fn cached_count(&self) -> usize {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.lru.len()
    }

    /// Byte budget of the LRU, as configured at construction.
    pub fn capacity_bytes(&self) -> u64 {
        self.capacity
    }

    /// Stops the pool: cancels every task, forgets remembered failures, wakes
    /// and joins all worker threads.
    ///
    /// A decode that is already running cannot be interrupted; `shutdown`
    /// waits for it to return (its result is discarded) before joining the
    /// worker. Idempotent; calling it again (or dropping the pool afterwards)
    /// does nothing. When called from inside the `on_event` callback, the
    /// calling worker cannot join itself: it is detached, cancels/joins the
    /// other workers, and exits after the callback returns. After `shutdown`,
    /// [`set_window`](AssetPool::set_window), [`insert`](AssetPool::insert),
    /// [`cancel_all`](AssetPool::cancel_all) and
    /// [`clear_failures`](AssetPool::clear_failures) are no-ops, while
    /// [`get_cached`](AssetPool::get_cached) still reads the cache and
    /// [`get_failure`](AssetPool::get_failure) returns `None` (failures were
    /// cleared).
    pub fn shutdown(&self) {
        let handles = {
            let mut guard = self
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.is_empty() {
                return;
            }
            std::mem::take(&mut *guard)
        };
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.shutdown = true;
            state.queue.clear();
            state.failures.clear();
            for (_, task) in state.tasks.drain() {
                task.cancel.store(true, AtomicOrdering::Release);
            }
            state.window = Window::empty(state.window.generation);
        }
        // Wake every worker: idle ones exit via the shutdown flag, busy ones see
        // it as soon as their current decode returns.
        wake(&self.shared, handles.len());
        let current = thread::current().id();
        for handle in handles {
            if handle.thread().id() == current {
                // Called from inside the callback: joining ourselves would
                // deadlock. The worker exits on its own after the callback.
                continue;
            }
            let _ = handle.join();
        }
    }
}

impl Drop for AssetPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// --------------------------------------------------------------------------- //
// Internal state
// --------------------------------------------------------------------------- //

struct Shared {
    max_in_flight_bytes: u64,
    state: Mutex<State>,
    /// Receive end of the wake-up channel; a worker blocks on it while idle.
    /// Workers share the receiver behind a mutex so that one wake-up token
    /// wakes exactly one worker.
    dispatch: Mutex<Receiver<()>>,
    /// Send end of the wake-up channel; one token is sent per enqueued task
    /// (and per worker on shutdown). Extra tokens only cause a harmless
    /// spurious wake-up. `Sender` is not `Sync`, hence the mutex.
    tx: Mutex<Sender<()>>,
    on_event: Arc<dyn Fn(CacheEvent) + Send + Sync>,
    /// Number of results that were accepted and whose `on_event` call has not
    /// returned yet. Used by tests to observe quiescence without sleeping.
    in_flight: AtomicUsize,
}

struct State {
    lru: ByteLru<PathKey, Arc<ImageAsset>>,
    /// Negative cache: paths whose last decode attempt failed, with the error
    /// message that was reported. Such paths are not enqueued again until
    /// [`AssetPool::clear_failures`] or a successful [`AssetPool::insert`].
    failures: HashMap<PathKey, Arc<str>>,
    /// Real decode duration per path, recorded when a pool decode lands in
    /// the LRU (and pruned when the entry is evicted), so a later cache hit
    /// can report the true decode cost instead of `0`.
    decode_times: HashMap<PathKey, Duration>,
    /// RGBA8 byte threshold above which cached entries outside the active
    /// window are pruned immediately on window updates.
    prune_large_above_bytes: u64,
    /// Summed estimated decoded bytes of the tasks currently running; see
    /// [`PoolConfig::max_in_flight_bytes`]. Incremented when a job is popped
    /// and decremented when its result is accepted/discarded.
    running_estimated_bytes: u64,
    window: Window,
    /// Every queued or running task, keyed by normalized path (deduplication).
    tasks: HashMap<PathKey, Task>,
    /// Priority queue of queued tasks; entries are validated against `tasks`.
    queue: BinaryHeap<QueueEntry>,
    next_seq: u64,
    shutdown: bool,
}

struct Task {
    generation: u64,
    prio: u64,
    cancel: Arc<AtomicBool>,
    state: TaskState,
    seq: u64,
    /// Original spelling of the path from the window listing; used for the
    /// decode itself and for `ReadyAsset::path`. Never used as a map key.
    path: PathBuf,
}

/// Normalized path key used for every internal map (LRU, failures, tasks,
/// window index).
///
/// On Windows the key is the path with `/` folded to `\`, redundant trailing
/// `\` removed (drive roots like `C:\` are kept) and Unicode lower-cased; on
/// other platforms it is the path unchanged. See the module docs for the exact
/// rules and how they relate to `fs::paths_equal`.
///
/// The key borrows as a [`Path`] (and exposes it through [`PathKey::as_path`]),
/// so `HashMap<PathKey, _>` and `ByteLru<PathKey, _>` can be queried with a
/// plain `&Path`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PathKey(PathBuf);

impl PathKey {
    /// Normalizes `path` into a key.
    pub(crate) fn new(path: &Path) -> Self {
        #[cfg(windows)]
        {
            use std::ffi::OsString;
            use std::os::windows::ffi::{OsStrExt, OsStringExt};

            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            for unit in &mut wide {
                if *unit == u16::from(b'/') {
                    *unit = u16::from(b'\\');
                }
            }
            // Same trailing-separator rule as `fs::paths_equal`: drop redundant
            // separators, but keep a drive root such as `C:\`.
            while wide.len() > 1 && wide[wide.len() - 1] == u16::from(b'\\') {
                let is_drive_root = wide.len() == 3 && wide[1] == u16::from(b':');
                if is_drive_root {
                    break;
                }
                wide.pop();
            }
            // Unicode full case mapping. The result may be longer than the input
            // (for example `İ` -> `i` + combining dot), so build a fresh buffer;
            // unpaired surrogates cannot be case-folded and are kept unchanged.
            let mut folded: Vec<u16> = Vec::with_capacity(wide.len());
            for decoded in char::decode_utf16(wide) {
                match decoded {
                    Ok(ch) => {
                        for lower in ch.to_lowercase() {
                            let mut buf = [0u16; 2];
                            folded.extend_from_slice(lower.encode_utf16(&mut buf));
                        }
                    }
                    Err(err) => folded.push(err.unpaired_surrogate()),
                }
            }
            Self(PathBuf::from(OsString::from_wide(&folded)))
        }
        #[cfg(not(windows))]
        {
            Self(path.to_path_buf())
        }
    }

    pub(crate) fn as_path(&self) -> &Path {
        &self.0
    }
}

impl Borrow<Path> for PathKey {
    fn borrow(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for PathKey {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskState {
    Queued,
    Running,
}

/// A queue entry. Ordering: lowest `prio` first (BinaryHeap is a max-heap), ties
/// broken by the lowest `seq` (FIFO).
struct QueueEntry {
    prio: u64,
    seq: u64,
    key: PathKey,
}

impl PartialEq for QueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.prio == other.prio && self.seq == other.seq && self.key == other.key
    }
}

impl Eq for QueueEntry {}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        other
            .prio
            .cmp(&self.prio)
            .then_with(|| other.seq.cmp(&self.seq))
            .then_with(|| self.key.0.cmp(&other.key.0))
    }
}

/// A popped job handed to a worker.
struct Job {
    key: PathKey,
    /// Original spelling to decode, as it was in the window listing.
    path: PathBuf,
    seq: u64,
    /// Estimated decoded bytes charged against the in-flight ceiling while
    /// this job runs (the window estimate captured at pop time).
    estimated_bytes: u64,
}

enum Pop {
    Job(Job),
    Empty,
    Shutdown,
}

/// Sends `count` wake-up tokens to the workers.
fn wake(shared: &Shared, count: usize) {
    if count == 0 {
        return;
    }
    let tx = shared
        .tx
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for _ in 0..count {
        let _ = tx.send(());
    }
}

/// The sliding prefetch window around the current image.
struct Window {
    generation: u64,
    paths: Arc<[PathBuf]>,
    center: usize,
    /// Caller's estimate of one decoded asset's size in this window (`0` =
    /// unknown); drives the in-flight ceiling in `next_job`.
    estimated_asset_bytes: u64,
    lo: usize,
    hi: usize,
    /// Normalized path key -> index, restricted to the window. For duplicate
    /// paths (including spellings that differ only in case or separators on
    /// Windows) the index with the highest priority (closest to the center)
    /// wins.
    index: HashMap<PathKey, usize>,
}

impl Window {
    fn empty(generation: u64) -> Self {
        Self {
            generation,
            paths: Arc::from(Vec::<PathBuf>::new()),
            center: 0,
            estimated_asset_bytes: 0,
            lo: 0,
            hi: 0,
            index: HashMap::new(),
        }
    }

    fn new(
        generation: u64,
        paths: Arc<[PathBuf]>,
        center: usize,
        backward: usize,
        forward: usize,
        estimated_asset_bytes: u64,
    ) -> Self {
        let len = paths.len();
        if len == 0 {
            return Self {
                generation,
                paths,
                center: 0,
                estimated_asset_bytes,
                lo: 0,
                hi: 0,
                index: HashMap::new(),
            };
        }
        let center = center.min(len - 1);
        let lo = center.saturating_sub(backward);
        let hi = center.saturating_add(forward).min(len - 1);
        let mut index = HashMap::new();
        for &i in &priority_order(center, lo, hi) {
            index.entry(PathKey::new(&paths[i])).or_insert(i);
        }
        Self {
            generation,
            paths,
            center,
            estimated_asset_bytes,
            lo,
            hi,
            index,
        }
    }

    /// Index of `path` in the window, if it belongs to it.
    fn index_of(&self, key: &PathKey) -> Option<usize> {
        self.index.get(key).copied()
    }

    /// Indices of the window in prefetch order: `N, N+1, N-1, N+2, N-2, ...`.
    fn priority_order(&self) -> Vec<usize> {
        if self.paths.is_empty() {
            return Vec::new();
        }
        priority_order(self.center, self.lo, self.hi)
    }
}

/// Indices `center, center+1, center-1, ...` restricted to `lo..=hi`.
fn priority_order(center: usize, lo: usize, hi: usize) -> Vec<usize> {
    let mut order = Vec::with_capacity(hi.saturating_sub(lo) + 1);
    order.push(center);
    let mut distance = 1usize;
    loop {
        let mut any = false;
        let right = center.saturating_add(distance);
        if right <= hi {
            order.push(right);
            any = true;
        }
        if center >= lo.saturating_add(distance) {
            order.push(center - distance);
            any = true;
        }
        if !any {
            break;
        }
        distance += 1;
    }
    order
}

/// Scheduling priority of `index` relative to `center`: `N=0, N+1=1, N-1=2,
/// N+2=3, N-2=4, ...`.
fn priority(center: usize, index: usize) -> u64 {
    match index.cmp(&center) {
        CmpOrdering::Equal => 0,
        CmpOrdering::Greater => 2 * (index - center) as u64 - 1,
        CmpOrdering::Less => 2 * (center - index) as u64,
    }
}

/// Registers a new queued task for `key` (the normalized form of `path`) if it
/// is in the window, not cached, not remembered as failed and not already
/// queued/running. `path` is the original spelling that will be decoded and
/// reported. Returns `true` when a task was enqueued.
fn enqueue_path(state: &mut State, key: &PathKey, path: &Path) -> bool {
    let Some(index) = state.window.index_of(key) else {
        return false;
    };
    if state.lru.contains(key.as_path())
        || state.tasks.contains_key(key)
        || state.failures.contains_key(key)
    {
        return false;
    }
    let generation = state.window.generation;
    let prio = priority(state.window.center, index);
    let seq = state.next_seq;
    state.next_seq += 1;
    state.tasks.insert(
        key.clone(),
        Task {
            generation,
            prio,
            cancel: Arc::new(AtomicBool::new(false)),
            state: TaskState::Queued,
            seq,
            path: path.to_path_buf(),
        },
    );
    state.queue.push(QueueEntry {
        prio,
        seq,
        key: key.clone(),
    });
    true
}

// --------------------------------------------------------------------------- //
// Worker
// --------------------------------------------------------------------------- //

fn worker_loop(shared: Arc<Shared>) {
    loop {
        match next_job(&shared) {
            Pop::Job(job) => process_job(&shared, job),
            Pop::Empty => {
                let rx = shared
                    .dispatch
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match rx.recv() {
                    Ok(()) => {}
                    // All wake senders are gone, which only happens once the pool
                    // itself is gone; there is nothing left to do.
                    Err(_) => return,
                }
            }
            Pop::Shutdown => return,
        }
    }
}

/// Pops the highest-priority valid queued task, skipping stale heap entries and
/// marking the task as running.
///
/// In-flight ceiling: when the summed estimates of the running jobs plus this
/// job's estimate would exceed [`PoolConfig::max_in_flight_bytes`] (and at
/// least one job is already running, so a single oversized decode is never
/// blocked forever), the entry is pushed back and `Empty` is returned. The
/// worker then blocks on the dispatch channel; whichever worker finishes the
/// running decode loops back here and picks the job up, so progress never
/// depends on an extra wake-up token.
fn next_job(shared: &Shared) -> Pop {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        if state.shutdown {
            return Pop::Shutdown;
        }
        let Some(entry) = state.queue.pop() else {
            return Pop::Empty;
        };
        let valid = state.tasks.get(&entry.key).is_some_and(|task| {
            task.state == TaskState::Queued && task.seq == entry.seq && task.prio == entry.prio
        });
        if !valid {
            continue;
        }
        let estimated_bytes = state.window.estimated_asset_bytes;
        let limit = shared.max_in_flight_bytes;
        if limit > 0
            && estimated_bytes > 0
            && state.running_estimated_bytes > 0
            && state
                .running_estimated_bytes
                .saturating_add(estimated_bytes)
                > limit
        {
            state.queue.push(entry);
            return Pop::Empty;
        }
        let path = {
            let task = state
                .tasks
                .get_mut(&entry.key)
                .expect("task was validated above");
            task.state = TaskState::Running;
            task.path.clone()
        };
        state.running_estimated_bytes = state
            .running_estimated_bytes
            .saturating_add(estimated_bytes);
        return Pop::Job(Job {
            key: entry.key,
            path,
            seq: entry.seq,
            estimated_bytes,
        });
    }
}

fn process_job(shared: &Shared, job: Job) {
    let started = Instant::now();
    let decoded = panic::catch_unwind(AssertUnwindSafe(|| decode_asset_file(&job.path)));
    let decode_time = started.elapsed();

    let mut wake = false;
    let mut ready: Option<ReadyAsset> = None;
    {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Release this job's in-flight estimate first: every exit path below
        // (shutdown, missing task, delivered/discarded result) passes here.
        state.running_estimated_bytes = state
            .running_estimated_bytes
            .saturating_sub(job.estimated_bytes);
        if state.shutdown {
            return;
        }
        let Some(task) = state.tasks.get(&job.key) else {
            return;
        };
        if task.seq != job.seq || task.state != TaskState::Running {
            return;
        }
        let generation = task.generation;
        let cancelled = task.cancel.load(AtomicOrdering::Acquire);
        let index = state.window.index_of(&job.key);
        state.tasks.remove(&job.key);

        if !cancelled && let Some(index) = index {
            // The event always carries the listing's spelling of the path, which
            // may differ from the one the task was created with.
            let event_path = state.window.paths[index].clone();
            let result = match decoded {
                Ok(Ok(asset)) => {
                    let asset = Arc::new(asset);
                    let size = asset.byte_size();
                    state.failures.remove(&job.key);
                    let evicted = state.lru.insert(job.key.clone(), Arc::clone(&asset), size);
                    for (evicted_key, _) in evicted {
                        state.decode_times.remove(&evicted_key);
                    }
                    if state.lru.contains(job.key.as_path()) {
                        state.decode_times.insert(job.key.clone(), decode_time);
                    }
                    Ok(asset)
                }
                Ok(Err(err)) => {
                    let message: Arc<str> = Arc::from(err.to_string());
                    state.failures.insert(job.key.clone(), Arc::clone(&message));
                    Err(message.to_string())
                }
                Err(_) => {
                    trace::log(format!(
                        "cache: decoder panicked while decoding {}",
                        job.path.display()
                    ));
                    let message: Arc<str> = Arc::from("image decoder panicked");
                    state.failures.insert(job.key.clone(), Arc::clone(&message));
                    Err(message.to_string())
                }
            };
            shared.in_flight.fetch_add(1, AtomicOrdering::AcqRel);
            ready = Some(ReadyAsset {
                generation,
                index,
                path: event_path,
                result,
                decode_time,
            });
        } else if let Some(index) = index
            && !state.lru.contains(job.key.as_path())
        {
            // The result was discarded, but the path is wanted again and is not
            // cached: decode it again with a fresh task.
            let path = state.window.paths[index].clone();
            wake = enqueue_path(&mut state, &job.key, &path);
        }
    }

    if wake {
        wake_shared(shared);
    }
    if let Some(ready) = ready {
        // A panicking callback must not kill the worker (or leave in_flight
        // unbalanced); the event is simply lost.
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            (shared.on_event)(CacheEvent::Ready(ready))
        }));
        if outcome.is_err() {
            trace::log("cache: on_event callback panicked");
        }
        shared.in_flight.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

/// Sends a single wake-up token.
fn wake_shared(shared: &Shared) {
    wake(shared, 1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;

    const TIMEOUT: Duration = Duration::from_secs(10);
    const BIG_SIDE: u32 = 1536;

    // ----------------------------------------------------------------------- //
    // Helpers
    // ----------------------------------------------------------------------- //

    fn fixture_path(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("decoder")
            .join(name)
    }

    fn window_of(paths: &[PathBuf]) -> Arc<[PathBuf]> {
        Arc::from(paths.to_vec())
    }

    fn config(workers: usize, capacity_bytes: u64) -> PoolConfig {
        PoolConfig {
            workers,
            capacity_bytes,
            // Unlimited here: scheduling tests must not depend on estimates.
            max_in_flight_bytes: 0,
        }
    }

    /// Event sink shared between the pool callback and the test thread.
    struct Events {
        list: Mutex<Vec<ReadyAsset>>,
    }

    impl Events {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                list: Mutex::new(Vec::new()),
            })
        }

        fn record(&self, asset: ReadyAsset) {
            self.list
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(asset);
        }

        fn snapshot(&self) -> Vec<ReadyAsset> {
            self.list.lock().unwrap_or_else(|p| p.into_inner()).clone()
        }
    }

    fn describe(events: &[ReadyAsset]) -> String {
        events
            .iter()
            .map(|event| {
                format!(
                    "{} gen={} idx={} ok={}",
                    event
                        .path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("?"),
                    event.generation,
                    event.index,
                    event.result.is_ok()
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn recorder(events: &Arc<Events>) -> impl Fn(CacheEvent) + Send + Sync + 'static {
        let events = Arc::clone(events);
        move |event| {
            let CacheEvent::Ready(ready) = event;
            events.record(ready);
        }
    }

    /// A one-shot gate used to hold a callback on a worker thread until the test
    /// thread has moved the window; it is `Send + Sync` so the callback stays
    /// `Fn + Send + Sync`.
    struct Gate {
        open: Mutex<bool>,
        changed: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                open: Mutex::new(false),
                changed: Condvar::new(),
            })
        }

        /// Blocks until the gate is opened or `timeout` elapses.
        fn wait(&self, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
            while !*open {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return;
                };
                let (guard, _) = self
                    .changed
                    .wait_timeout(open, remaining)
                    .unwrap_or_else(|p| p.into_inner());
                open = guard;
            }
        }

        fn open(&self) {
            let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
            *open = true;
            self.changed.notify_all();
        }
    }

    fn active_tasks(pool: &AssetPool) -> usize {
        pool.shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .tasks
            .len()
    }

    fn in_flight(pool: &AssetPool) -> usize {
        pool.shared.in_flight.load(AtomicOrdering::Acquire)
    }

    /// Waits until every task has finished, no event is mid-delivery and
    /// exactly `expected_events` events were recorded, then returns them.
    ///
    /// Because `in_flight` is raised under the state lock at the same moment a
    /// task leaves the task table, and lowered only after the callback returned
    /// (after the event was recorded), a settled pool can never emit another
    /// event on its own.
    fn wait_settled(
        pool: &AssetPool,
        events: &Events,
        expected_events: usize,
        timeout: Duration,
    ) -> Vec<ReadyAsset> {
        let deadline = Instant::now() + timeout;
        loop {
            let active = active_tasks(pool);
            let pending = in_flight(pool);
            let snapshot = events.snapshot();
            if active == 0 && pending == 0 && snapshot.len() == expected_events {
                return snapshot;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for pool to settle: active tasks {active}, events in flight {pending}, events {}/{expected_events}: {}",
                    snapshot.len(),
                    describe(&snapshot)
                );
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Deterministic "no more events" check: the pool is settled and stays so
    /// for a short grace period.
    fn assert_no_more_events(pool: &AssetPool, events: &Events, expected_events: usize) {
        let snapshot = wait_settled(pool, events, expected_events, TIMEOUT);
        thread::sleep(Duration::from_millis(60));
        let after = events.snapshot();
        assert_eq!(
            after.len(),
            expected_events,
            "unexpected extra events: {}",
            describe(&after)
        );
        assert_eq!(describe(&snapshot), describe(&after));
    }

    /// A temporary file in the system temp directory, removed on drop.
    struct TempFile {
        path: PathBuf,
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn temp_path(extension: &str) -> TempFile {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        TempFile {
            path: std::env::temp_dir().join(format!(
                "winpic-cache-test-{}-{}.{extension}",
                std::process::id(),
                NEXT_ID.fetch_add(1, AtomicOrdering::Relaxed)
            )),
        }
    }

    /// Writes a valid 24-bit solid-colour BMP to `path`.
    fn write_bmp(path: &Path, width: u32, height: u32) {
        use std::io::Write;

        let row_len = (width as usize * 3 + 3) & !3;
        let pixel_bytes = row_len * height as usize;
        let file_len = 54 + pixel_bytes;
        let mut header = [0u8; 54];
        header[0..2].copy_from_slice(b"BM");
        header[2..6].copy_from_slice(&(file_len as u32).to_le_bytes());
        header[10..14].copy_from_slice(&54u32.to_le_bytes());
        header[14..18].copy_from_slice(&40u32.to_le_bytes());
        header[18..22].copy_from_slice(&(width as i32).to_le_bytes());
        header[22..26].copy_from_slice(&(height as i32).to_le_bytes());
        header[26..28].copy_from_slice(&1u16.to_le_bytes());
        header[28..30].copy_from_slice(&24u16.to_le_bytes());
        header[34..38].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());

        let mut file =
            std::io::BufWriter::new(std::fs::File::create(path).expect("create temporary bitmap"));
        file.write_all(&header).expect("write bitmap header");
        let row = vec![0x5Au8; row_len];
        for _ in 0..height {
            file.write_all(&row).expect("write bitmap row");
        }
        file.flush().expect("flush temporary bitmap");
    }

    /// A large temporary BMP whose decode takes much longer than a tiny fixture.
    fn big_bmp() -> TempFile {
        let file = temp_path("bmp");
        write_bmp(&file.path, BIG_SIDE, BIG_SIDE);
        file
    }

    fn missing_path() -> TempFile {
        temp_path("png")
    }

    fn message_of(event: &ReadyAsset) -> String {
        event
            .result
            .as_ref()
            .err()
            .cloned()
            .expect("event must carry an error")
    }

    /// Starts decoding `big` and `a` on two workers with the callback for `a`
    /// blocked on a gate. Returns once `a` has been recorded and its callback is
    /// waiting; at that point the `big` decode is running or still queued, so
    /// cancelling it afterwards is deterministic. Call `open` on the returned
    /// gate to release the blocked callback.
    fn start_gated(events: &Arc<Events>, big: &Path, a: &Path) -> (AssetPool, Arc<Gate>) {
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let gate = Gate::new();
        let trigger = a.to_path_buf();
        let worker_gate = Arc::clone(&gate);
        let record = Arc::clone(events);
        let pool = AssetPool::new(config(2, 64 * 1024 * 1024), move |event| {
            let CacheEvent::Ready(ready) = event;
            let path = ready.path.clone();
            record.record(ready);
            if path == trigger {
                let _ = entered_tx.send(());
                worker_gate.wait(TIMEOUT);
            }
        });
        pool.set_window(1, window_of(&[big.to_path_buf(), a.to_path_buf()]), 0, 1);
        entered_rx
            .recv_timeout(TIMEOUT)
            .expect("the small task should finish while the big decode is pending or running");
        (pool, gate)
    }

    // ----------------------------------------------------------------------- //
    // Configuration
    // ----------------------------------------------------------------------- //

    #[test]
    fn default_config_matches_spec() {
        let config = PoolConfig::default();
        assert!(config.workers >= 1, "at least one worker is required");
        assert!(config.workers <= 4, "workers must be capped at 4");
        assert_eq!(config.capacity_bytes, crate::memory::cache_capacity_bytes());
        assert!(
            config.capacity_bytes >= crate::memory::MIN_DECODE_BUDGET_BYTES,
            "the cache must hold at least a floor-budget image"
        );
        assert!(
            config.capacity_bytes <= crate::memory::MAX_CACHE_CAPACITY_BYTES,
            "the default cache must stay within the 512 MiB cap"
        );
        assert_eq!(config.max_in_flight_bytes, DEFAULT_MAX_IN_FLIGHT_BYTES);
    }

    #[test]
    fn zero_workers_is_clamped_to_one() {
        let events = Events::new();
        let pool = AssetPool::new(config(0, 64 * 1024 * 1024), recorder(&events));
        let rgb = fixture_path("rgb.png");
        pool.set_window(1, window_of(std::slice::from_ref(&rgb)), 0, 0);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert_eq!(ready[0].path, rgb);
        assert!(ready[0].result.is_ok());
        pool.shutdown();
    }

    // ----------------------------------------------------------------------- //
    // Scheduling and caching
    // ----------------------------------------------------------------------- //

    #[test]
    fn priority_order_follows_distance_from_center() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let paths = vec![
            fixture_path("rgb.png"),   // N-2
            fixture_path("rgba.png"),  // N-1
            fixture_path("gray.png"),  // N
            fixture_path("photo.jpg"), // N+1
            fixture_path("rgb.bmp"),   // N+2
        ];
        pool.set_window(7, window_of(&paths), 2, 2);
        let ready = wait_settled(&pool, &events, 5, TIMEOUT);

        let order: Vec<usize> = ready.iter().map(|event| event.index).collect();
        assert_eq!(order, vec![2, 3, 1, 4, 0]);
        for event in &ready {
            assert_eq!(event.generation, 7);
            assert_eq!(event.path, paths[event.index]);
            assert!(
                event.result.is_ok(),
                "{} failed to decode",
                event.path.display()
            );
        }

        assert_eq!(pool.cached_count(), 5);
        let total: u64 = ready
            .iter()
            .map(|event| event.result.as_ref().expect("ok").byte_size())
            .sum();
        assert_eq!(pool.cached_bytes(), total);
        let cached = pool
            .get_cached(&paths[2])
            .expect("center asset must be cached");
        assert!(Arc::ptr_eq(&cached, ready[0].result.as_ref().expect("ok")));
        pool.shutdown();
    }

    #[test]
    fn empty_window_and_out_of_range_center_are_handled() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let rgb = fixture_path("rgb.png");

        // Empty listing: nothing to do, no panic.
        pool.set_window(1, window_of(&[]), 0, 3);
        assert_eq!(active_tasks(&pool), 0);
        assert_no_more_events(&pool, &events, 0);

        // Center past the end is clamped to the last entry.
        pool.set_window(2, window_of(std::slice::from_ref(&rgb)), 99, 3);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert_eq!(ready[0].path, rgb);
        assert_eq!(ready[0].generation, 2);
        assert_eq!(ready[0].index, 0);

        // A zero radius only covers the center (index 1 = rgba.png), so the
        // already cached rgb.png does not matter here.
        let other = fixture_path("rgba.png");
        pool.set_window(3, window_of(&[rgb.clone(), other.clone()]), 1, 0);
        let ready = wait_settled(&pool, &events, 2, TIMEOUT);
        assert_eq!(ready[1].path, other);
        assert_eq!(ready[1].index, 1);
        assert_eq!(ready[1].generation, 3);
        pool.shutdown();
    }

    #[test]
    fn already_cached_paths_are_not_decoded_again() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let rgb = fixture_path("rgb.png");
        let rgba = fixture_path("rgba.png");

        let asset = Arc::new(decode_asset_file(&rgb).expect("rgb.png decodes"));
        let size = asset.byte_size();
        pool.insert(rgb.clone(), Arc::clone(&asset));
        assert_eq!(pool.cached_count(), 1);
        assert_eq!(pool.cached_bytes(), size);
        let cached = pool.get_cached(&rgb).expect("inserted asset is cached");
        assert!(Arc::ptr_eq(&cached, &asset));

        // rgb.png is at the center and would be scheduled first if it were not
        // cached; only rgba.png must produce a Ready event.
        pool.set_window(1, window_of(&[rgb.clone(), rgba.clone()]), 0, 1);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert_eq!(ready[0].path, rgba);
        assert_eq!(ready[0].index, 1);
        assert_eq!(ready[0].generation, 1);
        assert_eq!(pool.cached_count(), 2);
        assert!(pool.get_cached(&rgb).is_some());
        pool.shutdown();
    }

    #[test]
    fn duplicate_paths_in_a_window_are_decoded_once() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let rgb = fixture_path("rgb.png");
        let rgba = fixture_path("rgba.png");
        pool.set_window(
            3,
            window_of(&[rgb.clone(), rgba.clone(), rgb.clone()]),
            0,
            2,
        );
        let ready = wait_settled(&pool, &events, 2, TIMEOUT);
        assert_eq!(ready[0].path, rgb);
        assert_eq!(ready[0].index, 0, "the closest duplicate wins");
        assert_eq!(ready[1].path, rgba);
        assert_eq!(ready[1].index, 1);
        assert_eq!(pool.cached_count(), 2);
        pool.shutdown();
    }

    #[test]
    fn window_update_keeps_queued_tasks_and_tags_them_with_the_new_generation() {
        let events = Events::new();
        let paths = window_of(&[
            fixture_path("rgb.png"),
            fixture_path("rgba.png"),
            fixture_path("gray.png"),
            fixture_path("rgb.bmp"),
        ]);
        let trigger = paths[0].clone();
        let switch_paths = Arc::clone(&paths);
        let record = Arc::clone(&events);
        let once = AtomicBool::new(false);
        let pool = Arc::new_cyclic(|weak: &std::sync::Weak<AssetPool>| {
            let weak = weak.clone();
            AssetPool::new(config(1, 64 * 1024 * 1024), move |event| {
                let CacheEvent::Ready(ready) = event;
                let path = ready.path.clone();
                record.record(ready);
                if path == trigger && !once.swap(true, AtomicOrdering::SeqCst) {
                    // Called on the worker thread without the pool lock held: if
                    // the lock were held across on_event this would deadlock.
                    if let Some(pool) = weak.upgrade()
                        && pool.cached_count() == 1
                    {
                        pool.set_window(2, Arc::clone(&switch_paths), 0, 3);
                    }
                }
            })
        });
        pool.set_window(1, Arc::clone(&paths), 0, 3);
        let ready = wait_settled(&pool, &events, 4, TIMEOUT);

        let order: Vec<usize> = ready.iter().map(|event| event.index).collect();
        assert_eq!(order, vec![0, 1, 2, 3]);
        assert_eq!(
            ready[0].generation, 1,
            "the first task finished before the window changed"
        );
        for event in &ready[1..] {
            assert_eq!(
                event.generation, 2,
                "queued tasks must pick up the newest generation"
            );
        }
        assert_eq!(pool.cached_count(), 4);
        pool.shutdown();
    }

    // ----------------------------------------------------------------------- //
    // Cancellation
    // ----------------------------------------------------------------------- //

    #[test]
    fn window_switch_cancels_queued_tasks_before_they_start() {
        let events = Events::new();
        let a = fixture_path("rgb.png");
        let b = fixture_path("rgba.png");
        let c = fixture_path("gray.png");
        let d = fixture_path("rgb.bmp");
        let trigger = a.clone();
        let new_window = window_of(&[c.clone(), d.clone()]);
        let record = Arc::clone(&events);
        let once = AtomicBool::new(false);
        let pool = Arc::new_cyclic(|weak: &std::sync::Weak<AssetPool>| {
            let weak = weak.clone();
            AssetPool::new(config(1, 64 * 1024 * 1024), move |event| {
                let CacheEvent::Ready(ready) = event;
                let path = ready.path.clone();
                record.record(ready);
                if path == trigger
                    && !once.swap(true, AtomicOrdering::SeqCst)
                    && let Some(pool) = weak.upgrade()
                {
                    pool.set_window(2, Arc::clone(&new_window), 0, 1);
                }
            })
        });
        // With a single worker, b is still queued while a's callback runs, so
        // switching the window inside that callback cancels b before it starts.
        pool.set_window(1, window_of(&[a.clone(), b.clone()]), 0, 1);
        let ready = wait_settled(&pool, &events, 3, TIMEOUT);

        let paths: Vec<PathBuf> = ready.iter().map(|event| event.path.clone()).collect();
        assert_eq!(paths, vec![a.clone(), c.clone(), d.clone()]);
        assert_eq!(ready[0].generation, 1);
        assert_eq!(ready[1].generation, 2);
        assert_eq!(ready[1].index, 0);
        assert_eq!(ready[2].generation, 2);
        assert_eq!(ready[2].index, 1);
        assert!(
            pool.get_cached(&b).is_none(),
            "a queued task that left the window must not be decoded or cached"
        );
        assert_eq!(pool.cached_count(), 3);
        pool.shutdown();
    }

    #[test]
    fn window_switch_cancels_a_running_decode_and_drops_its_result() {
        let big = big_bmp();
        let a = fixture_path("rgb.png");
        let c = fixture_path("gray.png");
        let d = fixture_path("rgb.bmp");
        let events = Events::new();
        let (pool, gate) = start_gated(&events, &big.path, &a);

        // The big decode is running on the other worker; moving the window must
        // cancel it and its result must never be cached or reported.
        pool.set_window(2, window_of(&[c.clone(), d.clone()]), 0, 1);
        gate.open();
        let ready = wait_settled(&pool, &events, 3, TIMEOUT);

        assert_eq!(ready[0].path, a);
        assert_eq!(ready[0].generation, 1);
        let mut others: Vec<(PathBuf, u64, usize)> = ready[1..]
            .iter()
            .map(|event| (event.path.clone(), event.generation, event.index))
            .collect();
        others.sort_by_key(|entry| entry.2);
        assert_eq!(
            others,
            vec![(c.clone(), 2, 0), (d.clone(), 2, 1)],
            "only the new window may be reported: {}",
            describe(&ready)
        );
        assert!(
            pool.get_cached(&big.path).is_none(),
            "a cancelled decode must not be written to the cache"
        );
        assert!(pool.get_cached(&a).is_some());
        assert!(pool.get_cached(&c).is_some());
        assert!(pool.get_cached(&d).is_some());
        assert_eq!(pool.cached_count(), 3);
        pool.shutdown();
    }

    #[test]
    fn running_task_stays_alive_when_its_path_returns_to_the_window() {
        let big = big_bmp();
        let a = fixture_path("rgb.png");
        let c = fixture_path("gray.png");
        let d = fixture_path("rgb.bmp");
        let events = Events::new();
        let (pool, gate) = start_gated(&events, &big.path, &a);

        // Move away (cancels the running big decode) and back before the worker
        // that holds the callback is released: the big path is wanted again and
        // must end up decoded and reported exactly once, under generation 3.
        pool.set_window(2, window_of(std::slice::from_ref(&c)), 0, 0);
        pool.set_window(3, window_of(&[big.path.clone(), d.clone()]), 0, 1);
        gate.open();
        let ready = wait_settled(&pool, &events, 3, TIMEOUT);

        let mut big_events = ready.iter().filter(|event| event.path == big.path);
        let big_event = big_events
            .next()
            .expect("the big path is in the final window and must produce a Ready");
        assert!(
            big_events.next().is_none(),
            "the big path must be reported once"
        );
        assert_eq!(big_event.generation, 3);
        assert_eq!(big_event.index, 0);
        assert!(big_event.result.is_ok());

        let d_event = ready
            .iter()
            .find(|event| event.path == d)
            .expect("d must be decoded");
        assert_eq!(d_event.generation, 3);
        assert_eq!(d_event.index, 1);
        assert!(
            ready.iter().all(|event| event.path != c),
            "c was only in the intermediate window: {}",
            describe(&ready)
        );
        assert!(pool.get_cached(&big.path).is_some());
        assert!(pool.get_cached(&c).is_none());
        pool.shutdown();
    }

    #[test]
    fn insert_supersedes_a_running_decode_for_the_same_path() {
        let big = big_bmp();
        let a = fixture_path("rgb.png");
        let rgb = fixture_path("rgb.png");
        let events = Events::new();
        let (pool, gate) = start_gated(&events, &big.path, &a);

        // The caller decoded/obtained an asset for the big path and inserted it
        // while the pool's own decode of that path is still running or queued.
        let inserted = Arc::new(decode_asset_file(&rgb).expect("fixture decodes"));
        pool.insert(big.path.clone(), Arc::clone(&inserted));
        // A window update must not revive the superseded task.
        pool.set_window(2, window_of(&[big.path.clone(), a.clone()]), 0, 1);
        gate.open();
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert_eq!(ready[0].path, a, "the superseded decode must not report");

        let cached = pool
            .get_cached(&big.path)
            .expect("the inserted asset must stay cached");
        assert!(
            Arc::ptr_eq(&cached, &inserted),
            "the pool's own result must not replace the inserted asset"
        );
        assert_eq!(pool.cached_count(), 2);
        assert_eq!(active_tasks(&pool), 0);
        assert_no_more_events(&pool, &events, 1);
        pool.shutdown();
    }

    #[test]
    fn cancel_all_stops_tasks_and_clears_the_window() {
        let big = big_bmp();
        let a = fixture_path("rgb.png");
        let rgba = fixture_path("rgba.png");
        let events = Events::new();
        let (pool, gate) = start_gated(&events, &big.path, &a);
        assert_eq!(events.snapshot().len(), 1);

        pool.cancel_all();
        gate.open();
        let after_cancel = wait_settled(&pool, &events, 1, TIMEOUT);
        assert_eq!(after_cancel[0].path, a);
        assert!(
            pool.get_cached(&big.path).is_none(),
            "a cancelled decode must not be cached"
        );
        assert_eq!(pool.cached_count(), 1, "cancel_all keeps the LRU");
        assert!(pool.get_cached(&a).is_some());
        assert_eq!(active_tasks(&pool), 0);

        // The pool keeps working after cancel_all.
        pool.set_window(2, window_of(&[a.clone(), rgba.clone()]), 0, 1);
        let ready = wait_settled(&pool, &events, 2, TIMEOUT);
        assert_eq!(ready[1].generation, 2);
        assert_eq!(ready[1].path, rgba);
        assert_eq!(ready[1].index, 1);
        assert!(pool.get_cached(&rgba).is_some());
        pool.shutdown();
    }

    // ----------------------------------------------------------------------- //
    // Failures and the negative cache
    // ----------------------------------------------------------------------- //

    #[test]
    fn failed_decode_is_reported_once_and_not_retried() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let missing = missing_path();
        let too_wide = fixture_path("too_wide.png");
        let rgb = fixture_path("rgb.png");
        pool.set_window(
            4,
            window_of(&[missing.path.clone(), too_wide.clone(), rgb.clone()]),
            0,
            2,
        );
        let ready = wait_settled(&pool, &events, 3, TIMEOUT);

        assert_eq!(ready[0].path, missing.path);
        assert_eq!(ready[0].generation, 4);
        assert_eq!(ready[0].index, 0);
        let missing_message = message_of(&ready[0]);
        assert!(
            !missing_message.is_empty(),
            "error message must not be empty"
        );

        assert_eq!(ready[1].path, too_wide);
        assert_eq!(ready[1].index, 1);
        let too_wide_message = message_of(&ready[1]);
        assert!(
            too_wide_message.contains("exceed"),
            "unexpected error message: {too_wide_message}"
        );

        assert_eq!(ready[2].path, rgb);
        assert_eq!(ready[2].index, 2);
        assert!(ready[2].result.is_ok());

        assert_eq!(pool.cached_count(), 1);
        assert!(pool.get_cached(&missing.path).is_none());
        assert!(pool.get_cached(&too_wide).is_none());
        assert!(pool.get_cached(&rgb).is_some());

        // The error message is remembered and matches the event.
        assert_eq!(pool.get_failure(&missing.path), Some(missing_message));
        assert_eq!(pool.get_failure(&too_wide), Some(too_wide_message));
        assert_eq!(pool.get_failure(&rgb), None);

        // Moving the window again must not enqueue the failed paths again, and
        // must not re-emit Ready events for them.
        pool.set_window(
            5,
            window_of(&[missing.path.clone(), too_wide.clone(), rgb.clone()]),
            1,
            2,
        );
        assert_eq!(
            active_tasks(&pool),
            0,
            "failed paths must not be queued again"
        );
        assert_no_more_events(&pool, &events, 3);
        pool.shutdown();
    }

    #[test]
    fn clear_failures_retries_paths_that_are_still_in_the_window() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let missing = missing_path();
        let rgb = fixture_path("rgb.png");
        pool.set_window(1, window_of(&[missing.path.clone(), rgb.clone()]), 0, 1);
        let ready = wait_settled(&pool, &events, 2, TIMEOUT);
        assert_eq!(ready[0].path, missing.path);
        assert!(ready[0].result.is_err());
        assert!(pool.get_failure(&missing.path).is_some());

        // Forgetting the failure retries the failed path that is still in the
        // window (with the current generation), and only that path.
        pool.clear_failures();
        let ready = wait_settled(&pool, &events, 3, TIMEOUT);
        assert_eq!(ready[2].path, missing.path);
        assert_eq!(ready[2].generation, 1);
        assert_eq!(ready[2].index, 0);
        assert!(ready[2].result.is_err());
        assert!(
            pool.get_failure(&missing.path).is_some(),
            "a repeated failure is remembered again"
        );
        assert_eq!(pool.cached_count(), 1);

        // A path that is not in the window is not retried by clear_failures,
        // but is retried once it enters the window.
        let other = missing_path();
        pool.set_window(2, window_of(&[rgb.clone(), other.path.clone()]), 1, 0);
        let ready = wait_settled(&pool, &events, 4, TIMEOUT);
        assert_eq!(ready[3].path, other.path);
        assert!(ready[3].result.is_err());
        assert!(pool.get_failure(&other.path).is_some());

        pool.clear_failures();
        let ready = wait_settled(&pool, &events, 5, TIMEOUT);
        assert_eq!(ready[4].path, other.path);
        assert_eq!(ready[4].generation, 2);
        assert!(ready[4].result.is_err());

        // With an empty window, clear_failures has nothing to retry.
        pool.cancel_all();
        pool.clear_failures();
        assert_no_more_events(&pool, &events, 5);
        assert_eq!(pool.get_failure(&other.path), None);
        pool.shutdown();
    }

    #[test]
    fn clear_failures_allows_success_after_the_file_is_fixed() {
        let file = temp_path("bmp");
        std::fs::write(&file.path, b"this is not an image").expect("write invalid file");
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        pool.set_window(1, window_of(std::slice::from_ref(&file.path)), 0, 0);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert!(ready[0].result.is_err());
        assert!(pool.get_failure(&file.path).is_some());

        // Fix the file on disk and tell the pool to forget the failure.
        write_bmp(&file.path, 8, 8);
        pool.clear_failures();
        let ready = wait_settled(&pool, &events, 2, TIMEOUT);
        assert_eq!(ready[1].path, file.path);
        assert_eq!(ready[1].generation, 1);
        let asset = ready[1].result.as_ref().expect("fixed file must decode");
        // Opaque BMP is stored as RGB8 (3 bytes/pixel).
        assert_eq!(asset.byte_size(), 8 * 8 * 3);
        assert_eq!(pool.get_failure(&file.path), None);
        assert!(pool.get_cached(&file.path).is_some());
        pool.shutdown();
    }

    #[test]
    fn insert_clears_a_failure_record() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let missing = missing_path();
        pool.set_window(1, window_of(std::slice::from_ref(&missing.path)), 0, 0);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert!(ready[0].result.is_err());
        assert!(pool.get_failure(&missing.path).is_some());

        // A successful insert supersedes the failure record.
        let rgb = fixture_path("rgb.png");
        let asset = Arc::new(decode_asset_file(&rgb).expect("fixture decodes"));
        pool.insert(missing.path.clone(), Arc::clone(&asset));
        assert_eq!(pool.get_failure(&missing.path), None);
        let cached = pool.get_cached(&missing.path).expect("asset is cached");
        assert!(Arc::ptr_eq(&cached, &asset));

        // A successful decode is never remembered as a failure.
        assert_eq!(pool.get_failure(&rgb), None);

        // An oversized asset still clears a failure record even though it
        // cannot be cached.
        let tiny = AssetPool::new(config(1, 10), recorder(&events));
        tiny.set_window(1, window_of(std::slice::from_ref(&missing.path)), 0, 0);
        let all = wait_settled(&tiny, &events, 2, TIMEOUT);
        assert!(all[1].result.is_err());
        assert!(tiny.get_failure(&missing.path).is_some());
        tiny.insert(missing.path.clone(), Arc::clone(&asset));
        assert_eq!(tiny.get_failure(&missing.path), None);
        assert_eq!(tiny.cached_count(), 0);
        tiny.shutdown();
        pool.shutdown();
    }

    #[test]
    fn cancel_all_keeps_failures_but_shutdown_clears_them() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let missing = missing_path();
        pool.set_window(1, window_of(std::slice::from_ref(&missing.path)), 0, 0);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert!(ready[0].result.is_err());
        assert!(pool.get_failure(&missing.path).is_some());

        // cancel_all (quick navigation within the same directory) keeps the
        // failure cache, so the broken file is not decoded again.
        pool.cancel_all();
        assert!(pool.get_failure(&missing.path).is_some());
        pool.set_window(2, window_of(std::slice::from_ref(&missing.path)), 0, 0);
        assert_eq!(active_tasks(&pool), 0);
        assert_no_more_events(&pool, &events, 1);
        assert!(pool.get_failure(&missing.path).is_some());

        pool.shutdown();
        assert_eq!(pool.get_failure(&missing.path), None);
    }

    // ----------------------------------------------------------------------- //
    // LRU behaviour and shutdown
    // ----------------------------------------------------------------------- //

    #[test]
    fn lru_eviction_uses_asset_byte_size() {
        // Storage sizes (opaque fixtures are RGB8): rgb.png 18 + rgba.png 24 +
        // gray.png 9 + still.gif 24 = 75 bytes; adding rgb.bmp (18) exceeds the
        // 80-byte budget and evicts the oldest entry.
        let events = Events::new();
        let pool = AssetPool::new(config(1, 80), recorder(&events));
        let paths = vec![
            fixture_path("rgb.png"),
            fixture_path("rgba.png"),
            fixture_path("gray.png"),
            fixture_path("still.gif"),
            fixture_path("rgb.bmp"),
        ];
        pool.set_window(1, window_of(&paths), 0, 4);
        let ready = wait_settled(&pool, &events, 5, TIMEOUT);
        let sizes: Vec<u64> = ready
            .iter()
            .map(|event| event.result.as_ref().expect("ok").byte_size())
            .collect();
        assert_eq!(sizes, vec![18, 24, 9, 24, 18]);

        assert_eq!(pool.capacity_bytes(), 80);
        assert_eq!(pool.cached_count(), 4);
        assert_eq!(pool.cached_bytes(), 75);
        assert!(
            pool.get_cached(&paths[0]).is_none(),
            "the least recently used asset must be evicted"
        );
        for path in &paths[1..] {
            assert!(
                pool.get_cached(path).is_some(),
                "{} should be cached",
                path.display()
            );
        }
        pool.shutdown();
    }

    #[test]
    fn animated_assets_are_cached_by_total_frame_bytes() {
        // Stored sizes (opaque frames are RGB8): anim.gif is 4x2 x 2 frames =
        // 48 bytes, anim.webp is 4x3 x 2 frames = 72 bytes, rgb.png is 3x2 =
        // 18 bytes.
        let events = Events::new();
        let pool = AssetPool::new(config(1, 120), recorder(&events));
        let rgb = fixture_path("rgb.png");
        let gif = fixture_path("anim.gif");
        let webp = fixture_path("anim.webp");
        pool.set_window(
            1,
            window_of(&[rgb.clone(), gif.clone(), webp.clone()]),
            0,
            2,
        );
        let ready = wait_settled(&pool, &events, 3, TIMEOUT);

        assert_eq!(ready[0].path, rgb);
        let gif_asset = ready[1].result.as_ref().expect("anim.gif decodes");
        assert!(gif_asset.is_animated(), "anim.gif must decode as Animated");
        assert_eq!(gif_asset.frame_count(), 2);
        // Opaque GIF frames are stored as RGB8: 4x2x3 bytes/frame.
        assert_eq!(gif_asset.byte_size(), 48);
        assert_eq!(gif_asset.rgba_bytes(), 64);
        let webp_asset = ready[2].result.as_ref().expect("anim.webp decodes");
        assert!(
            webp_asset.is_animated(),
            "anim.webp must decode as Animated"
        );
        assert_eq!(webp_asset.frame_count(), 2);
        assert_eq!(webp_asset.byte_size(), 72);
        assert_eq!(webp_asset.rgba_bytes(), 96);

        // 18 + 48 = 66 fits, adding 72 needs 138 > 120: rgb.png (18) is
        // evicted; the 48-byte GIF and the 72-byte WebP animation remain.
        assert_eq!(pool.cached_count(), 2);
        assert_eq!(pool.cached_bytes(), 120);
        assert!(pool.get_cached(&rgb).is_none());
        assert!(pool.get_cached(&gif).is_some());
        let cached = pool.get_cached(&webp).expect("anim.webp must be cached");
        assert!(Arc::ptr_eq(&cached, webp_asset));
        assert_eq!(cached.frame_count(), 2);

        // A 72-byte animation does not fit a 60-byte budget: Ready is still
        // emitted, but nothing is cached.
        let tiny = AssetPool::new(config(1, 60), recorder(&events));
        tiny.set_window(1, window_of(std::slice::from_ref(&webp)), 0, 0);
        let ready = wait_settled(&tiny, &events, 4, TIMEOUT);
        assert_eq!(ready[3].path, webp);
        assert!(ready[3].result.is_ok());
        assert_eq!(tiny.cached_count(), 0);
        assert_eq!(tiny.cached_bytes(), 0);
        tiny.shutdown();
        pool.shutdown();
    }

    #[test]
    fn oversized_assets_are_reported_but_not_cached() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 10), recorder(&events));
        let rgb = fixture_path("rgb.png");
        pool.set_window(1, window_of(std::slice::from_ref(&rgb)), 0, 0);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        let asset = ready[0].result.as_ref().expect("rgb.png decodes");
        assert_eq!(asset.byte_size(), 18, "rgb.png is 3x2 stored as RGB8");
        assert_eq!(pool.cached_count(), 0);
        assert_eq!(pool.cached_bytes(), 0);
        assert!(pool.get_cached(&rgb).is_none());

        // A direct insert of the same oversized asset is rejected as well.
        pool.insert(rgb.clone(), Arc::clone(asset));
        assert_eq!(pool.cached_count(), 0);
        assert_eq!(pool.cached_bytes(), 0);
        assert!(pool.get_cached(&rgb).is_none());
        pool.shutdown();
    }

    #[test]
    fn insert_caches_asset_and_get_cached_refreshes_recency() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 60), recorder(&events));
        let rgb = fixture_path("rgb.png"); // 18 bytes stored (RGB8)
        let rgba = fixture_path("rgba.png"); // 24 bytes stored (RGBA8)
        let gray = fixture_path("gray.png"); // 9 bytes stored (RGB8)
        let still = fixture_path("still.gif"); // 24 bytes stored (RGB8)

        for path in [&rgb, &rgba, &gray] {
            let asset = Arc::new(decode_asset_file(path).expect("fixture decodes"));
            pool.insert(path.clone(), asset);
        }
        assert_eq!(pool.cached_count(), 3);
        assert_eq!(pool.cached_bytes(), 51);
        assert_eq!(pool.capacity_bytes(), 60);

        // Touch rgb.png so rgba.png becomes the least recently used entry.
        assert!(pool.get_cached(&rgb).is_some());

        // Inserting still.gif (24) needs 15 bytes freed: rgba.png (24) goes,
        // rgb.png (18) survives because get_cached refreshed it.
        let asset = Arc::new(decode_asset_file(&still).expect("fixture decodes"));
        pool.insert(still.clone(), asset);
        assert_eq!(pool.cached_count(), 3);
        assert_eq!(pool.cached_bytes(), 51);
        assert!(
            pool.get_cached(&rgb).is_some(),
            "refreshed entry must survive"
        );
        assert!(pool.get_cached(&still).is_some());
        assert!(pool.get_cached(&rgba).is_none());
        assert!(pool.get_cached(&gray).is_some());
        pool.shutdown();
    }

    #[test]
    fn shutdown_joins_workers_and_is_idempotent() {
        let big = big_bmp();
        let a = fixture_path("rgb.png");
        let events = Events::new();
        let (pool, gate) = start_gated(&events, &big.path, &a);
        // Cancel the big decode first so its outcome is deterministic, then
        // release the blocked callback and shut the pool down while the big
        // decode may still be running.
        pool.cancel_all();
        gate.open();
        pool.shutdown();

        assert!(
            pool.handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty(),
            "shutdown must join every worker"
        );
        assert!(
            pool.shared
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .shutdown
        );
        let snapshot = events.snapshot();
        assert_eq!(
            snapshot.len(),
            1,
            "only the already-finished task: {}",
            describe(&snapshot)
        );
        assert_eq!(snapshot[0].path, a);
        assert!(
            pool.get_cached(&big.path).is_none(),
            "shutdown must discard in-flight results"
        );
        assert!(pool.get_cached(&a).is_some());

        // Idempotent, and the pool is inert afterwards.
        pool.shutdown();
        let other = fixture_path("rgba.png");
        pool.set_window(2, window_of(std::slice::from_ref(&other)), 0, 0);
        assert_eq!(active_tasks(&pool), 0);
        let asset = Arc::new(decode_asset_file(&other).expect("fixture decodes"));
        pool.insert(other.clone(), asset);
        assert_eq!(pool.cached_count(), 1, "insert is a no-op after shutdown");
        thread::sleep(Duration::from_millis(30));
        assert_eq!(events.snapshot().len(), 1);
    }

    #[test]
    fn shutdown_without_tasks_joins_idle_workers() {
        let events = Events::new();
        let pool = AssetPool::new(config(4, 1024 * 1024), recorder(&events));
        pool.shutdown();
        assert!(
            pool.handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        );
        // Dropping the already shut-down pool must not panic.
        drop(pool);
        assert!(events.snapshot().is_empty());
    }

    #[test]
    fn shutdown_from_inside_the_callback_does_not_deadlock() {
        let events = Events::new();
        let rgb = fixture_path("rgb.png");
        let record = Arc::clone(&events);
        let pool = Arc::new_cyclic(|weak: &std::sync::Weak<AssetPool>| {
            let weak = weak.clone();
            AssetPool::new(config(2, 64 * 1024 * 1024), move |event| {
                let CacheEvent::Ready(ready) = event;
                record.record(ready);
                // A callback that shuts the pool down must not deadlock on
                // joining its own worker thread.
                if let Some(pool) = weak.upgrade() {
                    pool.shutdown();
                }
            })
        });
        pool.set_window(1, window_of(std::slice::from_ref(&rgb)), 0, 0);
        let deadline = Instant::now() + TIMEOUT;
        while events.snapshot().is_empty() {
            assert!(Instant::now() < deadline, "callback never ran");
            thread::sleep(Duration::from_millis(2));
        }
        // The other worker was joined by the callback's shutdown call; the
        // calling worker is detached and exits right after the callback returns.
        // A second shutdown from the main thread is a no-op.
        pool.shutdown();
        let snapshot = events.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert!(snapshot[0].result.is_ok());
        assert!(
            pool.handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        );
    }

    #[test]
    fn drop_joins_workers_without_panicking() {
        let big = big_bmp();
        let a = fixture_path("rgb.png");
        let events = Events::new();
        {
            let (pool, gate) = start_gated(&events, &big.path, &a);
            // Cancel the big decode so its outcome is deterministic, then
            // release the blocked callback and drop the pool while the big
            // decode may still be running. Dropping cancels the in-flight decode
            // and joins the workers before returning.
            pool.cancel_all();
            gate.open();
            drop(pool);
        }
        let snapshot = events.snapshot();
        assert_eq!(
            snapshot.len(),
            1,
            "only the already-finished task: {}",
            describe(&snapshot)
        );
        assert_eq!(snapshot[0].path, a);
    }

    // ----------------------------------------------------------------------- //
    // Path key normalization (case / separators)
    // ----------------------------------------------------------------------- //

    /// A spelling of `path` that differs only in case and separator style
    /// (Windows only). The first ASCII letter of the final component is
    /// swapped in case, and every `\` becomes `/`.
    #[cfg(windows)]
    fn variant_spelling(path: &Path) -> PathBuf {
        let text = path.to_string_lossy();
        let mut chars: Vec<char> = text.chars().collect();
        // Flip the case of the first ASCII alphabetic character of the file name
        // so the variant never equals the original.
        if let Some(name_start) = chars.iter().rposition(|&c| c == '\\' || c == '/')
            && let Some(pos) = chars[name_start + 1..]
                .iter()
                .position(|c| c.is_ascii_alphabetic())
        {
            let index = name_start + 1 + pos;
            let flipped = if chars[index].is_ascii_uppercase() {
                chars[index].to_ascii_lowercase()
            } else {
                chars[index].to_ascii_uppercase()
            };
            chars[index] = flipped;
        }
        let swapped: String = chars
            .into_iter()
            .map(|c| if c == '\\' { '/' } else { c })
            .collect();
        let variant = PathBuf::from(swapped);
        assert_ne!(
            variant, path,
            "variant spelling must differ from the original"
        );
        variant
    }

    #[cfg(not(windows))]
    fn variant_spelling(path: &Path) -> PathBuf {
        path.to_path_buf()
    }

    #[test]
    fn path_key_normalizes_case_and_separators_on_windows() {
        #[cfg(windows)]
        {
            let key = PathKey::new(Path::new("C:\\Pictures\\Photo.JPG"));
            assert_eq!(key.as_path(), Path::new("c:\\pictures\\photo.jpg"));
            // Forward slashes, mixed case and redundant trailing separators all
            // fold to the same key.
            assert_eq!(key, PathKey::new(Path::new("c:/pictures/photo.jpg")));
            assert_eq!(key, PathKey::new(Path::new("C:\\Pictures\\Photo.JPG\\")));
            assert_eq!(key, PathKey::new(Path::new("C:/Pictures/Photo.JPG/")));
            // Drive roots keep their single trailing separator.
            assert_eq!(
                PathKey::new(Path::new("C:\\")),
                PathKey::new(Path::new("c:/"))
            );
            assert_eq!(PathKey::new(Path::new("C:\\")).as_path(), Path::new("c:\\"));
            // Relative paths fold too; `..` is not resolved.
            assert_eq!(
                PathKey::new(Path::new("dir\\A.png")),
                PathKey::new(Path::new("DIR/a.PNG"))
            );
            // Different names never collide.
            assert_ne!(key, PathKey::new(Path::new("C:\\Pictures\\Photo.JPG2")));
            // Unicode case folding (non-ASCII).
            assert_eq!(
                PathKey::new(Path::new("C:\\图库\\ÄÖÜ.JPG")),
                PathKey::new(Path::new("c:/图库/äöü.jpg"))
            );
        }
        #[cfg(not(windows))]
        {
            // Non-Windows: keys are the exact path, so case and separators matter.
            let key = PathKey::new(Path::new("C:\\Pictures\\Photo.JPG"));
            assert_eq!(key.as_path(), Path::new("C:\\Pictures\\Photo.JPG"));
            assert_ne!(key, PathKey::new(Path::new("c:\\pictures\\photo.jpg")));
            assert_ne!(key, PathKey::new(Path::new("C:/Pictures/Photo.JPG")));
        }
    }

    #[test]
    fn cache_hits_through_another_spelling_of_the_same_path() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let rgb = fixture_path("rgb.png");
        let variant = variant_spelling(&rgb);
        let asset = Arc::new(decode_asset_file(&rgb).expect("fixture decodes"));
        pool.insert(rgb.clone(), Arc::clone(&asset));

        // The original spelling and the variant hit the same entry.
        let hit = pool.get_cached(&rgb).expect("original spelling hits");
        assert!(Arc::ptr_eq(&hit, &asset));
        let hit = pool.get_cached(&variant).expect("variant spelling hits");
        assert!(Arc::ptr_eq(&hit, &asset));
        assert_eq!(pool.cached_count(), 1, "one asset, not two entries");
        assert_eq!(pool.cached_bytes(), asset.byte_size());

        // Inserting under the variant spelling replaces the same entry.
        let replacement = Arc::new(decode_asset_file(&rgb).expect("fixture decodes"));
        pool.insert(variant.clone(), Arc::clone(&replacement));
        assert_eq!(pool.cached_count(), 1);
        let hit = pool.get_cached(&rgb).expect("original spelling still hits");
        assert!(Arc::ptr_eq(&hit, &replacement));
        assert!(Arc::ptr_eq(
            &pool.get_cached(&variant).unwrap(),
            &replacement
        ));

        // A path that only shares a prefix is a different entry.
        let other = fixture_path("rgba.png");
        assert!(pool.get_cached(&other).is_none());
        pool.shutdown();
    }

    #[test]
    fn set_window_with_another_spelling_does_not_decode_twice() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let rgb = fixture_path("rgb.png");
        let variant = variant_spelling(&rgb);
        pool.set_window(1, window_of(std::slice::from_ref(&rgb)), 0, 0);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert_eq!(ready[0].path, rgb, "events keep the listing's spelling");
        assert!(ready[0].result.is_ok());
        let asset = ready[0].result.as_ref().expect("ok");

        // A window listing the same file under another spelling is fully cached:
        // no second decode, no second event, one cache entry.
        pool.set_window(2, window_of(std::slice::from_ref(&variant)), 0, 0);
        assert_eq!(active_tasks(&pool), 0, "cached under a normalized key");
        assert_no_more_events(&pool, &events, 1);
        assert_eq!(pool.cached_count(), 1);
        assert!(Arc::ptr_eq(&pool.get_cached(&variant).unwrap(), asset));
        pool.shutdown();
    }

    #[test]
    fn duplicate_spellings_in_one_window_are_decoded_once() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let rgb = fixture_path("rgb.png");
        let rgba = fixture_path("rgba.png");
        let variant = variant_spelling(&rgb);
        // On Windows the variant is a different spelling of the same file; on
        // other platforms it is identical and this degrades to a plain duplicate.
        #[cfg(windows)]
        assert_ne!(variant, rgb);
        // The variant spelling sits closer to the center than the original, so
        // the window index must point at index 0 and the event must carry the
        // listing's spelling at that index.
        let paths = vec![variant.clone(), rgba.clone(), rgb.clone()];
        pool.set_window(3, window_of(&paths), 0, 2);
        let ready = wait_settled(&pool, &events, 2, TIMEOUT);

        assert_eq!(ready[0].path, variant, "the closest spelling wins");
        assert_eq!(ready[0].index, 0);
        assert_eq!(ready[0].generation, 3);
        assert!(ready[0].result.is_ok());
        assert_eq!(ready[1].path, rgba);
        assert_eq!(ready[1].index, 1);
        assert_eq!(pool.cached_count(), 2, "the two spellings share one entry");
        assert!(pool.get_cached(&rgb).is_some());
        assert!(pool.get_cached(&variant).is_some());
        assert_eq!(active_tasks(&pool), 0);
        assert_no_more_events(&pool, &events, 2);
        pool.shutdown();
    }

    #[test]
    fn window_switch_to_another_spelling_keeps_the_queued_task() {
        // A queued task created under one spelling must be recognised as wanted
        // when the next window lists the same file under another spelling: it is
        // kept (generation updated, no re-enqueue), and its event carries the new
        // window's spelling.
        let events = Events::new();
        let a = fixture_path("rgb.png");
        let b = fixture_path("rgba.png");
        let b_variant = variant_spelling(&b);
        let trigger = a.clone();
        let new_window = window_of(std::slice::from_ref(&b_variant));
        let record = Arc::clone(&events);
        let once = AtomicBool::new(false);
        let pool = Arc::new_cyclic(|weak: &std::sync::Weak<AssetPool>| {
            let weak = weak.clone();
            AssetPool::new(config(1, 64 * 1024 * 1024), move |event| {
                let CacheEvent::Ready(ready) = event;
                let path = ready.path.clone();
                record.record(ready);
                if path == trigger
                    && !once.swap(true, AtomicOrdering::SeqCst)
                    && let Some(pool) = weak.upgrade()
                {
                    pool.set_window(2, Arc::clone(&new_window), 0, 0);
                }
            })
        });
        // Window 1: a (center, decoded first) and b (queued behind it on the
        // single worker, so b has not started when a's callback switches).
        pool.set_window(1, window_of(&[a.clone(), b.clone()]), 0, 1);
        let ready = wait_settled(&pool, &events, 2, TIMEOUT);

        assert_eq!(ready[0].path, a);
        assert_eq!(ready[0].generation, 1);
        assert_eq!(
            ready[1].path,
            b_variant,
            "event uses the latest window spelling: {}",
            describe(&ready)
        );
        assert_eq!(ready[1].generation, 2);
        assert_eq!(ready[1].index, 0);
        assert!(ready[1].result.is_ok());
        assert_eq!(pool.cached_count(), 2);
        assert!(pool.get_cached(&b).is_some());
        assert!(pool.get_cached(&b_variant).is_some());
        assert_eq!(active_tasks(&pool), 0);
        assert_no_more_events(&pool, &events, 2);
        pool.shutdown();
    }

    #[test]
    fn failure_cache_is_keyed_by_normalized_path() {
        let file = temp_path("bmp");
        std::fs::write(&file.path, b"this is not an image").expect("write invalid file");
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let variant = variant_spelling(&file.path);
        pool.set_window(1, window_of(std::slice::from_ref(&file.path)), 0, 0);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        let message = message_of(&ready[0]);
        assert!(!message.is_empty());

        // The failure is found under the original and the variant spelling.
        assert_eq!(pool.get_failure(&file.path), Some(message.clone()));
        assert_eq!(pool.get_failure(&variant), Some(message));

        // A window listing the broken file under the other spelling must not
        // enqueue it again (no second decode, no second Ready).
        pool.set_window(2, window_of(std::slice::from_ref(&variant)), 0, 0);
        assert_eq!(active_tasks(&pool), 0);
        assert_no_more_events(&pool, &events, 1);

        // Inserting a (valid) asset under the variant spelling clears the
        // failure record seen through the original spelling.
        let rgb = fixture_path("rgb.png");
        let asset = Arc::new(decode_asset_file(&rgb).expect("fixture decodes"));
        pool.insert(variant.clone(), Arc::clone(&asset));
        assert_eq!(pool.get_failure(&file.path), None);
        assert_eq!(pool.get_failure(&variant), None);
        assert!(Arc::ptr_eq(&pool.get_cached(&file.path).unwrap(), &asset));

        // clear_failures + a variant-spelled window retries the failed file once.
        let broken = temp_path("bmp");
        std::fs::write(&broken.path, b"still not an image").expect("write invalid file");
        let broken_variant = variant_spelling(&broken.path);
        pool.set_window(3, window_of(std::slice::from_ref(&broken.path)), 0, 0);
        let ready = wait_settled(&pool, &events, 2, TIMEOUT);
        assert!(ready[1].result.is_err());
        assert!(pool.get_failure(&broken_variant).is_some());
        pool.clear_failures();
        let ready = wait_settled(&pool, &events, 3, TIMEOUT);
        assert_eq!(ready[2].path, broken.path);
        assert_eq!(ready[2].generation, 3);
        assert!(ready[2].result.is_err());
        pool.shutdown();
    }

    #[test]
    fn insert_with_another_spelling_supersedes_a_running_decode() {
        let big = big_bmp();
        let a = fixture_path("rgb.png");
        let events = Events::new();
        let (pool, gate) = start_gated(&events, &big.path, &a);

        // The caller inserts the big path under a different spelling while the
        // pool's own decode (started with the original spelling) is running or
        // queued. The normalized key must make the insert cancel it and win.
        let variant = variant_spelling(&big.path);
        let inserted = Arc::new(decode_asset_file(&a).expect("fixture decodes"));
        pool.insert(variant.clone(), Arc::clone(&inserted));
        pool.set_window(2, window_of(&[big.path.clone(), a.clone()]), 0, 1);
        gate.open();
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert_eq!(ready[0].path, a, "the superseded decode must not report");

        let cached = pool
            .get_cached(&big.path)
            .expect("the inserted asset must be visible under the original spelling");
        assert!(
            Arc::ptr_eq(&cached, &inserted),
            "the pool's own result must not replace the inserted asset"
        );
        assert_eq!(pool.cached_count(), 2);
        assert_eq!(active_tasks(&pool), 0);
        assert_no_more_events(&pool, &events, 1);
        pool.shutdown();
    }

    fn set_prune_threshold(pool: &AssetPool, bytes: u64) {
        pool.shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prune_large_above_bytes = bytes;
    }

    fn decode_times_count(pool: &AssetPool) -> usize {
        pool.shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .decode_times
            .len()
    }

    #[test]
    fn out_of_window_large_assets_are_pruned_immediately_while_in_window_stay() {
        // 16x16 opaque BMP: byte_size = 768 B, rgba_bytes = 1024 B (> 512).
        let files: Vec<TempFile> = (0..5)
            .map(|_| {
                let file = temp_path("bmp");
                write_bmp(&file.path, 16, 16);
                file
            })
            .collect();
        let paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024), recorder(&events));
        set_prune_threshold(&pool, 512);

        // Cache all five images first (center = 2, radius = 2).
        pool.set_window(1, window_of(&paths), 2, 2);
        let ready = wait_settled(&pool, &events, 5, TIMEOUT);
        assert!(ready.iter().all(|event| event.result.is_ok()));
        assert_eq!(pool.cached_count(), 5);
        assert_eq!(decode_times_count(&pool), 5);

        // Move to asymmetric window [2, 3] (backward = 0, forward = 1, like an
        // oversized image moving forward). Entries 0, 1, 4 are large and out
        // of window, so they must be evicted immediately together with their
        // decode_times; entries 2 and 3 must stay cached.
        let paths_with_variant = vec![
            paths[0].clone(),
            paths[1].clone(),
            variant_spelling(&paths[2]),
            paths[3].clone(),
            paths[4].clone(),
        ];
        pool.set_window_extent(2, window_of(&paths_with_variant), 2, 0, 1, 1024);
        assert_eq!(pool.cached_count(), 2);
        assert_eq!(decode_times_count(&pool), 2);
        assert!(pool.get_cached(&paths[0]).is_none());
        assert!(pool.get_cached(&paths[1]).is_none());
        assert!(pool.get_cached(&paths[4]).is_none());
        assert_eq!(pool.decode_time(&paths[0]), None);
        assert_eq!(pool.decode_time(&paths[1]), None);
        assert_eq!(pool.decode_time(&paths[4]), None);
        assert!(pool.get_cached(&paths[2]).is_some());
        assert!(pool.get_cached(&paths[3]).is_some());
        assert!(pool.decode_time(&paths[2]).is_some());
        assert!(pool.decode_time(&paths[3]).is_some());
        assert_eq!(active_tasks(&pool), 0);
        pool.shutdown();
    }

    #[test]
    fn normal_sized_assets_stay_cached_outside_the_window() {
        // 8x8 opaque BMP: byte_size = 192 B, rgba_bytes = 256 B (<= 512).
        let files: Vec<TempFile> = (0..4)
            .map(|_| {
                let file = temp_path("bmp");
                write_bmp(&file.path, 8, 8);
                file
            })
            .collect();
        let paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024), recorder(&events));
        set_prune_threshold(&pool, 512);

        pool.set_window(1, window_of(&paths), 0, 3);
        let ready = wait_settled(&pool, &events, 4, TIMEOUT);
        assert!(ready.iter().all(|event| event.result.is_ok()));
        assert_eq!(pool.cached_count(), 4);
        assert_eq!(decode_times_count(&pool), 4);

        // Shrink the window to only index 3; normal-sized entries 0..=2 must
        // remain in the LRU under normal LRU rules.
        pool.set_window_extent(2, window_of(&paths), 3, 0, 0, 256);
        assert_eq!(pool.cached_count(), 4);
        assert_eq!(decode_times_count(&pool), 4);
        for path in &paths {
            assert!(pool.get_cached(path).is_some());
            assert!(pool.decode_time(path).is_some());
        }
        pool.shutdown();
    }

    #[test]
    fn decode_times_not_recorded_for_oversized_assets_and_cleaned_on_eviction() {
        // 1. Oversized asset rejected by the LRU must not leak decode_times.
        let events = Events::new();
        let tiny = AssetPool::new(config(1, 10), recorder(&events));
        let rgb = fixture_path("rgb.png"); // 18 bytes stored
        tiny.set_window(1, window_of(std::slice::from_ref(&rgb)), 0, 0);
        let ready = wait_settled(&tiny, &events, 1, TIMEOUT);
        assert!(ready[0].result.is_ok());
        assert_eq!(tiny.cached_count(), 0);
        assert_eq!(tiny.decode_time(&rgb), None);
        assert_eq!(decode_times_count(&tiny), 0);
        tiny.shutdown();

        // 2. LRU eviction and explicit evict() must drop decode_times.
        let events = Events::new();
        let pool = AssetPool::new(config(1, 42), recorder(&events));
        let rgba = fixture_path("rgba.png"); // 24 bytes
        let gray = fixture_path("gray.png"); // 9 bytes
        // rgb (18) + rgba (24) = 42 fits; adding gray (9) evicts rgb (18).
        let paths = vec![rgb.clone(), rgba.clone(), gray.clone()];
        pool.set_window(1, window_of(&paths), 0, 2);
        let ready = wait_settled(&pool, &events, 3, TIMEOUT);
        assert!(ready.iter().all(|event| event.result.is_ok()));
        assert_eq!(pool.cached_count(), 2);
        assert_eq!(decode_times_count(&pool), 2);
        assert!(pool.get_cached(&rgb).is_none());
        assert_eq!(pool.decode_time(&rgb), None);
        assert!(pool.decode_time(&rgba).is_some());
        assert!(pool.decode_time(&gray).is_some());

        assert!(pool.evict(&rgba));
        assert_eq!(pool.cached_count(), 1);
        assert_eq!(decode_times_count(&pool), 1);
        assert_eq!(pool.decode_time(&rgba), None);
        assert!(pool.decode_time(&gray).is_some());
        pool.shutdown();
    }

    #[test]
    fn cancel_all_then_variant_window_does_not_redecode_cached_asset() {
        let events = Events::new();
        let pool = AssetPool::new(config(1, 64 * 1024 * 1024), recorder(&events));
        let rgb = fixture_path("rgb.png");
        let variant = variant_spelling(&rgb);
        pool.set_window(1, window_of(std::slice::from_ref(&rgb)), 0, 0);
        let ready = wait_settled(&pool, &events, 1, TIMEOUT);
        assert!(ready[0].result.is_ok());

        // cancel_all keeps the LRU; a later window that spells the same file
        // differently is still a cache hit and enqueues nothing.
        pool.cancel_all();
        pool.set_window(2, window_of(std::slice::from_ref(&variant)), 0, 0);
        assert_eq!(active_tasks(&pool), 0);
        assert_no_more_events(&pool, &events, 1);
        assert!(pool.get_cached(&rgb).is_some());
        assert!(pool.get_cached(&variant).is_some());
        pool.shutdown();
    }
}
