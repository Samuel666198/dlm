//! Shared paths for the desktop app, native host, and MCP bridge.

use std::ffi::OsString;
use std::path::PathBuf;

pub fn data_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join("Library/Application Support/dlm"));
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|base| base.join("dlm"))
}

pub fn default_data_dir() -> PathBuf {
    data_dir().unwrap_or_else(|| PathBuf::from("dlm"))
}

pub fn downloads_dir() -> Option<PathBuf> {
    let profile = if cfg!(target_os = "macos") {
        "HOME"
    } else {
        "USERPROFILE"
    };
    std::env::var_os(profile)
        .map(PathBuf::from)
        .map(|home| home.join("Downloads"))
}

pub fn executable(name: &str) -> OsString {
    OsString::from(format!("{}{}", name, std::env::consts::EXE_SUFFIX))
}
