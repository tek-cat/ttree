//! ttree-tile: an i3-style tiling manager for live tmux windows.
//!
//! tmux stays the terminal engine. This process is a compositor over it: one
//! control-mode client streams every pane's output at once, an in-memory
//! container tree decides where each pane goes, and `resize-window` is the only
//! thing that ever changes a pane's shape. Panes therefore survive ttree-tile
//! exiting, and a plain tmux client can still attach to any individual window.
//!
//! See `docs/superpowers/specs/2026-09-12-i3-tiling-design.md`.
//!
//! The first instance for a session becomes the authority; later instances
//! connect to it over ttree-tile's own socket and render the same tree at their
//! own terminal size (see [`ipc`]).

pub mod app;
pub mod copy;
pub mod engine;
pub mod fx;
pub mod graphics;
pub mod guard;
pub mod history;
pub mod hit;
pub mod ipc;
pub mod keymap;
pub mod paste;
pub mod persist;
pub mod procinfo;
pub mod render;
pub mod restore;
pub mod sidebar;
pub mod terms;
pub mod tmux_layout;
pub mod tmux_tile;
pub mod tree;
pub mod workspaces;
