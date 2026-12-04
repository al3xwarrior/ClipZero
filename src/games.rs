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
        self.find(&exe, &String::from_utf16_lossy(&title[..len])).map(|g| (g.clone(), pid))
    }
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
        assert!(d.find("notepad.exe", "").is_none());

        s.excluded_games.push("CS2.exe".into());
        assert!(Detector::new(&s).find("cs2.exe", "").is_none());
    }
}
