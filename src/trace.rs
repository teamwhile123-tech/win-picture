//! Lightweight opt-in diagnostics controlled by the `WINPIC_TRACE` environment
//! variable.
//!
//! * unset / empty: disabled (zero work, no I/O on the normal path);
//! * `1` or `stderr`: write timestamped lines to stderr (visible in debug builds);
//! * anything else: append to the file with that path (handy for release builds,
//!   which use the Windows GUI subsystem and have no console).

use std::io::Write;
use std::sync::OnceLock;

fn target() -> Option<&'static str> {
    static TARGET: OnceLock<Option<String>> = OnceLock::new();
    TARGET
        .get_or_init(|| {
            std::env::var("WINPIC_TRACE")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .as_deref()
}

/// True when tracing is enabled. Use it to skip building expensive messages.
pub fn enabled() -> bool {
    target().is_some()
}

/// Writes one diagnostic line if tracing is enabled.
pub fn log(message: impl AsRef<str>) {
    let Some(target) = target() else {
        return;
    };
    let message = message.as_ref();
    if target == "1" || target.eq_ignore_ascii_case("stderr") {
        eprintln!("[winpic-trace] {message}");
    } else if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(target)
    {
        let _ = writeln!(file, "[winpic-trace] {message}");
    }
}
