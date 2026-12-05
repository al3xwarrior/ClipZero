//! Game detection: matches a window's process executable against the built-in
//! game list plus the user's custom games, minus exclusions.
//!
//! Detection is driven by foreground-window changes (see `app`), not polling,
//! and never touches the game process beyond reading its executable path.

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND},
        System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        UI::WindowsAndMessaging::{GetWindowTextW, GetWindowThreadProcessId},
    },
    core::PWSTR,
};

use crate::settings::Settings;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Game {
    pub name: String,
    /// Executable file name, matched case-insensitively (e.g. "cs2.exe").
    pub exe: String,
    /// For generic executables (e.g. javaw.exe): the window title must contain this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_contains: Option<String>,
}

pub struct Detector {
    games: Vec<Game>,
    excluded: Vec<String>,
}

/// The built-in game list (`games.json`).
pub fn builtin() -> Vec<Game> {
    serde_json::from_str(include_str!("games.json")).expect("games.json is valid")
}

impl Detector {
    pub fn new(settings: &Settings) -> Self {
        let builtin = builtin();
        // Custom entries come first so they can override built-in names.
        let games = settings.custom_games.iter().cloned().chain(builtin).collect();
        Self { games, excluded: settings.excluded_games.iter().map(|e| e.to_lowercase()).collect() }
    }

    /// Finds the game for an executable file name and window title.
    pub fn find(&self, exe: &str, title: &str) -> Option<&Game> {
        let exe = exe.to_lowercase();
        if self.excluded.contains(&exe) {
            return None;
        }
        let title = title.to_lowercase();
        self.games
            .iter()
            .find(|g| g.exe.to_lowercase() == exe && g.title_contains.as_ref().is_none_or(|t| title.contains(&t.to_lowercase())))
    }

    /// Returns the game and process id owning `hwnd`, if it is a known game.
    pub fn match_window(&self, hwnd: HWND) -> Option<(Game, u32)> {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 {
            return None;
        }
        let exe = process_exe(pid)?;
        let mut title = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, &mut title) } as usize;
        let found = self.find(&exe, &String::from_utf16_lossy(&title[..len])).map(|g| (g.clone(), pid));
        // The exe only: window titles (browser tabs, chats) stay out of the log.
        crate::log::debug(format_args!("foreground: {exe} -> {}", found.as_ref().map_or("not a game", |(g, _)| g.name.as_str())));
        found
    }
}

/// Programs with a visible main window, as (window title, executable), one per executable,
/// for "Add game". Leaves out ClipZero and Windows itself.
pub fn running_windows() -> Vec<(String, std::path::PathBuf)> {
    use windows::Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        UI::WindowsAndMessaging::{EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongW, GetWindowRect, IsWindowVisible, WS_EX_TOOLWINDOW},
    };
    use windows::core::BOOL;
    unsafe extern "system" fn each(hwnd: HWND, list: LPARAM) -> BOOL {
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(hwnd) };
        true.into()
    }
    let mut hwnds: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut hwnds as *mut _ as isize)) };
    let mut out: Vec<(String, std::path::PathBuf)> = Vec::new();
    for hwnd in hwnds {
        unsafe {
            let mut cloaked = 0u32;
            let mut rc = RECT::default();
            if !IsWindowVisible(hwnd).as_bool()
                || GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid())
                || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
                || (DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as _, 4).is_ok() && cloaked != 0)
                || GetWindowRect(hwnd, &mut rc).is_err()
                || rc.right - rc.left < 200
            {
                continue;
            }
        }
        let mut title = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, &mut title) } as usize;
        let title = String::from_utf16_lossy(&title[..len]);
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if title.trim().is_empty() || pid == std::process::id() {
            continue;
        }
        let Some(exe) = process_path(pid) else { continue };
        let name = exe.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()).to_lowercase() + "\\";
        let windows_dir = exe.to_string_lossy().to_lowercase().starts_with(&system_root);
        if windows_dir || ["explorer.exe", "applicationframehost.exe", "textinputhost.exe"].contains(&name.as_str()) || out.iter().any(|(_, e)| *e == exe) {
            continue;
        }
        out.push((title, exe));
    }
    out.sort_by_key(|(t, _)| t.to_lowercase());
    out
}

/// Executable file name of a process (e.g. "cs2.exe").
pub fn process_exe(pid: u32) -> Option<String> {
    process_path(pid)?.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Full path of a process's executable.
pub fn process_path(pid: u32) -> Option<std::path::PathBuf> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(process);
        if !ok {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_builtin_custom_title_and_exclusions() {
        let mut s = Settings::default();
        s.custom_games.push(Game { name: "Test Game".into(), exe: "ffplay.exe".into(), title_contains: None });
        let d = Detector::new(&s);
        assert_eq!(d.find("CS2.EXE", "").unwrap().name, "Counter-Strike 2");
        assert_eq!(d.find("ffplay.exe", "x").unwrap().name, "Test Game");
        assert!(d.find("javaw.exe", "Some IDE").is_none());
        assert_eq!(d.find("javaw.exe", "Minecraft 1.21").unwrap().name, "Minecraft");
        assert_eq!(d.find("javaw.exe", "Lunar Client 1.8.9 (v2.18.3)").unwrap().name, "Minecraft");
        assert!(d.find("Lunar Client.exe", "Lunar Client").is_none(), "the launcher itself is not the game");
        assert!(d.find("notepad.exe", "").is_none());

        s.excluded_games.push("CS2.exe".into());
        assert!(Detector::new(&s).find("cs2.exe", "").is_none());
    }
}
