#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod camera;
mod decoder;
mod i18n;
mod platform;
mod render;

use std::path::PathBuf;
use std::time::Instant;
use winit::event_loop::EventLoop;

fn main() {
    let process_start = Instant::now();
    let initial_file = std::env::args_os().nth(1).map(PathBuf::from);

    let event_loop = EventLoop::<app::AppEvent>::with_user_event()
        .build()
        .expect("Failed to create event loop");
    let proxy = event_loop.create_proxy();
    let mut app = app::WinPicApp::new(initial_file, proxy, process_start);

    if let Err(err) = event_loop.run_app(&mut app) {
        eprintln!("Event loop error: {err}");
    }
}
