//! Per-user file association registration for WinPic.
//!
//! Everything in this module is written under `HKEY_CURRENT_USER`, so no
//! administrator rights are required and nothing is changed machine-wide:
//!
//! * `Software\Classes\WinPic.Image` - the ProgID ("WinPic Image") with its
//!   icon and `shell\open\command` (`"<exe>" "%1"`).
//! * `Software\Classes\Applications\win_picture.exe` - the application entry
//!   (`FriendlyAppName`, `SupportedTypes`, icon and open command) so WinPic
//!   appears in "Open with" and in Settings > Default apps.
//! * `Software\Classes\<ext>\OpenWithProgids\WinPic.Image` - a zero-length
//!   `REG_NONE` value for `.jpg`, `.jpeg`, `.png`, `.webp`, `.gif`,
//!   `.bmp` and `.svg`. This is additive only: existing default associations are never
//!   overwritten; the user picks WinPic explicitly in Windows Settings.
//! * `Software\WinPic\Capabilities` plus `Software\RegisteredApplications` -
//!   the Default Programs registration that lets Windows list WinPic under
//!   "Set defaults for file types".
//!
//! Deliberately **not** registered: thumbnail providers, preview handlers,
//! property handlers, `shellex` context-menu handlers, or any other COM
//! server. WinPic therefore never starts a COM Surrogate (`dllhost.exe`)
//! just to draw an icon or preview in Explorer.
//!
//! [`unregister`] removes only the values and keys listed above and leaves
//! associations belonging to other applications alone. Both [`register`] and
//! [`unregister`] finish with `SHChangeNotify(SHCNE_ASSOCCHANGED, ...)` so
//! Explorer refreshes immediately.

use std::fmt;
use std::path::Path;

/// ProgID used for every image type WinPic supports.
pub const PROG_ID: &str = "WinPic.Image";

/// File extensions advertised by WinPic, in the order written to the registry.
pub const EXTENSIONS: [&str; 7] = [".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".svg"];

/// Default value of the ProgID key, shown in classic file-type UIs.
const PROG_ID_DESCRIPTION: &str = "WinPic Image";
/// Display name shown in "Open with" and Default apps.
const APPLICATION_NAME: &str = "WinPic";
/// Description shown in the Default apps UI.
const APPLICATION_DESCRIPTION: &str = "A fast, lightweight image viewer for Windows.";
/// Executable name used for the `Applications\<exe>` key.
const EXECUTABLE_NAME: &str = "win_picture.exe";

/// Root under which the per-user class registrations live (relative to HKCU).
const CLASSES_ROOT: &str = r"Software\Classes";
/// Settings root owned by WinPic; currently it only holds `Capabilities`.
const APPLICATION_DATA_KEY: &str = r"Software\WinPic";
/// Default Programs capabilities key.
const CAPABILITIES_KEY: &str = r"Software\WinPic\Capabilities";
/// Key listing every application capabilities key.
const REGISTERED_APPLICATIONS_KEY: &str = r"Software\RegisteredApplications";
/// Value name WinPic uses under `Software\RegisteredApplications`.
const REGISTERED_APPLICATION_NAME: &str = "WinPic";

/// Key of the ProgID (`Software\Classes\WinPic.Image`).
fn prog_id_key() -> String {
    format!(r"{CLASSES_ROOT}\{PROG_ID}")
}

/// Key of the application entry (`Software\Classes\Applications\win_picture.exe`).
fn application_key() -> String {
    format!(r"{CLASSES_ROOT}\Applications\{EXECUTABLE_NAME}")
}

/// Registry value type used by [`RegistryWrite`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegKind {
    /// `REG_SZ`: a NUL-terminated UTF-16 string.
    Sz,
    /// `REG_NONE`: a value without a defined type and with zero-length data.
    None,
}

/// Payload of a [`RegistryWrite`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegData {
    /// String data for [`RegKind::Sz`].
    Sz(String),
    /// Zero-length data for [`RegKind::None`].
    None,
}

/// One registry value to write, described independently of the Win32 API so
/// that the association layout can be unit-tested without touching a real hive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryWrite {
    /// Key path relative to `HKEY_CURRENT_USER`.
    pub key: String,
    /// Value name; `None` targets the default value of the key.
    pub value_name: Option<String>,
    /// Value type; must match `data`.
    pub kind: RegKind,
    /// Value payload; must match `kind`.
    pub data: RegData,
}

impl RegistryWrite {
    /// Builds a `REG_SZ` write; `value_name = None` targets the default value.
    pub fn sz(key: impl Into<String>, value_name: Option<&str>, data: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value_name: value_name.map(str::to_owned),
            kind: RegKind::Sz,
            data: RegData::Sz(data.into()),
        }
    }

    /// Builds a zero-length `REG_NONE` write for a named value.
    pub fn none(key: impl Into<String>, value_name: &str) -> Self {
        Self {
            key: key.into(),
            value_name: Some(value_name.to_owned()),
            kind: RegKind::None,
            data: RegData::None,
        }
    }
}

/// One registry cleanup operation produced by [`unregister_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryDelete {
    /// Delete a single value. A missing key or value is treated as already removed.
    Value {
        /// Key path relative to `HKEY_CURRENT_USER`.
        key: String,
        /// Name of the value to delete.
        value_name: String,
    },
    /// Delete a key and its entire subtree. A missing key is treated as already removed.
    Tree {
        /// Key path relative to `HKEY_CURRENT_USER`.
        key: String,
    },
}

/// Builds the `shell\open\command` value: the executable quoted (so paths
/// containing spaces survive) followed by a quoted `%1` placeholder.
pub fn quoted_command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

/// Builds the `DefaultIcon` value: the quoted executable plus icon index 0.
fn icon_reference(exe: &Path) -> String {
    format!("\"{}\",0", exe.display())
}

/// Returns every registry value [`register`] writes for `exe`, in write order.
///
/// The plan is pure data: no registry handle is opened, which keeps the layout
/// unit-testable. It contains no thumbnail/preview handler entries by design.
/// The `RegisteredApplications` value is written last so that WinPic only
/// becomes visible in Default apps once everything else exists.
pub fn registry_plan(exe: &Path) -> Vec<RegistryWrite> {
    let prog_id = prog_id_key();
    let application = application_key();
    let command = quoted_command(exe);
    let icon = icon_reference(exe);

    let mut writes = Vec::new();

    // ProgID: description, icon, and open command.
    writes.push(RegistryWrite::sz(&prog_id, None, PROG_ID_DESCRIPTION));
    writes.push(RegistryWrite::sz(
        format!(r"{prog_id}\DefaultIcon"),
        None,
        icon.clone(),
    ));
    writes.push(RegistryWrite::sz(
        format!(r"{prog_id}\shell\open\command"),
        None,
        command.clone(),
    ));

    // Application entry: makes WinPic appear in "Open with" and Default apps.
    writes.push(RegistryWrite::sz(
        &application,
        Some("FriendlyAppName"),
        APPLICATION_NAME,
    ));
    writes.push(RegistryWrite::sz(
        format!(r"{application}\DefaultIcon"),
        None,
        icon,
    ));
    writes.push(RegistryWrite::sz(
        format!(r"{application}\shell\open\command"),
        None,
        command,
    ));
    let supported_types = format!(r"{application}\SupportedTypes");
    for ext in EXTENSIONS {
        writes.push(RegistryWrite::sz(&supported_types, Some(ext), ""));
    }

    // OpenWithProgids: additive only; the current default association is not touched.
    for ext in EXTENSIONS {
        writes.push(RegistryWrite::none(
            format!(r"{CLASSES_ROOT}\{ext}\OpenWithProgids"),
            PROG_ID,
        ));
    }

    // Default Programs capabilities.
    writes.push(RegistryWrite::sz(
        CAPABILITIES_KEY,
        Some("ApplicationName"),
        APPLICATION_NAME,
    ));
    writes.push(RegistryWrite::sz(
        CAPABILITIES_KEY,
        Some("ApplicationDescription"),
        APPLICATION_DESCRIPTION,
    ));
    let file_associations = format!(r"{CAPABILITIES_KEY}\FileAssociations");
    for ext in EXTENSIONS {
        writes.push(RegistryWrite::sz(&file_associations, Some(ext), PROG_ID));
    }

    // Advertise the capabilities key; written last, see the function docs.
    writes.push(RegistryWrite::sz(
        REGISTERED_APPLICATIONS_KEY,
        Some(REGISTERED_APPLICATION_NAME),
        CAPABILITIES_KEY,
    ));

    writes
}

/// Returns the cleanup operations [`unregister`] performs, in execution order.
///
/// Only values and keys owned by WinPic are removed. The extension keys and
/// their `OpenWithProgids` subkeys are kept because they may hold ProgIDs of
/// other applications (and the extension key holds the current association).
/// The Default apps choice (`UserChoice`) is owned by Windows and is never
/// modified here; after unregistering, the user can pick another viewer in
/// Settings if WinPic had been the default.
pub fn unregister_plan() -> Vec<RegistryDelete> {
    let mut deletes = Vec::new();

    // Stop advertising WinPic first, so Explorer stops offering it before the
    // underlying ProgID and application entries disappear.
    deletes.push(RegistryDelete::Value {
        key: REGISTERED_APPLICATIONS_KEY.to_owned(),
        value_name: REGISTERED_APPLICATION_NAME.to_owned(),
    });

    // Remove only the WinPic ProgID from OpenWithProgids.
    for ext in EXTENSIONS {
        deletes.push(RegistryDelete::Value {
            key: format!(r"{CLASSES_ROOT}\{ext}\OpenWithProgids"),
            value_name: PROG_ID.to_owned(),
        });
    }

    // Capabilities, the application entry, and the ProgID are wholly owned by
    // WinPic, so their trees can be removed.
    deletes.push(RegistryDelete::Tree {
        key: APPLICATION_DATA_KEY.to_owned(),
    });
    deletes.push(RegistryDelete::Tree {
        key: application_key(),
    });
    deletes.push(RegistryDelete::Tree { key: prog_id_key() });

    deletes
}

/// Errors returned by the file association operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssocError {
    /// `std::env::current_exe()` failed.
    CurrentExe(String),
    /// A registry operation returned a Win32 error.
    Registry {
        /// Key path relative to `HKEY_CURRENT_USER`.
        key: String,
        /// Value name involved, or `None` for the default value or a tree operation.
        value_name: Option<String>,
        /// Raw Win32 error code (`WIN32_ERROR.0`).
        code: u32,
    },
    /// The Default apps settings page could not be opened.
    OpenSettings {
        /// Value returned by the primary `ShellExecuteW("ms-settings:defaultapps")` call.
        code: u32,
        /// Value returned by the fallback `ShellExecuteW("explorer.exe", ...)` call.
        fallback_code: u32,
    },
    /// Registration succeeded, but the Default apps settings page could not be opened.
    ///
    /// Returned only by [`register_and_open_settings`]. The registry changes made by
    /// [`register`] are **not** rolled back; see [`AssocError::registration_applied`].
    OpenSettingsAfterRegister {
        /// Value returned by the primary `ShellExecuteW("ms-settings:defaultapps")` call.
        code: u32,
        /// Value returned by the fallback `ShellExecuteW("explorer.exe", ...)` call.
        fallback_code: u32,
    },
    /// File associations are only implemented for Windows.
    #[allow(dead_code)] // Only constructed on non-Windows builds.
    UnsupportedPlatform,
}

impl AssocError {
    /// Returns `true` when the association was registered successfully even
    /// though the operation reported an error.
    ///
    /// This is only the case for [`AssocError::OpenSettingsAfterRegister`],
    /// which [`register_and_open_settings`] returns when registration worked
    /// but the settings page could not be opened. UI code can use this to show
    /// "registered, open Settings manually" instead of a registration failure.
    pub fn registration_applied(&self) -> bool {
        matches!(self, Self::OpenSettingsAfterRegister { .. })
    }
}

impl fmt::Display for AssocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CurrentExe(message) => {
                write!(
                    f,
                    "failed to determine the current executable path: {message}"
                )
            }
            Self::Registry {
                key,
                value_name: Some(name),
                code,
            } => write!(
                f,
                "registry operation failed for HKCU\\{key}\\{name} (Win32 error {code})"
            ),
            Self::Registry {
                key,
                value_name: None,
                code,
            } => write!(
                f,
                "registry operation failed for HKCU\\{key} (Win32 error {code})"
            ),
            Self::OpenSettings {
                code,
                fallback_code,
            } => write!(
                f,
                "failed to open the Default apps settings page (ShellExecuteW returned {code}; fallback returned {fallback_code})"
            ),
            Self::OpenSettingsAfterRegister {
                code,
                fallback_code,
            } => write!(
                f,
                "WinPic was registered, but the Default apps settings page could not be opened (ShellExecuteW returned {code}; fallback returned {fallback_code}); the registration is kept (not rolled back)"
            ),
            Self::UnsupportedPlatform => {
                f.write_str("file associations are only supported on Windows")
            }
        }
    }
}

impl std::error::Error for AssocError {}

/// Registers the per-user file associations for the running executable and
/// notifies the shell.
///
/// Writes [`registry_plan`] under `HKEY_CURRENT_USER` and broadcasts
/// `SHCNE_ASSOCCHANGED`. No administrator rights are needed, and existing
/// default associations are not modified: the user still chooses WinPic as
/// the default in Windows Settings (see [`open_default_apps_settings`] and
/// [`register_and_open_settings`]).
///
/// The function is idempotent: running it again rewrites the same values. It
/// never registers thumbnail or preview handlers.
pub fn register() -> Result<(), AssocError> {
    let exe = std::env::current_exe().map_err(|err| AssocError::CurrentExe(err.to_string()))?;
    register_for_exe(&exe)
}

fn register_for_exe(exe: &Path) -> Result<(), AssocError> {
    #[cfg(target_os = "windows")]
    {
        imp::apply_writes(&registry_plan(exe))?;
        imp::notify_assoc_changed();
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = exe;
        Err(AssocError::UnsupportedPlatform)
    }
}

/// Removes the entries written by [`register`] and notifies the shell.
///
/// Only the keys and values listed in [`unregister_plan`] are removed:
/// other registrations, the extension keys themselves, and the Default apps
/// choice of the user (`UserChoice`) are left untouched. Missing entries are
/// treated as already removed, so the call is idempotent.
pub fn unregister() -> Result<(), AssocError> {
    #[cfg(target_os = "windows")]
    {
        imp::apply_deletes(&unregister_plan())?;
        imp::notify_assoc_changed();
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(AssocError::UnsupportedPlatform)
    }
}

/// Opens Windows Settings > Apps > Default apps (`ms-settings:defaultapps`).
///
/// Calls `ShellExecuteW` with the `ms-settings:` URI and falls back to
/// `explorer.exe ms-settings:defaultapps` when the direct launch fails (return
/// value <= 32). Returns [`AssocError::OpenSettings`] when both attempts fail.
/// No COM initialization is required, so this is safe to call from the UI
/// thread.
pub fn open_default_apps_settings() -> Result<(), AssocError> {
    #[cfg(target_os = "windows")]
    {
        imp::open_default_apps_settings()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(AssocError::UnsupportedPlatform)
    }
}

/// Registers WinPic and then opens Settings > Default apps.
///
/// Registration always happens first and is **never rolled back** if opening
/// the settings page fails: the association is already active and the user can
/// open Settings manually. That case is reported as
/// [`AssocError::OpenSettingsAfterRegister`], for which
/// [`AssocError::registration_applied`] returns `true`. Errors from
/// [`register`] are returned unchanged (nothing was registered in that case).
pub fn register_and_open_settings() -> Result<(), AssocError> {
    register()?;
    open_default_apps_settings().map_err(|err| match err {
        AssocError::OpenSettings {
            code,
            fallback_code,
        } => AssocError::OpenSettingsAfterRegister {
            code,
            fallback_code,
        },
        other => other,
    })
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{AssocError, RegData, RegKind, RegistryDelete, RegistryWrite};
    use windows::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_CREATE_SUB_KEY, KEY_SET_VALUE, REG_NONE,
        REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW,
        RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
    };
    use windows::Win32::UI::Shell::{
        SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, ShellExecuteW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    /// Encodes `text` as NUL-terminated UTF-16 for the `*W` registry APIs.
    fn to_wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Encodes a `REG_SZ` payload: UTF-16 with a terminating NUL, as bytes.
    fn sz_bytes(text: &str) -> Vec<u8> {
        to_wide(text)
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    fn reg_type(kind: RegKind) -> REG_VALUE_TYPE {
        match kind {
            RegKind::Sz => REG_SZ,
            RegKind::None => REG_NONE,
        }
    }

    fn registry_error(key: &str, value_name: Option<String>, status: WIN32_ERROR) -> AssocError {
        AssocError::Registry {
            key: key.to_owned(),
            value_name,
            code: status.0,
        }
    }

    /// Applies every write in order, stopping at the first failure.
    ///
    /// A failure can leave earlier writes in place; `register` is idempotent,
    /// so retrying (or calling [`super::unregister`]) cleans up cleanly.
    pub(super) fn apply_writes(writes: &[RegistryWrite]) -> Result<(), AssocError> {
        for write in writes {
            write_value(write)?;
        }
        Ok(())
    }

    fn write_value(write: &RegistryWrite) -> Result<(), AssocError> {
        debug_assert!(matches!(
            (write.kind, &write.data),
            (RegKind::Sz, RegData::Sz(_)) | (RegKind::None, RegData::None)
        ));

        let key_wide = to_wide(&write.key);
        let mut hkey = HKEY(std::ptr::null_mut());
        // SAFETY: `key_wide` is NUL-terminated UTF-16 that outlives the call and `hkey` is a
        // valid out-pointer. HKCU needs no privileges; Software\\Classes is shared by the
        // 32-bit and 64-bit views, so no WOW64 flag is required.
        let open_status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(key_wide.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
                None,
                &mut hkey,
                None,
            )
        };
        if open_status != ERROR_SUCCESS {
            return Err(registry_error(
                &write.key,
                write.value_name.clone(),
                open_status,
            ));
        }

        let value_name_wide = write.value_name.as_deref().map(to_wide);
        let value_name = match value_name_wide.as_deref() {
            Some(name) => PCWSTR::from_raw(name.as_ptr()),
            None => PCWSTR::null(),
        };
        let data = match &write.data {
            RegData::Sz(text) => Some(sz_bytes(text)),
            RegData::None => None,
        };
        // SAFETY: `hkey` is a live key handle returned by RegCreateKeyExW. `value_name`
        // points into `value_name_wide` (or is null for the default value) and `data` is
        // either a valid byte buffer matching `write.kind` or None for REG_NONE.
        let set_status = unsafe {
            RegSetValueExW(
                hkey,
                value_name,
                None,
                reg_type(write.kind),
                data.as_deref(),
            )
        };
        // SAFETY: `hkey` was created above and is closed exactly once here.
        let close_status = unsafe { RegCloseKey(hkey) };
        if set_status != ERROR_SUCCESS {
            return Err(registry_error(
                &write.key,
                write.value_name.clone(),
                set_status,
            ));
        }
        // A close failure cannot invalidate a successful write; only report write errors.
        let _ = close_status;
        Ok(())
    }

    /// Applies every delete in order, stopping at the first unexpected failure.
    pub(super) fn apply_deletes(deletes: &[RegistryDelete]) -> Result<(), AssocError> {
        for delete in deletes {
            match delete {
                RegistryDelete::Value { key, value_name } => delete_value(key, value_name)?,
                RegistryDelete::Tree { key } => delete_tree(key)?,
            }
        }
        Ok(())
    }

    fn delete_value(key: &str, value_name: &str) -> Result<(), AssocError> {
        let key_wide = to_wide(key);
        let mut hkey = HKEY(std::ptr::null_mut());
        // SAFETY: `key_wide` is NUL-terminated UTF-16 that outlives the call and `hkey` is a
        // valid out-pointer. KEY_SET_VALUE is the minimum access needed to delete a value.
        let open_status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(key_wide.as_ptr()),
                None,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if open_status == ERROR_FILE_NOT_FOUND || open_status == ERROR_PATH_NOT_FOUND {
            return Ok(());
        }
        if open_status != ERROR_SUCCESS {
            return Err(registry_error(
                key,
                Some(value_name.to_owned()),
                open_status,
            ));
        }

        let value_wide = to_wide(value_name);
        // SAFETY: `hkey` is a live key handle opened with KEY_SET_VALUE and `value_wide` is
        // NUL-terminated UTF-16 that outlives the call.
        let delete_status = unsafe { RegDeleteValueW(hkey, PCWSTR::from_raw(value_wide.as_ptr())) };
        // SAFETY: `hkey` is live and is closed exactly once here.
        let close_status = unsafe { RegCloseKey(hkey) };
        let _ = close_status;
        if delete_status == ERROR_SUCCESS || delete_status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(registry_error(
                key,
                Some(value_name.to_owned()),
                delete_status,
            ))
        }
    }

    fn delete_tree(key: &str) -> Result<(), AssocError> {
        let key_wide = to_wide(key);
        // SAFETY: `key_wide` is a NUL-terminated path relative to HKEY_CURRENT_USER that
        // outlives the call; RegDeleteTreeW removes the key and all of its descendants.
        let status =
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR::from_raw(key_wide.as_ptr())) };
        if status == ERROR_SUCCESS
            || status == ERROR_FILE_NOT_FOUND
            || status == ERROR_PATH_NOT_FOUND
        {
            Ok(())
        } else {
            Err(registry_error(key, None, status))
        }
    }

    /// Tells Explorer that file associations changed.
    pub(super) fn notify_assoc_changed() {
        // SAFETY: SHCNE_ASSOCCHANGED ignores the item pointers; passing null items with
        // SHCNF_IDLIST is the documented way to broadcast an association change.
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        }
    }

    /// Opens Settings > Default apps, with an Explorer fallback.
    pub(super) fn open_default_apps_settings() -> Result<(), AssocError> {
        // SAFETY: all strings are static NUL-terminated UTF-16 literals, no output
        // parameters are involved, and ShellExecuteW works without COM initialization.
        let primary = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                w!("ms-settings:defaultapps"),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = primary.0 as isize;
        if code > 32 {
            return Ok(());
        }

        // Fallback: let Explorer open the URI when the direct protocol launch fails.
        // SAFETY: same as above; both strings are static NUL-terminated literals.
        let fallback = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                w!("explorer.exe"),
                w!("ms-settings:defaultapps"),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let fallback_code = fallback.0 as isize;
        if fallback_code > 32 {
            Ok(())
        } else {
            Err(AssocError::OpenSettings {
                code: code as u32,
                fallback_code: fallback_code as u32,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const SPACED_EXE: &str = r"C:\Program Files\WinPic\win_picture.exe";
    const PLAIN_EXE: &str = r"C:\Tools\win_picture.exe";

    fn plan_for(exe: &str) -> Vec<RegistryWrite> {
        registry_plan(Path::new(exe))
    }

    fn find(writes: &[RegistryWrite], key: &str, value_name: Option<&str>) -> RegistryWrite {
        writes
            .iter()
            .find(|write| write.key == key && write.value_name.as_deref() == value_name)
            .unwrap_or_else(|| panic!("missing registry write: key={key}, value={value_name:?}"))
            .clone()
    }

    fn sz(write: &RegistryWrite) -> &str {
        match (&write.kind, &write.data) {
            (RegKind::Sz, RegData::Sz(text)) => text,
            other => panic!("expected REG_SZ, got {other:?}"),
        }
    }

    #[test]
    fn quoted_command_quotes_executable_with_spaces() {
        assert_eq!(
            quoted_command(Path::new(SPACED_EXE)),
            r#""C:\Program Files\WinPic\win_picture.exe" "%1""#
        );
        assert_eq!(
            quoted_command(Path::new(PLAIN_EXE)),
            r#""C:\Tools\win_picture.exe" "%1""#
        );
    }

    #[test]
    fn supported_extensions_are_the_image_formats() {
        assert_eq!(
            EXTENSIONS,
            [".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".svg"]
        );
        assert_eq!(PROG_ID, "WinPic.Image");
    }

    #[test]
    fn registry_plan_writes_prog_id_description_icon_and_command() {
        let writes = plan_for(SPACED_EXE);
        let prog_id = prog_id_key();
        assert_eq!(prog_id, r"Software\Classes\WinPic.Image");

        let default = find(&writes, &prog_id, None);
        assert_eq!(default.kind, RegKind::Sz);
        assert_eq!(sz(&default), "WinPic Image");

        let icon = find(&writes, &format!(r"{prog_id}\DefaultIcon"), None);
        assert_eq!(sz(&icon), r#""C:\Program Files\WinPic\win_picture.exe",0"#);

        let command = find(&writes, &format!(r"{prog_id}\shell\open\command"), None);
        assert_eq!(
            sz(&command),
            r#""C:\Program Files\WinPic\win_picture.exe" "%1""#
        );
    }

    #[test]
    fn registry_plan_writes_application_entry_with_supported_types() {
        let writes = plan_for(PLAIN_EXE);
        let application = application_key();
        assert_eq!(
            application,
            r"Software\Classes\Applications\win_picture.exe"
        );

        let friendly = find(&writes, &application, Some("FriendlyAppName"));
        assert_eq!(sz(&friendly), "WinPic");

        let icon = find(&writes, &format!(r"{application}\DefaultIcon"), None);
        assert_eq!(sz(&icon), r#""C:\Tools\win_picture.exe",0"#);

        let command = find(&writes, &format!(r"{application}\shell\open\command"), None);
        assert_eq!(sz(&command), r#""C:\Tools\win_picture.exe" "%1""#);

        let supported = format!(r"{application}\SupportedTypes");
        for ext in EXTENSIONS {
            let write = find(&writes, &supported, Some(ext));
            assert_eq!(write.kind, RegKind::Sz, "SupportedTypes entry {ext}");
            assert_eq!(sz(&write), "", "SupportedTypes entry {ext} must be empty");
        }
    }

    #[test]
    fn registry_plan_adds_open_with_progids_without_touching_defaults() {
        let writes = plan_for(SPACED_EXE);
        for ext in EXTENSIONS {
            let key = format!(r"Software\Classes\{ext}\OpenWithProgids");
            let write = find(&writes, &key, Some(PROG_ID));
            assert_eq!(write.kind, RegKind::None);
            assert_eq!(write.data, RegData::None);

            // Nothing may be written to the extension key itself or as the default
            // value of OpenWithProgids: that would override the user association.
            let extension_key = format!(r"Software\Classes\{ext}");
            for candidate in &writes {
                if candidate.key == extension_key {
                    panic!("plan must not write the extension key: {candidate:?}");
                }
                if candidate.key == key {
                    assert_eq!(candidate.value_name.as_deref(), Some(PROG_ID));
                }
            }
        }

        let none_writes = writes.iter().filter(|w| w.kind == RegKind::None).count();
        assert_eq!(none_writes, EXTENSIONS.len());
    }

    #[test]
    fn registry_plan_declares_capabilities_and_registered_application() {
        let writes = plan_for(PLAIN_EXE);

        assert_eq!(
            sz(&find(&writes, CAPABILITIES_KEY, Some("ApplicationName"))),
            "WinPic"
        );
        let description_write = find(&writes, CAPABILITIES_KEY, Some("ApplicationDescription"));
        assert!(!sz(&description_write).is_empty());

        let associations = format!(r"{CAPABILITIES_KEY}\FileAssociations");
        for ext in EXTENSIONS {
            assert_eq!(
                sz(&find(&writes, &associations, Some(ext))),
                PROG_ID,
                "FileAssociations entry {ext}"
            );
        }

        assert_eq!(
            sz(&find(&writes, REGISTERED_APPLICATIONS_KEY, Some("WinPic"))),
            r"Software\WinPic\Capabilities"
        );
        // Advertising must come last so WinPic only shows up once fully registered.
        assert_eq!(
            writes.last().map(|w| w.key.as_str()),
            Some(REGISTERED_APPLICATIONS_KEY)
        );
    }

    #[test]
    fn registry_plan_never_registers_com_handlers() {
        let writes = plan_for(SPACED_EXE);
        let forbidden = [
            "thumbnail",
            "preview",
            "shellex",
            "handler",
            "clsid",
            "dllhost",
            "approved",
            "property",
            "contextmenu",
            "shellnew",
            "iunknown",
        ];
        for write in &writes {
            let haystack = format!(
                "{} {}",
                write.key,
                write.value_name.as_deref().unwrap_or("")
            )
            .to_ascii_lowercase();
            for needle in forbidden {
                assert!(
                    !haystack.contains(needle),
                    "unexpected handler-related write {write:?} (matched {needle})"
                );
            }
        }
    }

    #[test]
    fn registry_plan_is_hkcu_relative_deduplicated_and_consistent() {
        let writes = plan_for(SPACED_EXE);
        let mut seen = BTreeSet::new();
        for write in &writes {
            assert!(
                write.key.starts_with(r"Software\"),
                "key must be relative to HKEY_CURRENT_USER: {}",
                write.key
            );
            match (write.kind, &write.data) {
                (RegKind::Sz, RegData::Sz(_)) | (RegKind::None, RegData::None) => {}
                other => panic!("kind/data mismatch: {other:?}"),
            }
            let pair = (write.key.clone(), write.value_name.clone());
            assert!(seen.insert(pair.clone()), "duplicate write: {pair:?}");
        }
        // 7 extensions: 27 writes in M4 plus three per-extension writes for .svg
        // (OpenWithProgids, SupportedTypes, Capabilities FileAssociations).
        assert_eq!(writes.len(), 30);
        // The plan is deterministic, so repeated registrations write identical data.
        assert_eq!(plan_for(SPACED_EXE), writes);
    }

    #[test]
    fn unregister_plan_removes_only_winpic_entries() {
        let deletes = unregister_plan();

        let mut trees: Vec<&str> = deletes
            .iter()
            .filter_map(|delete| match delete {
                RegistryDelete::Tree { key } => Some(key.as_str()),
                RegistryDelete::Value { .. } => None,
            })
            .collect();
        trees.sort_unstable();
        assert_eq!(
            trees,
            [
                r"Software\Classes\Applications\win_picture.exe",
                r"Software\Classes\WinPic.Image",
                r"Software\WinPic",
            ]
        );

        let mut values: Vec<(String, String)> = deletes
            .iter()
            .filter_map(|delete| match delete {
                RegistryDelete::Value { key, value_name } => {
                    Some((key.clone(), value_name.clone()))
                }
                RegistryDelete::Tree { .. } => None,
            })
            .collect();
        values.sort();

        let mut expected = vec![(REGISTERED_APPLICATIONS_KEY.to_owned(), "WinPic".to_owned())];
        for ext in EXTENSIONS {
            expected.push((
                format!(r"Software\Classes\{ext}\OpenWithProgids"),
                PROG_ID.to_owned(),
            ));
        }
        expected.sort();
        assert_eq!(values, expected);

        // Extension keys and OpenWithProgids keys are shared with other apps and
        // must never be deleted as trees.
        for delete in &deletes {
            if let RegistryDelete::Tree { key } = delete {
                assert!(
                    !key.starts_with(r"Software\Classes\."),
                    "deletes extension key: {key}"
                );
                assert!(
                    !key.ends_with(r"\OpenWithProgids"),
                    "deletes OpenWithProgids key: {key}"
                );
            }
        }
    }

    #[test]
    fn unregister_plan_exactly_reverses_registry_plan() {
        let writes = plan_for(SPACED_EXE);
        let deletes = unregister_plan();

        for write in &writes {
            let removed = deletes.iter().any(|delete| match delete {
                RegistryDelete::Tree { key } => {
                    write.key == *key || write.key.starts_with(&format!("{key}\\"))
                }
                RegistryDelete::Value { key, value_name } => {
                    &write.key == key && write.value_name.as_deref() == Some(value_name.as_str())
                }
            });
            assert!(
                removed,
                "register write is not cleaned up by unregister: {write:?}"
            );
        }

        for delete in &deletes {
            let covered = match delete {
                RegistryDelete::Value { key, value_name } => writes.iter().any(|write| {
                    &write.key == key && write.value_name.as_deref() == Some(value_name.as_str())
                }),
                RegistryDelete::Tree { key } => writes
                    .iter()
                    .any(|write| write.key == *key || write.key.starts_with(&format!("{key}\\"))),
            };
            assert!(
                covered,
                "unregister deletes something register never wrote: {delete:?}"
            );
        }
    }

    #[test]
    fn assoc_error_display_and_registration_applied() {
        let open = AssocError::OpenSettings {
            code: 2,
            fallback_code: 3,
        };
        assert!(!open.registration_applied());
        assert!(open.to_string().contains("Default apps"));

        let after = AssocError::OpenSettingsAfterRegister {
            code: 2,
            fallback_code: 3,
        };
        assert!(after.registration_applied());
        let text = after.to_string();
        assert!(text.contains("registered"));
        assert!(text.contains("not rolled back"));

        let registry = AssocError::Registry {
            key: r"Software\WinPic".to_owned(),
            value_name: None,
            code: 5,
        };
        assert!(!registry.registration_applied());
        let text = registry.to_string();
        assert!(text.contains(r"HKCU\Software\WinPic"));
        assert!(text.contains("Win32 error 5"));

        let with_value = AssocError::Registry {
            key: r"Software\Classes\WinPic.Image".to_owned(),
            value_name: Some("DefaultIcon".to_owned()),
            code: 87,
        };
        assert!(with_value.to_string().contains(r"WinPic.Image\DefaultIcon"));

        assert!(!AssocError::UnsupportedPlatform.registration_applied());
        assert!(
            AssocError::UnsupportedPlatform
                .to_string()
                .contains("Windows")
        );

        let current_exe = AssocError::CurrentExe("access denied".to_owned());
        assert!(current_exe.to_string().contains("access denied"));
        // The error type is usable as a standard error.
        let _: &dyn std::error::Error = &registry;
    }
}
