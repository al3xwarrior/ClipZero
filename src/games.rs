//! Game detection: matches a window's process executable against the user's
//! custom games and the built-in list, then Windows' own game list and anything
//! a game launcher installed, minus exclusions and launcher tools that aren't games.
//!
//! Detection is driven by foreground-window changes (see `app`), not polling,
//! and never touches the game process beyond reading its executable path.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HWND},
        System::{
            Registry::{HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW},
            Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        },
        UI::WindowsAndMessaging::{GetWindowTextW, GetWindowThreadProcessId},
    },
    core::{PCWSTR, PWSTR, w},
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
    /// Names games were recorded under before (`Settings::game_paths`), so a detected game keeps its name and clips folder.
    known: Vec<(String, PathBuf)>,
}

/// Folders game launchers install games into (lowercase, `/` separators). A game is the
/// folder right after one of these, with the exe somewhere inside it.
const LAUNCHER_DIRS: &[&str] = &[
    "/steamapps/common/",
    "/epic games/",
    "/ea games/",
    "/origin games/",
    "/gog galaxy/games/",
    "/gog games/",
    "/ubisoft game launcher/games/",
    "/xboxgames/",
    "/riot games/",
    "/amazon games/library/",
    "/rockstar games/",
    "/itch/apps/",
];

/// Install folders (lowercase prefixes) that launchers fill with tools, not games.
const NOT_GAME_FOLDERS: &[&str] = &[
    "wallpaper_engine",
    "lossless scaling",
    "soundpad",
    "steamvr",
    "steamworks shared",
    "steam controller configs",
    "steamlinuxruntime",
    "proton",
    "blender",
    "obs studio",
    "vtube studio",
    "fpsvr",
    "ovr advanced settings",
    "virtual desktop",
    "aseprite",
    "krita",
    "godot engine",
    "gamemaker",
    "rpg maker",
    "sourcefilmmaker",
    "social club",
    "riot client",
    "epic online services",
    "ue_",
];

/// Parts of executable names (lowercase) that are never the game itself.
const NOT_GAME_EXE_PARTS: &[&str] = &[
    "launcher",
    "crashhandler",
    "crashreport",
    "crashpad",
    "crashsender",
    "bugsplat",
    "bssndrpt",
    "leagueclient",
    "setup",
    "installer",
    "unins",
    "redist",
    "updater",
    "patcher",
    "anticheat",
    "unrealeditor",
    "robloxstudio",
    "dowser",
];

/// Runtimes that host games and non-games alike: only the built-in title rules (Minecraft) match them.
const NOT_GAME_EXES: &[&str] = &["java.exe", "javaw.exe"];

/// The built-in game list (`games.json`).
pub fn builtin() -> Vec<Game> {
    serde_json::from_str(include_str!("games.json")).expect("games.json is valid")
}

impl Detector {
    pub fn new(settings: &Settings) -> Self {
        let builtin = builtin();
        // Custom entries come first so they can override built-in names.
        let games = settings.custom_games.iter().cloned().chain(builtin).collect();
        let known = settings.game_paths.iter().map(|(n, p)| (n.clone(), p.clone())).collect();
        Self { games, excluded: settings.excluded_games.iter().map(|e| e.to_lowercase()).collect(), known }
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
        let path = process_path(pid)?;
        let mut title = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, &mut title) } as usize;
        let found = self.detect(&path, &String::from_utf16_lossy(&title[..len]), in_windows_game_list).map(|g| (g, pid));
        // The exe only: window titles (browser tabs, chats) stay out of the log.
        let exe = path.file_name().unwrap_or_default().to_string_lossy();
        crate::log::debug(format_args!("foreground: {exe} -> {}", found.as_ref().map_or("not a game", |(g, _)| g.name.as_str())));
        found
    }

    /// The game a running executable belongs to: the user's and built-in lists first, then
    /// Windows' game list or a launcher's install folder, minus exclusions and launcher tools.
    fn detect(&self, path: &Path, title: &str, in_windows_list: impl Fn(&Path) -> bool) -> Option<Game> {
        let exe = path.file_name()?.to_string_lossy().into_owned();
        if let Some(g) = self.find(&exe, title) {
            return Some(g.clone());
        }
        if self.excluded.contains(&exe.to_lowercase()) || not_a_game(path) {
            return None;
        }
        if launcher_folder(path).is_none() && !in_windows_list(path) {
            return None;
        }
        Some(Game { name: self.auto_name(path), exe, title_contains: None })
    }

    /// A name for a detected game: the one it was recorded under before, else the launcher's
    /// name for it, its install folder, or the exe's name.
    fn auto_name(&self, path: &Path) -> String {
        if let Some((name, _)) = self.known.iter().find(|(_, p)| p.as_os_str().eq_ignore_ascii_case(path.as_os_str())) {
            return name.clone();
        }
        let stem = || path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        // Epic can suffix install folders ("MakeWaybd5d1" for "Make Way.exe"): then the exe's name reads better.
        let squash = |s: &str| s.replace(' ', "").to_lowercase();
        let suffixed = |f: &String| {
            let (f, s) = (squash(f), squash(&stem()));
            f.strip_prefix(&s).is_some_and(|rest| (1..=6).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_alphanumeric()) && rest.chars().any(|c| c.is_ascii_digit()))
        };
        let folder = launcher_folder(path).map(|(_, f)| f).filter(|f| !suffixed(f));
        let name = steam_name(path).or_else(|| epic_name(path)).or(folder).unwrap_or_else(stem);
        let name = name.replace(['™', '®', '©'], "").trim().to_string();
        if name.is_empty() { stem() } else { name }
    }
}

/// (Path up to and including the launcher folder, the game's install folder), with `/` separators.
fn launcher_folder(path: &Path) -> Option<(String, String)> {
    let s = path.to_string_lossy().replace('\\', "/");
    // ASCII lowercase keeps byte offsets, so they index `s` too.
    let lower = s.to_ascii_lowercase();
    LAUNCHER_DIRS.iter().find_map(|dir| {
        let start = lower.find(dir)? + dir.len();
        let (folder, rest) = s[start..].split_once('/')?;
        (!folder.is_empty() && !rest.is_empty()).then(|| (s[..start].to_string(), folder.to_string()))
    })
}

/// Tools, helpers and runtimes that launchers install or Windows lists, which aren't games.
fn not_a_game(path: &Path) -> bool {
    let exe = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    NOT_GAME_EXES.contains(&exe.as_str())
        || NOT_GAME_EXE_PARTS.iter().any(|part| exe.contains(part))
        || launcher_folder(path).is_some_and(|(_, folder)| {
            // "Launcher" anywhere: Epic's and Rockstar's "Launcher", Xbox's "Minecraft Launcher".
            let folder = folder.to_lowercase();
            folder.contains("launcher") || NOT_GAME_FOLDERS.iter().any(|f| folder.starts_with(f))
        })
}

/// Steam's store name for a game in a Steam library, from the library's appmanifest files.
fn steam_name(path: &Path) -> Option<String> {
    let (root, folder) = launcher_folder(path)?;
    if !root.to_ascii_lowercase().ends_with("/steamapps/common/") {
        return None;
    }
    let steamapps = &root[..root.len() - "common/".len()];
    std::fs::read_dir(steamapps).ok()?.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".acf")).find_map(|e| {
        let text = std::fs::read_to_string(e.path()).ok()?;
        // Lines look like: "installdir"		"PVZGW2"
        let field = |key: &str| {
            text.lines().find_map(|l| {
                let parts: Vec<&str> = l.split('"').collect();
                (parts.len() >= 4 && parts[1].eq_ignore_ascii_case(key)).then(|| parts[3].to_string())
            })
        };
        field("installdir").filter(|d| d.eq_ignore_ascii_case(&folder)).and_then(|_| field("name"))
    })
}

/// The Epic Games launcher's name for a game it installed, from its install manifests.
fn epic_name(path: &Path) -> Option<String> {
    let dir = PathBuf::from(std::env::var_os("ProgramData")?).join(r"Epic\EpicGamesLauncher\Data\Manifests");
    let exe = path.to_string_lossy().to_lowercase();
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let item: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok()?;
        let location = item["InstallLocation"].as_str()?.trim_end_matches(['\\', '/']).to_lowercase();
        if location.is_empty() || !exe.starts_with(&format!("{location}\\")) {
            return None;
        }
        item["DisplayName"].as_str().map(str::to_string)
    })
}

/// Whether Windows recognised `path` as a game: Game Bar's list in HKCU\System\GameConfigStore\Children,
/// filled from Microsoft's game catalogue and "Remember this is a game". Undocumented, so any failure is "no".
fn in_windows_game_list(path: &Path) -> bool {
    let target = path.to_string_lossy().to_lowercase();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!(r"System\GameConfigStore\Children"), None, KEY_READ, &mut key) != ERROR_SUCCESS {
            return false;
        }
        let mut found = false;
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, i, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None) != ERROR_SUCCESS {
                break;
            }
            let mut value = [0u16; 1024];
            let mut bytes = size_of_val(&value) as u32;
            if RegGetValueW(key, PCWSTR(name.as_ptr()), w!("MatchedExeFullPath"), RRF_RT_REG_SZ, None, Some(value.as_mut_ptr().cast()), Some(&mut bytes)) == ERROR_SUCCESS {
                let chars = (bytes as usize / 2).saturating_sub(1); // without the terminating NUL
                if String::from_utf16_lossy(&value[..chars]).to_lowercase() == target {
                    found = true;
                    break;
                }
            }
        }
        let _ = RegCloseKey(key);
        found
    }
}

/// Programs with a visible main window, as (window title, executable, window), one per executable,
/// for "Add game" and switching the recorded program. Leaves out ClipZero and Windows itself.
pub fn running_windows() -> Vec<(String, std::path::PathBuf, isize)> {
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
    let mut out: Vec<(String, std::path::PathBuf, isize)> = Vec::new();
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
        if windows_dir || ["explorer.exe", "applicationframehost.exe", "textinputhost.exe"].contains(&name.as_str()) || out.iter().any(|(_, e, _)| *e == exe) {
            continue;
        }
        out.push((title, exe, hwnd.0 as isize));
    }
    out.sort_by_key(|(t, _, _)| t.to_lowercase());
    out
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
        assert_eq!(d.find("ROBLOXPLAYERBETA.EXE", "").unwrap().name, "Roblox");
        assert_eq!(d.find("ffplay.exe", "x").unwrap().name, "Test Game");
        assert!(d.find("javaw.exe", "Some IDE").is_none());
        assert_eq!(d.find("javaw.exe", "Minecraft 1.21").unwrap().name, "Minecraft");
        assert_eq!(d.find("javaw.exe", "Lunar Client 1.8.9 (v2.18.3)").unwrap().name, "Minecraft");
        assert!(d.find("Lunar Client.exe", "Lunar Client").is_none(), "the launcher itself is not the game");
        assert!(d.find("notepad.exe", "").is_none());

        s.excluded_games.push("RobloxPlayerBeta.exe".into());
        assert!(Detector::new(&s).find("robloxplayerbeta.exe", "").is_none());
    }

    #[test]
    fn detects_launcher_and_windows_listed_games_but_not_tools() {
        let no = |_: &Path| false;
        let mut s = Settings::default();
        let d = Detector::new(&s);
        let name = |p: &str, listed: bool| d.detect(Path::new(p), "", |_: &Path| listed).map(|g| g.name);

        // Launcher folders, on any drive, named after the install folder when no manifest names it.
        assert_eq!(name(r"D:\SteamLibrary\steamapps\common\Some Indie\bin\Game.exe", false).as_deref(), Some("Some Indie"));
        assert_eq!(name(r"C:\Program Files\EA Games\PVZ Battle for Neighborville\PVZBattleforNeighborville.exe", false).as_deref(), Some("PVZ Battle for Neighborville"));
        assert_eq!(name(r"C:\XboxGames\Halo Infinite\Content\HaloInfinite.exe", false).as_deref(), Some("Halo Infinite"));
        assert_eq!(name(r"C:\Riot Games\VALORANT\live\VALORANT.exe", false).as_deref(), Some("VALORANT"));
        assert_eq!(name(r"C:\Riot Games\League of Legends\Game\League of Legends.exe", false).as_deref(), Some("League of Legends"));
        assert_eq!(name(r"C:\Program Files\Epic Games\MakeWaybd5d1\Make Way.exe", false).as_deref(), Some("Make Way"), "Epic's folder suffix");
        assert_eq!(name(r"C:\Program Files (x86)\Steam\steamapps\common\Geometry Dash Clone\GeometryDash.exe", false).as_deref(), Some("Geometry Dash Clone"));
        // Windows' game list, outside any launcher: named after the exe.
        assert_eq!(name(r"C:\Users\x\AppData\Roaming\Hytale\Client\HytaleClient.exe", true).as_deref(), Some("HytaleClient"));
        assert_eq!(name(r"C:\Tools\notepad.exe", false), None, "neither listed nor launcher-installed");
        assert_eq!(name(r"C:\Games\steamapps\common\Loose.exe", false), None, "an exe must sit inside an install folder");

        // Launcher tools, helpers and runtimes are never games, even when Windows lists them.
        for tool in [
            r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\Lossless Scaling\LosslessScaling.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\SteamVR\bin\win64\vrmonitor.exe",
            r"C:\Program Files (x86)\Epic Games\Launcher\Portal\Binaries\Win64\EpicGamesLauncher.exe",
            r"C:\Program Files\Epic Games\UE_5.8\Engine\Binaries\Win64\UnrealEditor.exe",
            r"C:\Riot Games\Riot Client\RiotClientServices.exe",
            r"C:\Riot Games\League of Legends\LeagueClientUx.exe",
            r"C:\XboxGames\Minecraft Launcher\Content\Minecraft.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\Chivalry 2\TBL\Binaries\Win64\BugSplatHD64.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\Cyberpunk 2077\REDprelauncher.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\Some Game\UnityCrashHandler64.exe",
            r"C:\Users\x\AppData\Local\Roblox\Versions\v1\RobloxStudioBeta.exe",
            r"C:\Users\x\AppData\Roaming\PrismLauncher\java\bin\javaw.exe",
        ] {
            assert_eq!(name(tool, true), None, "{tool}");
        }

        // Exclusions apply to detected games, and a game keeps the name it was recorded under.
        let gw2 = r"C:\Program Files (x86)\Steam\steamapps\common\PVZGW2\GW2.Main_Win64_Retail.exe";
        s.game_paths.insert("Garden Warfare 2".into(), gw2.to_uppercase().into());
        assert_eq!(Detector::new(&s).detect(Path::new(gw2), "", no).unwrap().name, "Garden Warfare 2");
        s.excluded_games.push("gw2.main_win64_retail.exe".into());
        assert!(Detector::new(&s).detect(Path::new(gw2), "", no).is_none());
    }

    #[test]
    fn names_steam_games_from_their_manifest() {
        let lib = std::env::temp_dir().join(format!("clipzero_steam_{}", std::process::id()));
        let game = lib.join(r"steamapps\common\PVZGW2");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(lib.join(r"steamapps\appmanifest_1.acf"), "\"AppState\"\n{\n\t\"name\"\t\t\"Other\"\n\t\"installdir\"\t\t\"Other\"\n}\n").unwrap();
        std::fs::write(lib.join(r"steamapps\appmanifest_2.acf"), "\"AppState\"\n{\n\t\"appid\"\t\t\"1922560\"\n\t\"name\"\t\t\"Plants vs. Zombies™ Garden Warfare 2: Deluxe Edition\"\n\t\"installdir\"\t\t\"PVZGW2\"\n}\n").unwrap();
        let g = Detector::new(&Settings::default()).detect(&game.join("GW2.Main_Win64_Retail.exe"), "", |_: &Path| false).unwrap();
        assert_eq!(g.name, "Plants vs. Zombies Garden Warfare 2: Deluxe Edition");
        assert_eq!(g.exe, "GW2.Main_Win64_Retail.exe");
        let _ = std::fs::remove_dir_all(lib);
    }

    /// Prints how every entry of this PC's Windows game list is classified.
    #[test]
    #[ignore = "reads this PC's game list"]
    fn classifies_this_pcs_windows_game_list() {
        let d = Detector::new(&Settings::default());
        let key = r"HKCU\System\GameConfigStore\Children";
        let out = std::process::Command::new("reg").args(["query", key, "/s", "/v", "MatchedExeFullPath"]).output().unwrap();
        for line in String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_once("REG_SZ").map(|(_, p)| p.trim().to_string())) {
            let p = Path::new(&line);
            assert!(in_windows_game_list(p), "{line}");
            println!("{:<45} <- {line}", d.detect(p, "", in_windows_game_list).map_or("(not a game)".into(), |g| g.name));
        }
    }
}
