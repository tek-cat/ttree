//! Where ttree's own config and state live on disk: `$XDG_CONFIG_HOME/ttree`
//! when that is set, otherwise `~/.config/ttree`. Shared by every ttree binary
//! so they agree on the same directory.

use std::path::PathBuf;

/// `None` only if the platform gives us no resolvable home/config directory.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        if xdg.is_absolute() {
            return Some(xdg.join("ttree"));
        }
    }
    platform_default()
}

/// macOS's own convention is `~/Library/Application Support`, but a terminal
/// tool's users expect `~/.config` there too, and it is what the README
/// documents; it also keeps the coordination sockets' paths short.
#[cfg(target_os = "macos")]
fn platform_default() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config").join("ttree"))
}

#[cfg(not(target_os = "macos"))]
fn platform_default() -> Option<PathBuf> {
    directories::ProjectDirs::from("com", "tek", "ttree")
        .map(|proj_dirs| proj_dirs.config_dir().to_path_buf())
}
