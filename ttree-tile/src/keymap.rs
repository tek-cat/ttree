//! Key handling: what belongs to the tiling manager and what belongs to the
//! pane.
//!
//! Two modes, mirroring ttree's tree and preview:
//!
//! - **Normal** (where ttree-tile starts): plain keys are tiling commands.
//!   `h`/`j`/`k`/`l` move focus, `Shift` plus a direction moves the pane, and
//!   the layout keys are i3's (`w` tabbed, `s` stacked, `e` toggle) alongside
//!   ttree's own split keys (`%` beside, `"` below). `a` selects the parent
//!   container and `d` comes back down, i3's focus parent and child, so those
//!   keys can act on a whole container. Nothing is typed into a pane.
//! - **Interactive**, entered with `Enter`: keys go to the focused pane
//!   untouched, and the user's tmux prefix is reserved exactly as ttree's
//!   preview reserves it. `prefix d` goes back to normal mode, `prefix <key>`
//!   runs that key's tiling command, and `prefix prefix` sends one prefix
//!   through for a nested tmux.
//!
//! In interactive mode every `Alt` chord goes to the pane. They used to run
//! commands there too, which turned the shell's `Alt+b` word motion into a
//! split and `Alt+q` into quitting; in normal mode `Alt+key` still means the
//! key.
//!
//! One command table serves every mode; the modes only decide whether a key
//! needs a modifier to reach it. [`resolve`] is pure, so the whole keymap is
//! unit tested without a terminal.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::engine::Action;
use crate::sidebar::View;
use crate::tree::{Direction, Layout};

/// Which input mode the view is in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Plain keys are tiling commands. Where ttree-tile starts.
    #[default]
    Normal,
    /// Keys go to the focused pane; the prefix reaches commands.
    Interactive,
    /// i3's resize mode: directions resize until Escape or Enter, then the
    /// view returns to whichever mode it came from.
    Resize,
    /// The prefix was pressed in interactive mode; the next key is a command.
    Prefix,
}

/// What a key turned into.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Mutate the workspace.
    Do(Action),
    /// Send the key to the focused pane.
    Forward,
    /// Flip the focused container's split orientation. Resolved by the caller,
    /// which is the side that knows what the current layout is.
    ToggleSplit,
    /// Close the focused pane, after asking: it kills whatever runs there.
    Close,
    EnterInteractive,
    LeaveInteractive,
    EnterResize,
    LeaveMode,
    ToggleHelp,
    /// Ask which window to pull in from elsewhere on the tmux server.
    PromptImport,
    /// Ask for a new name for the focused pane's tmux window.
    PromptRename,
    /// tmux's command prompt, run by ttree-tile itself.
    PromptCommand,
    /// Ask for a name and save a snapshot under it.
    PromptSnapshot,
    /// Show the saved snapshots in the sidebar to pick one to restore.
    BrowseSnapshots,
    /// Show the workspaces in the sidebar, to switch to one or make one.
    BrowseWorkspaces,
    /// Switch to the workspace at this place in the workspaces list, from 1.
    SwitchWorkspace(usize),
    /// Ask which workspace to send the selection to.
    PromptSend,
    ToggleSidebar,
    NarrowSidebar,
    WidenSidebar,
    /// Swap the sidebar between the workspace tree and the server tree.
    SwitchSidebarView,
    /// Start typing a filter for the sidebar's rows.
    StartFilter,
    Quit,
    /// Recognized, but there is nothing to do.
    Ignore,
}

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
/// The caller handles [`Command::Forward`] by encoding the key for the pane,
/// which is why this function never touches encoding itself.
pub fn resolve(mode: Mode, key: &KeyEvent) -> Command {
    match mode {
        Mode::Normal => {
            // Paging belongs to whatever is running in the pane (a pager, an
            // editor, a scrollback), and no command wants these keys, so they
            // go through without having to enter the pane first.
            if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                return Command::Forward;
            }
            // Ctrl+C quits, as it does in ttree's tree: in normal mode it is not
            // going to a pane, so it cannot mean anything else.
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('c'))
            {
                return Command::Quit;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                return Command::Ignore;
            }
            // Selecting containers is for normal mode only. Inside a pane the
            // selection is that pane, and these letters (and Alt+d, a shell's
            // delete-word) belong to what runs there.
            match key.code {
                KeyCode::Char('a') => return Command::Do(Action::FocusParent),
                KeyCode::Char('d') => return Command::Do(Action::FocusChild),
                _ => {}
            }
            command_for(key)
        }
        // Alt chords included: `Alt+b` is a word motion in every shell, and
        // running a command for it split the pane mid-sentence.
        Mode::Interactive => Command::Forward,
        Mode::Resize => resolve_resize(key),
        Mode::Prefix => {
            // A control-modified key is never a command here: that is how a
            // doubled prefix reaches a nested tmux, and forwarding encodes
            // exactly the byte the prefix itself is.
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                return Command::Forward;
            }
            match key.code {
                // `prefix d` leaves the pane, as it leaves ttree's preview.
                KeyCode::Char('d') | KeyCode::Esc => Command::LeaveInteractive,
                _ => match command_for(key) {
                    Command::Ignore | Command::EnterInteractive => Command::Forward,
                    cmd => cmd,
                },
            }
        }
    }
}

/// The one binding table, with any modifier already accounted for.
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
        KeyCode::Enter => Command::EnterInteractive,
        // ttree's split keys, and i3's orientation letters beside them.
        KeyCode::Char('%') | KeyCode::Char('b') => {
            Command::Do(Action::Split { layout: Layout::SplitH, command: None })
        }
        KeyCode::Char('"') | KeyCode::Char('v') => {
            Command::Do(Action::Split { layout: Layout::SplitV, command: None })
        }
        KeyCode::Char('w') => Command::Do(Action::Retype(Layout::Tabbed)),
        KeyCode::Char('s') => Command::Do(Action::Retype(Layout::Stacked)),
        KeyCode::Char('e') => Command::ToggleSplit,
        KeyCode::Char('x') => Command::Close,
        KeyCode::Char('u') => Command::Do(Action::Unpack),
        KeyCode::Char('r') => Command::EnterResize,
        KeyCode::Char('i') => Command::PromptImport,
        KeyCode::Char('S') => Command::PromptSnapshot,
        KeyCode::Char('R') => Command::BrowseSnapshots,
        KeyCode::Char('W') => Command::BrowseWorkspaces,
        // Numbered the way i3 numbers its workspaces, in the order W lists them.
        KeyCode::Char(c @ '1'..='9') => Command::SwitchWorkspace(c as usize - '0' as usize),
        KeyCode::Char('m') => Command::PromptSend,
        // tmux's own rename-window binding.
        KeyCode::Char(',') => Command::PromptRename,
        // And tmux's own command prompt, which a control client never sees
        // tmux draw, so ttree-tile asks for the command itself.
        KeyCode::Char(':') => Command::PromptCommand,
        KeyCode::Char('t') => Command::ToggleSidebar,
        KeyCode::Char('<') => Command::NarrowSidebar,
        KeyCode::Char('>') => Command::WidenSidebar,
        KeyCode::Tab => Command::SwitchSidebarView,
        // ttree's filter key, and less's and vim's search.
        KeyCode::Char('/') => Command::StartFilter,
        KeyCode::Char('?') => Command::ToggleHelp,
        KeyCode::Char('q') | KeyCode::Char('Q') => Command::Quit,
        _ => Command::Ignore,
    }
}

/// Resize mode: a direction moves the focused pane's border that way, as
/// tmux's `resize-pane` does. The key is spatial, so in a top/bottom pair `j`
/// pushes the shared border down from either pane.
fn resolve_resize(key: &KeyEvent) -> Command {
    if let Some(dir) = direction(key.code) {
        return Command::Do(Action::Resize { dir, step: RESIZE_STEP });
    }
    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('r') => Command::LeaveMode,
        KeyCode::Char('?') => Command::ToggleHelp,
        _ => Command::Ignore,
    }
}

/// What a key means while the sidebar shows the sessions or snapshots view in
/// normal mode.
///
/// Those views are for browsing, so the movement keys move their cursor
/// instead of pane focus, the way they move ttree's tree selection, and the
/// sessions view manages sessions with ttree's own keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Browse {
    Up,
    Down,
    Collapse,
    Expand,
    Toggle,
    /// Import the window under the cursor.
    Import,
    /// Back to the workspace view.
    Back,
    /// Kill what is under the cursor, after asking: a session or window in
    /// the sessions view, a saved snapshot in the snapshots view.
    Kill,
    /// Create a session (sessions view), or a workspace to switch to
    /// (workspaces view).
    New,
    /// Rename the session or window under the cursor (sessions view).
    Rename,
    /// Attach the session under the cursor in this terminal (sessions view).
    Attach,
    /// Not a browsing key: fall through to the normal table.
    Other,
}

pub fn resolve_browse(view: View, key: &KeyEvent) -> Browse {
    if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        return Browse::Other;
    }
    let sessions = view == View::Sessions;
    match key.code {
        KeyCode::Char('x') => Browse::Kill,
        // ttree's own letters. Attach is capital because `a` (and `d`) select
        // containers in normal mode, and keep doing so here.
        KeyCode::Char('n') if sessions || view == View::Workspaces => Browse::New,
        KeyCode::Char('r') if sessions => Browse::Rename,
        KeyCode::Char('A') if sessions => Browse::Attach,
        KeyCode::Char('j') | KeyCode::Down => Browse::Down,
        KeyCode::Char('k') | KeyCode::Up => Browse::Up,
        KeyCode::Char('h') | KeyCode::Left => Browse::Collapse,
        KeyCode::Char('l') | KeyCode::Right => Browse::Expand,
        KeyCode::Char(' ') => Browse::Toggle,
        KeyCode::Enter => Browse::Import,
        KeyCode::Esc => Browse::Back,
        _ => Browse::Other,
    }
}

/// `e`: flip the focused container between the two split orientations, which
/// is i3's `layout toggle split`.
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
    ("Normal mode", ""),
    ("h/j/k/l", "focus left / down / up / right"),
    ("H/J/K/L", "move the pane, or the selected container; out of a group at its end"),
    ("a / d", "select the parent container / back down towards the pane"),
    ("Enter", "interact mode: your keys go to the focused pane"),
    ("PgUp / PgDn", "sent straight to the focused pane"),
    ("% / \"", "new pane beside / below the selection (also b / v)"),
    ("w / s / e", "tabbed / stacked / toggle split orientation"),
    ("r", "resize mode: h/j/k/l move the selection's border that way, Esc leaves"),
    ("x", "close the pane, or every pane in the selection (asks first)"),
    ("u", "unpack a window's tmux panes into tiles, keeping the layout"),
    ("i", "import a window from elsewhere on this tmux server"),
    ("S / R", "save a named snapshot / list snapshots to restore one"),
    ("W", "workspaces: the tmux sessions ttree-tile tiles, to switch or make one"),
    ("1-9", "switch to that workspace, in the order W lists them"),
    ("m", "send the pane, or every pane in the selection, to another workspace"),
    (",", "name the pane (its tmux window) or the selected container; empty clears it"),
    (":", "run one tmux command on this server, as tmux's own prompt does"),
    ("t / Tab", "show or hide the sidebar / swap its view"),
    ("/", "filter the sidebar as you type; Enter acts on the match, Esc clears"),
    ("< / >", "narrow / widen the sidebar"),
    ("q / C-c", "quit (panes keep running in tmux)"),
    ("", ""),
    ("Interactive mode", ""),
    ("prefix d", "back to normal mode (prefix follows tmux)"),
    ("prefix <key>", "any normal-mode command"),
    ("prefix prefix", "send one prefix through, for nested tmux"),
    ("", ""),
    ("Sidebar, sessions view", ""),
    ("j/k  h/l  Enter", "move / collapse, expand / import the window"),
    ("n / r / x", "new session / rename the session or window / kill it (asks)"),
    ("A", "attach the session in this terminal; detaching comes back"),
    ("", ""),
    ("Sidebar, snapshots view (R)", ""),
    ("j/k  Enter  x  Esc", "move / restore it (asks) / delete it (asks) / back"),
    ("", ""),
    ("Sidebar, workspaces view (W)", ""),
    ("j/k  Enter  n  Esc", "move / switch to it / make a new one and switch / back"),
    ("", ""),
    ("Mouse", ""),
    ("click", "focus a pane, pick a tab or a sidebar row"),
    ("wheel over the sidebar", "move its selection, in every view"),
    ("drag a border", "resize; panes reflow when you let go"),
    ("drag a pane frame", "re-parent it: edges split, the middle joins as a tab"),
    ("wheel over a pane", "scroll its tmux history; back down, Enter or a key returns"),
    ("drag inside a pane", "select text, copied on release (the program's if it wants the mouse)"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), mods)
    }

    fn plain(c: char) -> KeyEvent {
        key(c, KeyModifiers::NONE)
    }

    fn alt(c: char) -> KeyEvent {
        key(c, KeyModifiers::ALT)
    }

    #[test]
    fn normal_mode_needs_no_modifier() {
        assert_eq!(
            resolve(Mode::Normal, &plain('h')),
            Command::Do(Action::FocusDir(Direction::Left))
        );
        assert_eq!(
            resolve(Mode::Normal, &KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            Command::Do(Action::FocusDir(Direction::Down))
        );
        assert_eq!(
            resolve(Mode::Normal, &key('K', KeyModifiers::SHIFT)),
            Command::Do(Action::MoveDir(Direction::Up))
        );
        assert_eq!(resolve(Mode::Normal, &plain('w')), Command::Do(Action::Retype(Layout::Tabbed)));
        assert_eq!(
            resolve(Mode::Normal, &plain('s')),
            Command::Do(Action::Retype(Layout::Stacked))
        );
        assert_eq!(resolve(Mode::Normal, &plain('e')), Command::ToggleSplit);
        assert_eq!(resolve(Mode::Normal, &plain('r')), Command::EnterResize);
        assert_eq!(resolve(Mode::Normal, &plain('i')), Command::PromptImport);
        assert_eq!(resolve(Mode::Normal, &plain(',')), Command::PromptRename);
        // And from inside a pane, through the prefix, as in tmux.
        assert_eq!(resolve(Mode::Prefix, &plain(',')), Command::PromptRename);
        // tmux's command prompt, reachable the way tmux reaches it.
        assert_eq!(resolve(Mode::Normal, &plain(':')), Command::PromptCommand);
        assert_eq!(resolve(Mode::Prefix, &plain(':')), Command::PromptCommand);
        assert_eq!(resolve(Mode::Interactive, &plain(':')), Command::Forward);
        assert_eq!(resolve(Mode::Normal, &plain('u')), Command::Do(Action::Unpack));
        assert_eq!(resolve(Mode::Normal, &plain('t')), Command::ToggleSidebar);
        assert_eq!(resolve(Mode::Normal, &plain('<')), Command::NarrowSidebar);
        assert_eq!(resolve(Mode::Normal, &plain('S')), Command::PromptSnapshot);
        assert_eq!(resolve(Mode::Normal, &plain('R')), Command::BrowseSnapshots);
        // Lower case keeps its own meaning.
        assert_eq!(resolve(Mode::Normal, &plain('r')), Command::EnterResize);
        assert_eq!(resolve(Mode::Normal, &plain('>')), Command::WidenSidebar);
        // Some terminals report these with Shift held; they still count.
        assert_eq!(resolve(Mode::Normal, &key('>', KeyModifiers::SHIFT)), Command::WidenSidebar);
        assert_eq!(
            resolve(Mode::Normal, &KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            Command::SwitchSidebarView
        );
        assert_eq!(resolve(Mode::Normal, &plain('?')), Command::ToggleHelp);
        assert_eq!(resolve(Mode::Normal, &plain('/')), Command::StartFilter);
        // Inside a pane, `/` is a search in less or vim.
        assert_eq!(resolve(Mode::Interactive, &plain('/')), Command::Forward);
    }

    #[test]
    fn ttree_split_keys_and_i3_letters_both_split() {
        for c in ['%', 'b'] {
            assert!(matches!(
                resolve(Mode::Normal, &plain(c)),
                Command::Do(Action::Split { layout: Layout::SplitH, .. })
            ));
        }
        for c in ['"', 'v'] {
            assert!(matches!(
                resolve(Mode::Normal, &plain(c)),
                Command::Do(Action::Split { layout: Layout::SplitV, .. })
            ));
        }
    }

    #[test]
    fn enter_moves_into_the_pane_and_prefix_d_comes_back() {
        assert_eq!(
            resolve(Mode::Normal, &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Command::EnterInteractive
        );
        assert_eq!(resolve(Mode::Prefix, &plain('d')), Command::LeaveInteractive);
    }

    #[test]
    fn quitting_is_harmless_and_closing_asks() {
        // q only quits ttree-tile, and the panes keep running, so it can be a
        // plain letter. Closing kills what runs in the pane, so it goes through
        // a confirmation the caller shows.
        assert_eq!(resolve(Mode::Normal, &plain('q')), Command::Quit);
        assert_eq!(resolve(Mode::Normal, &key('c', KeyModifiers::CONTROL)), Command::Quit);
        assert_eq!(resolve(Mode::Normal, &plain('x')), Command::Close);
    }

    #[test]
    fn normal_mode_types_nothing_into_a_pane() {
        // Unbound keys do nothing, rather than leaking into the focused pane
        // the way they would in interactive mode.
        for c in ['z', 'g', '0', 'y'] {
            assert_eq!(resolve(Mode::Normal, &plain(c)), Command::Ignore, "{c}");
        }
        assert_eq!(resolve(Mode::Normal, &key('z', KeyModifiers::CONTROL)), Command::Ignore);
    }

    #[test]
    fn a_and_d_select_containers_from_normal_mode_only() {
        assert_eq!(resolve(Mode::Normal, &plain('a')), Command::Do(Action::FocusParent));
        assert_eq!(resolve(Mode::Normal, &plain('d')), Command::Do(Action::FocusChild));
        // Inside a pane they are the pane's: Alt+d deletes a word in a shell,
        // and prefix d already means back to normal mode.
        assert_eq!(resolve(Mode::Interactive, &alt('a')), Command::Forward);
        assert_eq!(resolve(Mode::Interactive, &alt('d')), Command::Forward);
        assert_eq!(resolve(Mode::Prefix, &plain('a')), Command::Forward);
        assert_eq!(resolve(Mode::Prefix, &plain('d')), Command::LeaveInteractive);
        assert_eq!(resolve(Mode::Resize, &plain('a')), Command::Ignore);
    }

    #[test]
    fn interactive_mode_forwards_plain_and_control_keys() {
        for c in ['h', 'j', 'q', 'x', 'v', '?', 'd'] {
            assert_eq!(resolve(Mode::Interactive, &plain(c)), Command::Forward, "{c}");
        }
        // C-c has to kill the program in the pane, not ttree-tile.
        assert_eq!(resolve(Mode::Interactive, &key('c', KeyModifiers::CONTROL)), Command::Forward);
        assert_eq!(
            resolve(Mode::Interactive, &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Command::Forward
        );
        assert_eq!(
            resolve(Mode::Interactive, &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Command::Forward,
            "Escape belongs to vim and friends in a pane"
        );
    }

    #[test]
    fn every_alt_chord_inside_a_pane_goes_to_the_pane() {
        // Alt+b and Alt+f are word motions in every shell and readline, and
        // Alt+q is bound in plenty of editors: claiming them split the pane or
        // quit ttree-tile mid-sentence. Commands stay reachable through the
        // prefix.
        for c in ['b', 'f', 'q', 'x', 'l', 'w', 'd', '.'] {
            assert_eq!(resolve(Mode::Interactive, &alt(c)), Command::Forward, "Alt+{c}");
        }
        assert_eq!(
            resolve(Mode::Interactive, &KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
            Command::Forward
        );
        assert_eq!(
            resolve(Mode::Interactive, &KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
            Command::Forward
        );
        // Normal mode still reads Alt+key as the key.
        assert_eq!(
            resolve(Mode::Normal, &alt('l')),
            Command::Do(Action::FocusDir(Direction::Right))
        );
    }

    #[test]
    fn the_prefix_runs_the_same_commands() {
        assert_eq!(
            resolve(Mode::Prefix, &plain('h')),
            Command::Do(Action::FocusDir(Direction::Left))
        );
        assert_eq!(resolve(Mode::Prefix, &plain('x')), Command::Close);
        assert_eq!(resolve(Mode::Prefix, &plain('t')), Command::ToggleSidebar);
        // A doubled prefix sends one through to the pane, for nested tmux,
        // rather than running whatever that letter happens to be bound to.
        assert_eq!(resolve(Mode::Prefix, &key('b', KeyModifiers::CONTROL)), Command::Forward);
        assert_eq!(resolve(Mode::Prefix, &key('a', KeyModifiers::CONTROL)), Command::Forward);
        // An unbound key after the prefix goes to the pane rather than vanishing.
        assert_eq!(resolve(Mode::Prefix, &plain('z')), Command::Forward);
    }

    #[test]
    fn resize_mode_moves_borders_then_leaves() {
        // A direction is the way the border moves; the tree decides which
        // border and whether that grows or shrinks the focused pane.
        for (c, dir) in [
            ('h', Direction::Left),
            ('j', Direction::Down),
            ('k', Direction::Up),
            ('l', Direction::Right),
        ] {
            assert_eq!(
                resolve(Mode::Resize, &plain(c)),
                Command::Do(Action::Resize { dir, step: RESIZE_STEP })
            );
        }
        assert_eq!(
            resolve(Mode::Resize, &KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            Command::Do(Action::Resize { dir: Direction::Left, step: RESIZE_STEP })
        );
        for code in [KeyCode::Esc, KeyCode::Enter] {
            assert_eq!(
                resolve(Mode::Resize, &KeyEvent::new(code, KeyModifiers::NONE)),
                Command::LeaveMode
            );
        }
        // A key with no meaning in resize mode does nothing rather than
        // leaking into the pane mid-resize.
        assert_eq!(resolve(Mode::Resize, &plain('z')), Command::Ignore);
    }

    #[test]
    fn browsing_the_server_tree_uses_the_movement_keys() {
        let browse = |k: KeyEvent| resolve_browse(View::Sessions, &k);
        assert_eq!(browse(plain('j')), Browse::Down);
        assert_eq!(browse(plain('k')), Browse::Up);
        assert_eq!(browse(plain('h')), Browse::Collapse);
        assert_eq!(browse(plain('l')), Browse::Expand);
        assert_eq!(browse(plain(' ')), Browse::Toggle);
        assert_eq!(browse(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), Browse::Import);
        assert_eq!(browse(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), Browse::Back);
        // Everything else (quit, help, the view swap, the filter) still works
        // while browsing.
        assert_eq!(browse(plain('q')), Browse::Other);
        assert_eq!(browse(plain('/')), Browse::Other);
        assert_eq!(browse(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)), Browse::Other);
        assert_eq!(browse(alt('j')), Browse::Other);
    }

    #[test]
    fn the_sessions_view_manages_sessions_and_the_snapshots_view_only_deletes() {
        let sessions = |k: KeyEvent| resolve_browse(View::Sessions, &k);
        let snapshots = |k: KeyEvent| resolve_browse(View::Snapshots, &k);
        // ttree's own letters, with attach capital: `a` and `d` select
        // containers in normal mode and stay that.
        assert_eq!(sessions(plain('n')), Browse::New);
        assert_eq!(sessions(plain('r')), Browse::Rename);
        assert_eq!(sessions(plain('x')), Browse::Kill);
        assert_eq!(sessions(key('A', KeyModifiers::SHIFT)), Browse::Attach);
        assert_eq!(sessions(plain('a')), Browse::Other);
        assert_eq!(sessions(plain('d')), Browse::Other);
        assert_eq!(sessions(key('x', KeyModifiers::CONTROL)), Browse::Other);
        // A snapshot can be deleted, and nothing else here is new.
        assert_eq!(snapshots(plain('x')), Browse::Kill);
        assert_eq!(snapshots(plain('n')), Browse::Other);
        assert_eq!(snapshots(plain('r')), Browse::Other);
        assert_eq!(snapshots(key('A', KeyModifiers::SHIFT)), Browse::Other);
    }

    #[test]
    fn workspaces_are_listed_with_capital_w_switched_by_number_and_sent_to_with_m() {
        assert_eq!(
            resolve(Mode::Normal, &key('W', KeyModifiers::SHIFT)),
            Command::BrowseWorkspaces
        );
        assert_eq!(resolve(Mode::Normal, &plain('W')), Command::BrowseWorkspaces);
        for (c, n) in ('1'..='9').zip(1..) {
            assert_eq!(resolve(Mode::Normal, &plain(c)), Command::SwitchWorkspace(n), "{c}");
        }
        assert_eq!(resolve(Mode::Normal, &plain('0')), Command::Ignore, "there is no workspace 0");
        assert_eq!(resolve(Mode::Normal, &plain('m')), Command::PromptSend);
        // The letters beside them keep their meanings.
        assert_eq!(resolve(Mode::Normal, &plain('w')), Command::Do(Action::Retype(Layout::Tabbed)));
        assert_eq!(resolve(Mode::Normal, &plain('M')), Command::Ignore);
        // Inside a pane they are typing; after the prefix they are commands.
        assert_eq!(resolve(Mode::Interactive, &plain('3')), Command::Forward);
        assert_eq!(resolve(Mode::Interactive, &plain('m')), Command::Forward);
        assert_eq!(resolve(Mode::Prefix, &plain('3')), Command::SwitchWorkspace(3));
        assert_eq!(resolve(Mode::Prefix, &plain('W')), Command::BrowseWorkspaces);
    }

    #[test]
    fn the_workspaces_view_moves_switches_and_makes_one() {
        let workspaces = |k: KeyEvent| resolve_browse(View::Workspaces, &k);
        assert_eq!(workspaces(plain('j')), Browse::Down);
        assert_eq!(workspaces(plain('k')), Browse::Up);
        assert_eq!(workspaces(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), Browse::Import);
        assert_eq!(workspaces(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), Browse::Back);
        assert_eq!(workspaces(plain('n')), Browse::New);
        // Sessions are managed in the sessions view, and number keys still
        // switch from here.
        assert_eq!(workspaces(plain('r')), Browse::Other);
        assert_eq!(workspaces(key('A', KeyModifiers::SHIFT)), Browse::Other);
        assert_eq!(workspaces(plain('2')), Browse::Other);
    }

    #[test]
    fn split_toggle_flips_orientation_and_ungroups() {
        assert_eq!(toggle_split(Layout::SplitH), Layout::SplitV);
        assert_eq!(toggle_split(Layout::SplitV), Layout::SplitH);
        assert_eq!(toggle_split(Layout::Tabbed), Layout::SplitH);
        assert_eq!(toggle_split(Layout::Stacked), Layout::SplitH);
    }

    #[test]
    fn page_keys_reach_the_pane_from_normal_mode() {
        for code in [KeyCode::PageUp, KeyCode::PageDown] {
            for mods in [KeyModifiers::NONE, KeyModifiers::SHIFT, KeyModifiers::CONTROL] {
                let key = KeyEvent::new(code, mods);
                assert_eq!(resolve(Mode::Normal, &key), Command::Forward, "{key:?}");
            }
        }
    }

    #[test]
    fn every_single_key_in_the_help_is_actually_bound() {
        // The help is a promise; this keeps it honest for the one-letter keys
        // it lists under normal mode.
        let normal = HELP.iter().skip(1).take_while(|(keys, _)| !keys.is_empty());
        for (keys, _) in normal {
            for token in keys.split(['/', ' ']).filter(|t| t.chars().count() == 1) {
                let c = token.chars().next().unwrap();
                let cmd = resolve(Mode::Normal, &plain(c));
                assert_ne!(cmd, Command::Ignore, "`{c}` is documented but unbound");
            }
        }
    }
}
