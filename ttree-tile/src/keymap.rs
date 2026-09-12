//! Key handling: what belongs to the tiling manager and what belongs to the
//! pane.
//!
//! Modeled on i3, so the bindings are the ones muscle memory already has:
//! `Alt` plus a direction focuses, `Alt+Shift` plus a direction moves, and the
//! layout keys are i3's (`h`/`v` for split orientation, `w` tabbed, `s`
//! stacked, `e` toggle). Everything not claimed here is forwarded to the
//! focused pane untouched, which is what makes a tiled shell usable at all.
//!
//! `Alt` is the modifier because it is the one a terminal reliably delivers
//! without taking a key the shell wants. Some terminals do swallow it though,
//! so the tmux prefix (`C-b` by default, read from the user's own tmux config
//! through [`ttree_core::input::Prefix`]) works as a second trigger: prefix,
//! then the same letter.
//!
//! [`resolve`] is pure, so the whole keymap is unit tested without a terminal.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::engine::Action;
use crate::tree::{Direction, Layout};

/// Which input mode the view is in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Keys go to the focused pane unless they carry the tiling modifier.
    #[default]
    Normal,
    /// i3's resize mode: directions resize until Escape or Enter.
    Resize,
    /// The prefix was pressed; the next key is a tiling command.
    Prefix,
}

/// What a key turned into.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Mutate the workspace.
    Do(Action),
    /// Send these bytes to the focused pane.
    Forward,
    /// Flip the focused container's split orientation. Resolved by the caller,
    /// which is the side that knows what the current layout is.
    ToggleSplit,
    EnterResize,
    LeaveMode,
    ToggleHelp,
    /// Ask which window to pull in from elsewhere on the tmux server.
    PromptImport,
    Quit,
    /// Recognized, but there is nothing to do.
    Ignore,
}

/// The modifier that marks a key as the tiling manager's own.
const MOD: KeyModifiers = KeyModifiers::ALT;

fn direction(code: KeyCode) -> Option<Direction> {
    match code {
        KeyCode::Char('h') | KeyCode::Char('H') | KeyCode::Left => Some(Direction::Left),
        KeyCode::Char('j') | KeyCode::Char('J') | KeyCode::Down => Some(Direction::Down),
        KeyCode::Char('k') | KeyCode::Char('K') | KeyCode::Up => Some(Direction::Up),
        KeyCode::Char('l') | KeyCode::Char('L') | KeyCode::Right => Some(Direction::Right),
        _ => None,
    }
}

/// How much of the parent a single resize keypress moves.
pub const RESIZE_STEP: f32 = 0.03;

/// Turn a key event into a command.
///
/// `mode` is the current input mode. The caller handles [`Command::Forward`] by
/// encoding the key for the pane, which is why this function never touches
/// encoding itself.
pub fn resolve(mode: Mode, key: &KeyEvent) -> Command {
    match mode {
        Mode::Resize => resolve_resize(key),
        Mode::Prefix => {
            // After the prefix, the same letters work without Alt.
            //
            // A control-modified key is never a tiling command here: that is
            // how a doubled prefix reaches a nested tmux, and forwarding
            // encodes exactly the byte the prefix itself is. Matching on the
            // bare letter instead would turn `prefix prefix` into whatever
            // that letter is bound to.
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                return Command::Forward;
            }
            match command_for(key) {
                Command::Ignore => Command::Forward,
                cmd => cmd,
            }
        }
        Mode::Normal => {
            if key.modifiers.contains(MOD) {
                match command_for(key) {
                    Command::Ignore => Command::Forward,
                    cmd => cmd,
                }
            } else {
                Command::Forward
            }
        }
    }
}

/// The binding table, with the tiling modifier already accounted for.
fn command_for(key: &KeyEvent) -> Command {
    let shift = key.modifiers.contains(KeyModifiers::SHIFT)
        || matches!(key.code, KeyCode::Char(c) if c.is_ascii_uppercase());

    if let Some(dir) = direction(key.code) {
        return if shift {
            Command::Do(Action::MoveDir(dir))
        } else {
            Command::Do(Action::FocusDir(dir))
        };
    }

    match key.code {
        // A new pane, and i3's orientation keys for what the next split does.
        KeyCode::Enter => Command::Do(Action::Split { layout: Layout::SplitH, command: None }),
        KeyCode::Char('v') => Command::Do(Action::Split { layout: Layout::SplitV, command: None }),
        KeyCode::Char('b') => Command::Do(Action::Split { layout: Layout::SplitH, command: None }),
        KeyCode::Char('w') => Command::Do(Action::Retype(Layout::Tabbed)),
        KeyCode::Char('s') => Command::Do(Action::Retype(Layout::Stacked)),
        KeyCode::Char('e') => Command::ToggleSplit,
        KeyCode::Char('q') => Command::Do(Action::Close),
        KeyCode::Char('r') => Command::EnterResize,
        KeyCode::Char('i') => Command::PromptImport,
        KeyCode::Char('?') => Command::ToggleHelp,
        KeyCode::Char('Q') => Command::Quit,
        _ => Command::Ignore,
    }
}

fn resolve_resize(key: &KeyEvent) -> Command {
    if let Some(dir) = direction(key.code) {
        let grow = !key.modifiers.contains(KeyModifiers::SHIFT);
        let frac = if grow { RESIZE_STEP } else { -RESIZE_STEP };
        return Command::Do(Action::Resize { dir, frac });
    }
    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('r') => Command::LeaveMode,
        KeyCode::Char('?') => Command::ToggleHelp,
        _ => Command::Ignore,
    }
}

/// `Alt+e`: flip the focused container between the two split orientations,
/// which is i3's `layout toggle split`. Needs the current layout, so the
/// caller resolves it and this only names the answer.
pub fn toggle_split(current: Layout) -> Layout {
    match current {
        Layout::SplitH => Layout::SplitV,
        // A tabbed or stacked container toggles back to a plain split, which
        // is the only sane "undo" for having grouped it.
        _ => Layout::SplitH,
    }
}

/// The help text, kept beside the bindings it documents so the two cannot
/// drift apart.
pub const HELP: &[(&str, &str)] = &[
    ("Alt+h/j/k/l", "focus left / down / up / right"),
    ("Alt+Shift+h/j/k/l", "move the pane"),
    ("Alt+Enter", "new pane beside this one"),
    ("Alt+v / Alt+b", "new pane below / beside"),
    ("Alt+w / Alt+s", "make the container tabbed / stacked"),
    ("Alt+e", "toggle split orientation"),
    ("Alt+r", "resize mode (h/j/k/l, Shift to shrink, Esc to leave)"),
    ("Alt+i", "import a window from elsewhere on this tmux server"),
    ("Alt+q", "close the pane"),
    ("Alt+Shift+Q", "quit ttree-tile (panes keep running in tmux)"),
    ("Alt+?", "this help"),
    ("prefix then key", "same commands, if your terminal eats Alt"),
    ("", ""),
    ("click", "focus a pane, or select a tab"),
    ("drag a border", "resize; panes reflow when you let go"),
    ("drag a pane", "re-parent it: edges split, the middle joins as a tab"),
    ("anything else", "goes to the focused pane"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), mods)
    }

    fn alt(c: char) -> KeyEvent {
        key(c, MOD)
    }

    #[test]
    fn bare_keys_go_to_the_pane() {
        for c in ['h', 'j', 'q', 'v', 'r', 'x', '?'] {
            assert_eq!(
                resolve(Mode::Normal, &key(c, KeyModifiers::NONE)),
                Command::Forward,
                "{c} must reach the shell"
            );
        }
        // Control keys too: C-c has to kill the program in the pane, not ttree.
        assert_eq!(resolve(Mode::Normal, &key('c', KeyModifiers::CONTROL)), Command::Forward);
    }

    #[test]
    fn alt_directions_focus_and_alt_shift_moves() {
        assert_eq!(
            resolve(Mode::Normal, &alt('h')),
            Command::Do(Action::FocusDir(Direction::Left))
        );
        assert_eq!(
            resolve(Mode::Normal, &alt('l')),
            Command::Do(Action::FocusDir(Direction::Right))
        );
        assert_eq!(
            resolve(Mode::Normal, &KeyEvent::new(KeyCode::Down, MOD)),
            Command::Do(Action::FocusDir(Direction::Down))
        );
        assert_eq!(
            resolve(Mode::Normal, &key('K', MOD | KeyModifiers::SHIFT)),
            Command::Do(Action::MoveDir(Direction::Up))
        );
        assert_eq!(
            resolve(Mode::Normal, &KeyEvent::new(KeyCode::Left, MOD | KeyModifiers::SHIFT)),
            Command::Do(Action::MoveDir(Direction::Left))
        );
    }

    #[test]
    fn layout_keys_follow_i3() {
        assert!(matches!(
            resolve(Mode::Normal, &KeyEvent::new(KeyCode::Enter, MOD)),
            Command::Do(Action::Split { layout: Layout::SplitH, .. })
        ));
        assert!(matches!(
            resolve(Mode::Normal, &alt('v')),
            Command::Do(Action::Split { layout: Layout::SplitV, .. })
        ));
        assert_eq!(resolve(Mode::Normal, &alt('w')), Command::Do(Action::Retype(Layout::Tabbed)));
        assert_eq!(resolve(Mode::Normal, &alt('s')), Command::Do(Action::Retype(Layout::Stacked)));
        assert_eq!(resolve(Mode::Normal, &alt('q')), Command::Do(Action::Close));
        assert_eq!(resolve(Mode::Normal, &alt('r')), Command::EnterResize);
        assert_eq!(resolve(Mode::Normal, &alt('?')), Command::ToggleHelp);
        assert_eq!(resolve(Mode::Normal, &alt('i')), Command::PromptImport);
    }

    #[test]
    fn quitting_takes_the_shifted_key_so_a_typo_cannot_do_it() {
        assert_eq!(resolve(Mode::Normal, &key('Q', MOD | KeyModifiers::SHIFT)), Command::Quit);
        assert_eq!(resolve(Mode::Normal, &alt('q')), Command::Do(Action::Close));
    }

    #[test]
    fn an_unbound_alt_key_still_reaches_the_pane() {
        // Alt+f is a word-motion in every shell: claiming it silently would be
        // worse than not having a binding for it.
        assert_eq!(resolve(Mode::Normal, &alt('f')), Command::Forward);
        assert_eq!(resolve(Mode::Normal, &alt('.')), Command::Forward);
    }

    #[test]
    fn resize_mode_grows_and_shrinks_then_leaves() {
        let grow = resolve(Mode::Resize, &key('l', KeyModifiers::NONE));
        assert_eq!(grow, Command::Do(Action::Resize { dir: Direction::Right, frac: RESIZE_STEP }));
        let shrink = resolve(Mode::Resize, &key('L', KeyModifiers::SHIFT));
        assert_eq!(
            shrink,
            Command::Do(Action::Resize { dir: Direction::Right, frac: -RESIZE_STEP })
        );
        for code in [KeyCode::Esc, KeyCode::Enter] {
            assert_eq!(
                resolve(Mode::Resize, &KeyEvent::new(code, KeyModifiers::NONE)),
                Command::LeaveMode
            );
        }
        // A key with no meaning in resize mode does nothing rather than
        // leaking into the pane mid-resize.
        assert_eq!(resolve(Mode::Resize, &key('z', KeyModifiers::NONE)), Command::Ignore);
    }

    #[test]
    fn the_prefix_runs_the_same_commands_without_alt() {
        assert_eq!(
            resolve(Mode::Prefix, &key('h', KeyModifiers::NONE)),
            Command::Do(Action::FocusDir(Direction::Left))
        );
        assert_eq!(
            resolve(Mode::Prefix, &key('q', KeyModifiers::NONE)),
            Command::Do(Action::Close)
        );
        // A doubled prefix sends one through to the pane, for nested tmux,
        // rather than running whatever that letter happens to be bound to.
        assert_eq!(resolve(Mode::Prefix, &key('b', KeyModifiers::CONTROL)), Command::Forward);
        assert_eq!(resolve(Mode::Prefix, &key('a', KeyModifiers::CONTROL)), Command::Forward);
        // An unbound key after the prefix goes to the pane rather than
        // vanishing.
        assert_eq!(resolve(Mode::Prefix, &key('z', KeyModifiers::NONE)), Command::Forward);
    }

    #[test]
    fn split_toggle_flips_orientation_and_ungroups() {
        assert_eq!(toggle_split(Layout::SplitH), Layout::SplitV);
        assert_eq!(toggle_split(Layout::SplitV), Layout::SplitH);
        assert_eq!(toggle_split(Layout::Tabbed), Layout::SplitH);
        assert_eq!(toggle_split(Layout::Stacked), Layout::SplitH);
    }

    #[test]
    fn every_binding_in_the_help_text_actually_exists() {
        // The help is a promise; this keeps it honest for the single keys.
        for (keys, _) in HELP {
            if let Some(rest) = keys.strip_prefix("Alt+") {
                if rest.len() == 1 {
                    let c = rest.chars().next().unwrap();
                    let cmd = resolve(Mode::Normal, &alt(c));
                    assert_ne!(cmd, Command::Forward, "Alt+{c} is documented but unbound");
                }
            }
        }
    }
}
