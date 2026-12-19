//! Directory scanning and path helpers.
//!
//! Scanning is deliberately shallow: only direct child files of the requested
//! directory are returned, filtered by [`SUPPORTED_EXTENSIONS`] and sorted with
//! Windows Explorer's natural order (see [`crate::fs::natural_cmp`]). The
//! extension filter is only a cheap candidate filter - the decoder still
//! sniffs file contents before trusting a file as an image.

use std::io;
use std::path::{Path, PathBuf};

use super::natural_cmp;

/// Lower-case file extensions considered as image candidates.
///
/// Matching is case-insensitive. This list only decides which directory
/// entries are worth decoding; the actual format is detected from content.
pub const SUPPORTED_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp", "svg"];

/// Returns `true` when `path` has one of [`SUPPORTED_EXTENSIONS`] (ASCII
/// case-insensitive).
pub fn is_supported_image(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    SUPPORTED_EXTENSIONS
        .iter()
        .any(|supported| ext.eq_ignore_ascii_case(supported))
}

/// Compares two paths for "same file" purposes.
///
/// On Windows the comparison is case-insensitive and ignores `/` versus `\`
/// separators and redundant trailing separators. On other platforms paths are
/// compared exactly. The comparison is lexical: it does not resolve `.`/`..`,
/// symlinks or short (8.3) names.
pub fn paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

        let wide_a = normalize_wide(a);
        let wide_b = normalize_wide(b);
        // An empty slice is passed with length 0, which CompareStringOrdinal
        // interprets as a NUL-terminated string; handle empty paths up front.
        if wide_a.is_empty() || wide_b.is_empty() {
            return wide_a == wide_b;
        }
        // SAFETY: both slices are non-empty valid UTF-16 buffers; with explicit
        // lengths CompareStringOrdinal does not read past the slice.
        let result = unsafe { CompareStringOrdinal(&wide_a, &wide_b, true) };
        result == CSTR_EQUAL
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Normalizes a Windows path into UTF-16 with `\` separators and no redundant
/// trailing separator, so `/` and `\` forms compare equal.
#[cfg(windows)]
fn normalize_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    for unit in &mut wide {
        if *unit == u16::from(b'/') {
            *unit = u16::from(b'\\');
        }
    }
    while wide.len() > 1 && wide[wide.len() - 1] == u16::from(b'\\') {
        // Keep drive roots like `C:\` intact; every other trailing separator
        // is redundant for comparison purposes.
        let is_drive_root = wide.len() == 3 && wide[1] == u16::from(b':');
        if is_drive_root {
            break;
        }
        wide.pop();
    }
    wide
}

/// Sorts paths by file name using natural ordering.
///
/// Entries with the same file name (possible when sorting paths from different
/// directories) are ordered by their full path, also naturally. Names that the
/// natural comparison considers equal - on Windows that includes names that
/// differ only in case - are finally ordered bytewise so the result is a
/// deterministic total order regardless of the input order.
pub fn sort_paths(paths: &mut [PathBuf]) {
    paths.sort_by(|a, b| {
        let name_a = a.file_name().unwrap_or_else(|| a.as_os_str());
        let name_b = b.file_name().unwrap_or_else(|| b.as_os_str());
        natural_cmp(name_a, name_b)
            .then_with(|| natural_cmp(a.as_os_str(), b.as_os_str()))
            .then_with(|| a.as_os_str().cmp(b.as_os_str()))
    });
}

/// Scans the direct child files of `dir` (never recurses).
///
/// Returns supported image candidates sorted with [`sort_paths`]. Sub-directories
/// are skipped even when their names end in a supported extension. Failing to
/// open or read the directory itself is returned as an error; a single entry
/// whose metadata cannot be read is skipped so one bad entry cannot hide the
/// rest of the folder.
pub fn scan_directory(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(dir)?;
    let mut files = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            // A single unreadable entry is skipped, like a metadata failure.
            continue;
        };
        let path = entry.path();
        if !is_supported_image(&path) {
            continue;
        }
        // Follow symlinks (like Explorer does); a directory or a dangling link
        // is not an image file. A metadata failure skips only this entry.
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => files.push(path),
            Ok(_) | Err(_) => {}
        }
    }
    sort_paths(&mut files);
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::test_support::TempDir;

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"not really an image").expect("write temp file");
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn supported_extension_filter_is_case_insensitive() {
        assert_eq!(
            SUPPORTED_EXTENSIONS,
            &["jpg", "jpeg", "png", "webp", "gif", "bmp", "svg"]
        );
        for good in [
            "a.jpg", "a.JPG", "a.JpEg", "a.jpeg", "a.PNG", "a.WebP", "a.GIF", "a.bmp", "a.BMP",
            "a.svg", "a.SVG", "a.Svg",
        ] {
            assert!(is_supported_image(Path::new(good)), "{good} should match");
        }
        for bad in [
            "a.txt",
            "a.pngx",
            "a.png.bak",
            "a.tiff",
            "a.avif",
            "a.svgz",
            "a.ico",
            "jpg",
            "a.",
            "",
        ] {
            assert!(
                !is_supported_image(Path::new(bad)),
                "{bad} should not match"
            );
        }
    }

    #[test]
    fn paths_equal_is_case_insensitive_on_windows() {
        let a = Path::new("C:\\Pictures\\Photo.JPG");
        let b = Path::new("c:\\pictures\\photo.jpg");
        assert!(paths_equal(a, b));
        assert!(!paths_equal(a, Path::new("C:\\Pictures\\other.jpg")));
        // Separator style and redundant trailing separators are ignored.
        assert!(paths_equal(
            Path::new("C:\\Pictures\\sub\\a.jpg"),
            Path::new("C:/Pictures/sub/a.jpg")
        ));
        assert!(paths_equal(
            Path::new("C:\\Pictures\\sub\\"),
            Path::new("C:\\Pictures\\sub")
        ));
        assert!(paths_equal(Path::new("C:\\"), Path::new("c:/")));
        // A file is not equal to a longer name sharing its prefix.
        assert!(!paths_equal(
            Path::new("C:\\a.jpg"),
            Path::new("C:\\a.jpg2")
        ));
        // Relative paths still compare case-insensitively.
        assert!(paths_equal(Path::new("dir\\A.png"), Path::new("DIR/a.PNG")));
        // Empty paths never reach CompareStringOrdinal with length 0.
        assert!(paths_equal(Path::new(""), Path::new("")));
        assert!(!paths_equal(Path::new(""), Path::new("a.jpg")));
    }

    #[test]
    fn sort_paths_orders_naturally_and_deterministically() {
        let mut paths: Vec<PathBuf> = [
            "img10.jpg",
            "img2.jpg",
            "IMG1.jpg",
            "img02.jpg",
            "a1b10.png",
            "a1b2.png",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        sort_paths(&mut paths);
        assert_eq!(
            names(&paths),
            [
                "a1b2.png",
                "a1b10.png",
                "IMG1.jpg",
                "img02.jpg",
                "img2.jpg",
                "img10.jpg"
            ]
        );
    }

    #[test]
    fn sort_paths_uses_full_path_as_tie_breaker() {
        let mut paths: Vec<PathBuf> = ["z\\same.jpg", "a\\same.jpg", "b\\same.jpg"]
            .iter()
            .map(PathBuf::from)
            .collect();
        sort_paths(&mut paths);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("a\\same.jpg"),
                PathBuf::from("b\\same.jpg"),
                PathBuf::from("z\\same.jpg"),
            ]
        );
    }

    #[test]
    fn sort_paths_is_total_even_for_case_only_differences() {
        // Natural comparison is case-insensitive on Windows, so these compare
        // equal; the bytewise final tie-break keeps the order deterministic.
        let forward = [PathBuf::from("A.jpg"), PathBuf::from("a.jpg")];
        let mut reversed = [PathBuf::from("a.jpg"), PathBuf::from("A.jpg")];
        let mut forward = forward.to_vec();
        sort_paths(&mut forward);
        sort_paths(&mut reversed);
        assert_eq!(forward, reversed);
        assert_eq!(
            forward,
            vec![PathBuf::from("A.jpg"), PathBuf::from("a.jpg")]
        );
    }

    #[test]
    fn scan_directory_filters_sorts_and_does_not_recurse() {
        let dir = TempDir::new("scan");
        let root = dir.path();
        for name in [
            "img10.jpg",
            "img2.jpg",
            "IMG1.JPG",
            "photo.JPEG",
            "anim.gif",
            "pic.webp",
            "scan.bmp",
            "upper.PNG",
            "notes.txt",
            "archive.zip",
            "fake.jpg.bak",
            "noext",
        ] {
            touch(root, name);
        }
        // Directories with image-like names must not be listed as images.
        std::fs::create_dir(root.join("folder.jpg")).expect("create dir");
        std::fs::create_dir(root.join("sub")).expect("create dir");
        // A file inside a nested directory must not be found (non-recursive).
        touch(&root.join("sub"), "nested.png");

        let scanned = scan_directory(root).expect("scan directory");
        // Every supported file is present, unsupported entries and directories are not.
        assert_eq!(
            names(&scanned),
            [
                "anim.gif",
                "IMG1.JPG",
                "img2.jpg",
                "img10.jpg",
                "photo.JPEG",
                "pic.webp",
                "scan.bmp",
                "upper.PNG",
            ]
        );
        assert!(
            !scanned
                .iter()
                .any(|p| p.file_name().unwrap() == "folder.jpg")
        );
        assert!(
            !scanned
                .iter()
                .any(|p| p.file_name().unwrap() == "nested.png")
        );
        assert!(!scanned.iter().any(|p| p.file_name().unwrap() == "sub"));
    }

    #[test]
    fn scan_directory_empty_and_missing() {
        let dir = TempDir::new("empty");
        assert!(
            scan_directory(dir.path())
                .expect("scan empty dir")
                .is_empty()
        );

        let missing = dir.path().join("does-not-exist");
        let err = scan_directory(&missing).expect_err("missing dir must be an error");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn scan_directory_returns_paths_that_match_paths_equal() {
        let dir = TempDir::new("match");
        touch(dir.path(), "Photo.JPG");
        let scanned = scan_directory(dir.path()).expect("scan");
        assert_eq!(scanned.len(), 1);
        // A case-variant spelling of the same path must match the scanned entry.
        let current = PathBuf::from(format!("{}/photo.jpg", dir.path().display()));
        assert!(paths_equal(&current, &scanned[0]));
    }
}
