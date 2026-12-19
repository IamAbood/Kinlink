//! Where this app keeps its identity, friends and log; and starting with Windows.
use crate::wide;
use std::path::PathBuf;
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::Win32::System::Registry::*;
use windows::core::{PCWSTR, w};

pub fn data_dir() -> Option<PathBuf> {
    let name = std::env::var("KINLINK_XP_PROFILE").map(|p| format!("KinlinkXP-{p}")).unwrap_or_else(|_| "KinlinkXP".into());
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join(name))
}

/// Each test profile has its own entry, so tests never touch the real one.
fn entry() -> Vec<u16> {
    wide(&data_dir().and_then(|d| Some(d.file_name()?.to_string_lossy().to_string())).unwrap_or_default())
}

fn run_key<T>(f: impl FnOnce(HKEY) -> T) -> Option<T> {
    let mut k = HKEY::default();
    unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"), None, KEY_QUERY_VALUE | KEY_SET_VALUE, &mut k).ok().ok()?;
        let r = f(k);
        let _ = RegCloseKey(k);
        Some(r)
    }
}

pub fn autostart() -> bool {
    let e = entry();
    run_key(|k| unsafe { RegQueryValueExW(k, PCWSTR(e.as_ptr()), None, None, None, None).is_ok() }).unwrap_or(false)
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    let e = entry();
    let done = if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let path = exe.display().to_string();
        let drive = wide(&path.chars().take(3).collect::<String>());
        if unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) } != 3 {
            return Err("Copy Kinlink from the USB stick to this PC first.".into());
        }
        let cmd: Vec<u8> = wide(&format!("\"{path}\" --minimized")).iter().flat_map(|c| c.to_le_bytes()).collect();
        run_key(|k| unsafe { RegSetValueExW(k, PCWSTR(e.as_ptr()), None, REG_SZ, Some(&cmd)).is_ok() })
    } else {
        run_key(|k| unsafe { RegDeleteValueW(k, PCWSTR(e.as_ptr())).is_ok() })
    };
    if done == Some(true) { Ok(()) } else { Err("Windows didn't allow that (antivirus?).".into()) }
}
