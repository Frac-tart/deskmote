#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![cfg_attr(not(windows), allow(dead_code))]
#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod encoder;
mod fast;
#[cfg(windows)]
mod fast_media;
mod feature_logic;
#[cfg(windows)]
mod files;
#[cfg(windows)]
mod focus;
mod geometry;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod input;
mod protocol;
#[cfg(windows)]
mod transfers;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod video;
#[cfg(windows)]
mod video_scale;
#[cfg(windows)]
mod window_capture;
#[cfg(windows)]
fn main() {
    ui::run()
}
#[cfg(not(windows))]
fn main() {
    eprintln!("Windows required")
}
