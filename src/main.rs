// No console window: ClipZero runs in the system tray.
#![windows_subsystem = "windows"]

fn main() {
    std::process::exit(clipzero::app::run());
}
