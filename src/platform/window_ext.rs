use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

/// Query Windows registry for whether apps should use dark theme.
#[cfg(target_os = "windows")]
pub fn is_system_dark_mode() -> bool {
    // Explicit override for verification and for users who want a fixed
    // theme regardless of the Windows setting.
    if let Ok(value) = std::env::var("WINPIC_THEME") {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => return false,
            "dark" => return true,
            _ => {}
        }
    }
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;

    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `value` and `size` are valid stack locals matching RRF_RT_REG_DWORD.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if status.is_ok() { value == 0 } else { true }
}

#[cfg(not(target_os = "windows"))]
pub fn is_system_dark_mode() -> bool {
    true
}

/// Apply native Windows 10/11 dark titlebar and Win11 Mica backdrop attribute when supported.
#[cfg(target_os = "windows")]
pub fn configure_native_window(window: &Window, dark_mode: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DWM_SYSTEMBACKDROP_TYPE, DWMSBT_MAINWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
        DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
    };

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);

    let dark: i32 = i32::from(dark_mode);
    // SAFETY: `hwnd` is a valid Win32 window handle obtained from winit, and `dark` is a 4-byte BOOL.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of::<i32>() as u32,
        );

        let backdrop: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_MAINWINDOW;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&raw const backdrop).cast(),
            std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        );
    }
}

#[cfg(not(target_os = "windows"))]
pub fn configure_native_window(_window: &Window, _dark_mode: bool) {}
