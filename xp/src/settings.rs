//! Where this app keeps its identity, friends and log.
use std::path::PathBuf;

pub fn data_dir() -> Option<PathBuf> {
    let name = std::env::var("KINLINK_XP_PROFILE").map(|p| format!("KinlinkXP-{p}")).unwrap_or_else(|_| "KinlinkXP".into());
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join(name))
}
