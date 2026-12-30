//! The same program without a black console window, for double-clicking.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    partyline::cli::main(show_error)
}

/// There is no console to write to, so a problem gets its own small window.
#[cfg(windows)]
fn show_error(problem: &str) {
    use std::ffi::c_void;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(owner: *mut c_void, text: *const u16, title: *const u16, kind: u32) -> i32;
    }
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, title) = (wide(problem), wide("Partyline"));
    const ICON_ERROR: u32 = 0x10;
    // Both texts end in a zero and live until the call returns.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            ICON_ERROR,
        )
    };
}

#[cfg(not(windows))]
fn show_error(problem: &str) {
    eprintln!("{problem}");
}
