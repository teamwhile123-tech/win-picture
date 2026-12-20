//! Pure navigation and animation-playback state for M2.
//!
//! Nothing in this module touches the window, the GPU or the filesystem. It
//! only models what should be shown and when, which keeps the interesting
//! edge cases (directory reconciliation, finite loops, stepping, pausing)
//! unit-testable without an event loop.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::decoder::{ImageAsset, LoopCount};
use crate::fs::paths_equal;

/// Number of neighbours on each side that are prefetched around the current
/// index: `N -> N+1 -> N-1 -> N+2 -> N-2`.
pub const PREFETCH_RADIUS: usize = 2;

/// Decoded RGBA8 size above which the prefetch window narrows to ±1 (64 MiB).
pub const PREFETCH_NORMAL_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Decoded RGBA8 size above which only the neighbour in the last navigation
/// direction is prefetched (256 MiB). A 14256x9504 JPEG (~517 MiB) therefore
/// keeps just `N` and `N + last_nav_dir`, instead of five ~517 MiB buffers.
pub const PREFETCH_LARGE_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Prefetch extent `(backward, forward)` around the current image.
///
/// `asset_bytes` is the decoded RGBA8 size of the current image (0 when
/// unknown, treated as a normal image) and `base_radius` the configured
/// radius (see [`PREFETCH_RADIUS`]). Normal images keep `±base_radius`,
/// large images narrow to ±1, and oversized images prefetch only the single
/// neighbour in the last navigation direction (`last_nav_dir < 0` means
/// backwards, anything else forwards).
pub fn prefetch_extent(asset_bytes: u64, base_radius: usize, last_nav_dir: i32) -> (usize, usize) {
    if asset_bytes > PREFETCH_LARGE_MAX_BYTES {
        if last_nav_dir < 0 {
            (base_radius.min(1), 0)
        } else {
            (0, base_radius.min(1))
        }
    } else if asset_bytes > PREFETCH_NORMAL_MAX_BYTES {
        let radius = base_radius.min(1);
        (radius, radius)
    } else {
        (base_radius, base_radius)
    }
}

/// What to do with the current image after a directory rescan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryReconcile {
    /// The current file is still present, now at this index. The displayed
    /// image stays the same even if files were inserted or removed before it.
    Keep(usize),
    /// The current file disappeared. Show the entry now at this (clamped)
    /// index, keeping the old index position as stable as possible.
    Switch(usize),
    /// The directory no longer contains any supported image.
    Empty,
}

/// Reconciles the currently displayed file with a fresh directory listing.
///
/// Preserving the current *path* (rather than the raw index) means an image
/// being viewed never changes just because another file appeared earlier in
/// the folder. If the viewed file itself was deleted or renamed, the old index
/// is clamped into the new list so the viewer moves to the nearest neighbour.
pub fn reconcile_directory(
    current: Option<&Path>,
    old_index: usize,
    new_paths: &[PathBuf],
) -> DirectoryReconcile {
    if let Some(current) = current
        && let Some(pos) = new_paths.iter().position(|p| paths_equal(p, current))
    {
        return DirectoryReconcile::Keep(pos);
    }
    if new_paths.is_empty() {
        DirectoryReconcile::Empty
    } else {
        DirectoryReconcile::Switch(old_index.min(new_paths.len() - 1))
    }
}

/// Number of frames an asset has (1 for a static image).
pub fn frame_count(asset: &ImageAsset) -> usize {
    match asset {
        ImageAsset::Static(_) => 1,
        ImageAsset::Animated { frames, .. } => frames.len(),
    }
}

/// Returns the image for frame `index`, or `None` when the index is out of
/// range. Static images always return their single image for index 0.
pub fn frame_image(asset: &ImageAsset, index: usize) -> Option<&crate::decoder::DecodedImage> {
    match asset {
        ImageAsset::Static(image) => (index == 0).then_some(image),
        ImageAsset::Animated { frames, .. } => frames.get(index).map(|frame| &frame.image),
    }
}

/// Clamps a relative navigation step to the directory bounds. Returns `None`
/// for an empty listing; does not wrap at the ends.
pub fn navigate_target(current: usize, len: usize, delta: i32) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len as i64 - 1;
    Some((current as i64 + i64::from(delta)).clamp(0, last) as usize)
}

/// Delay of frame `index`; static images and out-of-range indices have none.
pub fn frame_delay(asset: &ImageAsset, index: usize) -> Duration {
    match asset {
        ImageAsset::Static(_) => Duration::ZERO,
        ImageAsset::Animated { frames, .. } => frames
            .get(index)
            .map_or(Duration::ZERO, |frame| frame.delay),
    }
}

/// Loop count of an asset; static images are treated as a single pass.
pub fn loop_count(asset: &ImageAsset) -> LoopCount {
    match asset {
        ImageAsset::Static(_) => LoopCount::Finite(0),
        ImageAsset::Animated { loop_count, .. } => *loop_count,
    }
}

/// Animation clock for the currently displayed asset.
///
/// The clock is only armed while `playing` is true; pausing clears the
/// deadline so the event loop can go back to a pure `ControlFlow::Wait`.
/// `advance_due` moves at most one frame per call and schedules the next
/// deadline relative to `now`, so a late wake-up (hidden window, slow frame)
/// never fast-forwards through the animation.
#[derive(Debug, Clone, Default)]
pub struct Playback {
    frame: usize,
    playing: bool,
    loops_done: u32,
    next_frame_at: Option<Instant>,
}

impl Playback {
    /// Starts an asset: animated assets autoplay from frame 0, static ones stay
    /// idle with no scheduled deadline.
    pub fn new(asset: &ImageAsset, now: Instant) -> Self {
        let frames = frame_count(asset);
        if frames <= 1 {
            return Self::default();
        }
        Self {
            frame: 0,
            playing: true,
            loops_done: 0,
            next_frame_at: Some(now + frame_delay(asset, 0)),
        }
    }

    pub fn frame(&self) -> usize {
        self.frame
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Deadline for the next frame while playing; `None` when paused or static.
    pub fn next_frame_at(&self) -> Option<Instant> {
        self.next_frame_at
    }

    /// True once a finite animation has completed all of its passes.
    pub fn is_finished(&self, asset: &ImageAsset) -> bool {
        match loop_count(asset) {
            LoopCount::Infinite => false,
            LoopCount::Finite(repeats) => self.loops_done > repeats,
        }
    }

    /// Stops the clock at the current frame.
    pub fn pause(&mut self) {
        self.playing = false;
        self.next_frame_at = None;
    }

    /// Resumes from the current frame; a finished finite animation restarts
    /// from frame 0. Static images never start playing.
    pub fn resume(&mut self, asset: &ImageAsset, now: Instant) {
        if self.playing || frame_count(asset) <= 1 {
            return;
        }
        if self.is_finished(asset) {
            self.frame = 0;
            self.loops_done = 0;
        }
        self.playing = true;
        self.next_frame_at = Some(now + frame_delay(asset, self.frame));
    }

    /// Space: pause when playing, otherwise resume/restart.
    pub fn toggle(&mut self, asset: &ImageAsset, now: Instant) {
        if self.playing {
            self.pause();
        } else {
            self.resume(asset, now);
        }
    }

    /// `.` / `,`: pause and move by `delta` frames, wrapping at both ends.
    pub fn step(&mut self, asset: &ImageAsset, delta: i32) {
        let frames = frame_count(asset);
        if frames <= 1 {
            return;
        }
        self.pause();
        let frames_i64 = frames as i64;
        let next = (self.frame as i64 + i64::from(delta)).rem_euclid(frames_i64);
        self.frame = next as usize;
    }

    /// Re-arms the clock from the current frame without advancing it.
    ///
    /// Called when the window becomes visible again after being hidden or
    /// minimized: the old deadline may have passed long ago, and the animation
    /// should continue from where it was left instead of skipping ahead.
    pub fn rearm(&mut self, asset: &ImageAsset, now: Instant) {
        if self.playing && frame_count(asset) > 1 {
            self.next_frame_at = Some(now + frame_delay(asset, self.frame));
        }
    }

    /// Advances one frame if the playback deadline has been reached. Returns
    /// true when the displayed frame changed and the GPU texture must be
    /// refreshed. At the end of a finite animation the last frame stays on
    /// screen and the clock stops.
    pub fn advance_due(&mut self, asset: &ImageAsset, now: Instant) -> bool {
        if !self.playing {
            return false;
        }
        let Some(deadline) = self.next_frame_at else {
            return false;
        };
        if now < deadline {
            return false;
        }
        let frames = frame_count(asset);
        if frames <= 1 {
            self.pause();
            return false;
        }

        let next = self.frame + 1;
        if next < frames {
            self.frame = next;
            self.next_frame_at = Some(now + frame_delay(asset, self.frame));
            return true;
        }

        // The last frame finished its delay: one full pass is complete.
        self.loops_done = self.loops_done.saturating_add(1);
        let finished = match loop_count(asset) {
            LoopCount::Infinite => false,
            LoopCount::Finite(repeats) => self.loops_done > repeats,
        };
        if finished {
            // Stay on the last frame.
            self.playing = false;
            self.next_frame_at = None;
            return false;
        }
        self.frame = 0;
        self.next_frame_at = Some(now + frame_delay(asset, 0));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::{AnimationFrame, DecodedImage};

    fn image(width: u32, height: u32) -> DecodedImage {
        DecodedImage::new(width, height, vec![0; (width * height * 4) as usize])
    }

    fn animated(delays_ms: &[u64], loop_count: LoopCount) -> ImageAsset {
        ImageAsset::Animated {
            frames: delays_ms
                .iter()
                .map(|ms| AnimationFrame {
                    image: image(2, 2),
                    delay: Duration::from_millis(*ms),
                })
                .collect(),
            loop_count,
        }
    }

    fn static_asset() -> ImageAsset {
        ImageAsset::Static(image(2, 2))
    }

    fn t0() -> Instant {
        Instant::now()
    }

    fn ms(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn prefetch_extent_shrinks_with_image_size_and_direction() {
        let mib = 1024 * 1024;
        // Normal / unknown: full radius on both sides.
        assert_eq!(prefetch_extent(0, 2, 1), (2, 2));
        assert_eq!(prefetch_extent(64 * mib, 2, -1), (2, 2));
        // Large: ±1 regardless of direction.
        assert_eq!(prefetch_extent(64 * mib + 1, 2, 1), (1, 1));
        assert_eq!(prefetch_extent(256 * mib, 2, -1), (1, 1));
        // Oversized (14256x9504 RGBA ~517 MiB): only the navigation direction.
        assert_eq!(prefetch_extent(256 * mib + 1, 2, 1), (0, 1));
        assert_eq!(prefetch_extent(517 * mib, 2, -1), (1, 0));
        // A configured radius of 0 disables prefetching at every size.
        assert_eq!(prefetch_extent(517 * mib, 0, 1), (0, 0));
        assert_eq!(prefetch_extent(mib, 0, 1), (0, 0));
    }

    #[test]
    fn static_asset_stays_idle_without_deadline() {
        let asset = static_asset();
        let mut playback = Playback::new(&asset, t0());
        assert!(!playback.is_playing());
        assert_eq!(playback.next_frame_at(), None);
        assert_eq!(playback.frame(), 0);
        assert!(!playback.advance_due(&asset, ms(t0(), 1000)));
        playback.toggle(&asset, ms(t0(), 1000));
        assert!(!playback.is_playing());
        assert_eq!(playback.next_frame_at(), None);
    }

    #[test]
    fn animated_asset_autoplays_and_schedules_first_deadline() {
        let asset = animated(&[100, 50, 200], LoopCount::Infinite);
        let base = t0();
        let playback = Playback::new(&asset, base);
        assert!(playback.is_playing());
        assert_eq!(playback.frame(), 0);
        assert_eq!(
            playback.next_frame_at(),
            Some(base + Duration::from_millis(100))
        );
    }

    #[test]
    fn advance_due_respects_deadline_and_advances_one_frame() {
        let asset = animated(&[100, 50, 200], LoopCount::Infinite);
        let base = t0();
        let mut playback = Playback::new(&asset, base);
        assert!(!playback.advance_due(&asset, ms(base, 99)));
        assert_eq!(playback.frame(), 0);
        // A very late wake-up still advances exactly one frame and schedules
        // the next deadline relative to `now` (no fast-forwarding).
        let late = ms(base, 10_000);
        assert!(playback.advance_due(&asset, late));
        assert_eq!(playback.frame(), 1);
        assert_eq!(
            playback.next_frame_at(),
            Some(late + Duration::from_millis(50))
        );
        assert!(playback.advance_due(&asset, late + Duration::from_millis(50)));
        assert_eq!(playback.frame(), 2);
    }

    #[test]
    fn infinite_loop_wraps_forever() {
        let asset = animated(&[100, 100], LoopCount::Infinite);
        let base = t0();
        let mut playback = Playback::new(&asset, base);
        let mut now = base;
        for expected in [1, 0, 1, 0, 1] {
            now += Duration::from_millis(100);
            assert!(playback.advance_due(&asset, now));
            assert_eq!(playback.frame(), expected);
            assert!(playback.is_playing());
        }
    }

    #[test]
    fn finite_loop_count_plays_repeats_plus_one_passes_and_stops_on_last_frame() {
        // Finite(1) means the first pass plus one repeat: two passes total.
        let asset = animated(&[100, 100], LoopCount::Finite(1));
        let base = t0();
        let mut playback = Playback::new(&asset, base);
        let mut now = base;
        // Pass 1: 0 -> 1 -> 0.
        for expected in [1, 0] {
            now += Duration::from_millis(100);
            assert!(playback.advance_due(&asset, now));
            assert_eq!(playback.frame(), expected);
        }
        assert!(playback.is_playing());
        // Pass 2: 0 -> 1, then finish on the last frame.
        now += Duration::from_millis(100);
        assert!(playback.advance_due(&asset, now));
        assert_eq!(playback.frame(), 1);
        now += Duration::from_millis(100);
        assert!(!playback.advance_due(&asset, now));
        assert_eq!(playback.frame(), 1);
        assert!(!playback.is_playing());
        assert_eq!(playback.next_frame_at(), None);
        assert!(playback.is_finished(&asset));
    }

    #[test]
    fn finite_zero_repeats_plays_exactly_once() {
        let asset = animated(&[100, 100], LoopCount::Finite(0));
        let base = t0();
        let mut playback = Playback::new(&asset, base);
        assert!(playback.advance_due(&asset, base + Duration::from_millis(100)));
        assert!(!playback.advance_due(&asset, base + Duration::from_millis(200)));
        assert_eq!(playback.frame(), 1);
        assert!(!playback.is_playing());
        assert!(playback.is_finished(&asset));
    }

    #[test]
    fn pause_clears_deadline_and_resume_rearms_from_current_frame() {
        let asset = animated(&[100, 250], LoopCount::Infinite);
        let base = t0();
        let mut playback = Playback::new(&asset, base);
        assert!(playback.advance_due(&asset, base + Duration::from_millis(100)));
        playback.pause();
        assert!(!playback.is_playing());
        assert_eq!(playback.next_frame_at(), None);
        // While paused time passes but nothing advances.
        assert!(!playback.advance_due(&asset, base + Duration::from_millis(100_000)));
        assert_eq!(playback.frame(), 1);
        let resume_at = base + Duration::from_millis(100_000);
        playback.toggle(&asset, resume_at);
        assert!(playback.is_playing());
        assert_eq!(
            playback.next_frame_at(),
            Some(resume_at + Duration::from_millis(250))
        );
        assert!(!playback.advance_due(&asset, resume_at + Duration::from_millis(249)));
        assert!(playback.advance_due(&asset, resume_at + Duration::from_millis(250)));
        assert_eq!(playback.frame(), 0);
    }

    #[test]
    fn step_pauses_and_wraps_in_both_directions() {
        let asset = animated(&[100, 100, 100], LoopCount::Infinite);
        let base = t0();
        let mut playback = Playback::new(&asset, base);
        playback.step(&asset, 1);
        assert!(!playback.is_playing());
        assert_eq!(playback.frame(), 1);
        assert_eq!(playback.next_frame_at(), None);
        playback.step(&asset, -1);
        assert_eq!(playback.frame(), 0);
        playback.step(&asset, -1);
        assert_eq!(playback.frame(), 2);
        playback.step(&asset, 1);
        assert_eq!(playback.frame(), 0);
        // Stepping a static image is a no-op.
        let still = static_asset();
        playback.step(&still, 1);
        assert_eq!(playback.frame(), 0);
    }

    #[test]
    fn rearm_reschedules_from_the_current_frame_without_advancing() {
        let asset = animated(&[100, 250], LoopCount::Infinite);
        let base = t0();
        let mut playback = Playback::new(&asset, base);
        assert!(playback.advance_due(&asset, base + Duration::from_millis(100)));
        assert_eq!(playback.frame(), 1);

        // While hidden, the old deadline (base + 350ms) passes and no advance
        // happens; on re-show the clock restarts from the current frame.
        let rearm_at = base + Duration::from_millis(10_000);
        playback.rearm(&asset, rearm_at);
        assert_eq!(playback.frame(), 1);
        assert_eq!(
            playback.next_frame_at(),
            Some(rearm_at + Duration::from_millis(250))
        );
        assert!(!playback.advance_due(&asset, rearm_at + Duration::from_millis(249)));
        assert!(playback.advance_due(&asset, rearm_at + Duration::from_millis(250)));
        assert_eq!(playback.frame(), 0);

        // A paused animation stays paused; a static asset has no clock at all.
        playback.pause();
        playback.rearm(&asset, rearm_at);
        assert_eq!(playback.next_frame_at(), None);
        let still = static_asset();
        let mut idle = Playback::new(&still, base);
        idle.rearm(&still, rearm_at);
        assert_eq!(idle.next_frame_at(), None);
    }

    #[test]
    fn resuming_after_finish_restarts_from_frame_zero() {
        let asset = animated(&[100, 100], LoopCount::Finite(0));
        let base = t0();
        let mut playback = Playback::new(&asset, base);
        assert!(playback.advance_due(&asset, base + Duration::from_millis(100)));
        assert!(!playback.advance_due(&asset, base + Duration::from_millis(200)));
        assert!(playback.is_finished(&asset));
        let resume_at = base + Duration::from_millis(500);
        playback.resume(&asset, resume_at);
        assert!(playback.is_playing());
        assert_eq!(playback.frame(), 0);
        assert_eq!(
            playback.next_frame_at(),
            Some(resume_at + Duration::from_millis(100))
        );
        assert!(!playback.is_finished(&asset));
        // One more pass then stops again.
        assert!(playback.advance_due(&asset, resume_at + Duration::from_millis(100)));
        assert!(!playback.advance_due(&asset, resume_at + Duration::from_millis(200)));
        assert!(playback.is_finished(&asset));
    }

    #[test]
    fn reconcile_keeps_the_current_file_when_other_files_change() {
        let old = [
            PathBuf::from(r"C:\pics\img2.png"),
            PathBuf::from(r"C:\pics\img10.png"),
        ];
        let current = old[1].clone();
        // A file inserted before the current one shifts its index but keeps the image.
        let new = vec![
            PathBuf::from(r"C:\pics\img1.png"),
            PathBuf::from(r"C:\pics\img2.png"),
            PathBuf::from(r"C:\pics\img10.png"),
        ];
        assert_eq!(
            reconcile_directory(Some(&current), 1, &new),
            DirectoryReconcile::Keep(2)
        );
        // Removing a file before it shifts the index down.
        let new = vec![PathBuf::from(r"C:\pics\img10.png")];
        assert_eq!(
            reconcile_directory(Some(&current), 1, &new),
            DirectoryReconcile::Keep(0)
        );
    }

    #[test]
    fn reconcile_switches_to_the_clamped_index_when_the_current_file_is_gone() {
        let current = PathBuf::from(r"C:\pics\img5.png");
        let new = vec![
            PathBuf::from(r"C:\pics\img1.png"),
            PathBuf::from(r"C:\pics\img2.png"),
        ];
        assert_eq!(
            reconcile_directory(Some(&current), 4, &new),
            DirectoryReconcile::Switch(1)
        );
        assert_eq!(
            reconcile_directory(Some(&current), 0, &new),
            DirectoryReconcile::Switch(0)
        );
    }

    #[test]
    fn reconcile_reports_empty_directory() {
        assert_eq!(
            reconcile_directory(Some(Path::new(r"C:\pics\img1.png")), 3, &[]),
            DirectoryReconcile::Empty
        );
    }

    #[test]
    fn reconcile_without_current_file_starts_at_clamped_index() {
        let new = vec![PathBuf::from(r"C:\pics\img1.png")];
        assert_eq!(
            reconcile_directory(None, 5, &new),
            DirectoryReconcile::Switch(0)
        );
        assert_eq!(reconcile_directory(None, 0, &[]), DirectoryReconcile::Empty);
    }

    #[test]
    fn navigation_clamps_at_both_ends_and_handles_empty_lists() {
        assert_eq!(navigate_target(0, 0, 1), None);
        assert_eq!(navigate_target(0, 1, 1), Some(0));
        assert_eq!(navigate_target(0, 1, -1), Some(0));
        assert_eq!(navigate_target(0, 3, -1), Some(0));
        assert_eq!(navigate_target(1, 3, 1), Some(2));
        assert_eq!(navigate_target(2, 3, 1), Some(2));
        assert_eq!(navigate_target(2, 3, -1), Some(1));
        assert_eq!(navigate_target(1, 3, -5), Some(0));
        assert_eq!(navigate_target(1, 3, 5), Some(2));
    }

    #[test]
    fn frame_image_rejects_out_of_range_indices() {
        let still = static_asset();
        assert!(frame_image(&still, 0).is_some());
        assert!(frame_image(&still, 1).is_none());
        let animation = animated(&[100, 100], LoopCount::Infinite);
        assert!(frame_image(&animation, 0).is_some());
        assert!(frame_image(&animation, 1).is_some());
        assert!(frame_image(&animation, 2).is_none());
    }
}
