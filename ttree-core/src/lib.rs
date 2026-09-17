//! Shared plumbing for ttree's binaries: tmux read/write commands, the
//! tmux-status-bar theme, config-directory resolution, and the terminal
//! input-encoding layer. See `docs/superpowers/specs/2026-09-12-i3-tiling-design.md`
//! for why this crate exists.

pub mod actions;
pub mod base64;
pub mod charset;
pub mod config;
pub mod control_mode;
pub mod input;
pub mod theme;
pub mod tmux_client;
pub mod tmux_socket;
