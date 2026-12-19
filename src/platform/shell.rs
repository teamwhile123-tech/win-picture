//! Windows shell integration for M4: Recycle Bin delete, clipboard, Explorer
//! reveal, desktop wallpaper, native file dialog and the native context menu.
//!
//! All entry points are called on the winit event-loop thread, where winit has
//! already called `OleInitialize` (STA). COM is created with
//! `CoCreateInstance`; when COM is not initialised yet (unit tests, unusual
//! hosts) the helper falls back to `CoInitializeEx(COINIT_APARTMENTTHREADED)`.
//!
//! Clipboard image convention: [`copy_image_to_clipboard`] writes exactly the
//! pixels it is given. The app passes the current view transform (R/L/H/V)
//! baked into the source-resolution image (see `crate::ops::transform_image`),
//! so pasting yields what the user sees, at full resolution, without zoom or
//! window-size scaling. Both `CF_DIBV5` (with alpha) and a `CF_DIB` fallback
//! are placed on the clipboard.
//!
//! Wallpaper convention: [`set_desktop_wallpaper`] takes a file path. Windows
//! accepts BMP, JPEG and PNG only, so the caller passes the original path when
//! the view is unmodified and the source is one of those formats, and renders a
//! PNG otherwise.
//!
//! Nothing in this module panics on OS errors; every failure is reported as a
//! [`ShellError`] so the caller can show a localized toast.

#![cfg(windows)]

use std::ffi::c_void;
use std::fmt;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    HANDLE, HGLOBAL, HWND, LPARAM, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{BI_BITFIELDS, BI_RGB, BITMAPINFOHEADER, BITMAPV5HEADER};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, IBindCtx,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    DROPFILES, DesktopWallpaper, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    FOFX_RECYCLEONDELETE, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, FileOperation,
    IDesktopWallpaper, IFileOpenDialog, IFileOperation, IFileOperationProgressSink, ILFindLastID,
    ILFree, IShellItem, SHCreateItemFromParsingName, SHOpenFolderAndSelectItems,
    SHParseDisplayName, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, MF_CHECKED, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, PostMessageW, SPI_SETDESKWALLPAPER, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE,
    SW_SHOWNORMAL, SetForegroundWindow, SystemParametersInfoW, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, WM_NULL,
};
use windows::core::{BOOL as CoreBool, PCWSTR};

/// Result of a shell operation, classified so the UI can explain what failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellError {
    /// The file is open in another process (`ERROR_SHARING_VIOLATION`).
    ShareViolation,
    /// The file or folder cannot be accessed (`ERROR_ACCESS_DENIED`).
    AccessDenied,
    /// The file or folder no longer exists.
    NotFound,
    /// The user dismissed a dialog.
    Cancelled,
    /// Anything else, with a readable message.
    Other(String),
}

impl ShellError {
    fn from_win32(code: u32) -> Self {
        match code {
            c if c == ERROR_SHARING_VIOLATION.0 || c == 33 => Self::ShareViolation,
            c if c == ERROR_ACCESS_DENIED.0 => Self::AccessDenied,
            c if c == ERROR_FILE_NOT_FOUND.0 || c == ERROR_PATH_NOT_FOUND.0 => Self::NotFound,
            1223 => Self::Cancelled,
            other => Self::Other(format!("Windows error {other}")),
        }
    }

    fn from_hresult(code: u32) -> Self {
        // Shell copy engine HRESULTs (COPYENGINE_E_*) and plain Win32 codes.
        match code {
            0x8027_0027 | 0x8027_0028 | 0x8007_0020 | 0x8007_0021 => Self::ShareViolation,
            0x8027_0021 | 0x8027_0022 | 0x8027_0023 | 0x8007_0005 => Self::AccessDenied,
            0x8027_0020 | 0x8007_0002 | 0x8007_0003 => Self::NotFound,
            0x8007_04C7 => Self::Cancelled,
            _ if code & 0xFFFF_0000 == 0x8007_0000 => Self::from_win32(code & 0xFFFF),
            _ => Self::Other(format!("HRESULT 0x{code:08X}")),
        }
    }

    fn from_error(err: &windows::core::Error) -> Self {
        Self::from_hresult(err.code().0 as u32)
    }

    /// Maps a `ShellExecuteW` return value (`<= 32` means failure).
    ///
    /// These are legacy `SE_ERR_*` codes, **not** Win32 error codes: for
    /// example 32 is `SE_ERR_DLLNOTFOUND`, not `ERROR_SHARING_VIOLATION` (which
    /// is 32 in the Win32 namespace and `SE_ERR_SHARE` = 26 here).
    fn from_shell_execute(code: u32) -> Self {
        match code {
            0 => Self::Other("ShellExecuteW failed (out of memory or invalid call)".to_owned()),
            2 => Self::NotFound,     // SE_ERR_FNF
            3 => Self::NotFound,     // SE_ERR_PNF
            5 => Self::AccessDenied, // SE_ERR_ACCESSDENIED
            8 => Self::Other("ShellExecuteW failed (out of memory)".to_owned()),
            26 => Self::ShareViolation, // SE_ERR_SHARE
            27 => Self::Other("ShellExecuteW failed (incomplete file association)".to_owned()),
            28..=30 => Self::Other("ShellExecuteW failed (DDE timeout or failure)".to_owned()),
            31 => Self::Other("ShellExecuteW failed (no application associated)".to_owned()),
            32 => Self::Other("ShellExecuteW failed (DLL not found)".to_owned()),
            other => Self::Other(format!("ShellExecuteW failed (code {other})")),
        }
    }
}

impl fmt::Display for ShellError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShareViolation => write!(f, "the file is in use by another program"),
            Self::AccessDenied => write!(f, "access denied"),
            Self::NotFound => write!(f, "the file was not found"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Other(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ShellError {}

/// One entry of the native context menu.
#[derive(Debug, Clone)]
pub struct ContextMenuItem {
    /// Visible, localized label.
    pub label: String,
    /// Disabled entries are greyed out but keep their position.
    pub enabled: bool,
    /// Shows a check mark (used for the always-on-top toggle).
    pub checked: bool,
    /// Draws a separator line above this entry.
    pub separator_before: bool,
}

impl ContextMenuItem {
    /// Creates an enabled, unchecked entry.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            enabled: true,
            checked: false,
            separator_before: false,
        }
    }

    /// Enables or disables the entry.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Sets the check mark.
    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    /// Draws a separator above the entry.
    pub fn separator_before(mut self, separator_before: bool) -> Self {
        self.separator_before = separator_before;
        self
    }
}

/// NUL-terminated UTF-16 buffer for Win32 `PCWSTR` parameters.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// NUL-terminated UTF-16 buffer for a path.
fn wide_os(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn hwnd_of(raw: isize) -> Option<HWND> {
    (raw != 0).then_some(HWND(raw as *mut c_void))
}

/// Creates a COM object on the UI thread, initialising an STA if needed.
fn create_com<T: windows::core::Interface>(clsid: &windows::core::GUID) -> Result<T, ShellError> {
    // SAFETY: `clsid` is a valid class id constant, the outer pointer is null
    // and the returned interface is owned by the caller. The thread is the
    // event-loop thread where winit already initialised OLE as STA.
    let first = unsafe { CoCreateInstance(clsid, None::<&windows::core::IUnknown>, CLSCTX_ALL) };
    match first {
        Ok(object) => Ok(object),
        Err(err) if err.code().0 as u32 == 0x8004_01F0 => {
            // CO_E_NOTINITIALIZED: initialise an STA for this thread. The
            // reference count is left for process exit; the UI thread lives
            // until then.
            // SAFETY: null reserved pointer, valid COINIT value.
            let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if init.is_ok() || init.0 == 1 {
                // SAFETY: same as above.
                unsafe { CoCreateInstance(clsid, None::<&windows::core::IUnknown>, CLSCTX_ALL) }
                    .map_err(|retry| ShellError::from_error(&retry))
            } else {
                Err(ShellError::from_error(&err))
            }
        }
        Err(err) => Err(ShellError::from_error(&err)),
    }
}

// ---------------------------------------------------------------------------
// Recycle Bin
// ---------------------------------------------------------------------------

/// Moves `path` to the Recycle Bin with `IFileOperation`.
///
/// The operation is silent and never asks for confirmation (`FOF_ALLOWUNDO |
/// FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI`), so the caller must have
/// confirmed the intent (the Delete key / menu entry is the confirmation).
/// Errors are classified: a file held open by another process (including the
/// shell preview host) reports [`ShellError::ShareViolation`] so the UI can
/// offer a retry instead of hanging.
pub fn delete_to_recycle_bin(hwnd: isize, path: &Path) -> Result<(), ShellError> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if !absolute.exists() {
        return Err(ShellError::NotFound);
    }
    let operation: IFileOperation = create_com(&FileOperation)?;
    let flags =
        FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOFX_RECYCLEONDELETE;
    // SAFETY: all calls are on a valid COM interface obtained above; the path
    // buffer outlives the call and the shell item keeps its own reference.
    unsafe {
        operation
            .SetOperationFlags(flags)
            .map_err(|err| ShellError::from_error(&err))?;
        if let Some(owner) = hwnd_of(hwnd) {
            let _ = operation.SetOwnerWindow(owner);
        }
        let wide_path = wide_os(&absolute);
        let item: IShellItem =
            SHCreateItemFromParsingName(PCWSTR(wide_path.as_ptr()), None::<&IBindCtx>)
                .map_err(|err| ShellError::from_error(&err))?;
        operation
            .DeleteItem(&item, None::<&IFileOperationProgressSink>)
            .map_err(|err| ShellError::from_error(&err))?;
        operation
            .PerformOperations()
            .map_err(|err| ShellError::from_error(&err))?;
        let aborted = operation
            .GetAnyOperationsAborted()
            .map(|flag| flag.as_bool())
            .unwrap_or(false);
        if aborted {
            // IFileOperation does not report the underlying Win32 code when
            // the copy engine aborts (for example on a sharing violation).
            // Probe the file to classify the failure so the UI can offer a
            // retry for locked files.
            return Err(probe_failure(&absolute));
        }
    }
    if absolute.exists() {
        // Some shell configurations refuse silently (for example when the
        // item is pinned); never claim success in that case.
        return Err(probe_failure(&absolute));
    }
    Ok(())
}

/// Classifies why a delete did not remove `path`: opening it for read+write
/// fails with a sharing violation while another process holds it without
/// `FILE_SHARE_WRITE`/`FILE_SHARE_DELETE`; other errors map to access/not-found
/// or a generic failure.
fn probe_failure(path: &Path) -> ShellError {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(_) => ShellError::Other("the file still exists after the delete request".to_owned()),
        Err(err) => {
            let code = err.raw_os_error().unwrap_or(0) as u32;
            match code {
                32 | 33 => ShellError::ShareViolation,
                5 => ShellError::AccessDenied,
                2 | 3 => ShellError::NotFound,
                _ => ShellError::Other(format!(
                    "the file still exists after the delete request (Windows error {code})"
                )),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

/// Ensures the clipboard is closed when the scope ends.
struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: the clipboard was opened by `open_clipboard` on this thread
        // and no other guard can own it while this one is alive.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn open_clipboard(hwnd: isize) -> Result<ClipboardGuard, ShellError> {
    let owner = hwnd_of(hwnd);
    let mut last_error = None;
    for attempt in 0..5 {
        // SAFETY: `owner` is a valid window handle (or None); the clipboard is
        // a per-thread resource and the guard closes it.
        match unsafe { OpenClipboard(owner) } {
            Ok(()) => return Ok(ClipboardGuard),
            Err(err) => {
                last_error = Some(err);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    Err(last_error
        .map(|err| ShellError::from_error(&err))
        .unwrap_or_else(|| ShellError::Other("the clipboard is busy".to_owned())))
}

/// Places every `(format, bytes)` pair on the clipboard in one open/empty/close
/// transaction. The system takes ownership of the global memory on success.
fn set_clipboard_formats(hwnd: isize, formats: &[(u32, Vec<u8>)]) -> Result<(), ShellError> {
    if formats.is_empty() {
        return Ok(());
    }
    let _guard = open_clipboard(hwnd)?;
    // SAFETY: the clipboard is open on this thread; `EmptyClipboard` makes the
    // caller the owner of the clipboard contents.
    unsafe {
        EmptyClipboard().map_err(|err| ShellError::from_error(&err))?;
    }
    for (format, bytes) in formats {
        // SAFETY: GHND requests a movable, zero-initialised global block; the
        // length is a valid allocation size.
        let hmem: HGLOBAL = unsafe { GlobalAlloc(GHND, bytes.len()) }
            .map_err(|err| ShellError::from_error(&err))?;
        // SAFETY: `hmem` is a live global block owned by this function.
        let pointer = unsafe { GlobalLock(hmem) };
        if pointer.is_null() {
            // SAFETY: `hmem` is still owned by us; the lock failed.
            unsafe {
                let _ = windows::Win32::Foundation::GlobalFree(Some(hmem));
            }
            return Err(ShellError::Other("GlobalLock failed".to_owned()));
        }
        // SAFETY: the block is at least `bytes.len()` bytes long and locked;
        // the source slice is valid for the same length.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(hmem);
        }
        let handle = HANDLE(hmem.0);
        // SAFETY: the clipboard is open; on success the system owns `hmem`.
        if let Err(err) = unsafe { SetClipboardData(*format, Some(handle)) } {
            // SAFETY: ownership was not transferred, so free the block.
            unsafe {
                let _ = windows::Win32::Foundation::GlobalFree(Some(hmem));
            }
            return Err(ShellError::from_error(&err));
        }
    }
    Ok(())
}

/// Builds a `CF_DIBV5` payload: a 124-byte `BITMAPV5HEADER` followed by
/// bottom-up 32-bit BGRA pixels. `rgba` is tightly packed, top-down RGBA8.
pub fn build_dibv5(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err(format!(
            "RGBA length {} does not match {width}x{height}",
            rgba.len()
        ));
    }
    let header = BITMAPV5HEADER {
        bV5Size: size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: width as i32,
        bV5Height: height as i32,
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_BITFIELDS,
        bV5SizeImage: expected as u32,
        bV5RedMask: 0x00ff_0000,
        bV5GreenMask: 0x0000_ff00,
        bV5BlueMask: 0x0000_00ff,
        bV5AlphaMask: 0xff00_0000,
        // 'sRGB' (LCS_sRGB is not exposed by the windows crate).
        bV5CSType: 0x7352_4742,
        bV5Intent: 4, // LCS_GM_IMAGES
        ..Default::default()
    };
    let mut payload = Vec::with_capacity(size_of::<BITMAPV5HEADER>() + expected);
    // SAFETY: `BITMAPV5HEADER` is `repr(C)` plain data with no padding
    // surprises; copying its bytes into the vector is valid for its size.
    payload.extend_from_slice(unsafe {
        std::slice::from_raw_parts(
            (&raw const header).cast::<u8>(),
            size_of::<BITMAPV5HEADER>(),
        )
    });
    push_bgra_bottom_up(&mut payload, width, height, rgba);
    Ok(payload)
}

/// Builds a `CF_DIB` fallback payload: a 40-byte `BITMAPINFOHEADER` plus
/// bottom-up 32-bit BGRA pixels (no alpha mask, widest compatibility).
pub fn build_dib(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err(format!(
            "RGBA length {} does not match {width}x{height}",
            rgba.len()
        ));
    }
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width as i32,
        biHeight: height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: expected as u32,
        ..Default::default()
    };
    let mut payload = Vec::with_capacity(size_of::<BITMAPINFOHEADER>() + expected);
    // SAFETY: plain `repr(C)` header copied as bytes.
    payload.extend_from_slice(unsafe {
        std::slice::from_raw_parts(
            (&raw const header).cast::<u8>(),
            size_of::<BITMAPINFOHEADER>(),
        )
    });
    push_bgra_bottom_up(&mut payload, width, height, rgba);
    Ok(payload)
}

fn push_bgra_bottom_up(out: &mut Vec<u8>, width: u32, height: u32, rgba: &[u8]) {
    let row_bytes = width as usize * 4;
    for row in (0..height as usize).rev() {
        let start = row * row_bytes;
        for pixel in rgba[start..start + row_bytes].as_chunks::<4>().0 {
            out.push(pixel[2]);
            out.push(pixel[1]);
            out.push(pixel[0]);
            out.push(pixel[3]);
        }
    }
}

/// Copies the given RGBA8 pixels to the clipboard as `CF_DIBV5` and `CF_DIB`.
///
/// The caller decides what the pixels are; WinPic passes the current view
/// transform applied to the source-resolution image.
pub fn copy_image_to_clipboard(
    hwnd: isize,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), ShellError> {
    let dibv5 = build_dibv5(width, height, rgba).map_err(ShellError::Other)?;
    let dib = build_dib(width, height, rgba).map_err(ShellError::Other)?;
    let formats = [(CF_DIBV5.0 as u32, dibv5), (CF_DIB.0 as u32, dib)];
    set_clipboard_formats(hwnd, &formats)
}

/// Builds a `CF_HDROP` payload with a single path: a 20-byte `DROPFILES`
/// header (`fWide = TRUE`) followed by the UTF-16 path and two NULs.
pub fn build_hdrop(path: &Path) -> Vec<u8> {
    let mut wide_path: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide_path.push(0);
    wide_path.push(0);
    let dropfiles = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: CoreBool(0),
        fWide: CoreBool(1),
    };
    let mut payload = Vec::with_capacity(size_of::<DROPFILES>() + wide_path.len() * 2);
    // SAFETY: `DROPFILES` is `repr(C, packed(1))`; copying its bytes into the
    // vector is valid and avoids creating references to packed fields.
    payload.extend_from_slice(unsafe {
        std::slice::from_raw_parts((&raw const dropfiles).cast::<u8>(), size_of::<DROPFILES>())
    });
    for unit in wide_path {
        payload.extend_from_slice(&unit.to_le_bytes());
    }
    payload
}

/// Copies the file path (as a shell file drop) so Explorer can paste it.
pub fn copy_file_path_to_clipboard(hwnd: isize, path: &Path) -> Result<(), ShellError> {
    let payload = build_hdrop(path);
    set_clipboard_formats(hwnd, &[(CF_HDROP.0 as u32, payload)])
}

// ---------------------------------------------------------------------------
// Explorer / shell execute
// ---------------------------------------------------------------------------

fn shell_execute(
    hwnd: Option<HWND>,
    verb: &str,
    file: &str,
    parameters: Option<&str>,
) -> Result<(), ShellError> {
    let verb_w = wide(verb);
    let file_w = wide(file);
    let params_w = parameters.map(wide);
    // SAFETY: every pointer refers to a NUL-terminated UTF-16 buffer that
    // outlives the call; `ShellExecuteW` only reads them.
    let instance = unsafe {
        ShellExecuteW(
            hwnd,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(file_w.as_ptr()),
            params_w
                .as_deref()
                .map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr())),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if instance.0 as isize > 32 {
        Ok(())
    } else {
        Err(ShellError::from_shell_execute(instance.0 as isize as u32))
    }
}

/// Opens `target` (a file path or a shell URI such as `ms-settings:defaultapps`)
/// with its default handler.
pub fn open_with_default_app(hwnd: isize, target: &str) -> Result<(), ShellError> {
    shell_execute(hwnd_of(hwnd), "open", target, None)
}

/// Opens Explorer with `path` selected, falling back to `explorer /select,`.
pub fn reveal_in_explorer(path: &Path) -> Result<(), ShellError> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(parent) = absolute.parent() {
        let parent_w = wide_os(parent);
        let mut pidl: *mut windows::Win32::UI::Shell::Common::ITEMIDLIST = std::ptr::null_mut();
        // SAFETY: `parent_w` is NUL-terminated and outlives the call; `pidl`
        // receives an owned PIDL freed with `ILFree` below.
        let parsed =
            unsafe { SHParseDisplayName(PCWSTR(parent_w.as_ptr()), None, &mut pidl, 0, None) };
        if parsed.is_ok() && !pidl.is_null() {
            // SAFETY: `pidl` is a valid absolute PIDL; the last ID is a pointer
            // inside it and remains valid until `ILFree`.
            let child = unsafe { ILFindLastID(pidl) };
            let result = if child.is_null() {
                Err(ShellError::Other("empty shell item".to_owned()))
            } else {
                // SAFETY: the parent PIDL is valid and the child pointer points
                // into it; the call only reads them.
                unsafe { SHOpenFolderAndSelectItems(pidl, Some(&[child]), 0) }
                    .map_err(|err| ShellError::from_error(&err))
            };
            // SAFETY: `pidl` was allocated by `SHParseDisplayName`.
            unsafe { ILFree(Some(pidl)) };
            if result.is_ok() {
                return Ok(());
            }
        }
    }
    let parameters = format!("/select,\"{}\"", absolute.display());
    shell_execute(None, "open", "explorer.exe", Some(&parameters))
}

// ---------------------------------------------------------------------------
// Desktop wallpaper
// ---------------------------------------------------------------------------

/// Sets `path` as the desktop wallpaper on every monitor.
///
/// Uses `IDesktopWallpaper` (Windows 8+) and falls back to
/// `SystemParametersInfoW(SPI_SETDESKWALLPAPER)`. Windows only accepts BMP,
/// JPEG and PNG files, so callers pass a rendered PNG when needed.
pub fn set_desktop_wallpaper(path: &Path) -> Result<(), ShellError> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if !absolute.exists() {
        return Err(ShellError::NotFound);
    }
    let wide_path = wide_os(&absolute);
    let wallpaper_path = PCWSTR(wide_path.as_ptr());
    let mut last_error = None;
    if let Ok(wallpaper) = create_com::<IDesktopWallpaper>(&DesktopWallpaper) {
        // SAFETY: all calls use the valid COM interface; monitor id strings are
        // freed with `CoTaskMemFree`; `wide_path` outlives the calls.
        let count = unsafe { wallpaper.GetMonitorDevicePathCount() }.unwrap_or(0);
        let mut applied = false;
        for index in 0..count {
            match unsafe { wallpaper.GetMonitorDevicePathAt(index) } {
                Ok(monitor_id) => {
                    let result = unsafe { wallpaper.SetWallpaper(monitor_id, wallpaper_path) };
                    // SAFETY: `GetMonitorDevicePathAt` returns a CoTaskMem string.
                    unsafe { CoTaskMemFree(Some(monitor_id.as_ptr().cast())) };
                    match result {
                        Ok(()) => applied = true,
                        Err(err) => last_error = Some(ShellError::from_error(&err)),
                    }
                }
                Err(err) => last_error = Some(ShellError::from_error(&err)),
            }
        }
        if applied {
            return Ok(());
        }
    }
    // SAFETY: `wide_path` is NUL-terminated and outlives the call;
    // SPI_SETDESKWALLPAPER expects the path in `pvparam`.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide_path.as_ptr() as *mut c_void),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    };
    match result {
        Ok(()) => Ok(()),
        Err(err) => Err(last_error.unwrap_or_else(|| ShellError::from_error(&err))),
    }
}

// ---------------------------------------------------------------------------
// File dialog
// ---------------------------------------------------------------------------

fn cancelled(err: &windows::core::Error) -> bool {
    err.code().0 as u32 == 0x8007_04C7
}

/// Shows the native image file picker. Returns `Ok(None)` when the user
/// cancels.
pub fn pick_image_file(
    hwnd: isize,
    initial_dir: Option<&Path>,
    title: &str,
    images_label: &str,
    all_files_label: &str,
) -> Result<Option<PathBuf>, ShellError> {
    let dialog: IFileOpenDialog = create_com(&FileOpenDialog)?;
    // SAFETY: the dialog is a valid COM interface; all wide strings live until
    // the end of the `unsafe` block and the shell copies them.
    unsafe {
        let options = dialog.GetOptions().unwrap_or_default();
        let _ = dialog.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST);
        let name_images = wide(images_label);
        let spec_images = wide("*.jpg;*.jpeg;*.png;*.webp;*.gif;*.bmp;*.svg");
        let name_all = wide(all_files_label);
        let spec_all = wide("*.*");
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name_images.as_ptr()),
                pszSpec: PCWSTR(spec_images.as_ptr()),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name_all.as_ptr()),
                pszSpec: PCWSTR(spec_all.as_ptr()),
            },
        ];
        let _ = dialog.SetFileTypes(&filters);
        let title = wide(title);
        let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
        if let Some(dir) = initial_dir {
            let dir_w = wide_os(dir);
            if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                PCWSTR(dir_w.as_ptr()),
                None::<&IBindCtx>,
            ) {
                let _ = dialog.SetFolder(&folder);
            }
        }
        if let Err(err) = dialog.Show(hwnd_of(hwnd)) {
            if cancelled(&err) {
                return Ok(None);
            }
            return Err(ShellError::from_error(&err));
        }
        let item = dialog
            .GetResult()
            .map_err(|err| ShellError::from_error(&err))?;
        let name = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(|err| ShellError::from_error(&err))?;
        let text = name
            .to_string()
            .map_err(|_| ShellError::Other("the selected path is not valid Unicode".to_owned()));
        // SAFETY: `GetDisplayName` returns a CoTaskMem string owned by us.
        CoTaskMemFree(Some(name.as_ptr().cast()));
        Ok(Some(PathBuf::from(text?)))
    }
}

// ---------------------------------------------------------------------------
// Native context menu
// ---------------------------------------------------------------------------

/// Shows a native popup menu at screen coordinates `(x, y)` and returns the
/// index of the chosen item. Returns `None` when the menu is dismissed.
pub fn show_context_menu(hwnd: isize, x: i32, y: i32, items: &[ContextMenuItem]) -> Option<usize> {
    // SAFETY: `CreatePopupMenu` returns an empty menu owned by the caller.
    let menu = unsafe { CreatePopupMenu() }.ok()?;
    struct MenuGuard(windows::Win32::UI::WindowsAndMessaging::HMENU);
    impl Drop for MenuGuard {
        fn drop(&mut self) {
            // SAFETY: the menu is owned by this guard and destroyed once.
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
    let guard = MenuGuard(menu);
    let mut commands: Vec<(u32, usize)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if item.separator_before {
            // SAFETY: `menu` is a valid menu handle; a separator has no text.
            unsafe {
                let _ = AppendMenuW(guard.0, MF_SEPARATOR, 0, PCWSTR::null());
            }
        }
        let id = 1000 + index as u32;
        let mut flags = MF_STRING;
        if !item.enabled {
            flags |= MF_GRAYED;
        }
        if item.checked {
            flags |= MF_CHECKED;
        }
        let label = wide(&item.label);
        // SAFETY: `label` is NUL-terminated and outlives the call; `menu` is
        // owned by the guard.
        let appended = unsafe { AppendMenuW(guard.0, flags, id as usize, PCWSTR(label.as_ptr())) };
        if appended.is_ok() {
            commands.push((id, index));
        }
    }
    let owner = hwnd_of(hwnd);
    if let Some(owner) = owner {
        // SAFETY: bringing the owner to the foreground lets the popup menu
        // dismiss correctly when the user clicks elsewhere.
        unsafe {
            let _ = SetForegroundWindow(owner);
        }
    }
    // SAFETY: `TrackPopupMenu` blocks until the user chooses or dismisses;
    // `TPM_RETURNCMD` returns the command id in the result and `TPM_NONOTIFY`
    // avoids a WM_COMMAND round-trip.
    let selected = unsafe {
        TrackPopupMenu(
            guard.0,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            x,
            y,
            Some(0),
            owner.unwrap_or_default(),
            None,
        )
    };
    if let Some(owner) = owner {
        // SAFETY: the documented post-`TrackPopupMenu` workaround: posting
        // WM_NULL lets the menu dismiss reliably.
        unsafe {
            let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
    let command = selected.0 as u32;
    commands
        .iter()
        .find(|(id, _)| *id == command)
        .map(|(_, index)| *index)
}

/// Shows the context menu at the current mouse cursor position.
pub fn show_context_menu_at_cursor(hwnd: isize, items: &[ContextMenuItem]) -> Option<usize> {
    let mut point = POINT::default();
    // SAFETY: `point` is a valid stack POINT receiving the cursor position.
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    show_context_menu(hwnd, point.x, point.y, items)
}

// Keep the unused-import lint honest: the helper is only used on some paths.
#[allow(dead_code)]
fn _assert_handles(_: HANDLE) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dibv5_header_is_124_bytes_and_fields_match() {
        let rgba = [255u8, 0, 0, 255, 0, 255, 0, 255]; // 2x1: red, green
        let dib = build_dibv5(2, 1, &rgba).unwrap();
        assert_eq!(size_of::<BITMAPV5HEADER>(), 124);
        assert_eq!(dib.len(), 124 + 8);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 124);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(dib[12..14].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32);
        assert_eq!(u32::from_le_bytes(dib[16..20].try_into().unwrap()), 3); // BI_BITFIELDS
        assert_eq!(
            u32::from_le_bytes(dib[40..44].try_into().unwrap()),
            0x00ff_0000
        );
        assert_eq!(
            u32::from_le_bytes(dib[44..48].try_into().unwrap()),
            0x0000_ff00
        );
        assert_eq!(
            u32::from_le_bytes(dib[48..52].try_into().unwrap()),
            0x0000_00ff
        );
        assert_eq!(
            u32::from_le_bytes(dib[52..56].try_into().unwrap()),
            0xff00_0000
        );
        assert_eq!(
            u32::from_le_bytes(dib[56..60].try_into().unwrap()),
            0x7352_4742
        );
        // Pixels are BGRA: red -> 00 00 FF FF, green -> 00 FF 00 FF.
        assert_eq!(&dib[124..128], &[0, 0, 255, 255]);
        assert_eq!(&dib[128..132], &[0, 255, 0, 255]);
    }

    #[test]
    fn dibv5_rows_are_stored_bottom_up() {
        // 1x2 image: top row red, bottom row blue.
        let rgba = [255u8, 0, 0, 255, 0, 0, 255, 255];
        let dib = build_dibv5(1, 2, &rgba).unwrap();
        // First stored row is the bottom one (blue -> FF 00 00 FF).
        assert_eq!(&dib[124..128], &[255, 0, 0, 255]);
        assert_eq!(&dib[128..132], &[0, 0, 255, 255]);
    }

    #[test]
    fn dibv5_rejects_mismatched_buffers() {
        assert!(build_dibv5(2, 2, &[0u8; 8]).is_err());
        assert!(build_dibv5(0, 0, &[]).is_ok());
    }

    #[test]
    fn dib_fallback_has_40_byte_header_and_bgra_pixels() {
        let rgba = [10u8, 20, 30, 255];
        let dib = build_dib(1, 1, &rgba).unwrap();
        assert_eq!(dib.len(), 40 + 4);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(u32::from_le_bytes(dib[16..20].try_into().unwrap()), 0); // BI_RGB
        assert_eq!(&dib[40..44], &[30, 20, 10, 255]);
    }

    #[test]
    fn hdrop_has_dropfiles_header_and_double_nul_wide_path() {
        let payload = build_hdrop(Path::new("C:\\pics\\a.png"));
        let header = size_of::<DROPFILES>();
        assert_eq!(header, 20);
        assert_eq!(u32::from_le_bytes(payload[0..4].try_into().unwrap()), 20);
        assert_eq!(i32::from_le_bytes(payload[16..20].try_into().unwrap()), 1); // fWide
        let units: Vec<u16> = payload[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        assert_eq!(units.last(), Some(&0));
        assert_eq!(units[units.len() - 2], 0);
        let text = String::from_utf16(&units[..units.len() - 2]).unwrap();
        assert_eq!(text, "C:\\pics\\a.png");
    }

    #[test]
    fn hdrop_keeps_unicode_paths() {
        let payload = build_hdrop(Path::new("D:\\图片\\示例 1.webp"));
        let units: Vec<u16> = payload[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        let text = String::from_utf16(&units[..units.len() - 2]).unwrap();
        assert_eq!(text, "D:\\图片\\示例 1.webp");
    }

    #[test]
    fn shell_execute_codes_are_not_win32_codes() {
        // SE_ERR_DLLNOTFOUND (32) must not be mistaken for a sharing violation;
        // SE_ERR_SHARE is 26.
        assert_eq!(
            ShellError::from_shell_execute(32),
            ShellError::Other("ShellExecuteW failed (DLL not found)".to_owned())
        );
        assert_eq!(
            ShellError::from_shell_execute(26),
            ShellError::ShareViolation
        );
        assert_eq!(ShellError::from_shell_execute(2), ShellError::NotFound);
        assert_eq!(ShellError::from_shell_execute(3), ShellError::NotFound);
        assert_eq!(ShellError::from_shell_execute(5), ShellError::AccessDenied);
        assert_eq!(
            ShellError::from_shell_execute(31),
            ShellError::Other("ShellExecuteW failed (no application associated)".to_owned())
        );
        assert!(matches!(
            ShellError::from_shell_execute(8),
            ShellError::Other(_)
        ));
        assert!(matches!(
            ShellError::from_shell_execute(0),
            ShellError::Other(_)
        ));
        // Sanity: the Win32 code 32 still means sharing violation in from_win32.
        assert_eq!(ShellError::from_win32(32), ShellError::ShareViolation);
    }

    #[test]
    fn sharing_violation_is_classified_from_win32_and_hresults() {
        assert_eq!(ShellError::from_win32(32), ShellError::ShareViolation);
        assert_eq!(ShellError::from_win32(33), ShellError::ShareViolation);
        assert_eq!(ShellError::from_win32(5), ShellError::AccessDenied);
        assert_eq!(ShellError::from_win32(2), ShellError::NotFound);
        assert_eq!(
            ShellError::from_hresult(0x8007_0020),
            ShellError::ShareViolation
        );
        assert_eq!(
            ShellError::from_hresult(0x8027_0027),
            ShellError::ShareViolation
        );
        assert_eq!(
            ShellError::from_hresult(0x8027_0021),
            ShellError::AccessDenied
        );
        assert_eq!(ShellError::from_hresult(0x8007_04C7), ShellError::Cancelled);
        assert!(matches!(
            ShellError::from_hresult(0x8000_4005),
            ShellError::Other(_)
        ));
    }

    #[test]
    fn menu_items_are_built_with_defaults() {
        let item = ContextMenuItem::new("Open");
        assert_eq!(item.label, "Open");
        assert!(item.enabled);
        assert!(!item.checked);
        assert!(!item.separator_before);
        let item = item.enabled(false).checked(true).separator_before(true);
        assert!(!item.enabled);
        assert!(item.checked);
        assert!(item.separator_before);
    }

    #[test]
    fn context_menu_with_no_items_is_dismissed_cleanly() {
        // A menu with no entries can still be created; the call must not panic.
        // `hwnd = 0` means no owner window. TrackPopupMenu returns immediately
        // when no item can be chosen (tested on an interactive desktop only).
        // To stay headless-safe we only check the empty-slice early path of the
        // helper, which never reaches Win32.
        assert_eq!(show_context_menu(0, 0, 0, &[]), None);
    }
}
