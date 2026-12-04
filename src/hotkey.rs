//! Parses hotkey strings like "F8", "Alt+F10" or "Ctrl+Shift+S" for RegisterHotKey.

use windows::Win32::UI::Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN};

/// Returns (modifiers, virtual-key code).
pub fn parse(s: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = MOD_NOREPEAT;
    let mut key = None;
    for part in s.split('+').map(|p| p.trim().to_ascii_uppercase()) {
        match part.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "WIN" => mods |= MOD_WIN,
            k if key.is_none() => key = Some(vk(k)?),
            _ => return None,
        }
    }
    Some((mods, key?))
}

fn vk(k: &str) -> Option<u32> {
    let b = k.as_bytes();
    Some(match k {
        _ if b.len() == 1 && (b[0].is_ascii_uppercase() || b[0].is_ascii_digit()) => b[0] as u32,
        _ if b.len() >= 2 && b[0] == b'F' => match k[1..].parse::<u32>().ok()? {
            n @ 1..=24 => 0x70 + n - 1,
            _ => return None,
        },
        "PRINTSCREEN" => 0x2C,
        "PAUSE" => 0x13,
        "INSERT" => 0x2D,
        "DELETE" => 0x2E,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_hotkeys() {
        assert_eq!(parse("F8"), Some((MOD_NOREPEAT, 0x77)));
        assert_eq!(parse("alt + f10"), Some((MOD_NOREPEAT | MOD_ALT, 0x79)));
        assert_eq!(parse("Ctrl+Shift+S"), Some((MOD_NOREPEAT | MOD_CONTROL | MOD_SHIFT, b'S' as u32)));
        assert_eq!(parse("Win+PrintScreen"), Some((MOD_NOREPEAT | MOD_WIN, 0x2C)));
        assert_eq!(parse("F25"), None);
        assert_eq!(parse("Ctrl"), None);
        assert_eq!(parse("A+B"), None);
        assert_eq!(parse("Hyper+X"), None);
    }
}
