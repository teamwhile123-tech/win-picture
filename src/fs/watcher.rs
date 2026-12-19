//! Debounced directory watching built on `notify`.
//!
//! [`DirectoryWatcher`] watches one directory (non-recursively) and invokes a
//! callback once a burst of filesystem changes has been quiet for [`DEBOUNCE`].
//! The callback runs on a dedicated debounce thread; the watcher must be dropped
//! on the owning thread to stop and join that thread.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::event::{EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::fs::is_supported_image;

/// Quiet period after the last filesystem event before `on_change` is invoked.
pub const DEBOUNCE: Duration = Duration::from_millis(150);

/// Everything that can go wrong while creating a [`DirectoryWatcher`].
#[derive(Debug)]
pub enum WatchError {
    /// `notify` failed to create the watcher or to watch the directory.
    Notify(notify::Error),
    /// The debounce thread could not be spawned.
    Spawn(io::Error),
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Notify(err) => write!(f, "failed to watch directory: {err}"),
            Self::Spawn(err) => write!(f, "failed to start directory watcher thread: {err}"),
        }
    }
}

impl Error for WatchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Notify(err) => Some(err),
            Self::Spawn(err) => Some(err),
        }
    }
}

impl From<notify::Error> for WatchError {
    fn from(err: notify::Error) -> Self {
        Self::Notify(err)
    }
}

impl From<io::Error> for WatchError {
    fn from(err: io::Error) -> Self {
        Self::Spawn(err)
    }
}

/// Message sent to the debounce thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Msg {
    /// Something in the watched directory changed and the listing should be
    /// refreshed once the burst settles.
    Changed,
    /// The watcher is being dropped: exit without invoking the callback.
    Stop,
}

/// A debounced, non-recursive watcher for a single directory.
///
/// Filesystem events are delivered by `notify` to a private channel and merged
/// by a debounce thread: after the first event the callback is scheduled
/// [`DEBOUNCE`] later, every further event pushes the deadline out, and the
/// callback runs exactly once when the directory has been quiet for a full
/// [`DEBOUNCE`]. Notify errors and rescan requests are treated like changes so
/// a broken event stream still refreshes the listing.
///
/// The callback runs on the watcher's own thread, so it must be quick and
/// non-blocking (for example, post a message to the UI event loop). Dropping
/// the watcher stops the thread and waits for it, so a callback that is already
/// running finishes before [`Drop`] returns, and a pending (not yet fired)
/// callback is discarded.
pub struct DirectoryWatcher {
    tx: Sender<Msg>,
    watcher: Option<RecommendedWatcher>,
    thread: Option<JoinHandle<()>>,
}

impl DirectoryWatcher {
    /// Starts watching `dir` (non-recursively) and calls `on_change` once per
    /// debounced burst of changes.
    ///
    /// Returns an error if `notify` cannot create a watcher or cannot watch
    /// `dir` (for example because the directory does not exist), or if the
    /// debounce thread cannot be spawned. In that case nothing is left running.
    pub fn new(dir: &Path, on_change: impl Fn() + Send + 'static) -> Result<Self, WatchError> {
        let (tx, rx) = mpsc::channel::<Msg>();

        let handler_tx = tx.clone();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            if should_refresh(&result) {
                // A send error means the debounce thread is gone (the watcher is
                // shutting down), so there is nobody left to notify.
                let _ = handler_tx.send(Msg::Changed);
            }
        })?;
        // `watch` reports failure synchronously (missing path, access denied, ...).
        watcher.watch(dir, RecursiveMode::NonRecursive)?;

        let thread = thread::Builder::new()
            .name("winpic-fs-watcher".to_owned())
            .spawn(move || debounce_loop(&rx, on_change))
            .map_err(WatchError::Spawn)?;

        Ok(Self {
            tx,
            watcher: Some(watcher),
            thread: Some(thread),
        })
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        // Tell the debounce thread to exit without firing a pending callback.
        let _ = self.tx.send(Msg::Stop);
        // Drop the notify watcher first so its backend stops feeding the channel
        // while we wait for the debounce thread to finish.
        drop(self.watcher.take());
        if let Some(handle) = self.thread.take() {
            // Dropping the watcher from inside its own callback would otherwise
            // join the current thread and deadlock; the queued Stop message makes
            // the thread exit as soon as the callback returns, so detaching is safe.
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

/// Whether a `notify` result should schedule a refresh.
///
/// The watcher only ever lists direct child *image* files, so events that
/// cannot change that list are dropped:
///
/// * Errors, rescan requests (`Flag::Rescan`) and renames always refresh: a
///   rename may turn any name into an image name (or the reverse), and a rescan
///   means events were missed.
/// * Access events (opening/closing/reading a file) do not change the directory
///   listing and are ignored, which keeps our own image reads from triggering
///   rescans.
/// * Create/Remove/Modify(Data|Metadata|Any) refresh only when the event names
///   at least one supported image path. Events without paths, or with a path
///   whose extension cannot be inspected, are kept conservatively.
/// * Everything else (unknown kinds, `ModifyKind::Name` is handled above) is
///   kept conservatively so no listing change can be missed.
fn should_refresh(result: &notify::Result<Event>) -> bool {
    let Ok(event) = result else {
        return true;
    };
    if event.need_rescan() {
        return true;
    }
    match event.kind {
        EventKind::Access(_) => false,
        EventKind::Modify(ModifyKind::Name(_)) => true,
        EventKind::Create(_)
        | EventKind::Remove(_)
        | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Any) => {
            event.paths.is_empty() || !event.paths.iter().all(|path| is_ignorable_path(path))
        }
        _ => true,
    }
}

/// Whether an event path definitely cannot be (or become) an image listing
/// entry for a shallow, file-only scan.
///
/// A directory or extensionless file has no extension and can never be listed,
/// so it is ignorable. A readable non-image extension is equally ignorable. An
/// extension that is not valid UTF-8 cannot be classified by
/// [`is_supported_image`], so the path is kept (returns `false`) to stay
/// conservative.
fn is_ignorable_path(path: &Path) -> bool {
    !is_supported_image(path) && path.extension().is_none_or(|ext| ext.to_str().is_some())
}

/// Merges a burst of change messages into a single `on_change` call.
///
/// Runs until a [`Msg::Stop`] arrives or every sender is dropped. The callback
/// is invoked only after [`DEBOUNCE`] of silence; a pending callback is
/// discarded when the loop is stopped.
fn debounce_loop(rx: &Receiver<Msg>, on_change: impl Fn()) {
    let mut pending = false;
    let mut deadline = Instant::now();
    loop {
        if pending {
            let wait = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(Msg::Changed) => deadline = Instant::now() + DEBOUNCE,
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    pending = false;
                    on_change();
                }
            }
        } else {
            match rx.recv() {
                Ok(Msg::Changed) => {
                    pending = true;
                    deadline = Instant::now() + DEBOUNCE;
                }
                Ok(Msg::Stop) | Err(_) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind,
        RenameMode,
    };

    use super::*;
    use crate::fs::test_support::TempDir;

    fn wait_for_signal(rx: &Receiver<()>, timeout: Duration) -> bool {
        rx.recv_timeout(timeout).is_ok()
    }

    fn drain(rx: &Receiver<()>, quiet: Duration) -> usize {
        let mut extra = 0;
        while rx.recv_timeout(quiet).is_ok() {
            extra += 1;
        }
        extra
    }

    #[test]
    fn debounce_constant_is_150ms() {
        assert_eq!(DEBOUNCE, Duration::from_millis(150));
    }

    #[cfg(windows)]
    #[test]
    fn directory_watcher_is_send() {
        // The app stores the watcher in its state, which must stay Send.
        fn assert_send<T: Send>() {}
        assert_send::<DirectoryWatcher>();
    }

    #[test]
    fn should_refresh_treats_errors_and_mutations_as_changes() {
        let error: notify::Result<Event> = Err(notify::Error::generic("stream broke"));
        assert!(should_refresh(&error));

        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Remove(notify::event::RemoveKind::File),
            EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::From)),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Any,
            EventKind::Other,
        ] {
            let event: notify::Result<Event> = Ok(Event::new(kind));
            assert!(should_refresh(&event), "{kind:?} should refresh");
        }

        // Rescan requests mean events may have been missed and must refresh.
        let rescan: notify::Result<Event> = Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan));
        assert!(should_refresh(&rescan));

        // Pure access events do not change the directory listing.
        for kind in [
            EventKind::Access(AccessKind::Open(AccessMode::Read)),
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Any),
        ] {
            let event: notify::Result<Event> = Ok(Event::new(kind));
            assert!(!should_refresh(&event), "{kind:?} should be ignored");
        }
    }

    /// Builds a successful event of `kind` carrying `paths`.
    fn event_with(kind: EventKind, paths: &[&str]) -> notify::Result<Event> {
        let event = paths.iter().fold(Event::new(kind), |event, path| {
            event.add_path(Path::new(path).to_path_buf())
        });
        Ok(event)
    }

    #[test]
    fn should_refresh_ignores_non_image_create_modify_and_remove() {
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Create(CreateKind::Any),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(RemoveKind::File),
            EventKind::Remove(RemoveKind::Any),
        ] {
            for path in [
                "notes.txt",
                "archive.zip",
                "README",
                "folder/subdir",
                "folder.txt/child",
                ".hidden",
            ] {
                let event = event_with(kind, &[path]);
                assert!(
                    !should_refresh(&event),
                    "{kind:?} for {path} should be ignored"
                );
            }
            // Every path in the event must be non-image for the event to be ignored.
            let mixed = event_with(kind, &["notes.txt", "photo.png"]);
            assert!(
                should_refresh(&mixed),
                "{kind:?} with an image path should refresh"
            );
        }
    }

    #[test]
    fn should_refresh_keeps_image_create_modify_and_remove() {
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(RemoveKind::File),
        ] {
            for path in [
                "photo.jpg",
                "photo.JPEG",
                "photo.png",
                "photo.WebP",
                "photo.gif",
                "photo.bmp",
                "dir/photo.png",
            ] {
                let event = event_with(kind, &[path]);
                assert!(should_refresh(&event), "{kind:?} for {path} should refresh");
            }
        }
    }

    #[test]
    fn should_refresh_keeps_renames_even_for_non_image_paths() {
        for mode in [
            RenameMode::From,
            RenameMode::To,
            RenameMode::Both,
            RenameMode::Any,
        ] {
            let kind = EventKind::Modify(ModifyKind::Name(mode));
            for paths in [
                &["notes.txt"][..],
                &["notes.txt", "notes.md"][..],
                &["notes.txt", "photo.png"][..],
                &["photo.png"][..],
                &[][..],
            ] {
                let event = event_with(kind, paths);
                assert!(
                    should_refresh(&event),
                    "{kind:?} with {paths:?} should refresh"
                );
            }
        }
    }

    #[test]
    fn should_refresh_keeps_rescans_errors_and_pathless_events() {
        // A rescan flag always wins, even on an otherwise ignorable event.
        let rescan = Ok(Event::new(EventKind::Create(CreateKind::File))
            .add_path(Path::new("notes.txt").to_path_buf())
            .set_flag(Flag::Rescan));
        assert!(should_refresh(&rescan));
        let rescan_access =
            Ok(Event::new(EventKind::Access(AccessKind::Any)).set_flag(Flag::Rescan));
        assert!(should_refresh(&rescan_access));

        // Errors are always refreshed.
        let error: notify::Result<Event> = Err(notify::Error::generic("stream broke"));
        assert!(should_refresh(&error));

        // Without paths the event cannot be classified, so it is kept.
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(RemoveKind::File),
        ] {
            let event: notify::Result<Event> = Ok(Event::new(kind));
            assert!(should_refresh(&event), "pathless {kind:?} should refresh");
        }
    }

    #[test]
    fn should_refresh_ignores_access_events_even_for_image_paths() {
        for kind in [
            EventKind::Access(AccessKind::Open(AccessMode::Read)),
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Any),
        ] {
            for paths in [&[][..], &["photo.png"][..], &["notes.txt"][..]] {
                let event = event_with(kind, paths);
                assert!(
                    !should_refresh(&event),
                    "{kind:?} with {paths:?} should be ignored"
                );
            }
        }
    }

    #[test]
    fn debounce_merges_a_burst_into_one_callback() {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (fired_tx, fired_rx) = mpsc::channel::<()>();
        let calls = Arc::new(AtomicUsize::new(0));
        let thread_calls = Arc::clone(&calls);
        let handle = thread::spawn(move || {
            debounce_loop(&rx, move || {
                thread_calls.fetch_add(1, Ordering::SeqCst);
                let _ = fired_tx.send(());
            });
        });

        // A burst shorter than DEBOUNCE: every message resets the deadline.
        for _ in 0..5 {
            tx.send(Msg::Changed).expect("send change");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            wait_for_signal(&fired_rx, Duration::from_secs(3)),
            "callback should fire after the burst"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "burst must be merged");
        // No further callback while the directory stays quiet.
        assert_eq!(drain(&fired_rx, DEBOUNCE * 3), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tx.send(Msg::Stop).expect("send stop");
        handle.join().expect("debounce thread exits");
    }

    #[test]
    fn debounce_fires_again_for_a_later_burst() {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (fired_tx, fired_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            debounce_loop(&rx, move || {
                let _ = fired_tx.send(());
            });
        });

        tx.send(Msg::Changed).expect("send first change");
        assert!(wait_for_signal(&fired_rx, Duration::from_secs(3)));
        tx.send(Msg::Changed).expect("send second change");
        assert!(wait_for_signal(&fired_rx, Duration::from_secs(3)));
        assert_eq!(drain(&fired_rx, DEBOUNCE * 2), 0);

        tx.send(Msg::Stop).expect("send stop");
        handle.join().expect("debounce thread exits");
    }

    #[test]
    fn stop_discards_a_pending_callback_and_exits() {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (fired_tx, fired_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            debounce_loop(&rx, move || {
                let _ = fired_tx.send(());
            });
            let _ = done_tx.send(());
        });

        tx.send(Msg::Changed).expect("send change");
        tx.send(Msg::Stop).expect("send stop");
        assert!(
            wait_for_signal(&done_rx, Duration::from_secs(3)),
            "debounce thread should exit promptly on stop"
        );
        handle.join().expect("join debounce thread");
        assert!(
            fired_rx.recv_timeout(DEBOUNCE * 2).is_err(),
            "a pending callback must not fire after stop"
        );
    }

    #[test]
    fn new_reports_missing_directory() {
        let dir = TempDir::new("watch-missing");
        let missing = dir.path().join("no-such-dir");
        let err = DirectoryWatcher::new(&missing, || {})
            .err()
            .expect("watching a missing directory must fail");
        assert!(
            matches!(err, WatchError::Notify(_)),
            "expected a notify error, got {err:?}"
        );
        assert!(err.to_string().contains("failed to watch directory"));
        assert!(err.source().is_some());
    }

    #[test]
    fn watch_error_display_and_source() {
        let notify_err = WatchError::Notify(notify::Error::generic("boom"));
        assert!(notify_err.to_string().contains("boom"));
        assert!(notify_err.source().is_some());

        let spawn_err = WatchError::Spawn(io::Error::other("no threads"));
        assert!(spawn_err.to_string().contains("no threads"));
        assert!(spawn_err.source().is_some());

        let from_notify: WatchError = notify::Error::generic("x").into();
        assert!(matches!(from_notify, WatchError::Notify(_)));
        let from_io: WatchError = io::Error::other("y").into();
        assert!(matches!(from_io, WatchError::Spawn(_)));
    }

    /// Gives the notify backend a moment to arm before mutating the directory.
    fn settle() {
        thread::sleep(Duration::from_millis(50));
    }

    #[test]
    fn creating_a_file_triggers_the_callback() {
        let dir = TempDir::new("watch-create");
        let (tx, rx) = mpsc::channel::<()>();
        let _watcher = DirectoryWatcher::new(dir.path(), move || {
            let _ = tx.send(());
        })
        .expect("start watcher");
        settle();

        std::fs::write(dir.path().join("new.png"), b"data").expect("write file");
        assert!(
            wait_for_signal(&rx, Duration::from_secs(3)),
            "creating a file must trigger on_change"
        );
    }

    #[test]
    fn deleting_a_file_triggers_the_callback() {
        let dir = TempDir::new("watch-delete");
        let file = dir.path().join("gone.jpg");
        std::fs::write(&file, b"data").expect("write file");

        let (tx, rx) = mpsc::channel::<()>();
        let _watcher = DirectoryWatcher::new(dir.path(), move || {
            let _ = tx.send(());
        })
        .expect("start watcher");
        settle();

        std::fs::remove_file(&file).expect("remove file");
        assert!(
            wait_for_signal(&rx, Duration::from_secs(3)),
            "deleting a file must trigger on_change"
        );
    }

    #[test]
    fn renaming_a_file_triggers_the_callback() {
        let dir = TempDir::new("watch-rename");
        let before = dir.path().join("before.png");
        let after = dir.path().join("after.png");
        std::fs::write(&before, b"data").expect("write file");

        let (tx, rx) = mpsc::channel::<()>();
        let _watcher = DirectoryWatcher::new(dir.path(), move || {
            let _ = tx.send(());
        })
        .expect("start watcher");
        settle();

        std::fs::rename(&before, &after).expect("rename file");
        assert!(
            wait_for_signal(&rx, Duration::from_secs(3)),
            "renaming a file must trigger on_change"
        );
    }

    #[test]
    fn rapid_changes_are_coalesced() {
        let dir = TempDir::new("watch-burst");
        let (tx, rx) = mpsc::channel::<()>();
        let _watcher = DirectoryWatcher::new(dir.path(), move || {
            let _ = tx.send(());
        })
        .expect("start watcher");
        settle();

        // Several distinct files written well inside one DEBOUNCE window.
        let burst = 6;
        for i in 0..burst {
            std::fs::write(dir.path().join(format!("burst-{i}.png")), b"x").expect("write");
            thread::sleep(Duration::from_millis(15));
        }

        assert!(
            wait_for_signal(&rx, Duration::from_secs(3)),
            "the burst must trigger at least one callback"
        );
        // Give any stragglers time to fire, then count callbacks for this burst.
        // On an idle machine the six writes coalesce into exactly one callback;
        // allow a second one in case the OS delivers events with a >DEBOUNCE gap,
        // but far fewer than one callback per write.
        let total = 1 + drain(&rx, DEBOUNCE * 3);
        assert!(
            (1..=2).contains(&total) && total < burst,
            "a single burst should be coalesced (got {total} callbacks for {burst} writes)"
        );
    }

    #[test]
    fn drop_stops_the_thread_and_no_callback_fires_afterwards() {
        let dir = TempDir::new("watch-drop");
        let (tx, rx) = mpsc::channel::<()>();
        let watcher = DirectoryWatcher::new(dir.path(), move || {
            let _ = tx.send(());
        })
        .expect("start watcher");
        settle();

        // Queue a change and drop immediately: the pending debounce is discarded.
        std::fs::write(dir.path().join("pending.png"), b"x").expect("write");
        drop(watcher);
        assert!(
            rx.recv_timeout(DEBOUNCE * 3).is_err(),
            "no callback may run after drop returns"
        );

        // The directory is no longer watched, so later changes stay silent.
        std::fs::write(dir.path().join("after-drop.png"), b"x").expect("write");
        thread::sleep(DEBOUNCE * 3);
        assert!(
            rx.recv_timeout(Duration::from_millis(1)).is_err(),
            "dropped watcher must not emit callbacks"
        );
    }

    #[test]
    fn drop_is_idempotent_with_repeated_construction() {
        // Creating and dropping watchers in a loop must not leak threads or handles.
        let dir = TempDir::new("watch-loop");
        for _ in 0..10 {
            let watcher = DirectoryWatcher::new(dir.path(), || {}).expect("start watcher");
            drop(watcher);
        }
    }
}
