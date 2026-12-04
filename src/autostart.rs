//! "Launch on Windows startup" via the per-user Run registry key (no admin needed).

use windows::{
    Win32::{
        Foundation::ERROR_SUCCESS,
        System::Registry::{HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW},
    },
    core::w,
};

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE: windows::core::PCWSTR = w!("ClipZero");

pub fn is_enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, RRF_RT_REG_SZ, None, None, None) == ERROR_SUCCESS }
}

/// Adds or removes the Run entry. When enabling, it always points at the running executable.
pub fn set(enabled: bool) -> Result<(), String> {
    unsafe {
        if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let cmd: Vec<u16> = format!("\"{}\" --background", exe.display()).encode_utf16().chain([0]).collect();
            let r = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, REG_SZ.0, Some(cmd.as_ptr() as _), (cmd.len() * 2) as u32);
            if r != ERROR_SUCCESS {
                return Err(windows::core::Error::from(r.to_hresult()).message());
            }
        } else if is_enabled() {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE);
            if r != ERROR_SUCCESS {
                return Err(windows::core::Error::from(r.to_hresult()).message());
            }
        }
        Ok(())
    }
}
