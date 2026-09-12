//! The tmux side of tiling: one dedicated session, one window per leaf.
//!
//! Every hot-path call (`resize-window`, `send-keys`) is written down the
//! existing control-mode connection rather than forked as a new `tmux`
//! process. That is the difference between a keystroke costing ~0.26 ms (what
//! the control client measured) and costing a process spawn.
//!
//! Session setup follows the pattern ttree already uses for `mouse` and
//! `set-clipboard` around its preview: read the old value, set ours, put the
//! old one back on the way out. Here the option is `window-size manual`, which
//! is what lets each window in the session hold its own size instead of being
//! resized to fit whichever client is attached.

use anyhow::{Context, Result};
use ttree_core::control_mode::ControlClient;
use ttree_core::tmux_socket::{self, TmuxSocket};

/// One tmux window backing one leaf.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub window: String,
    pub pane: String,
    pub name: String,
    pub command: String,
    /// How many panes the window holds. More than one means someone split it
    /// with plain tmux; only the active pane is composited, and the leaf's
    /// chrome says so.
    pub panes: usize,
    /// The size tmux currently has this window at. Used when adopting a window
    /// so its screen is parsed at the right width before the first layout pass
    /// runs: output arriving in the meantime would otherwise be wrapped to
    /// whatever placeholder size the parser started at.
    pub width: u16,
    pub height: u16,
}

/// Quote one argument for tmux's own command parser.
///
/// Commands sent over the control connection are parsed by tmux, not by a
/// shell, but they are still split on whitespace and honor quotes, so a window
/// name or a command with a space in it has to be quoted here.
pub fn quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%$".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `resize-window`, the one command whose call count actually matters: the
/// engine issues it only for leaves whose rect really changed.
pub fn resize_window_cmd(window: &str, cols: u16, rows: u16) -> String {
    format!("resize-window -t {} -x {} -y {}", quote(window), cols.max(1), rows.max(1))
}

/// `send-keys -H`, which takes each byte as a hex literal, so arbitrary input
/// (including escape sequences and UTF-8) goes through untouched.
pub fn send_keys_cmd(pane: &str, bytes: &[u8]) -> String {
    let mut cmd = String::with_capacity(24 + bytes.len() * 3);
    cmd.push_str("send-keys -t ");
    cmd.push_str(&quote(pane));
    cmd.push_str(" -H");
    for b in bytes {
        cmd.push(' ');
        cmd.push_str(&format!("{b:02x}"));
    }
    cmd
}

/// A detached new window, printing the ids the engine needs to key the leaf on.
/// Detached (`-d`) because a new leaf must never steal the terminal.
pub fn new_window_cmd(session: &str, command: Option<&str>) -> String {
    let mut cmd = format!(
        "new-window -d -P -F '#{{window_id}} #{{pane_id}}' -t {}",
        quote(&format!("{session}:"))
    );
    if let Some(c) = command {
        cmd.push(' ');
        cmd.push_str(&quote(c));
    }
    cmd
}

/// Import an existing window from anywhere else on the same server.
///
/// This is the payoff for sharing the user's ambient socket: the window keeps
/// its scrollback and its running process, so a live agent or build can be
/// pulled into the tiling view instead of being killed and restarted.
pub fn move_window_cmd(src_window: &str, session: &str) -> String {
    format!("move-window -s {} -t {}", quote(src_window), quote(&format!("{session}:")))
}

pub fn kill_window_cmd(window: &str) -> String {
    format!("kill-window -t {}", quote(window))
}

/// Resume a pane tmux paused for flow control.
pub fn resume_cmd(pane: &str) -> String {
    format!("refresh-client -A {}", quote(&format!("{pane}:continue")))
}

/// Respawn a leaf whose process exited, reusing its window.
pub fn respawn_cmd(window: &str, command: Option<&str>) -> String {
    let mut cmd = format!("respawn-window -k -t {}", quote(window));
    if let Some(c) = command {
        cmd.push(' ');
        cmd.push_str(&quote(c));
    }
    cmd
}

const FIELD: char = '\u{001f}';

/// Field-separated `list-windows`, matching the separator convention
/// `ttree-core`'s snapshot query already uses.
pub fn list_windows_cmd(session: &str) -> String {
    format!(
        "list-windows -t {} -F '#{{window_id}}{FIELD}#{{pane_id}}{FIELD}#{{window_name}}{FIELD}#{{pane_current_command}}{FIELD}#{{window_panes}}{FIELD}#{{window_width}}{FIELD}#{{window_height}}'",
        quote(session)
    )
}

/// Parse what [`list_windows_cmd`] returns. Pure, so reconciliation is tested
/// without tmux.
pub fn parse_window_list(text: &str) -> Vec<WindowInfo> {
    text.lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.trim_end_matches('\r').split(FIELD).collect();
            if parts.len() < 5 || !parts[0].starts_with('@') {
                return None;
            }
            Some(WindowInfo {
                window: parts[0].to_string(),
                pane: parts[1].to_string(),
                name: parts[2].to_string(),
                command: parts[3].to_string(),
                panes: parts[4].parse().unwrap_or(1),
                width: parts.get(5).and_then(|v| v.parse().ok()).unwrap_or(0),
                height: parts.get(6).and_then(|v| v.parse().ok()).unwrap_or(0),
            })
        })
        .collect()
}

/// Parse the `#{window_id} #{pane_id}` reply from [`new_window_cmd`].
pub fn parse_new_window(reply: &str) -> Option<(String, String)> {
    let mut it = reply.split_whitespace();
    let window = it.next()?.to_string();
    let pane = it.next()?.to_string();
    if window.starts_with('@') && pane.starts_with('%') {
        Some((window, pane))
    } else {
        None
    }
}

/// The dedicated session, created if missing, with `window-size manual` set.
///
/// Returns the session id and whatever `window-size` was before, so exiting can
/// put it back. A session id rather than the name is deliberate: it is stable
/// under renames and needs no quoting in any later command.
pub struct Session {
    pub id: String,
    pub name: String,
    pub previous_window_size: Option<String>,
    pub created: bool,
}

impl Session {
    pub async fn ensure(socket: &TmuxSocket, name: &str, cols: u16, rows: u16) -> Result<Session> {
        let existing = tmux_socket::run(
            socket,
            &["list-sessions", "-F", "#{session_id}\u{001f}#{session_name}"],
        )
        .await
        .unwrap_or_default();
        let found = existing.lines().find_map(|l| {
            let (id, n) = l.split_once('\u{001f}')?;
            (n == name).then(|| id.to_string())
        });

        let (id, created) = match found {
            Some(id) => (id, false),
            None => {
                // `-d` so creating the workspace never takes over the terminal
                // ttree-tile is drawing in.
                let id = tmux_socket::run(
                    socket,
                    &[
                        "new-session",
                        "-d",
                        "-s",
                        name,
                        "-x",
                        &cols.max(20).to_string(),
                        "-y",
                        &rows.max(6).to_string(),
                        "-P",
                        "-F",
                        "#{session_id}",
                    ],
                )
                .await
                .context("creating the tiling session")?;
                (id.trim().to_string(), true)
            }
        };

        // Only this session is touched: the user's other sessions keep whatever
        // window-size they had, which is the isolation the spec asks for.
        let previous = tmux_socket::run(socket, &["show-options", "-t", &id, "-v", "window-size"])
            .await
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        tmux_socket::run(socket, &["set-option", "-t", &id, "window-size", "manual"])
            .await
            .context("setting window-size manual on the tiling session")?;

        Ok(Session { id, name: name.to_string(), previous_window_size: previous, created })
    }

    /// Put `window-size` back the way it was. Best effort: this runs on the way
    /// out, including from the panic hook, and a failure here must never
    /// replace the real error.
    pub fn restore_blocking(&self, socket: &TmuxSocket) {
        let mut cmd = socket.std_command();
        match &self.previous_window_size {
            Some(v) => {
                cmd.args(["set-option", "-t", &self.id, "window-size", v]);
            }
            None => {
                cmd.args(["set-option", "-u", "-t", &self.id, "window-size"]);
            }
        }
        let _ =
            cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }
}

/// Read the session's current windows through the control connection.
pub async fn list_windows(ctl: &ControlClient, session: &str) -> Result<Vec<WindowInfo>> {
    let reply = ctl.command(list_windows_cmd(session)).await?;
    if reply.error {
        anyhow::bail!("list-windows failed: {}", reply.text());
    }
    Ok(parse_window_list(&reply.text()))
}

/// Create a leaf's window and return its ids.
pub async fn new_window(
    ctl: &ControlClient,
    session: &str,
    command: Option<&str>,
) -> Result<(String, String)> {
    let reply = ctl.command(new_window_cmd(session, command)).await?;
    if reply.error {
        anyhow::bail!("new-window failed: {}", reply.text());
    }
    parse_new_window(&reply.first_line())
        .with_context(|| format!("unexpected new-window reply: {:?}", reply.text()))
}

/// Move an existing window into the tiling session, then report its pane.
pub async fn import_window(
    ctl: &ControlClient,
    session: &str,
    src_window: &str,
) -> Result<WindowInfo> {
    let reply = ctl.command(move_window_cmd(src_window, session)).await?;
    if reply.error {
        anyhow::bail!("move-window failed: {}", reply.text());
    }
    let windows = list_windows(ctl, session).await?;
    windows
        .into_iter()
        .find(|w| w.window == src_window)
        .with_context(|| format!("{src_window} did not arrive in {session}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_leaves_plain_arguments_alone() {
        assert_eq!(quote("@12"), "@12");
        assert_eq!(quote("%3"), "%3");
        assert_eq!(quote("ttree-tile:"), "ttree-tile:");
        assert_eq!(quote("/bin/sh"), "/bin/sh");
    }

    #[test]
    fn quoting_protects_spaces_and_quotes() {
        assert_eq!(quote("my session"), "'my session'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
        // A name crafted to break out of the command still ends up as one
        // argument.
        assert_eq!(quote("a; kill-server"), "'a; kill-server'");
    }

    #[test]
    fn resize_is_addressed_by_window_id_with_a_floor_of_one_cell() {
        assert_eq!(resize_window_cmd("@4", 80, 24), "resize-window -t @4 -x 80 -y 24");
        assert_eq!(resize_window_cmd("@4", 0, 0), "resize-window -t @4 -x 1 -y 1");
    }

    #[test]
    fn send_keys_encodes_every_byte_as_hex() {
        assert_eq!(send_keys_cmd("%2", b"hi"), "send-keys -t %2 -H 68 69");
        // An escape sequence and a high UTF-8 byte survive intact.
        assert_eq!(
            send_keys_cmd("%2", &[0x1b, b'[', b'A', 0xc3, 0xa9]),
            "send-keys -t %2 -H 1b 5b 41 c3 a9"
        );
        assert_eq!(send_keys_cmd("%2", &[]), "send-keys -t %2 -H");
    }

    #[test]
    fn new_window_is_detached_and_prints_both_ids() {
        let cmd = new_window_cmd("ttree-tile", None);
        assert!(cmd.starts_with("new-window -d -P -F '#{window_id} #{pane_id}'"), "{cmd}");
        assert!(cmd.ends_with("-t ttree-tile:"), "{cmd}");
        let cmd = new_window_cmd("ttree-tile", Some("htop -d 5"));
        assert!(cmd.ends_with("-t ttree-tile: 'htop -d 5'"), "{cmd}");
    }

    #[test]
    fn import_uses_move_window_within_the_one_server() {
        assert_eq!(move_window_cmd("@9", "ttree-tile"), "move-window -s @9 -t ttree-tile:");
        assert_eq!(move_window_cmd("@9", "my tiles"), "move-window -s @9 -t 'my tiles:'");
    }

    #[test]
    fn the_window_list_parses_into_leaf_facts() {
        let text = "@0\u{1f}%0\u{1f}zsh\u{1f}zsh\u{1f}1\u{1f}80\u{1f}24\n\
                    @3\u{1f}%7\u{1f}my win\u{1f}htop\u{1f}2\u{1f}40\u{1f}10";
        let got = parse_window_list(text);
        assert_eq!(
            got,
            vec![
                WindowInfo {
                    window: "@0".into(),
                    pane: "%0".into(),
                    name: "zsh".into(),
                    command: "zsh".into(),
                    panes: 1,
                    width: 80,
                    height: 24,
                },
                WindowInfo {
                    window: "@3".into(),
                    pane: "%7".into(),
                    name: "my win".into(),
                    command: "htop".into(),
                    panes: 2,
                    width: 40,
                    height: 10,
                },
            ]
        );
    }

    #[test]
    fn the_window_list_ignores_noise() {
        // Control-mode replies can carry blank lines; a line that isn't a
        // window must not become a phantom leaf.
        assert!(parse_window_list("\n\nno separators here\n").is_empty());
        assert!(parse_window_list("").is_empty());
        // An older tmux with fewer fields still parses, minus the sizes.
        let short = parse_window_list("@1\u{1f}%1\u{1f}n\u{1f}sh\u{1f}1");
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].width, 0);
    }

    #[test]
    fn new_window_replies_parse_and_bad_ones_do_not() {
        assert_eq!(parse_new_window("@5 %9"), Some(("@5".into(), "%9".into())));
        assert_eq!(parse_new_window("@5 %9 extra"), Some(("@5".into(), "%9".into())));
        assert_eq!(parse_new_window("5 9"), None);
        assert_eq!(parse_new_window(""), None);
        assert_eq!(parse_new_window("@5"), None);
    }

    #[test]
    fn respawn_and_resume_have_their_tmux_spellings() {
        assert_eq!(respawn_cmd("@2", None), "respawn-window -k -t @2");
        assert_eq!(respawn_cmd("@2", Some("sh -c ls")), "respawn-window -k -t @2 'sh -c ls'");
        assert_eq!(resume_cmd("%4"), "refresh-client -A %4:continue");
    }
}
