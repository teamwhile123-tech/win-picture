//! In-process thumbnail generation for the M5a filmstrip.
//!
//! [`ThumbnailService`] owns one background worker thread. The UI thread
//! publishes the paths it wants with [`ThumbnailService::set_window`] (in
//! priority order, typically the visible filmstrip items); the worker decodes
//! each file with the shared zero-hold reader, resizes it with
//! `fast_image_resize` (Lanczos3) and stores the small RGBA image in a
//! byte-budget LRU keyed by normalized path. Results are reported through a
//! callback that is never invoked while an internal lock is held, so the app
//! can forward them to the winit event loop.
//!
//! The service never touches the Windows Shell thumbnail cache and never runs
//! on the UI thread. Only the first frame of an animated image is used.
//! Failed files are remembered in a negative cache until
//! [`ThumbnailService::clear_failures`] so a broken image is not retried on
//! every frame. `set_window` only replaces the *queued* work; a decode that is
//! already running is allowed to finish (its result is still a valid cache
//! entry), which keeps the state machine simple and avoids half-decoded
//! cancellation paths.

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

use crate::cache::{ByteLru, PathKey};
use crate::decoder::{DecodedImage, decode_thumbnail_file};
use crate::trace;

/// Default longest side of a thumbnail, in pixels.
pub const DEFAULT_MAX_SIDE: u32 = 128;
/// Default byte budget of the thumbnail LRU (64 MiB).
pub const DEFAULT_CAPACITY_BYTES: u64 = 64 * 1024 * 1024;

/// Result of one finished thumbnail request.
#[derive(Clone)]
pub struct ThumbEvent {
    /// Path as spelled by the request (the listing spelling).
    pub path: PathBuf,
    /// The thumbnail, or the decoder/resizer error message.
    pub result: Result<Arc<DecodedImage>, String>,
}

/// Fits `(width, height)` inside a `max_side` square, preserving aspect ratio.
///
/// Images that already fit are returned unchanged (never upscaled); the
/// result is always at least 1x1 for non-empty inputs. Degenerate inputs
/// (zero width/height or zero `max_side`) are returned as `(1, 1)`.
pub fn fit_within(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_side == 0 {
        return (1, 1);
    }
    let longest = width.max(height);
    if longest <= max_side {
        return (width, height);
    }
    let scale = f64::from(max_side) / f64::from(longest);
    let fitted_w = ((f64::from(width) * scale).round() as u32).clamp(1, max_side);
    let fitted_h = ((f64::from(height) * scale).round() as u32).clamp(1, max_side);
    (fitted_w, fitted_h)
}

/// Resizes a decoded RGBA image to exactly `(dst_w, dst_h)`.
///
/// The source is straight-alpha RGBA8; alpha-weighted resampling is enabled
/// for images with transparency and skipped for opaque ones. The returned
/// image derives its `opaque` flag from the resized alpha bytes.
pub fn resize_rgba(src: &DecodedImage, dst_w: u32, dst_h: u32) -> Result<DecodedImage, String> {
    if dst_w == 0 || dst_h == 0 {
        return Err(format!("invalid thumbnail size {dst_w}x{dst_h}"));
    }
    if dst_w == src.width && dst_h == src.height {
        return Ok(src.clone());
    }
    let mut dst = Image::new(dst_w, dst_h, PixelType::U8x4);
    let mut resizer = Resizer::new();
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(!src.opaque);
    let src_rgba = src.rgba_bytes();
    let resized = match ImageRef::new(src.width, src.height, &src_rgba, PixelType::U8x4) {
        Ok(source) => resizer.resize(&source, &mut dst, &options),
        Err(_) => {
            // `ImageRef` requires the buffer to be aligned like U8x4. A Vec<u8>
            // is normally at least 4-byte aligned, but that is not guaranteed by
            // the type system; copy through a u32 buffer when it is not.
            let mut aligned = vec![0u32; src.width as usize * src.height as usize];
            let bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut aligned);
            bytes.copy_from_slice(&src_rgba);
            let source = ImageRef::new(src.width, src.height, bytes, PixelType::U8x4)
                .map_err(|err| format!("thumbnail source rejected: {err}"))?;
            resizer.resize(&source, &mut dst, &options)
        }
    };
    resized.map_err(|err| format!("thumbnail resize failed: {err}"))?;
    Ok(DecodedImage::new(dst_w, dst_h, dst.into_vec()))
}

/// Produces a thumbnail whose longest side is at most `max_side`.
///
/// Small images are cloned unchanged; large images are downscaled with
/// Lanczos3 and never upscaled.
pub fn generate_thumbnail(image: &DecodedImage, max_side: u32) -> Result<DecodedImage, String> {
    let (width, height) = fit_within(image.width, image.height, max_side);
    if width == image.width && height == image.height {
        return Ok(image.clone());
    }
    resize_rgba(image, width, height)
}

/// Background thumbnail worker plus LRU/negative caches.
///
/// See the [module documentation](self) for the scheduling rules.
pub struct ThumbnailService {
    shared: Arc<Shared>,
    handles: Mutex<Vec<JoinHandle<()>>>,
    max_side: u32,
    capacity: u64,
}

impl ThumbnailService {
    /// Creates the service and spawns its worker thread (`winpic-thumbs`).
    ///
    /// A failure to spawn the thread is logged; the service then simply never
    /// produces results (it never panics).
    pub fn new(
        max_side: u32,
        capacity_bytes: u64,
        on_event: impl Fn(ThumbEvent) + Send + Sync + 'static,
    ) -> Self {
        let max_side = max_side.max(1);
        let (tx, rx) = mpsc::channel::<()>();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                lru: ByteLru::new(capacity_bytes),
                failures: HashMap::new(),
                queue: VecDeque::new(),
                queued: HashSet::new(),
                running: None,
                epoch: 0,
                shutdown: false,
            }),
            dispatch: Mutex::new(rx),
            tx: Mutex::new(tx),
            on_event: Arc::new(on_event),
            max_side,
        });
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("winpic-thumbs".to_owned())
            .spawn(move || worker_loop(worker_shared));
        let handles = match handle {
            Ok(handle) => vec![handle],
            Err(err) => {
                trace::log(format!("thumbs: failed to spawn worker: {err}"));
                Vec::new()
            }
        };
        Self {
            shared,
            handles: Mutex::new(handles),
            max_side,
            capacity: capacity_bytes,
        }
    }

    /// Longest side of the thumbnails produced by this service.
    #[allow(dead_code)]
    pub fn max_side(&self) -> u32 {
        self.max_side
    }

    /// Byte budget of the thumbnail LRU.
    #[allow(dead_code)]
    pub fn capacity_bytes(&self) -> u64 {
        self.capacity
    }

    /// Returns the cached thumbnail for `path`, marking it most recently used.
    pub fn cached(&self, path: &Path) -> Option<Arc<DecodedImage>> {
        let key = PathKey::new(path);
        let mut state = lock(&self.shared.state);
        state.lru.get(key.as_path()).cloned()
    }

    /// Returns the recorded decode/resize error for `path`, if any.
    pub fn failure(&self, path: &Path) -> Option<Arc<str>> {
        let key = PathKey::new(path);
        lock(&self.shared.state).failures.get(&key).cloned()
    }

    /// Number of cached thumbnails.
    #[allow(dead_code)]
    pub fn cached_count(&self) -> usize {
        lock(&self.shared.state).lru.len()
    }

    /// Bytes currently held by cached thumbnails.
    #[allow(dead_code)]
    pub fn cached_bytes(&self) -> u64 {
        lock(&self.shared.state).lru.bytes()
    }

    /// Replaces the queued work with `paths` (highest priority first).
    ///
    /// Already cached or failed paths are skipped; duplicates are ignored;
    /// queued paths that are not in the new list are dropped. A decode that is
    /// already running is not interrupted.
    pub fn set_window(&self, paths: Vec<PathBuf>) {
        let desired: Vec<(PathKey, PathBuf)> = paths
            .into_iter()
            .map(|path| (PathKey::new(&path), path))
            .collect();
        let wake = {
            let mut state = lock(&self.shared.state);
            if state.shutdown {
                return;
            }
            let was_empty = state.queue.is_empty();
            apply_window(&mut state, &desired);
            was_empty && !state.queue.is_empty()
        };
        if wake {
            wake_worker(&self.shared);
        }
    }

    /// Drops every cached thumbnail, failure record and queued request.
    ///
    /// A decode that is already running is discarded instead of being cached
    /// or reported. The app keeps the worker's LRU between folder changes;
    /// this is part of the service API and is exercised by the tests.
    #[allow(dead_code)]
    pub fn clear(&self) {
        let mut state = lock(&self.shared.state);
        state.epoch = state.epoch.wrapping_add(1);
        let _ = state.lru.clear();
        state.failures.clear();
        state.queue.clear();
        state.queued.clear();
    }

    /// Forgets all recorded failures so those files are retried on the next
    /// [`set_window`](Self::set_window).
    pub fn clear_failures(&self) {
        lock(&self.shared.state).failures.clear();
    }

    /// Stops the worker and joins it (idempotent).
    pub fn shutdown(&self) {
        let handles = {
            let mut guard = lock(&self.handles);
            if guard.is_empty() {
                return;
            }
            std::mem::take(&mut *guard)
        };
        {
            let mut state = lock(&self.shared.state);
            state.shutdown = true;
            state.queue.clear();
            state.queued.clear();
        }
        for _ in 0..handles.len() {
            wake_worker(&self.shared);
        }
        let current = thread::current().id();
        for handle in handles {
            if handle.thread().id() == current {
                continue;
            }
            let _ = handle.join();
        }
    }
}

impl Drop for ThumbnailService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// --------------------------------------------------------------------------- //
// Internal state
// --------------------------------------------------------------------------- //

struct Shared {
    state: Mutex<State>,
    dispatch: Mutex<Receiver<()>>,
    tx: Mutex<Sender<()>>,
    on_event: Arc<dyn Fn(ThumbEvent) + Send + Sync>,
    max_side: u32,
}

struct State {
    lru: ByteLru<PathKey, Arc<DecodedImage>>,
    failures: HashMap<PathKey, Arc<str>>,
    /// Pending requests in priority order (front = next).
    queue: VecDeque<QueueItem>,
    queued: HashSet<PathKey>,
    running: Option<PathKey>,
    epoch: u64,
    shutdown: bool,
}

struct QueueItem {
    key: PathKey,
    path: PathBuf,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn wake_worker(shared: &Shared) {
    let tx = lock(&shared.tx);
    let _ = tx.send(());
}

/// Replaces the queue with the wanted paths that are neither cached, failed,
/// queued already nor currently running.
fn apply_window(state: &mut State, desired: &[(PathKey, PathBuf)]) {
    state.queue.clear();
    state.queued.clear();
    for (key, path) in desired {
        if state.lru.contains(key.as_path())
            || state.failures.contains_key(key)
            || state.running.as_ref() == Some(key)
            || !state.queued.insert(key.clone())
        {
            continue;
        }
        state.queue.push_back(QueueItem {
            key: key.clone(),
            path: path.clone(),
        });
    }
}

fn worker_loop(shared: Arc<Shared>) {
    loop {
        let next = {
            let mut state = lock(&shared.state);
            if state.shutdown {
                return;
            }
            match state.queue.pop_front() {
                Some(item) => {
                    state.queued.remove(&item.key);
                    state.running = Some(item.key.clone());
                    Some((item, state.epoch))
                }
                None => {
                    state.running = None;
                    None
                }
            }
        };
        let Some((item, epoch)) = next else {
            let rx = lock(&shared.dispatch);
            match rx.recv() {
                Ok(()) => continue,
                // All senders are gone: the service itself is gone.
                Err(_) => return,
            }
        };
        let started = std::time::Instant::now();
        let produced = panic::catch_unwind(AssertUnwindSafe(|| {
            // JPEGs are decoded with a reduced IDCT (at least `max_side` on
            // the longest side), so a 14256x9504 photo costs a few MiB
            // instead of the ~517 MiB full RGBA8 frame. Other formats and
            // small/lossless JPEGs fall back to a full decode.
            let image = decode_thumbnail_file(&item.path, shared.max_side)
                .map_err(|err| err.to_string())?;
            generate_thumbnail(&image, shared.max_side)
        }));
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let result = match produced {
            Ok(Ok(thumbnail)) => Ok(Arc::new(thumbnail)),
            Ok(Err(message)) => Err(message),
            Err(_) => {
                trace::log(format!(
                    "thumbs: worker panicked while thumbnailing {}",
                    item.path.display()
                ));
                Err("thumbnail worker panicked".to_owned())
            }
        };
        let stale = {
            let mut state = lock(&shared.state);
            if state.running.as_ref() == Some(&item.key) {
                state.running = None;
            }
            if state.shutdown || state.epoch != epoch {
                true
            } else {
                match &result {
                    Ok(thumbnail) => {
                        state.failures.remove(&item.key);
                        let size = thumbnail.storage_len();
                        let _ = state
                            .lru
                            .insert(item.key.clone(), Arc::clone(thumbnail), size);
                    }
                    Err(message) => {
                        state
                            .failures
                            .insert(item.key.clone(), Arc::from(message.as_str()));
                    }
                }
                false
            }
        };
        if stale {
            continue;
        }
        if trace::enabled() {
            let outcome = match &result {
                Ok(thumbnail) => format!("{}x{}", thumbnail.width, thumbnail.height),
                Err(message) => format!("error: {message}"),
            };
            trace::log(format!(
                "thumb ready: {} ({outcome}) in {elapsed_ms:.1} ms",
                item.path.display()
            ));
        }
        (shared.on_event)(ThumbEvent {
            path: item.path,
            result,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::decode_file;
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("decoder")
            .join(name)
    }

    fn collect_events(rx: &Receiver<ThumbEvent>, count: usize) -> Vec<ThumbEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        while events.len() < count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(event) => events.push(event),
                Err(RecvTimeoutError::Timeout) => panic!("timed out waiting for thumbnail events"),
                Err(RecvTimeoutError::Disconnected) => panic!("thumbnail event channel closed"),
            }
        }
        events
    }

    fn service(max_side: u32, capacity: u64) -> (ThumbnailService, Receiver<ThumbEvent>) {
        let (tx, rx) = mpsc::channel();
        let service = ThumbnailService::new(max_side, capacity, move |event| {
            let _ = tx.send(event);
        });
        (service, rx)
    }

    #[test]
    fn fit_within_keeps_small_images_unchanged() {
        assert_eq!(fit_within(32, 24, 128), (32, 24));
        assert_eq!(fit_within(128, 128, 128), (128, 128));
    }

    #[test]
    fn fit_within_preserves_aspect_ratio() {
        assert_eq!(fit_within(4000, 3000, 128), (128, 96));
        assert_eq!(fit_within(3000, 4000, 128), (96, 128));
        assert_eq!(fit_within(1920, 1080, 128), (128, 72));
    }

    #[test]
    fn fit_within_handles_extreme_and_degenerate_inputs() {
        assert_eq!(fit_within(32768, 1, 128), (128, 1));
        assert_eq!(fit_within(1, 32768, 128), (1, 128));
        assert_eq!(fit_within(0, 100, 128), (1, 1));
        assert_eq!(fit_within(100, 0, 128), (1, 1));
        assert_eq!(fit_within(100, 100, 0), (1, 1));
    }

    #[test]
    fn resize_rgba_produces_the_requested_size() {
        let source = decode_file(&fixture("photo.jpg")).unwrap();
        let resized = resize_rgba(&source, 8, 4).unwrap();
        assert_eq!((resized.width, resized.height), (8, 4));
        assert_eq!(resized.rgba_len(), 8 * 4 * 4);
        assert!(resized.opaque, "a JPEG thumbnail stays opaque");
    }

    #[test]
    fn resize_rgba_preserves_transparency() {
        let source = decode_file(&fixture("rgba.png")).unwrap();
        assert!(!source.opaque);
        let resized = resize_rgba(&source, 6, 4).unwrap();
        assert_eq!((resized.width, resized.height), (6, 4));
        assert_eq!(resized.rgba_len(), 6 * 4 * 4);
        // At least one source pixel is fully transparent; the downscale must
        // keep a non-opaque pixel rather than flattening the alpha channel.
        assert!(!resized.opaque);
    }

    #[test]
    fn resize_rgba_rejects_zero_sizes() {
        let source = decode_file(&fixture("rgb.png")).unwrap();
        assert!(resize_rgba(&source, 0, 4).is_err());
        assert!(resize_rgba(&source, 4, 0).is_err());
    }

    #[test]
    fn generate_thumbnail_never_upscales() {
        let source = decode_file(&fixture("rgb.png")).unwrap();
        let thumbnail = generate_thumbnail(&source, 128).unwrap();
        assert_eq!((thumbnail.width, thumbnail.height), (3, 2));
        assert_eq!(thumbnail.rgba_bytes(), source.rgba_bytes());
    }

    #[test]
    fn generate_thumbnail_fits_large_images() {
        let source = decode_file(&fixture("photo.jpg")).unwrap();
        let thumbnail = generate_thumbnail(&source, 8).unwrap();
        assert_eq!((thumbnail.width, thumbnail.height), (8, 4));
    }

    #[test]
    fn worker_produces_thumbnails_and_caches_them() {
        let (service, rx) = service(8, 1024 * 1024);
        let photo = fixture("photo.jpg");
        service.set_window(vec![photo.clone()]);
        let events = collect_events(&rx, 1);
        assert_eq!(events[0].path, photo);
        let thumbnail = events[0].result.as_ref().expect("thumbnail should succeed");
        assert_eq!((thumbnail.width, thumbnail.height), (8, 4));
        let cached = service.cached(&photo).expect("thumbnail should be cached");
        assert_eq!(cached.rgba_bytes(), thumbnail.rgba_bytes());
        assert_eq!(service.cached_count(), 1);
        // Opaque thumbnails are stored as RGB8 (3 bytes/pixel).
        assert_eq!(service.cached_bytes(), 8 * 4 * 3);
    }

    #[test]
    fn cached_paths_are_not_requested_again() {
        let (service, rx) = service(8, 1024 * 1024);
        let photo = fixture("photo.jpg");
        service.set_window(vec![photo.clone()]);
        let _ = collect_events(&rx, 1);
        service.set_window(vec![photo.clone()]);
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "a cached thumbnail must not be produced twice"
        );
    }

    #[test]
    fn failures_are_remembered_and_skipped() {
        let (service, rx) = service(8, 1024 * 1024);
        let missing = PathBuf::from("Z:\\winpic-definitely-missing\\thumb.png");
        service.set_window(vec![missing.clone()]);
        let events = collect_events(&rx, 1);
        assert!(events[0].result.is_err());
        assert!(service.failure(&missing).is_some());
        service.set_window(vec![missing.clone()]);
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "a failed path must not be retried automatically"
        );
        service.clear_failures();
        service.set_window(vec![missing.clone()]);
        let retried = collect_events(&rx, 1);
        assert!(retried[0].result.is_err());
    }

    #[test]
    fn lru_evicts_the_least_recently_used_thumbnail() {
        // photo.jpg (16x8) at max side 8 -> 8x4 stored RGB8 = 96 bytes.
        // rgb.png (3x2) -> 3x2 stored RGB8 = 18 bytes. Capacity 100 keeps one.
        let (service, rx) = service(8, 100);
        let photo = fixture("photo.jpg");
        let rgb = fixture("rgb.png");
        service.set_window(vec![photo.clone(), rgb.clone()]);
        let events = collect_events(&rx, 2);
        assert_eq!(events.len(), 2);
        assert!(service.cached(&rgb).is_some());
        assert!(
            service.cached(&photo).is_none(),
            "the first thumbnail should have been evicted by the second"
        );
        assert_eq!(service.cached_bytes(), 3 * 2 * 3);
    }

    #[test]
    fn set_window_deduplicates_and_prioritizes() {
        let mut state = State {
            lru: ByteLru::new(1024 * 1024),
            failures: HashMap::new(),
            queue: VecDeque::new(),
            queued: HashSet::new(),
            running: None,
            epoch: 0,
            shutdown: false,
        };
        let a = PathBuf::from("a.png");
        let b = PathBuf::from("b.png");
        let c = PathBuf::from("c.png");
        let desired = vec![
            (PathKey::new(&a), a.clone()),
            (PathKey::new(&b), b.clone()),
            (PathKey::new(&a), a.clone()),
            (PathKey::new(&c), c.clone()),
        ];
        apply_window(&mut state, &desired);
        let queued: Vec<PathBuf> = state.queue.iter().map(|item| item.path.clone()).collect();
        assert_eq!(queued, vec![a.clone(), b.clone(), c.clone()]);
        assert_eq!(state.queued.len(), 3);

        // Replacing the window drops the old queue; a running path is skipped.
        state.running = Some(PathKey::new(&b));
        apply_window(&mut state, &desired);
        let queued: Vec<PathBuf> = state.queue.iter().map(|item| item.path.clone()).collect();
        assert_eq!(queued, vec![a, c]);
        assert_eq!(state.queued.len(), 2);
    }

    #[test]
    fn apply_window_skips_cached_and_failed_paths() {
        let mut state = State {
            lru: ByteLru::new(1024 * 1024),
            failures: HashMap::new(),
            queue: VecDeque::new(),
            queued: HashSet::new(),
            running: None,
            epoch: 0,
            shutdown: false,
        };
        let cached = PathBuf::from("cached.png");
        let failed = PathBuf::from("failed.png");
        let fresh = PathBuf::from("fresh.png");
        let tiny = DecodedImage::new(1, 1, vec![0, 0, 0, 255]);
        state.lru.insert(PathKey::new(&cached), Arc::new(tiny), 4);
        state
            .failures
            .insert(PathKey::new(&failed), Arc::from("broken"));
        let desired = vec![
            (PathKey::new(&cached), cached.clone()),
            (PathKey::new(&failed), failed.clone()),
            (PathKey::new(&fresh), fresh.clone()),
        ];
        apply_window(&mut state, &desired);
        let queued: Vec<PathBuf> = state.queue.iter().map(|item| item.path.clone()).collect();
        assert_eq!(queued, vec![fresh]);
    }

    #[test]
    fn clear_drops_cached_and_failed_entries() {
        let (service, rx) = service(8, 1024 * 1024);
        let photo = fixture("photo.jpg");
        let missing = PathBuf::from("Z:\\winpic-definitely-missing\\thumb.png");
        service.set_window(vec![photo.clone(), missing.clone()]);
        let _ = collect_events(&rx, 2);
        assert!(service.cached(&photo).is_some());
        assert!(service.failure(&missing).is_some());
        service.clear();
        assert!(service.cached(&photo).is_none());
        assert!(service.failure(&missing).is_none());
        assert_eq!(service.cached_count(), 0);
    }

    #[test]
    fn shutdown_is_idempotent_and_stops_the_worker() {
        let (service, _rx) = service(8, 1024 * 1024);
        service.shutdown();
        service.shutdown();
        service.set_window(vec![fixture("photo.jpg")]);
        // Dropping the service after an explicit shutdown must not hang.
        drop(service);
    }
}
