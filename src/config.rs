//! Persistent user configuration for WinPic.
//!
//! Settings live in `%APPDATA%\WinPic\config.toml` and control the UI
//! language, the colour theme, single-instance mode and mouse-wheel behaviour.
//! The file is read with a small dependency-free parser for the TOML subset
//! WinPic writes: `key = "value"` and `key = true|false` assignments, `#`
//! comments, blank lines and an optional `[general]` section.
//!
//! Parsing is deliberately lenient. An unknown key, an unknown section, a
//! malformed line or an invalid value is reported as a warning and leaves
//! only the affected setting at its default (or at an earlier valid value),
//! so one typo never discards the rest of the configuration.
//! [`Config::parse_strict`] exposes the same parser with fail-fast semantics.
//!
//! Values that can follow the system use the precedence
//! environment variable > config file > Windows system setting.

// `main.rs` loads the configuration at startup. The remaining helpers (strict
// parsing, explicit-path load/save and environment-injected resolution) are
// public for the app, the settings UI and tests, so unused-code warnings are
// silenced for the whole module in the binary target.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::i18n::Lang;
use crate::platform::window_ext;
use crate::trace;

/// Environment variable that overrides the configured UI language.
pub const LANG_ENV: &str = "WINPIC_LANG";
/// Environment variable that overrides the configured colour theme.
pub const THEME_ENV: &str = "WINPIC_THEME";

/// Directory name below `%APPDATA%` that holds the WinPic configuration.
const APP_DIR: &str = "WinPic";
/// Configuration file name inside the WinPic app-data directory.
const CONFIG_FILE: &str = "config.toml";

/// Configured UI language preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LanguagePref {
    /// Follow the Windows UI language.
    #[default]
    Auto,
    /// Force Simplified Chinese.
    ZhCn,
    /// Force English.
    EnUs,
}

impl LanguagePref {
    /// TOML token written to the configuration file.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ZhCn => "zh",
            Self::EnUs => "en",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "zh" => Some(Self::ZhCn),
            "en" => Some(Self::EnUs),
            _ => None,
        }
    }
}

/// Configured colour theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePref {
    /// Follow the Windows app theme.
    #[default]
    Auto,
    /// Force the dark palette.
    Dark,
    /// Force the light palette.
    Light,
}

impl ThemePref {
    /// TOML token written to the configuration file.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

/// What the mouse wheel does over the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WheelMode {
    /// Zoom around the cursor.
    #[default]
    Zoom,
    /// Switch to the previous / next image.
    Navigate,
}

impl WheelMode {
    /// TOML token written to the configuration file.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zoom => "zoom",
            Self::Navigate => "navigate",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "zoom" => Some(Self::Zoom),
            "navigate" => Some(Self::Navigate),
            _ => None,
        }
    }
}

/// User configuration loaded from `%APPDATA%\WinPic\config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// UI language preference; defaults to [`LanguagePref::Auto`].
    pub language: LanguagePref,
    /// Colour theme preference; defaults to [`ThemePref::Auto`].
    pub theme: ThemePref,
    /// When `false` (the default) every launch opens an independent window;
    /// when `true` a second launch forwards its path to the running window.
    pub single_instance: bool,
    /// Mouse-wheel behaviour; defaults to [`WheelMode::Zoom`].
    pub wheel: WheelMode,
    /// M5b: convert images carrying a non-sRGB ICC profile to sRGB before
    /// display (default `true`). Images without a profile, and sRGB profiles,
    /// are left byte-identical. Set to `false` to show the raw pixel values.
    pub color_management: bool,
    /// Optional override of the decoded-asset cache capacity, in MiB
    /// (`cache_limit_mb`). `None` uses the physical-memory derived default
    /// (see [`crate::memory::cache_capacity_bytes`], capped at 1.5 GiB).
    pub cache_limit_mb: Option<u64>,
    /// Optional override of the prefetch radius around the current image
    /// (`prefetch_radius`); `0` disables neighbour prefetching. `None` uses
    /// [`crate::session::PREFETCH_RADIUS`]. Large images always narrow the
    /// effective window (see `session::prefetch_extent`).
    pub prefetch_radius: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: LanguagePref::Auto,
            theme: ThemePref::Auto,
            single_instance: false,
            wheel: WheelMode::Zoom,
            // M5b: colour management is on by default.
            color_management: true,
            cache_limit_mb: None,
            prefetch_radius: None,
        }
    }
}

/// Problem found while strictly parsing a configuration document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    /// 1-based line number of the offending entry.
    pub line: usize,
    /// Human-readable description of the problem.
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { line, message } = self;
        write!(formatter, "line {line}: {message}")
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Parses a configuration document, applying every valid entry and
    /// collecting warnings for anything that had to be ignored.
    ///
    /// This function never fails. Unknown keys and sections, malformed lines,
    /// duplicate keys and invalid values each produce one warning (prefixed
    /// with the 1-based line number) and leave only the affected setting at
    /// its default or at an earlier valid value. The returned warnings are
    /// intended for [`crate::trace::log`].
    pub fn parse(input: &str) -> (Config, Vec<String>) {
        let (config, issues) = parse_document(input);
        (config, issues.iter().map(Issue::warning).collect())
    }

    /// Strict variant of [`Config::parse`]: fails on the first warning.
    ///
    /// Unknown keys and sections are errors here as well, which makes this a
    /// convenient validation helper for hand-edited files and tests.
    pub fn parse_strict(input: &str) -> Result<Config, ConfigError> {
        let (config, issues) = parse_document(input);
        match issues.into_iter().next() {
            Some(issue) => Err(ConfigError {
                line: issue.line,
                message: issue.message,
            }),
            None => Ok(config),
        }
    }

    /// Resolves the effective UI language.
    ///
    /// Precedence: `WINPIC_LANG` (`zh*` / `en*`, case-insensitive, same rules
    /// as [`Lang::detect`]) > configured language > system UI language.
    pub fn resolve_language(&self) -> Lang {
        let env = std::env::var(LANG_ENV).ok();
        // `WINPIC_LANG` was absent or unusable, so the system value is the
        // only remaining fallback. `Lang::detect()` would also honour the
        // environment variable; going through `detect_system` keeps the
        // precedence in this function explicit.
        self.resolve_language_with_env(env.as_deref(), Lang::detect_system())
    }

    /// Pure form of [`Config::resolve_language`] for tests and callers that
    /// already captured the environment value.
    pub fn resolve_language_with_env(&self, env: Option<&str>, system: Lang) -> Lang {
        if let Some(language) = env.and_then(parse_language_env) {
            return language;
        }
        match self.language {
            LanguagePref::ZhCn => Lang::ZhCn,
            LanguagePref::EnUs => Lang::EnUs,
            LanguagePref::Auto => system,
        }
    }

    /// Resolves whether the dark palette should be used.
    ///
    /// Precedence: `WINPIC_THEME` (`dark` / `light`, case-insensitive) >
    /// configured theme > system app theme. `window_ext::is_system_dark_mode`
    /// also reads `WINPIC_THEME`, so the environment is checked here first
    /// and the system helper is only consulted for its registry fallback.
    pub fn resolve_dark_mode(&self) -> bool {
        let env = std::env::var(THEME_ENV).ok();
        self.resolve_dark_mode_with_env(env.as_deref(), window_ext::is_system_dark_mode())
    }

    /// Pure form of [`Config::resolve_dark_mode`] for tests and callers that
    /// already captured the environment value.
    pub fn resolve_dark_mode_with_env(&self, env: Option<&str>, system_dark: bool) -> bool {
        if let Some(dark) = env.and_then(parse_theme_env) {
            return dark;
        }
        match self.theme {
            ThemePref::Dark => true,
            ThemePref::Light => false,
            ThemePref::Auto => system_dark,
        }
    }

    /// Resolves both preferences from explicit environment values and system
    /// fallbacks; pure helper combining [`Config::resolve_language_with_env`]
    /// and [`Config::resolve_dark_mode_with_env`].
    pub fn with_env(
        &self,
        language_env: Option<&str>,
        theme_env: Option<&str>,
        system_lang: Lang,
        system_dark: bool,
    ) -> (Lang, bool) {
        (
            self.resolve_language_with_env(language_env, system_lang),
            self.resolve_dark_mode_with_env(theme_env, system_dark),
        )
    }

    /// Effective decoded-asset cache capacity in bytes: the `cache_limit_mb`
    /// override when present, otherwise the physical-memory default from
    /// [`crate::memory::cache_capacity_bytes`].
    pub fn effective_cache_capacity_bytes(&self) -> u64 {
        match self.cache_limit_mb {
            Some(mb) => mb.saturating_mul(1024 * 1024),
            None => crate::memory::cache_capacity_bytes(),
        }
    }

    /// Effective base prefetch radius: the `prefetch_radius` override when
    /// present, otherwise [`crate::session::PREFETCH_RADIUS`]. Large images
    /// narrow this further at application time.
    pub fn effective_prefetch_radius(&self) -> usize {
        self.prefetch_radius
            .unwrap_or(crate::session::PREFETCH_RADIUS)
    }

    /// Returns the configuration file location: `%APPDATA%\WinPic\config.toml`.
    ///
    /// When `APPDATA` is unset or empty the Windows default
    /// `%USERPROFILE%\AppData\Roaming` is used instead. Returns `None` only when
    /// neither variable is available.
    pub fn config_path() -> Option<PathBuf> {
        let appdata = std::env::var_os("APPDATA");
        let userprofile = std::env::var_os("USERPROFILE");
        config_path_in(appdata.as_deref(), userprofile.as_deref())
    }

    /// Loads the configuration from the standard location.
    ///
    /// A missing, unreadable or partially invalid file never fails: the
    /// affected settings fall back to their defaults and the reason is written
    /// to the trace log.
    pub fn load() -> Config {
        let Some(path) = Self::config_path() else {
            trace::log("config: neither APPDATA nor USERPROFILE is set; using defaults");
            return Config::default();
        };
        Self::load_from(&path)
    }

    /// Loads the configuration from an explicit path.
    ///
    /// Missing files, read errors and invalid UTF-8 yield the defaults;
    /// individual invalid entries are reported through [`crate::trace::log`]
    /// while every valid entry is still applied.
    pub fn load_from(path: &Path) -> Config {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let (config, warnings) = Config::parse(&text);
                for warning in &warnings {
                    trace::log(format!("config: {}: {warning}", path.display()));
                }
                config
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                trace::log(format!(
                    "config: {} not found; using defaults",
                    path.display()
                ));
                Config::default()
            }
            Err(err) => {
                trace::log(format!(
                    "config: cannot read {}: {err}; using defaults",
                    path.display()
                ));
                Config::default()
            }
        }
    }

    /// Saves the configuration to `%APPDATA%\WinPic\config.toml` and returns
    /// the path that was written.
    ///
    /// Missing parent directories are created. The file is always rewritten as
    /// a complete UTF-8 template, so hand-written comments and unknown keys are
    /// not preserved.
    pub fn save(&self) -> std::io::Result<PathBuf> {
        let path = Self::config_path().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "cannot locate the WinPic config directory: APPDATA and USERPROFILE are unset",
            )
        })?;
        self.save_to(&path)?;
        Ok(path)
    }

    /// Saves the configuration to an explicit path, creating parent
    /// directories as needed.
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, self.to_toml())
    }

    /// Renders the configuration as the commented TOML template written by
    /// [`Config::save`]. Parsing the result strictly yields the same values.
    pub fn to_toml(self) -> String {
        // Optional overrides are only written when set, so the default
        // template stays free of assignments the user never asked for.
        let cache_limit_line = self
            .cache_limit_mb
            .map_or_else(String::new, |mb| format!("cache_limit_mb = {mb}\n"));
        let prefetch_radius_line = self.prefetch_radius.map_or_else(String::new, |radius| {
            format!("prefetch_radius = {radius}\n")
        });
        format!(
            concat!(
                "# WinPic configuration\n",
                "#\n",
                "# Read on startup from %APPDATA%\\WinPic\\config.toml. Saving from the app\n",
                "# rewrites this file in this format. Unknown keys, unknown sections and\n",
                "# invalid values are ignored with a warning in the trace log (set\n",
                "# WINPIC_TRACE=1 to see them); only the affected setting falls back to\n",
                "# its default. Keys are matched case-insensitively.\n",
                "#\n",
                "# WINPIC_LANG=zh|en and WINPIC_THEME=dark|light override this file.\n",
                "\n",
                "[general]\n",
                "# UI language: \"auto\" follows Windows, \"zh\" is Simplified Chinese,\n",
                "# \"en\" is English.\n",
                "language = \"{language}\"\n",
                "\n",
                "# Colour theme: \"auto\" follows the Windows app theme, or force\n",
                "# \"dark\" / \"light\".\n",
                "theme = \"{theme}\"\n",
                "\n",
                "# Single-instance mode: false (default) opens an independent window on\n",
                "# every launch; true forwards the path to the already running window.\n",
                "single_instance = {single_instance}\n",
                "\n",
                "# Mouse wheel over the image: \"zoom\" (default) zooms around the cursor,\n",
                "# \"navigate\" switches to the previous / next image.\n",
                "wheel = \"{wheel}\"\n",
                "\n",
                "# M5b colour management: convert embedded non-sRGB ICC profiles\n",
                "# (Display P3, Adobe RGB, ...) to sRGB before display. Images without\n",
                "# a profile and sRGB profiles are left untouched.\n",
                "color_management = {color_management}\n",
                "\n",
                "# Optional decoded-asset cache capacity in MiB. Omit for the\n",
                "# automatic default (derived from physical memory, capped at\n",
                "# 1536). Example: cache_limit_mb = 1024\n",
                "{cache_limit_line}",
                "\n",
                "# Optional prefetch radius around the current image (0 disables\n",
                "# neighbour prefetching; default 2). Large images always narrow\n",
                "# the effective window. Example: prefetch_radius = 3\n",
                "{prefetch_radius_line}",
            ),
            language = self.language.as_str(),
            theme = self.theme.as_str(),
            single_instance = self.single_instance,
            wheel = self.wheel.as_str(),
            color_management = self.color_management,
            cache_limit_line = cache_limit_line,
            prefetch_radius_line = prefetch_radius_line,
        )
    }
}

/// Computes the config file path from explicit `APPDATA` / `USERPROFILE`
/// values; an empty `APPDATA` is treated as unset.
fn config_path_in(appdata: Option<&OsStr>, userprofile: Option<&OsStr>) -> Option<PathBuf> {
    let appdata = appdata.filter(|value| !value.is_empty());
    if let Some(appdata) = appdata {
        return Some(PathBuf::from(appdata).join(APP_DIR).join(CONFIG_FILE));
    }
    let userprofile = userprofile.filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(userprofile)
            .join("AppData")
            .join("Roaming")
            .join(APP_DIR)
            .join(CONFIG_FILE),
    )
}

/// Parses a `WINPIC_LANG` value using the same rules as [`Lang::detect`]: a
/// case-insensitive `zh*` or `en*` prefix wins; anything else is unusable.
fn parse_language_env(value: &str) -> Option<Lang> {
    let value = value.trim().to_ascii_lowercase();
    if value.starts_with("zh") {
        Some(Lang::ZhCn)
    } else if value.starts_with("en") {
        Some(Lang::EnUs)
    } else {
        None
    }
}

/// Parses a `WINPIC_THEME` value; only `dark` and `light` (case-insensitive)
/// are meaningful. Anything else falls through to the next precedence level.
fn parse_theme_env(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "dark" => Some(true),
        "light" => Some(false),
        _ => None,
    }
}

/// One leniently-parsed problem in a configuration document.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Issue {
    line: usize,
    message: String,
}

impl Issue {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }

    fn warning(&self) -> String {
        format!("line {}: {}", self.line, self.message)
    }
}

/// Settings whose meaning depends on which section they appear in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setting {
    Language,
    Theme,
    SingleInstance,
    Wheel,
    ColorManagement,
    CacheLimitMb,
    PrefetchRadius,
}

/// Section currently active while walking the document. Only `[general]` (and
/// the implicit top-level section) is meaningful; any other section is
/// reported once and its entries are ignored.
enum Section<'a> {
    General,
    Unknown(&'a str),
}

/// The single lenient parser behind [`Config::parse`] and
/// [`Config::parse_strict`].
fn parse_document(input: &str) -> (Config, Vec<Issue>) {
    // A UTF-8 byte-order mark (Notepad and some editors add one) must not
    // turn the first key or section header into an unknown entry.
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut config = Config::default();
    let mut issues = Vec::new();
    let mut section = Section::General;
    // Settings already applied and the line where they were first seen, so a
    // repeated key can be reported while still letting the last value win.
    let mut seen: Vec<(Setting, usize)> = Vec::new();

    for (index, raw_line) in input.lines().enumerate() {
        let line = index + 1;
        let text = strip_comment(raw_line).trim();
        if text.is_empty() {
            continue;
        }

        if let Some(header) = text
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            let name = header.trim();
            section = if name.eq_ignore_ascii_case("general") {
                Section::General
            } else {
                issues.push(Issue::new(
                    line,
                    format!("unknown section [{name}]; its entries are ignored"),
                ));
                Section::Unknown(name)
            };
            continue;
        }

        let Some((raw_key, raw_value)) = text.split_once('=') else {
            issues.push(Issue::new(
                line,
                format!("expected `key = value`, found `{text}`; line ignored"),
            ));
            continue;
        };
        let key = raw_key.trim();
        let value = raw_value.trim();
        if key.is_empty() {
            issues.push(Issue::new(line, "missing key before `=`; line ignored"));
            continue;
        }

        // Keys are matched case-insensitively and `-` is accepted as a word
        // separator, so `single-instance` and `Single_Instance` work too.
        let normalized = key.to_ascii_lowercase().replace(['-', ' '], "_");
        let Some(setting) = setting_for(&normalized) else {
            issues.push(Issue::new(line, format!("unknown key `{key}`; ignored")));
            continue;
        };
        if let Section::Unknown(name) = section {
            issues.push(Issue::new(
                line,
                format!("key `{key}` is in unknown section [{name}]; ignored"),
            ));
            continue;
        }

        if seen.iter().any(|(other, _)| *other == setting) {
            issues.push(Issue::new(
                line,
                format!("duplicate key `{key}`; the last value wins"),
            ));
        }

        let applied = match setting {
            Setting::Language => parse_string_value(value)
                .and_then(|value| LanguagePref::parse(&value))
                .map(|language| config.language = language),
            Setting::Theme => parse_string_value(value)
                .and_then(|value| ThemePref::parse(&value))
                .map(|theme| config.theme = theme),
            Setting::Wheel => parse_string_value(value)
                .and_then(|value| WheelMode::parse(&value))
                .map(|wheel| config.wheel = wheel),
            Setting::SingleInstance => parse_bool_value(value)
                .map(|single_instance| config.single_instance = single_instance),
            Setting::ColorManagement => parse_bool_value(value)
                .map(|color_management| config.color_management = color_management),
            // A cache limit of 0 MiB would retain nothing at all; treat it as
            // invalid so the memory-derived default applies instead.
            Setting::CacheLimitMb => parse_int_value(value)
                .filter(|mb| *mb > 0)
                .map(|mb| config.cache_limit_mb = Some(mb)),
            Setting::PrefetchRadius => parse_int_value(value)
                .and_then(|radius| usize::try_from(radius).ok())
                .map(|radius| config.prefetch_radius = Some(radius)),
        };
        if applied.is_some() {
            seen.push((setting, line));
        } else {
            issues.push(Issue::new(
                line,
                format!("invalid value `{value}` for `{key}`; entry ignored"),
            ));
        }
    }

    (config, issues)
}

/// Maps a normalized key to its setting; `None` means the key is unknown.
fn setting_for(normalized: &str) -> Option<Setting> {
    match normalized {
        "language" => Some(Setting::Language),
        "theme" => Some(Setting::Theme),
        "single_instance" => Some(Setting::SingleInstance),
        "wheel" => Some(Setting::Wheel),
        "color_management" => Some(Setting::ColorManagement),
        "cache_limit_mb" => Some(Setting::CacheLimitMb),
        "prefetch_radius" => Some(Setting::PrefetchRadius),
        _ => None,
    }
}

/// Removes a trailing `#` comment while respecting double-quoted strings.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if active == '"' && ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == '#' {
            return &line[..index];
        }
    }
    line
}

/// Parses a TOML string value (a double-quoted basic string or a
/// single-quoted literal string) and returns its unescaped contents, or
/// `None` for anything else. A value followed by trailing text is rejected.
fn parse_string_value(value: &str) -> Option<String> {
    let mut chars = value.chars();
    match chars.next()? {
        '"' => {
            let mut out = String::new();
            while let Some(ch) = chars.next() {
                match ch {
                    '"' => return chars.as_str().trim().is_empty().then_some(out),
                    '\\' => match chars.next() {
                        Some('\\') => out.push('\\'),
                        Some('"') => out.push('"'),
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('r') => out.push('\r'),
                        Some(other) => {
                            // Keep unknown escapes verbatim rather than rejecting
                            // the whole value; the caller still validates the result.
                            out.push('\\');
                            out.push(other);
                        }
                        None => return None,
                    },
                    other => out.push(other),
                }
            }
            None
        }
        '\'' => {
            // Literal strings have no escapes: the next quote always closes
            // the value, which also keeps Windows paths such as 'C:\Pics'
            // usable without doubling backslashes.
            let end = chars.as_str().find('\'')?;
            let (literal, rest) = chars.as_str().split_at(end);
            rest[1..].trim().is_empty().then(|| literal.to_string())
        }
        _ => None,
    }
}

/// Parses a TOML boolean; `true` and `false` are the only accepted spellings.
fn parse_bool_value(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Parses a non-negative TOML integer, allowing `_` digit separators
/// (`1_536`). Signs, fractions and trailing text are rejected.
fn parse_int_value(value: &str) -> Option<u64> {
    value.replace('_', "").parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn full_config() -> Config {
        Config {
            language: LanguagePref::ZhCn,
            theme: ThemePref::Dark,
            single_instance: true,
            wheel: WheelMode::Navigate,
            color_management: false,
            cache_limit_mb: Some(1024),
            prefetch_radius: Some(3),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "winpic-config-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    // --- defaults and parsing ------------------------------------------

    #[test]
    fn defaults_match_documented_behavior() {
        let config = Config::default();
        assert_eq!(config.language, LanguagePref::Auto);
        assert_eq!(config.theme, ThemePref::Auto);
        assert!(!config.single_instance);
        assert_eq!(config.wheel, WheelMode::Zoom);
        assert!(config.color_management, "colour management defaults on");
        assert_eq!(
            config.cache_limit_mb, None,
            "cache limit defaults to automatic"
        );
        assert_eq!(
            config.prefetch_radius, None,
            "prefetch radius defaults to automatic"
        );
    }

    #[test]
    fn empty_and_comment_only_documents_yield_defaults() {
        for input in ["", "   \n\t\n", "# only a comment\n\n# another\n"] {
            let (config, warnings) = Config::parse(input);
            assert_eq!(config, Config::default(), "input: {input:?}");
            assert!(
                warnings.is_empty(),
                "input: {input:?}, warnings: {warnings:?}"
            );
        }
    }

    #[test]
    fn parse_reads_every_setting() {
        let (config, warnings) = Config::parse(
            "language = \"zh\"\ntheme = \"dark\"\nsingle_instance = true\nwheel = \"navigate\"\ncolor_management = false\ncache_limit_mb = 1024\nprefetch_radius = 3\n",
        );
        assert_eq!(config, full_config());
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn parse_accepts_general_section_comments_and_whitespace() {
        let input = concat!(
            "# WinPic config\r\n",
            "\r\n",
            "  [general]  # section header\r\n",
            "  language = \"zh\"   # force Chinese\r\n",
            "\r\n",
            "\ttheme\t=\t\"light\"\r\n",
            "single_instance = true # comment\r\n",
            "wheel = \"navigate\"\r\n",
        );
        let (config, warnings) = Config::parse(input);
        assert_eq!(
            config,
            Config {
                language: LanguagePref::ZhCn,
                theme: ThemePref::Light,
                single_instance: true,
                wheel: WheelMode::Navigate,
                color_management: true,
                ..Config::default()
            }
        );
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn parse_tolerates_a_utf8_bom() {
        let (config, warnings) = Config::parse("\u{feff}language = \"en\"\n");
        assert_eq!(config.language, LanguagePref::EnUs);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn parse_accepts_literal_strings_and_case_insensitive_values() {
        let (config, warnings) =
            Config::parse("language = 'en'\ntheme = \"LIGHT\"\nwheel = 'Navigate'\n");
        assert_eq!(config.language, LanguagePref::EnUs);
        assert_eq!(config.theme, ThemePref::Light);
        assert_eq!(config.wheel, WheelMode::Navigate);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn keys_are_case_insensitive_and_dashes_are_accepted() {
        let (config, warnings) =
            Config::parse("Language = \"zh\"\nSingle-Instance = true\nWHEEL = \"navigate\"\n");
        assert_eq!(config.language, LanguagePref::ZhCn);
        assert!(config.single_instance);
        assert_eq!(config.wheel, WheelMode::Navigate);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn keys_without_a_section_are_treated_as_general() {
        let (config, warnings) = Config::parse("theme = \"dark\"\n");
        assert_eq!(config.theme, ThemePref::Dark);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    // --- unknown entries, invalid values and warnings ------------------

    #[test]
    fn unknown_keys_are_ignored_with_a_warning_and_other_keys_still_apply() {
        let (config, warnings) =
            Config::parse("unknown_key = 123\nlanguage = \"zh\"\nanother = \"x\"\n");
        assert_eq!(config.language, LanguagePref::ZhCn);
        assert_eq!(config.theme, ThemePref::Auto);
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
        assert!(warnings[0].contains("line 1"), "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("unknown_key"),
            "warnings: {warnings:?}"
        );
        assert!(warnings[1].contains("line 3"), "warnings: {warnings:?}");
    }

    #[test]
    fn unknown_section_is_reported_and_its_entries_are_ignored() {
        let input =
            "[display]\nlanguage = \"zh\"\ntheme = \"dark\"\n[general]\ntheme = \"light\"\n";
        let (config, warnings) = Config::parse(input);
        // The language under the unknown section is ignored; the theme after
        // returning to [general] is applied.
        assert_eq!(config.language, LanguagePref::Auto);
        assert_eq!(config.theme, ThemePref::Light);
        assert_eq!(warnings.len(), 3, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("unknown section [display]"),
            "{warnings:?}"
        );
        assert!(warnings[1].contains("language"), "{warnings:?}");
        assert!(warnings[2].contains("theme"), "{warnings:?}");
    }

    #[test]
    fn invalid_values_fall_back_per_setting_without_dropping_valid_ones() {
        let (config, warnings) = Config::parse(
            "language = \"french\"\ntheme = \"dark\"\nsingle_instance = \"yes\"\nwheel = \"scroll\"\ncolor_management = \"maybe\"\n",
        );
        assert_eq!(config.language, LanguagePref::Auto);
        assert_eq!(config.theme, ThemePref::Dark);
        assert!(!config.single_instance);
        assert_eq!(config.wheel, WheelMode::Zoom);
        assert!(config.color_management, "invalid value keeps the default");
        assert_eq!(warnings.len(), 4, "warnings: {warnings:?}");
        assert!(warnings[0].contains("line 1"), "{warnings:?}");
        assert!(warnings[1].contains("line 3"), "{warnings:?}");
        assert!(warnings[2].contains("line 4"), "{warnings:?}");
        assert!(warnings[3].contains("line 5"), "{warnings:?}");
    }

    #[test]
    fn malformed_lines_are_reported_and_skipped() {
        let (config, warnings) = Config::parse(
            "language = \"zh\"\nthis is not an assignment\ntheme = \"dark\"\n= \"orphan\"\n",
        );
        assert_eq!(config.language, LanguagePref::ZhCn);
        assert_eq!(config.theme, ThemePref::Dark);
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
        assert!(warnings[0].contains("line 2"), "{warnings:?}");
        assert!(warnings[1].contains("line 4"), "{warnings:?}");
    }

    #[test]
    fn non_string_language_or_theme_is_invalid() {
        let (config, warnings) = Config::parse("language = en\ntheme = 1\n");
        assert_eq!(config.language, LanguagePref::Auto);
        assert_eq!(config.theme, ThemePref::Auto);
        assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
    }

    #[test]
    fn duplicate_keys_warn_and_the_last_value_wins() {
        let (config, warnings) = Config::parse("theme = \"dark\"\ntheme = \"light\"\n");
        assert_eq!(config.theme, ThemePref::Light);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("line 2"), "{warnings:?}");
        assert!(warnings[0].contains("duplicate"), "{warnings:?}");
    }

    #[test]
    fn invalid_earlier_value_does_not_shadow_a_later_valid_one() {
        let (config, warnings) = Config::parse("wheel = \"scroll\"\nwheel = \"navigate\"\n");
        assert_eq!(config.wheel, WheelMode::Navigate);
        // Only the invalid entry is reported; the valid duplicate is fine.
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("line 1"), "{warnings:?}");
    }

    // --- strict parsing ------------------------------------------------

    #[test]
    fn strict_parse_accepts_a_valid_document() {
        let input = Config::default().to_toml();
        let config = Config::parse_strict(&input).expect("template must be valid");
        assert_eq!(config, Config::default());
    }

    #[test]
    fn strict_parse_reports_the_first_problem_with_its_line() {
        let err = Config::parse_strict("language = \"zh\"\nwheel = \"scroll\"\n").unwrap_err();
        assert_eq!(err.line, 2);
        assert!(err.message.contains("wheel"), "{err}");
        assert_eq!(err.to_string(), format!("line 2: {}", err.message));

        let err = Config::parse_strict("bogus = true\n").unwrap_err();
        assert_eq!(err.line, 1);
        assert!(err.message.contains("unknown key"), "{err}");
    }

    // --- precedence: environment > config > system ---------------------

    #[test]
    fn language_precedence_is_env_then_config_then_system() {
        // Environment wins over both config and system.
        assert_eq!(
            full_config().resolve_language_with_env(Some("en-us"), Lang::ZhCn),
            Lang::EnUs
        );
        assert_eq!(
            full_config().resolve_language_with_env(Some("zh-CN"), Lang::EnUs),
            Lang::ZhCn
        );
        // Config wins over the system value when no usable env value exists.
        assert_eq!(
            full_config().resolve_language_with_env(None, Lang::EnUs),
            Lang::ZhCn
        );
        // Auto defers to the system value.
        assert_eq!(
            Config::default().resolve_language_with_env(None, Lang::EnUs),
            Lang::EnUs
        );
        assert_eq!(
            Config::default().resolve_language_with_env(None, Lang::ZhCn),
            Lang::ZhCn
        );
    }

    #[test]
    fn language_env_uses_the_same_prefix_rules_as_lang_detect() {
        let config = Config {
            language: LanguagePref::ZhCn,
            ..Config::default()
        };
        // Unusable values fall through to the configured language.
        for env in ["", "   ", "fr", "japanese", "korean"] {
            assert_eq!(
                config.resolve_language_with_env(Some(env), Lang::EnUs),
                Lang::ZhCn,
                "env: {env:?}"
            );
        }
        // Prefix matches win, case-insensitively and ignoring surrounding space.
        assert_eq!(
            config.resolve_language_with_env(Some("  EN-gb  "), Lang::ZhCn),
            Lang::EnUs
        );
        assert_eq!(
            config.resolve_language_with_env(Some("ZH-Hans"), Lang::EnUs),
            Lang::ZhCn
        );
        // "english" matches the "en" prefix, exactly like Lang::detect.
        assert_eq!(
            config.resolve_language_with_env(Some("english"), Lang::ZhCn),
            Lang::EnUs
        );
    }

    #[test]
    fn dark_mode_precedence_is_env_then_config_then_system() {
        // Environment wins over both config and system.
        assert!(!full_config().resolve_dark_mode_with_env(Some("light"), true));
        assert!(!full_config().resolve_dark_mode_with_env(Some(" LIGHT "), false));
        assert!(full_config().resolve_dark_mode_with_env(Some("dark"), false));
        assert!(full_config().resolve_dark_mode_with_env(Some("DARK"), true));
        // Config wins over the system value when no usable env value exists.
        assert!(full_config().resolve_dark_mode_with_env(None, false));
        let light = Config {
            theme: ThemePref::Light,
            ..Config::default()
        };
        assert!(!light.resolve_dark_mode_with_env(None, true));
        // Auto defers to the system value.
        assert!(Config::default().resolve_dark_mode_with_env(None, true));
        assert!(!Config::default().resolve_dark_mode_with_env(None, false));
    }

    #[test]
    fn unusable_theme_env_values_fall_through() {
        for env in ["", "  ", "auto", "system", "blue"] {
            assert!(
                full_config().resolve_dark_mode_with_env(Some(env), false),
                "env: {env:?}"
            );
            assert!(
                Config::default().resolve_dark_mode_with_env(Some(env), true),
                "env: {env:?}"
            );
            assert!(
                !Config::default().resolve_dark_mode_with_env(Some(env), false),
                "env: {env:?}"
            );
        }
    }

    #[test]
    fn with_env_resolves_both_preferences_at_once() {
        let config = Config {
            language: LanguagePref::EnUs,
            theme: ThemePref::Light,
            ..Config::default()
        };
        // Config applies when no env override is given.
        assert_eq!(
            config.with_env(None, None, Lang::ZhCn, true),
            (Lang::EnUs, false)
        );
        // Environment wins for both.
        assert_eq!(
            config.with_env(Some("zh"), Some("dark"), Lang::EnUs, false),
            (Lang::ZhCn, true)
        );
        // Auto defers to the system values.
        assert_eq!(
            Config::default().with_env(None, None, Lang::ZhCn, true),
            (Lang::ZhCn, true)
        );
    }

    // --- serialization / round trips -----------------------------------

    #[test]
    fn to_toml_round_trips_every_combination_strictly() {
        let languages = [LanguagePref::Auto, LanguagePref::ZhCn, LanguagePref::EnUs];
        let themes = [ThemePref::Auto, ThemePref::Dark, ThemePref::Light];
        let wheels = [WheelMode::Zoom, WheelMode::Navigate];
        for language in languages {
            for theme in themes {
                for single_instance in [false, true] {
                    for wheel in wheels {
                        for color_management in [false, true] {
                            let config = Config {
                                language,
                                theme,
                                single_instance,
                                wheel,
                                color_management,
                                ..Config::default()
                            };
                            let text = config.to_toml();
                            let parsed =
                                Config::parse_strict(&text).expect("generated template must parse");
                            assert_eq!(parsed, config, "template:\n{text}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn template_has_comments_and_machine_readable_assignments() {
        let text = full_config().to_toml();
        assert!(text.starts_with("# WinPic configuration\n"));
        assert!(text.contains("[general]\n"));
        assert!(text.contains("# UI language:"));
        assert!(text.contains("language = \"zh\"\n"));
        assert!(text.contains("theme = \"dark\"\n"));
        assert!(text.contains("single_instance = true\n"));
        assert!(text.contains("wheel = \"navigate\"\n"));

        let default_text = Config::default().to_toml();
        assert!(default_text.contains("language = \"auto\"\n"));
        assert!(default_text.contains("theme = \"auto\"\n"));
        assert!(default_text.contains("single_instance = false\n"));
        assert!(default_text.contains("wheel = \"zoom\"\n"));
    }

    #[test]
    fn enum_tokens_are_stable() {
        assert_eq!(LanguagePref::Auto.as_str(), "auto");
        assert_eq!(LanguagePref::ZhCn.as_str(), "zh");
        assert_eq!(LanguagePref::EnUs.as_str(), "en");
        assert_eq!(ThemePref::Auto.as_str(), "auto");
        assert_eq!(ThemePref::Dark.as_str(), "dark");
        assert_eq!(ThemePref::Light.as_str(), "light");
        assert_eq!(WheelMode::Zoom.as_str(), "zoom");
        assert_eq!(WheelMode::Navigate.as_str(), "navigate");
    }

    #[test]
    fn template_edits_round_trip_through_parse() {
        // Simulate a user editing the saved template by hand.
        let edited = Config::default()
            .to_toml()
            .replace("language = \"auto\"", "language = \"zh\"")
            .replace("theme = \"auto\"", "theme = \"dark\"")
            .replace("single_instance = false", "single_instance = true")
            .replace("wheel = \"zoom\"", "wheel = \"navigate\"")
            .replace("color_management = true", "color_management = false")
            .replace(
                "# 1536). Example: cache_limit_mb = 1024\n",
                "cache_limit_mb = 1024\n",
            )
            .replace(
                "# the effective window. Example: prefetch_radius = 3\n",
                "prefetch_radius = 3\n",
            );
        let (config, warnings) = Config::parse(&edited);
        assert_eq!(config, full_config());
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn comment_characters_inside_quotes_are_not_stripped() {
        // "#" inside a quoted value stays part of the value, making it
        // invalid; "#" after a value starts a comment and is stripped.
        let (config, warnings) =
            Config::parse("language = \"zh#x\"\ntheme = \"light\" # trailing \"quoted\" comment\n");
        assert_eq!(config.language, LanguagePref::Auto);
        assert_eq!(config.theme, ThemePref::Light);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("line 1"), "{warnings:?}");
    }

    // --- filesystem helpers --------------------------------------------

    #[test]
    fn config_path_prefers_appdata() {
        let path = config_path_in(
            Some(OsStr::new(r"C:\Users\me\AppData\Roaming")),
            Some(OsStr::new(r"C:\Users\me")),
        )
        .expect("APPDATA is present");
        assert_eq!(
            path,
            PathBuf::from(r"C:\Users\me\AppData\Roaming")
                .join("WinPic")
                .join("config.toml")
        );
    }

    #[test]
    fn config_path_falls_back_to_userprofile_when_appdata_is_missing_or_empty() {
        let expected = PathBuf::from(r"C:\Users\me")
            .join("AppData")
            .join("Roaming")
            .join("WinPic")
            .join("config.toml");
        assert_eq!(
            config_path_in(None, Some(OsStr::new(r"C:\Users\me"))),
            Some(expected.clone())
        );
        assert_eq!(
            config_path_in(Some(OsStr::new("")), Some(OsStr::new(r"C:\Users\me"))),
            Some(expected)
        );
    }

    #[test]
    fn config_path_is_none_when_no_environment_is_available() {
        assert_eq!(config_path_in(None, None), None);
        assert_eq!(config_path_in(Some(OsStr::new("")), None), None);
        assert_eq!(config_path_in(None, Some(OsStr::new(""))), None);
    }

    #[test]
    fn load_from_missing_file_returns_defaults() {
        let dir = temp_dir("missing");
        let missing = dir.join("does-not-exist.toml");
        assert_eq!(Config::load_from(&missing), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_read_error_returns_defaults() {
        let dir = temp_dir("unreadable");
        // A directory cannot be read as a file; this exercises the error branch
        // without depending on file permissions.
        assert_eq!(Config::load_from(&dir), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_non_utf8_file_returns_defaults() {
        let dir = temp_dir("binary");
        let path = dir.join("config.toml");
        std::fs::write(&path, [0xFF_u8, 0xFE, 0x00, 0x80]).expect("write binary fixture");
        assert_eq!(Config::load_from(&path), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_keeps_valid_entries_when_another_entry_is_invalid() {
        let dir = temp_dir("partial");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "language = \"zh\"\ntheme = \"neon\"\nwheel = \"navigate\"\n",
        )
        .expect("write partial fixture");
        let config = Config::load_from(&path);
        assert_eq!(config.language, LanguagePref::ZhCn);
        assert_eq!(config.theme, ThemePref::Auto);
        assert_eq!(config.wheel, WheelMode::Navigate);
        assert!(!config.single_instance);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_to_creates_parent_directories_and_round_trips() {
        let dir = temp_dir("save");
        let path = dir.join("nested").join("deeper").join("config.toml");
        let config = full_config();
        config.save_to(&path).expect("save succeeds");
        assert!(
            path.is_file(),
            "save must create the file at {}",
            path.display()
        );
        let bytes = std::fs::read(&path).expect("read saved file");
        let text = String::from_utf8(bytes).expect("saved file must be UTF-8");
        assert_eq!(text, config.to_toml());
        assert_eq!(Config::load_from(&path), config);
        // Saving again overwrites the same file with the new values.
        let updated = Config {
            language: LanguagePref::EnUs,
            single_instance: true,
            ..Config::default()
        };
        updated.save_to(&path).expect("second save succeeds");
        assert_eq!(Config::load_from(&path), updated);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
