//! Natural ("human") ordering for file names.
//!
//! On Windows this delegates to `StrCmpLogicalW`, the exact comparison Windows
//! Explorer uses, so directory listings match Explorer's order (including its
//! handling of digit runs, leading zeros, case, punctuation and full-width
//! characters). Other platforms get a best-effort fallback so the crate still
//! builds and the tests still run there.

use std::cmp::Ordering;
use std::ffi::OsStr;

/// Compares two file names (or paths) using natural ordering.
///
/// On Windows the result is exactly that of
/// [`StrCmpLogicalW`](https://learn.microsoft.com/windows/win32/api/shlwapi/nf-shlwapi-strcmplogicalw):
/// digit runs are compared by numeric value, case and full-width/half-width
/// variants are folded, and ties are broken the way Explorer breaks them.
///
/// On other platforms a best-effort natural-order fallback is used: digit runs
/// are compared numerically, more leading zeros sort first when the numeric
/// value is equal, ASCII letters are compared case-insensitively, and
/// everything else is compared by code point.
///
/// The Windows comparison is case-insensitive, so `Equal` does not imply that
/// the two names are byte-for-byte identical. Callers that need a deterministic
/// total order over distinct strings should add an explicit tie-break (see
/// [`crate::fs::sort_paths`]).
pub fn natural_cmp(a: &OsStr, b: &OsStr) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        cmp_wide(a.encode_wide(), b.encode_wide())
    }
    #[cfg(not(windows))]
    {
        cmp_str_fallback(&a.to_string_lossy(), &b.to_string_lossy())
    }
}

/// Convenience wrapper around [`natural_cmp`] for UTF-8 strings.
#[allow(dead_code)] // convenience API kept for callers/tests
pub fn natural_cmp_str(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    #[cfg(windows)]
    {
        cmp_wide(a.encode_utf16(), b.encode_utf16())
    }
    #[cfg(not(windows))]
    {
        cmp_str_fallback(a, b)
    }
}

/// Compares two UTF-16 strings with `StrCmpLogicalW`.
///
/// Both buffers are NUL-terminated because the Win32 function has no length
/// parameter. An interior NUL would truncate the comparison, but Windows paths
/// and file names cannot contain NUL characters.
#[cfg(windows)]
fn cmp_wide(a: impl Iterator<Item = u16>, b: impl Iterator<Item = u16>) -> Ordering {
    use windows::Win32::UI::Shell::StrCmpLogicalW;
    use windows::core::PCWSTR;

    let wide_a: Vec<u16> = a.chain(std::iter::once(0)).collect();
    let wide_b: Vec<u16> = b.chain(std::iter::once(0)).collect();
    // SAFETY: both buffers are NUL-terminated UTF-16 strings and outlive the call.
    let raw = unsafe { StrCmpLogicalW(PCWSTR(wide_a.as_ptr()), PCWSTR(wide_b.as_ptr())) };
    raw.cmp(&0)
}

/// Best-effort natural ordering used on non-Windows targets.
#[cfg(not(windows))]
fn cmp_str_fallback(a: &str, b: &str) -> Ordering {
    let mut a_chars = a.chars().peekable();
    let mut b_chars = b.chars().peekable();
    loop {
        let (ca, cb) = match (a_chars.peek().copied(), b_chars.peek().copied()) {
            (Some(ca), Some(cb)) => (ca, cb),
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        };
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let (zeros_a, digits_a) = take_digit_run(&mut a_chars);
            let (zeros_b, digits_b) = take_digit_run(&mut b_chars);
            let numeric = digits_a
                .len()
                .cmp(&digits_b.len())
                .then_with(|| digits_a.cmp(&digits_b));
            if numeric != Ordering::Equal {
                return numeric;
            }
            // Equal numeric value: the name with more leading zeros sorts first,
            // matching Explorer (`img01.jpg` before `img1.jpg`).
            let zeros = zeros_a.cmp(&zeros_b).reverse();
            if zeros != Ordering::Equal {
                return zeros;
            }
        } else {
            let folded_a = fold_case(ca);
            let folded_b = fold_case(cb);
            if folded_a != folded_b {
                return folded_a.cmp(&folded_b);
            }
            a_chars.next();
            b_chars.next();
        }
    }
}

/// Consumes one run of ASCII digits, returning `(leading_zeros, significant_digits)`.
#[cfg(not(windows))]
fn take_digit_run(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> (usize, String) {
    let mut zeros = 0;
    let mut significant = String::new();
    let mut seen_nonzero = false;
    while let Some(&c) = chars.peek() {
        if !c.is_ascii_digit() {
            break;
        }
        chars.next();
        if c == '0' && !seen_nonzero {
            zeros += 1;
        } else {
            seen_nonzero = true;
            significant.push(c);
        }
    }
    (zeros, significant)
}

#[cfg(not(windows))]
fn fold_case(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmp(a: &str, b: &str) -> Ordering {
        natural_cmp(OsStr::new(a), OsStr::new(b))
    }

    fn assert_less(a: &str, b: &str) {
        assert_eq!(cmp(a, b), Ordering::Less, "expected {a:?} < {b:?}");
        assert_eq!(cmp(b, a), Ordering::Greater, "expected {b:?} > {a:?}");
    }

    #[test]
    fn numeric_runs_are_compared_by_value() {
        assert_less("img2.jpg", "img10.jpg");
        assert_less("img1.jpg", "img2.jpg");
        assert_less("a1b2", "a1b10");
        assert_less("a2", "a10");
        assert_less("file9", "file10");
        assert_less("file2.txt", "file10.txt");
        assert_less("x2y10", "x10y2");
        assert_less("a1b2c3", "a1b2c10");
        assert_less("v1.2.3", "v1.10.0");
        assert_less("2file", "10file");
        assert_less("img2.jpg", "IMG10.jpg");
        assert_less("图2.jpg", "图10.jpg");
    }

    #[test]
    fn leading_zeros_are_tie_broken_like_explorer() {
        // Equal numeric value: more leading zeros sort first.
        assert_less("img01.jpg", "img1.jpg");
        assert_less("img001.jpg", "img01.jpg");
        assert_less("img02.jpg", "img2.jpg");
        assert_less("a01b", "a1b");
        assert_less("a1b02", "a1b2");
        assert_less("a01b02", "a1b2");
        assert_less("a00b", "a0b");
        assert_less("a010", "a10");
        assert_less("x01", "x1");
        // Zero runs still sort by their numeric value (both are zero).
        assert_less("img00", "img0");
        assert_less("img0", "img1");
    }

    #[test]
    fn case_is_ignored_like_explorer() {
        assert_eq!(cmp("a", "A"), Ordering::Equal);
        assert_eq!(cmp("apple", "Apple"), Ordering::Equal);
        assert_eq!(cmp("aB", "Ab"), Ordering::Equal);
        assert_eq!(cmp("a1b", "A1B"), Ordering::Equal);
        assert_eq!(cmp("abc", "ABC"), Ordering::Equal);
        assert_less("A1", "a2");
        assert_less("a", "Z");
        assert_less("img1", "IMG2");
        assert_less("apple", "Banana");
    }

    #[test]
    fn names_without_extension_and_dotted_names() {
        assert_less("file", "file1");
        assert_less("img2", "img2.gif");
        assert_less("img2.gif", "img2.jpg");
        assert_less("img2.jpg", "img2.png");
        assert_less("a", "a.txt");
        assert_less("a1.jpg", "a1.png");
        assert_less("file2", "file2a");
        assert_less("10", "10a");
    }

    #[test]
    fn spaces_are_compared_like_explorer() {
        assert_less("a 2", "a 10");
        assert_less("img 2", "img 10");
        assert_less("a 2", "a2");
        assert_less("photo", "photo 1");
    }

    /// Assertions that depend on quirks of `StrCmpLogicalW` itself (punctuation,
    /// full-width characters); the cross-platform fallback is only best-effort.
    #[cfg(windows)]
    #[test]
    fn matches_windows_api_quirks() {
        // Digits sort after punctuation, except for the hyphen, which Windows
        // orders after the digits that follow it.
        assert_less("a1", "a-1");
        assert_less("a_1", "a1");
        assert_less("a.1", "a1");
        assert_less("a 1", "a1");
        assert_less("a1", "ab");
        assert_less("1", "a");
        // Full-width digits/letters are folded against their half-width forms.
        assert_less("A2", "Ａ2");
        assert_less("Ａ2", "A10");
        // The raw API result is zero for case-only differences.
        assert_eq!(cmp("aBc", "Abc"), Ordering::Equal);
    }

    #[test]
    fn natural_cmp_str_agrees_with_natural_cmp() {
        for (a, b) in [
            ("img2.jpg", "img10.jpg"),
            ("img01.jpg", "img1.jpg"),
            ("a", "A"),
            ("a 2", "a 10"),
            ("图2.jpg", "图10.jpg"),
        ] {
            assert_eq!(
                natural_cmp_str(a, b),
                natural_cmp(OsStr::new(a), OsStr::new(b)),
                "mismatch for {a:?} vs {b:?}"
            );
        }
    }
}
