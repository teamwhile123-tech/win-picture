#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cache;
mod camera;
mod color;
mod config;
mod decoder;
mod exif;
mod fs;
mod histogram;
mod i18n;
mod memory;
mod ops;
mod platform;
mod render;
mod session;
mod thumbs;
mod trace;
mod ui;

use std::path::PathBuf;
use std::time::Instant;
use winit::event_loop::EventLoop;

/// Per-session mutex / pipe name used when `single_instance = true`.
const SINGLE_INSTANCE_NAME: &str = "WinPic.SingleInstance";

fn main() {
    let process_start = Instant::now();
    let mut args = std::env::args_os().skip(1);
    let first = args.next();

    // Maintenance flags for file association management (used by scripts and
    // the README); they exit without opening a window.
    if let Some(flag) = first.as_deref().and_then(|arg| arg.to_str()) {
        match flag {
            "--register-association" => {
                let code = match platform::assoc::register() {
                    Ok(()) => 0,
                    Err(err) => {
                        trace::log(format!("register association failed: {err}"));
                        1
                    }
                };
                std::process::exit(code);
            }
            "--unregister-association" => {
                let code = match platform::assoc::unregister() {
                    Ok(()) => 0,
                    Err(err) => {
                        trace::log(format!("unregister association failed: {err}"));
                        1
                    }
                };
                std::process::exit(code);
            }
            _ => {}
        }
    }

    let initial_file = first.map(PathBuf::from);
    let config = config::Config::load();
    // M5b: colour management switch for the decode workers.
    color::set_enabled(config.color_management);

    // Single-instance mode is opt-in (`single_instance = true` in config.toml).
    // The default keeps every launch as an independent window.
    let mut single_instance_guard = None;
    if config.single_instance {
        match platform::single_instance::try_acquire(SINGLE_INSTANCE_NAME) {
            Ok(platform::single_instance::Acquire::First(guard)) => {
                single_instance_guard = Some(guard);
            }
            Ok(platform::single_instance::Acquire::Existing) => {
                let forwarded = platform::single_instance::forward_open(
                    SINGLE_INSTANCE_NAME,
                    initial_file.as_deref(),
                );
                trace::log(format!(
                    "single instance: forwarded open request (success={forwarded}); exiting"
                ));
                return;
            }
            Err(err) => {
                // Never block startup because the guard could not be created.
                trace::log(format!("single instance unavailable: {err}"));
            }
        }
    }

    let event_loop = EventLoop::<app::AppEvent>::with_user_event()
        .build()
        .expect("Failed to create event loop");
    let proxy = event_loop.create_proxy();
    if config.single_instance && single_instance_guard.is_some() {
        let listener_proxy = proxy.clone();
        platform::single_instance::spawn_listener(SINGLE_INSTANCE_NAME, move |path| {
            let event = if path.as_os_str().is_empty() {
                app::AppEvent::Activate
            } else {
                app::AppEvent::OpenPath(path)
            };
            let _ = listener_proxy.send_event(event);
        });
    }
    let mut app = app::WinPicApp::new(
        initial_file,
        proxy,
        process_start,
        config,
        single_instance_guard,
    );

    if let Err(err) = event_loop.run_app(&mut app) {
        eprintln!("Event loop error: {err}");
    }
}
