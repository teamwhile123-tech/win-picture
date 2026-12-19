//! Filesystem layer: directory scanning, natural sorting and directory watching.
//!
//! * [`natural_cmp`] - Windows Explorer's natural ordering (`StrCmpLogicalW`),
//!   with a portable fallback on other platforms.
//! * [`scan_directory`] / [`sort_paths`] / [`is_supported_image`] /
//!   [`paths_equal`] - shallow directory listing and path helpers.
//! * [`DirectoryWatcher`] - debounced `notify` watcher for one directory.
//!
//! The module is synchronous; callers run [`scan_directory`] on a background
//! worker and let [`DirectoryWatcher`] post a "refresh" message to their UI
//! event loop from its debounce thread.

pub mod natural;
pub mod scanner;
pub mod watcher;

#[cfg(test)]
mod test_support;

pub use natural::natural_cmp;
#[allow(unused_imports)] // part of the fs API surface; exercised by tests
pub use scanner::{
    SUPPORTED_EXTENSIONS, is_supported_image, paths_equal, scan_directory, sort_paths,
};
#[allow(unused_imports)] // part of the fs API surface; exercised by tests
pub use watcher::{DEBOUNCE, DirectoryWatcher, WatchError};
