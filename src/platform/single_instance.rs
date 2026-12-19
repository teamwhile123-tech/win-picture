//! Single-instance guard and command-line path forwarding.
//!
//! When the `single_instance` preference is enabled, the first process claims a
//! per-session named mutex (`Local\<name>`) and starts a named-pipe listener
//! (`\\.\pipe\<name>.s<session>`). A second process sees `ERROR_ALREADY_EXISTS`, sends
//! its initial path through the pipe and exits immediately.
//!
//! Protocol: one client connection carries exactly one message. The client
//! writes the raw UTF-8 path bytes (zero bytes when no path was given) and
//! closes the handle; the server reads until end-of-stream. An empty message
//! is delivered to the callback as an empty [`PathBuf`] so the running
//! instance can bring its window to the front.
//!
//! The mutex handle returned by [`try_acquire`] must stay alive for the whole
//! process lifetime: dropping it releases the guard and lets another instance
//! start. The listener thread runs detached until the process exits.

#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_CONNECTED,
    GENERIC_WRITE, GetLastError, HANDLE,
};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    PIPE_ACCESS_INBOUND, ReadFile, WriteFile,
};
#[cfg(windows)]
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
#[cfg(windows)]
use windows::Win32::System::Threading::CreateMutexW;
#[cfg(windows)]
use windows::core::{HRESULT, PCWSTR};

#[cfg(windows)]
use crate::trace;

/// Maximum payload accepted from one client, in bytes.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// Number of attempts the client makes to open the server pipe.
///
/// 50 attempts x 20 ms = 1 s covers a slow first start and a server that is
/// still finishing the previous client (the listener serves one client at a
/// time).
#[cfg(windows)]
const CONNECT_ATTEMPTS: u32 = 50;

/// Delay between two client connection attempts.
#[cfg(windows)]
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(20);

/// Owns the named-mutex handle that marks this process as the single instance.
///
/// The handle is closed on drop, which releases the mutex.
pub struct SingleInstance {
    #[cfg(windows)]
    handle: HANDLE,
}

// SAFETY: a Win32 mutex handle is a kernel object handle that can be used and
// closed from any thread. `SingleInstance` has exclusive ownership of the
// handle, so moving it between threads is sound.
#[cfg(windows)]
unsafe impl Send for SingleInstance {}

#[cfg(windows)]
impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is a valid mutex handle returned by
        // `CreateMutexW` and is not closed anywhere else; `Drop` runs once.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

/// Result of [`try_acquire`].
pub enum Acquire {
    /// This process created the mutex and is the single instance.
    First(SingleInstance),
    /// Another process already owns the mutex.
    Existing,
}

/// Builds the mutex name in the per-session `Local\` namespace.
fn mutex_name(name: &str) -> String {
    format!("Local\\{name}")
}

/// Returns the current logon session id, or 0 when Windows cannot report it.
#[cfg(windows)]
fn current_session_id() -> u32 {
    let mut session = 0u32;
    // SAFETY: `session` is a valid out-pointer; `GetCurrentProcessId` has no
    // preconditions and the call only reads the session id.
    let ok = unsafe {
        windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            windows::Win32::System::Threading::GetCurrentProcessId(),
            &mut session,
        )
    };
    if ok.is_ok() { session } else { 0 }
}

/// Builds the named-pipe path for the listener.
///
/// Named pipes live in the machine-global `\\.\pipe\` namespace, while the
/// mutex lives in the per-session `Local\` namespace. The session id is part
/// of the pipe name so two sessions (RDP, fast user switching) never collide:
/// each session gets its own mutex and its own pipe.
fn pipe_name(name: &str) -> String {
    #[cfg(windows)]
    {
        format!("\\\\.\\pipe\\{name}.s{}", current_session_id())
    }
    #[cfg(not(windows))]
    {
        format!("\\\\.\\pipe\\{name}")
    }
}

/// Encodes an optional path into the UTF-8 payload sent over the pipe.
///
/// `None` and an empty path both produce an empty payload; non-Unicode
/// sequences are replaced lossily rather than dropped.
fn encode_path(path: Option<&Path>) -> Vec<u8> {
    match path {
        Some(path) => path.to_string_lossy().into_owned().into_bytes(),
        None => Vec::new(),
    }
}

/// Decodes a pipe payload into a path; an empty payload maps to an empty path.
fn decode_path(payload: &[u8]) -> PathBuf {
    if payload.is_empty() {
        return PathBuf::new();
    }
    PathBuf::from(String::from_utf8_lossy(payload).into_owned())
}

/// Tries to become the single instance for `name`.
///
/// Creates the named mutex `Local\<name>`. Returns [`Acquire::Existing`] when
/// another process already holds the mutex, and [`Acquire::First`] (owning the
/// handle) when this call created it. A mutex left behind by a crashed process
/// disappears automatically once its last handle is closed by the kernel.
pub fn try_acquire(name: &str) -> Result<Acquire, String> {
    #[cfg(windows)]
    {
        let wide = wide_null(&mutex_name(name));
        // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that outlives the
        // call, and a null security descriptor requests the default DACL.
        let handle = match unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) } {
            Ok(handle) => handle,
            Err(err) => return Err(format!("CreateMutexW failed: {err}")),
        };
        // Read the error code immediately: the `windows` wrapper only calls
        // `GetLastError` on failure, so on success this value still belongs to
        // `CreateMutexW`, which sets `ERROR_ALREADY_EXISTS` when the named
        // mutex already existed.
        // SAFETY: `GetLastError` has no preconditions.
        let last_error = unsafe { GetLastError() };
        if last_error == ERROR_ALREADY_EXISTS {
            // SAFETY: `handle` is a valid handle returned by `CreateMutexW` and
            // is not used again.
            let _ = unsafe { CloseHandle(handle) };
            return Ok(Acquire::Existing);
        }
        Ok(Acquire::First(SingleInstance { handle }))
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Ok(Acquire::First(SingleInstance {}))
    }
}

/// Forwards an optional path to the running instance's pipe `\\.\pipe\<name>`.
///
/// The path is sent as UTF-8 bytes; `None` (or an empty path) sends an empty
/// message. The client retries briefly (10 attempts, 20 ms apart) so a
/// listener that is still starting up, or still finishing the previous client,
/// can be reached. Returns `true` only when the whole message was written.
pub fn forward_open(name: &str, path: Option<&Path>) -> bool {
    #[cfg(windows)]
    {
        let pipe = wide_null(&pipe_name(name));
        let payload = encode_path(path);
        for attempt in 0..CONNECT_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(CONNECT_RETRY_DELAY);
            }
            // SAFETY: `pipe` is a NUL-terminated UTF-16 name that outlives the
            // call; no security attributes or template file are needed for a
            // client pipe handle.
            let handle = match unsafe {
                CreateFileW(
                    PCWSTR(pipe.as_ptr()),
                    GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            } {
                Ok(handle) => handle,
                Err(err) => {
                    trace::log(format!(
                        "single-instance: pipe open attempt {}/{} failed: {err}",
                        attempt + 1,
                        CONNECT_ATTEMPTS
                    ));
                    continue;
                }
            };
            let sent = write_payload(handle, &payload);
            // SAFETY: `handle` is a valid pipe handle returned by `CreateFileW`
            // and is not used after this call.
            let _ = unsafe { CloseHandle(handle) };
            if sent {
                return true;
            }
            trace::log(format!(
                "single-instance: pipe write attempt {}/{} failed",
                attempt + 1,
                CONNECT_ATTEMPTS
            ));
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = (name, path);
        false
    }
}

/// Spawns the detached pipe listener for `name`.
///
/// The thread loops `CreateNamedPipeW` / `ConnectNamedPipe` / `ReadFile` /
/// `DisconnectNamedPipe` / `CloseHandle` and invokes `on_path` on the listener
/// thread for every received message. An empty message is delivered as
/// `PathBuf::new()`. The thread never exits until the process ends. Call this
/// once, after [`try_acquire`] returned [`Acquire::First`].
pub fn spawn_listener(name: &str, on_path: impl Fn(PathBuf) + Send + 'static) {
    #[cfg(windows)]
    {
        let pipe = wide_null(&pipe_name(name));
        let spawned = std::thread::Builder::new()
            .name("winpic-single-instance".into())
            .spawn(move || listener_loop(&pipe, on_path));
        if let Err(err) = spawned {
            trace::log(format!(
                "single-instance: failed to spawn listener thread: {err}"
            ));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (name, on_path);
    }
}

/// Converts a string into a NUL-terminated UTF-16 buffer.
#[cfg(windows)]
fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns `true` when `err` carries the given Win32 error code.
#[cfg(windows)]
fn is_win32_error(
    err: &windows::core::Error,
    code: windows::Win32::Foundation::WIN32_ERROR,
) -> bool {
    err.code() == HRESULT::from_win32(code.0)
}

/// Writes the complete payload to a connected pipe handle.
///
/// `WriteFile` may write fewer bytes than requested, so loop until everything
/// is sent. An empty payload needs no write at all: closing the handle signals
/// end-of-message to the server.
#[cfg(windows)]
fn write_payload(pipe: HANDLE, payload: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset < payload.len() {
        let mut written: u32 = 0;
        // SAFETY: `pipe` is a valid handle opened for writing by the caller;
        // `payload[offset..]` is a readable slice and `written` is a valid
        // out-pointer for the duration of the call.
        match unsafe { WriteFile(pipe, Some(&payload[offset..]), Some(&mut written), None) } {
            Ok(()) if written > 0 => offset += written as usize,
            Ok(()) => return false,
            Err(err) => {
                trace::log(format!("single-instance: WriteFile failed: {err}"));
                return false;
            }
        }
    }
    true
}

/// Server loop running on the detached listener thread.
#[cfg(windows)]
fn listener_loop(pipe: &[u16], on_path: impl Fn(PathBuf)) {
    let mut buffer = vec![0u8; MAX_MESSAGE_BYTES];
    loop {
        // SAFETY: `pipe` is a NUL-terminated UTF-16 name that outlives the
        // call; a null security descriptor requests the default DACL.
        let server = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe.as_ptr()),
                PIPE_ACCESS_INBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            )
        };
        if server.is_invalid() {
            // SAFETY: `GetLastError` has no preconditions.
            let code = unsafe { GetLastError() };
            trace::log(format!(
                "single-instance: CreateNamedPipeW failed (error {})",
                code.0
            ));
            // Never give up: another process may still hold the pipe name, or
            // the system may be temporarily out of resources.
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }

        // SAFETY: `server` is a valid pipe handle created above; a blocking
        // `ConnectNamedPipe` waits for one client and does not touch `buffer`.
        let connected = match unsafe { ConnectNamedPipe(server, None) } {
            Ok(()) => true,
            Err(err) => {
                // A client may connect (and even close) between CreateNamedPipeW
                // and ConnectNamedPipe; both cases mean the client is already
                // there and the pipe can be read.
                let already_connected = is_win32_error(&err, ERROR_PIPE_CONNECTED)
                    || is_win32_error(&err, ERROR_NO_DATA);
                if !already_connected {
                    trace::log(format!("single-instance: ConnectNamedPipe failed: {err}"));
                }
                already_connected
            }
        };

        if connected {
            let mut payload: Vec<u8> = Vec::new();
            let mut overflow = false;
            loop {
                let mut read: u32 = 0;
                // SAFETY: `server` is a connected pipe handle and `buffer` is a
                // writable slice of MAX_MESSAGE_BYTES bytes; `read` is a valid
                // out-pointer for the duration of the call.
                let result =
                    unsafe { ReadFile(server, Some(buffer.as_mut_slice()), Some(&mut read), None) };
                match result {
                    Ok(()) => {}
                    Err(err) => {
                        // The writer closing the handle ends the message; some
                        // Windows versions report ERROR_NO_DATA instead.
                        let end_of_message = is_win32_error(&err, ERROR_BROKEN_PIPE)
                            || is_win32_error(&err, ERROR_NO_DATA);
                        if !end_of_message {
                            trace::log(format!("single-instance: ReadFile failed: {err}"));
                        }
                        break;
                    }
                }
                if read == 0 {
                    break;
                }
                let read = read as usize;
                if payload.len() + read > MAX_MESSAGE_BYTES {
                    overflow = true;
                    break;
                }
                payload.extend_from_slice(&buffer[..read]);
            }
            if overflow {
                trace::log("single-instance: message exceeds 64 KiB; dropped");
            } else {
                let path = decode_path(&payload);
                trace::log(format!("single-instance: received path {path:?}"));
                // Isolate the listener from a panicking callback so the next
                // client can still be served.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    on_path(path);
                }));
                if outcome.is_err() {
                    trace::log("single-instance: path callback panicked");
                }
            }
        }

        // SAFETY: `server` is a valid pipe handle; disconnecting an unconnected
        // pipe merely returns an error that is ignored.
        let _ = unsafe { DisconnectNamedPipe(server) };
        // SAFETY: `server` is a valid handle returned by `CreateNamedPipeW` and
        // is not used after this call.
        let _ = unsafe { CloseHandle(server) };
        if !connected {
            // Avoid a tight create/fail loop on unexpected connect errors.
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutex_name_uses_local_namespace() {
        assert_eq!(
            mutex_name("WinPic.SingleInstance"),
            "Local\\WinPic.SingleInstance"
        );
        assert_eq!(mutex_name("demo"), "Local\\demo");
    }

    #[test]
    fn pipe_name_is_session_scoped() {
        let name = pipe_name("WinPic.SingleInstance");
        let session = current_session_id();
        assert_eq!(
            name,
            format!("\\\\.\\pipe\\WinPic.SingleInstance.s{session}")
        );
        assert!(name.starts_with("\\\\.\\pipe\\WinPic.SingleInstance.s"));
        assert!(name.ends_with(&format!(".s{session}")));
        // The pipe must not be the unscoped machine-global name.
        assert_ne!(name, "\\\\.\\pipe\\WinPic.SingleInstance");
    }

    #[test]
    fn encode_none_and_empty_path_produce_empty_payload() {
        assert!(encode_path(None).is_empty());
        assert!(encode_path(Some(Path::new(""))).is_empty());
    }

    #[test]
    fn encode_decode_round_trip_unicode_path() {
        let path = Path::new("D:\\图片\\相册 2026\\示例.webp");
        let bytes = encode_path(Some(path));
        assert_eq!(bytes, path.to_string_lossy().as_bytes());
        assert_eq!(decode_path(&bytes).as_path(), path);
    }

    #[test]
    fn decode_empty_payload_is_empty_path() {
        assert_eq!(decode_path(&[]), PathBuf::new());
    }

    #[test]
    fn decode_invalid_utf8_is_lossy_and_does_not_panic() {
        let decoded = decode_path(&[0xFF, 0xFE, b'a']);
        assert!(decoded.to_string_lossy().ends_with('a'));
    }
}
