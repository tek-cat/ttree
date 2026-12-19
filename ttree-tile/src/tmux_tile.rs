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
use ttree_core::control_mode::{ControlClient, Reply};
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
    /// The pane's working directory.
    pub path: String,
    /// The pane's first process, whose terminal says what is in the foreground.
    pub pid: u32,
    /// The stable key ttree-tile tagged this window with, if any.
    pub key: String,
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

/// The most bytes one `send-keys` carries. Each is an argument of its own, and
/// tmux's parser gives up somewhere between 5000 and 10000 of them ("memory
/// exhausted"), which lost a long paste whole. Small is also faster: tmux
/// takes 60 kB in pieces of 256 in a third of the time it does in 4096.
const KEYS_PER_COMMAND: usize = 256;

/// Input for a pane, in as many commands as tmux needs. They run in order, so
/// a piece may end anywhere, inside a character included.
pub fn send_keys_cmds<'a>(pane: &'a str, bytes: &'a [u8]) -> impl Iterator<Item = String> + 'a {
    bytes.chunks(KEYS_PER_COMMAND).map(move |piece| send_keys_cmd(pane, piece))
}

/// `send-keys -H`, which takes each byte as a hex literal, so arbitrary input
/// (including escape sequences and UTF-8) goes through untouched.
fn send_keys_cmd(pane: &str, bytes: &[u8]) -> String {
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
///
/// `command` is tmux's argv for the pane: one element is run by the user's
/// shell, several are executed directly. `cwd` starts it in that directory and
/// `key` is exported as the pane's stable id.
pub fn new_window_cmd(
    session: &str,
    command: &[String],
    cwd: Option<&str>,
    key: Option<&str>,
) -> String {
    let mut cmd = "new-window -d -P -F '#{window_id} #{pane_id}'".to_string();
    if let Some(dir) = cwd {
        cmd.push_str(" -c ");
        cmd.push_str(&quote(dir));
    }
    if let Some(key) = key {
        cmd.push_str(" -e ");
        cmd.push_str(&quote(&format!("{}={key}", crate::restore::PANE_ENV)));
    }
    cmd.push_str(" -t ");
    cmd.push_str(&quote(&format!("{session}:")));
    for arg in command {
        cmd.push(' ');
        cmd.push_str(&quote(arg));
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

/// Tag a window with its pane's stable key, as a tmux user option.
///
/// tmux numbers windows from `@0` again after its server restarts, so a saved
/// window id alone can name a different window. The key says whether it
/// really is the same one.
/// Send a window to another session, by that session's id, without making it
/// the current window there: sending panes away must not rearrange what someone
/// attached to that session is looking at.
pub fn send_window_cmd(window: &str, session_id: &str) -> String {
    format!("move-window -d -s {} -t {}", quote(window), quote(&format!("{session_id}:")))
}

/// Let tmux size a window again. `resize-window` pinned it at a tile's size,
/// and restoring a session re-fits every window the same way.
pub fn refit_window_cmd(window: &str) -> String {
    format!("resize-window -A -t {}", quote(window))
}

pub fn tag_window_cmd(window: &str, key: &str) -> String {
    format!("set-option -w -t {} @ttree_tile_key {}", quote(window), quote(key))
}

/// tmux's own `automatic-rename-format`, for when it cannot be read.
pub const AUTOMATIC_NAME: &str =
    "#{?pane_in_mode,[tmux],#{pane_current_command}}#{?pane_dead,[dead],}";

/// An `automatic-rename-format` that names a window after the Claude Code
/// session in it, and by `otherwise`, the format it replaces, in every other
/// case.
///
/// Claude Code sets its terminal title to a mark, a space and the session's
/// name (`/rename`, or the name it gives a session itself), and to `Claude
/// Code` while there is none. The mark turns with its spinner, so any one
/// word without a letter or digit counts as one. The program is `claude`, or
/// its version number where the binary is called that. The title is a value
/// to tmux, never expanded again, so a `#{...}` or a comma in one is text.
pub fn name_format(otherwise: &str) -> String {
    let name = "#{s/^[^ ]* //:pane_title}";
    let is_claude = "#{m/r:^(claude|[0-9]+[.][0-9]+[.][0-9]+)$,#{pane_current_command}}";
    let is_marked = "#{m/r:^[^ a-zA-Z0-9]+ .,#{pane_title}}";
    let is_named = format!("#{{!=:{name},Claude Code}}");
    format!("#{{?#{{&&:{is_claude},#{{&&:{is_marked},{is_named}}}}},#{{=32:{name}}},{otherwise}}}")
}

/// Give a window [`name_format`]. `-o` leaves a format somebody set on this
/// window alone, and makes doing it again free.
///
/// Then `automatic-rename` is set to what it already is, which is what makes
/// tmux work the name out now where it is on: otherwise it waits for output,
/// and a Claude Code sitting idle writes none. A window named by hand has it
/// off and keeps its name. Not `if-shell`: the command it runs answers with a
/// reply of its own, and every reply after it would go to the wrong request.
pub fn name_after_program_cmds(window: &str, format: &str) -> [String; 2] {
    let window = quote(window);
    [
        format!("set-option -w -o -q -t {window} automatic-rename-format {}", quote(format)),
        format!("set-option -w -F -t {window} automatic-rename '#{{?automatic-rename,on,off}}'"),
    ]
}

/// Let a window's programs send images in tmux's passthrough. With it off, as
/// it is by default, Claude Code sends them bare, and tmux takes a bare
/// `ESC _` string for the pane's title: the window lost its session's name to
/// a page of base64. `-o` leaves a window's own setting, `-q` a tmux before
/// 3.3, which has no such option.
pub fn allow_images_cmd(window: &str) -> String {
    format!("set-option -w -o -q -t {} allow-passthrough on", quote(window))
}

pub fn kill_window_cmd(window: &str) -> String {
    format!("kill-window -t {}", quote(window))
}

/// Resume a pane tmux paused for flow control.
pub fn resume_cmd(pane: &str) -> String {
    format!("refresh-client -A {}", quote(&format!("{pane}:continue")))
}

/// What tmux shows in a pane, as bytes that draw it on a fresh screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seed {
    /// The size tmux has the pane at, which the bytes are laid out for.
    pub rows: u16,
    pub cols: u16,
    pub bytes: Vec<u8>,
}

/// Size, cursor and input modes, in the order [`parse_seed`] reads them.
///
/// `bracket_paste_flag` is asked for as a conditional because tmux before 3.6
/// does not have it and would print nothing, leaving one number short and the
/// whole seed refused; a conditional on an unknown variable reads `0`.
const SEED_FORMAT: &str = "#{pane_width} #{pane_height} #{cursor_x} #{cursor_y} #{cursor_flag} \
     #{alternate_on} #{alternate_saved_x} #{alternate_saved_y} #{?bracket_paste_flag,1,0} \
     #{mouse_standard_flag} #{mouse_button_flag} #{mouse_any_flag} #{mouse_sgr_flag} \
     #{mouse_utf8_flag} #{keypad_cursor_flag} #{keypad_flag}";

/// The commands that read a pane's screen: the screen hidden behind an
/// alternate one (`-a`, quietly empty when there is none), the pane's size,
/// cursor and modes, then what it shows. `-e` keeps colors and `-N` trailing
/// spaces, so a colored background survives.
///
/// What shows is read last on purpose. tmux runs commands that arrive together
/// back to back, but if it ever read these in two goes, output in between is
/// then in the capture rather than lost behind it.
pub fn seed_cmds(pane: &str) -> Vec<String> {
    let pane = quote(pane);
    vec![
        format!("capture-pane -a -q -p -e -N -t {pane}"),
        format!("display-message -p -t {pane} '{SEED_FORMAT}'"),
        format!("capture-pane -p -e -N -t {pane}"),
    ]
}

/// Turn the replies to [`seed_cmds`] into a screen. `None` when the pane is
/// gone or a reply is not what was asked for, in which case the pane simply
/// keeps the screen it has.
pub fn parse_seed(replies: &[Reply]) -> Option<Seed> {
    let [primary, info, visible] = replies else { return None };
    if info.error || visible.error {
        return None;
    }
    let fields: Vec<u32> =
        info.first_line().split_whitespace().map(|f| f.parse().ok()).collect::<Option<_>>()?;
    let [cols, rows, cx, cy, cursor, alternate, saved_x, saved_y, paste, standard, button, any, sgr, utf8, keypad_cursor, keypad] =
        fields[..]
    else {
        return None;
    };
    let (rows, cols) = (u16::try_from(rows).ok()?, u16::try_from(cols).ok()?);
    if rows == 0 || cols == 0 {
        return None;
    }

    let mut bytes = Vec::new();
    let mut put = |s: &str| bytes.extend_from_slice(s.as_bytes());
    put("\x1b[H\x1b[2J");
    // Each row placed explicitly, and no reset between rows: `-e` carries
    // attributes from one line into the next rather than repeating them.
    let paint = |bytes: &mut Vec<u8>, lines: &[Vec<u8>]| {
        for (row, line) in lines.iter().take(rows as usize).enumerate() {
            bytes.extend_from_slice(format!("\x1b[{};1H", row + 1).as_bytes());
            bytes.extend_from_slice(line);
        }
        bytes.extend_from_slice(b"\x1b[0m");
    };
    if alternate != 0 && !primary.error {
        // The shell underneath a full-screen program, then the switch, from
        // the cursor tmux saved for it, so leaving the program restores both.
        paint(&mut bytes, &primary.lines);
        bytes.extend_from_slice(
            format!("\x1b[{};{}H\x1b[?1049h", saved_y.saturating_add(1), saved_x.saturating_add(1))
                .as_bytes(),
        );
    }
    paint(&mut bytes, &visible.lines);
    let mut put = |on: u32, s: &str| {
        if on != 0 {
            bytes.extend_from_slice(s.as_bytes());
        }
    };
    put(u32::from(cursor == 0), "\x1b[?25l");
    put(paste, "\x1b[?2004h");
    // vt100 keeps one mouse mode, so the most inclusive one goes last.
    put(standard, "\x1b[?1000h");
    put(button, "\x1b[?1002h");
    put(any, "\x1b[?1003h");
    put(utf8, "\x1b[?1005h");
    put(sgr, "\x1b[?1006h");
    put(keypad_cursor, "\x1b[?1h");
    put(keypad, "\x1b=");
    bytes.extend_from_slice(
        format!("\x1b[{};{}H", cy.saturating_add(1), cx.saturating_add(1)).as_bytes(),
    );
    Some(Seed { rows, cols, bytes })
}

use ttree_core::fields::{self, FIELD};

/// Field-separated `list-windows`, matching the separator convention
/// `ttree-core`'s snapshot query already uses.
pub fn list_windows_cmd(session: &str) -> String {
    format!(
        "list-windows -t {} -F '#{{window_id}}{FIELD}#{{pane_id}}{FIELD}#{{window_name}}{FIELD}#{{pane_current_command}}{FIELD}#{{window_panes}}{FIELD}#{{window_width}}{FIELD}#{{window_height}}{FIELD}#{{pane_current_path}}{FIELD}#{{pane_pid}}{FIELD}#{{@ttree_tile_key}}'",
        quote(session)
    )
}

/// Parse what [`list_windows_cmd`] returns. Pure, so reconciliation is tested
/// without tmux.
pub fn parse_window_list(text: &str) -> Vec<WindowInfo> {
    text.lines()
        .filter_map(|line| {
            let parts: Vec<&str> = fields::split(line.trim_end_matches('\r'));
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
                path: parts.get(7).map(|v| v.to_string()).unwrap_or_default(),
                pid: parts.get(8).and_then(|v| v.parse().ok()).unwrap_or(0),
                key: parts.get(9).map(|v| v.to_string()).unwrap_or_default(),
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
#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub previous_window_size: Option<String>,
    pub previous_detach_on_destroy: Option<String>,
    pub created: bool,
}

/// Read one session option's own value, `None` when it is inherited.
async fn session_option(socket: &TmuxSocket, id: &str, name: &str) -> Option<String> {
    tmux_socket::run(socket, &["show-options", "-t", id, "-v", name])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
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
            let [id, n] = fields::split(l)[..] else { return None };
            (n == name).then(|| id.to_string())
        });

        let (id, created) = match found {
            Some(id) => (id, false),
            None => {
                // `-d` so creating the workspace never takes over the terminal
                // ttree-tile is drawing in.
                let (cols, rows) = (cols.max(20).to_string(), rows.max(6).to_string());
                let mut args = vec!["new-session", "-d", "-s", name, "-x", &cols, "-y", &rows];
                // Here and not only once attached, or the session's first
                // shell would be the one without it.
                let images = format!("{}=1", crate::graphics::CLAUDE_IMAGES_ENV);
                if crate::graphics::supported() {
                    args.extend(["-e", &images]);
                }
                args.extend(["-P", "-F", "#{session_id}"]);
                let id =
                    tmux_socket::run(socket, &args).await.context("creating the tiling session")?;
                (id.trim().to_string(), true)
            }
        };

        // Read before anything is set, so exiting can put these back.
        let previous = session_option(socket, &id, "window-size").await;
        let previous_detach = session_option(socket, &id, "detach-on-destroy").await;
        let session = Session {
            id,
            name: name.to_string(),
            previous_window_size: previous,
            previous_detach_on_destroy: previous_detach,
            created,
        };
        session.reclaim(socket).await?;
        Ok(session)
    }

    /// Set ttree-tile's options on the session.
    ///
    /// Apart from [`Session::ensure`] for a session handed back part way
    /// through a switch that then failed: its values from before ttree-tile
    /// are already known, and reading them again would only read these.
    pub async fn reclaim(&self, socket: &TmuxSocket) -> Result<()> {
        let id = self.id.as_str();
        // Only this session is touched: the user's other sessions keep whatever
        // window-size they had, which is the isolation the spec asks for.
        tmux_socket::run(socket, &["set-option", "-t", id, "window-size", "manual"])
            .await
            .context("setting window-size manual on the tiling session")?;

        // When this session's last window closes, a client attached to it is
        // normally switched to some other session on the server. For the
        // control client that would mean silently attaching to one of the
        // user's own sessions. `detach-on-destroy on` makes tmux end the
        // connection instead, which is what lets ttree-tile notice the
        // workspace is gone.
        tmux_socket::run(socket, &["set-option", "-t", id, "detach-on-destroy", "on"])
            .await
            .context("setting detach-on-destroy on the tiling session")?;

        // Marked as a workspace, and left marked on the way out: it is still
        // a workspace to come back to, and the marker changes nothing tmux
        // does.
        tmux_socket::run(socket, &["set-option", "-t", id, crate::workspaces::MARKER, "1"])
            .await
            .context("marking the tiling session as a workspace")?;
        Ok(())
    }

    /// Put the session back the way it was. Best effort: this runs on the way
    /// out, including from the panic hook, and a failure here must never
    /// replace the real error.
    pub fn restore_blocking(&self, socket: &TmuxSocket) {
        restore_blocking(
            socket,
            &self.id,
            self.previous_window_size.as_deref(),
            self.previous_detach_on_destroy.as_deref(),
        );
    }
}

/// The restore itself, callable from the panic hook, which cannot hold a
/// `Session`.
///
/// Restoring `window-size` alone is not enough: tmux re-fits only the window a
/// client is looking at, and every other window keeps the size ttree-tile gave
/// it until something forces a recalculation. `resize-window -A` does that for
/// each window, so a plain `tmux attach` afterwards sees normally sized windows
/// rather than ones stuck at a tiled pane's dimensions.
pub fn restore_blocking(
    socket: &TmuxSocket,
    session: &str,
    window_size: Option<&str>,
    detach_on_destroy: Option<&str>,
) {
    let run = |args: &[&str]| {
        let _ = socket
            .std_command()
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    };
    // Windows first, options second: `resize-window` sets `window-size manual`
    // as a side effect, so re-fitting after restoring the option would undo
    // the restore. Listed here rather than passed in, so the panic hook re-fits
    // whatever windows exist at the moment of the crash.
    let listed = socket
        .std_command()
        .args(["list-windows", "-t", session, "-F", "#{window_id}"])
        .stderr(std::process::Stdio::null())
        .output();
    if let Ok(out) = listed {
        for window in String::from_utf8_lossy(&out.stdout).lines() {
            run(&["resize-window", "-A", "-t", window.trim()]);
        }
    }
    match window_size {
        Some(v) => run(&["set-option", "-t", session, "window-size", v]),
        None => run(&["set-option", "-u", "-t", session, "window-size"]),
    }
    match detach_on_destroy {
        Some(v) => run(&["set-option", "-t", session, "detach-on-destroy", v]),
        None => run(&["set-option", "-u", "-t", session, "detach-on-destroy"]),
    }
}

/// Whether a session still exists on the server. `false` as well when the server
/// itself is gone, which for ttree-tile means the same thing: the workspace
/// ended.
pub async fn session_exists(socket: &TmuxSocket, session: &str) -> bool {
    tmux_socket::run(socket, &["has-session", "-t", session]).await.is_ok()
}

/// Whether `$TMUX` (`tmux_env`) names the server whose socket is
/// `socket_path`. The path is `$TMUX`'s first comma-separated field.
pub fn same_server(tmux_env: Option<&str>, socket_path: &str) -> bool {
    let Some(theirs) = tmux_env.and_then(|v| v.split(',').next()).map(str::trim) else {
        return false;
    };
    !theirs.is_empty() && theirs == socket_path.trim()
}

/// What a refused import says, in the bar and in the error.
pub const OWN_WINDOW_REFUSAL: &str = "ttree is running in it";

/// The pane ttree-tile is running in, when that pane is on this server.
///
/// Asked rather than assumed: `$TMUX_PANE` is a pane id, and pane ids repeat
/// across servers, so on a different server (`-L elsewhere`) the same id is
/// somebody else's pane. Whichever server answers reports its own
/// `#{socket_path}`, which says whether it is the one `$TMUX` names.
pub async fn own_pane(socket: &TmuxSocket) -> Option<String> {
    let pane = std::env::var("TMUX_PANE").ok()?.trim().to_string();
    if !pane.starts_with('%') {
        return None;
    }
    let tmux = std::env::var("TMUX").ok()?;
    let path =
        tmux_socket::run(socket, &["display-message", "-p", "-t", &pane, "#{socket_path}"]).await;
    same_server(Some(&tmux), &path.ok()?).then_some(pane)
}

/// The name of the session `pane` is in, through a tmux process.
pub async fn session_of_pane(socket: &TmuxSocket, pane: &str) -> Option<String> {
    let name =
        tmux_socket::run(socket, &["display-message", "-p", "-t", pane, "#{session_name}"]).await;
    name.ok().map(|n| n.trim().to_string()).filter(|n| !n.is_empty())
}

/// Whether a window target holds `pane`. `false` when the target resolves to
/// nothing, so tmux is left to report that itself.
pub async fn window_holds_pane(ctl: &ControlClient, target: &str, pane: &str) -> bool {
    let cmd = format!("list-panes -t {} -F '#{{pane_id}}'", quote(target));
    match ctl.command(cmd).await {
        Ok(reply) if !reply.error => holds(&reply.text(), pane),
        _ => false,
    }
}

/// The same question through a tmux process, for a follower, which holds no
/// control connection of its own.
pub async fn window_holds_pane_on(socket: &TmuxSocket, target: &str, pane: &str) -> bool {
    match tmux_socket::run(socket, &["list-panes", "-t", target, "-F", "#{pane_id}"]).await {
        Ok(text) => holds(&text, pane),
        Err(_) => false,
    }
}

fn holds(text: &str, pane: &str) -> bool {
    text.lines().any(|line| line.trim() == pane)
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
    command: &[String],
    cwd: Option<&str>,
    key: Option<&str>,
) -> Result<(String, String)> {
    let reply = ctl.command(new_window_cmd(session, command, cwd, key)).await?;
    if reply.error {
        anyhow::bail!("new-window failed: {}", reply.text());
    }
    parse_new_window(&reply.first_line())
        .with_context(|| format!("unexpected new-window reply: {:?}", reply.text()))
}

/// Move an existing window into the tiling session, then report its pane.
/// Every window on the server, for [`pick_window`]: id, session id, session
/// name and window name.
pub fn all_windows_cmd() -> String {
    format!(
        "list-windows -a -F '#{{window_id}}{FIELD}#{{session_id}}{FIELD}#{{session_name}}{FIELD}#{{window_name}}'"
    )
}

/// Which window a typed import target means, as a window id.
///
/// An id is taken as it is. A name is looked up across the whole server,
/// as `name` or `session:name`, because that is what the prompt offers: tmux
/// itself resolves a bare name only in the client's own session, which for
/// ttree's control client is the workspace, the one place an import never
/// comes from. Windows already in `workspace` are not candidates, and a name
/// that matches more than one window is refused with the ids to choose from
/// rather than taking whichever tmux would.
pub fn pick_window(listing: &str, workspace: &str, target: &str) -> Result<String> {
    let target = target.trim();
    if target.starts_with('@') {
        return Ok(target.to_string());
    }
    let found: Vec<&str> = listing
        .lines()
        .filter_map(|line| match fields::split(line.trim_end_matches('\r'))[..] {
            [id, session_id, session, name] if session_id != workspace => {
                let qualified =
                    target.split_once(':').is_some_and(|(s, n)| s == session && n == name);
                (name == target || qualified).then_some(id)
            }
            _ => None,
        })
        .collect();
    match found[..] {
        [one] => Ok(one.to_string()),
        [] => anyhow::bail!("no window named {target} outside this workspace"),
        _ => anyhow::bail!(
            "{target} names {} windows ({}); import one by id",
            found.len(),
            found.join(", ")
        ),
    }
}

/// [`pick_window`] against the live server.
pub async fn resolve_window(ctl: &ControlClient, workspace: &str, target: &str) -> Result<String> {
    if target.trim().starts_with('@') {
        return Ok(target.trim().to_string());
    }
    let reply = ctl.command(all_windows_cmd()).await?;
    if reply.error {
        anyhow::bail!("list-windows failed: {}", reply.text());
    }
    pick_window(&reply.text(), workspace, target)
}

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
    fn an_import_target_is_found_anywhere_on_the_server_but_the_workspace() {
        let f = FIELD;
        let listing = [
            format!("@1{f}$0{f}ttree-tile{f}editor"),
            format!("@2{f}$1{f}running{f}agent"),
            format!("@3{f}$1{f}running{f}tests"),
            format!("@4{f}$2{f}other{f}tests"),
            format!("@5{f}$0{f}ttree-tile{f}git"),
            format!("@6{f}$2{f}other{f}git"),
        ]
        .join("\n");
        let pick = |t: &str| pick_window(&listing, "$0", t);
        assert_eq!(pick("agent").unwrap(), "@2");
        assert_eq!(pick("@9").unwrap(), "@9", "an id is taken as it is");
        assert_eq!(pick("running:tests").unwrap(), "@3");
        // A git already in the workspace is not a candidate, so the other one
        // is the only match.
        assert_eq!(pick("git").unwrap(), "@6");
        let both = pick("tests").unwrap_err().to_string();
        assert!(both.contains("@3") && both.contains("@4"), "{both}");
        assert!(pick("editor").is_err(), "a window already tiled is not imported");
        assert!(pick("nope").is_err());
    }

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
        let cmd = new_window_cmd("ttree-tile", &[], None, None);
        assert!(cmd.starts_with("new-window -d -P -F '#{window_id} #{pane_id}'"), "{cmd}");
        assert!(cmd.ends_with("-t ttree-tile:"), "{cmd}");
        let cmd = new_window_cmd("ttree-tile", &["htop -d 5".into()], None, None);
        assert!(cmd.ends_with("-t ttree-tile: 'htop -d 5'"), "{cmd}");
    }

    #[test]
    fn a_restored_window_gets_its_directory_its_id_and_a_direct_argv() {
        let argv = vec!["sh".to_string(), "-c".into(), "claude --continue; exec x".into()];
        let cmd = new_window_cmd("s", &argv, Some("/home/u/my project"), Some("0123abcd"));
        assert!(cmd.contains(" -c '/home/u/my project'"), "{cmd}");
        assert!(cmd.contains(" -e TTREE_TILE_PANE=0123abcd"), "{cmd}");
        // Three words, so tmux executes them rather than handing one string to
        // whatever shell the user has.
        assert!(cmd.ends_with("-t s: sh -c 'claude --continue; exec x'"), "{cmd}");
    }

    #[test]
    fn a_window_is_tagged_with_its_key_as_a_user_option() {
        assert_eq!(
            tag_window_cmd("@3", "0123abcd"),
            "set-option -w -t @3 @ttree_tile_key 0123abcd"
        );
    }

    #[test]
    fn import_uses_move_window_within_the_one_server() {
        assert_eq!(move_window_cmd("@9", "ttree-tile"), "move-window -s @9 -t ttree-tile:");
        assert_eq!(move_window_cmd("@9", "my tiles"), "move-window -s @9 -t 'my tiles:'");
    }

    #[test]
    fn sending_a_window_away_names_the_session_by_id_and_leaves_its_current_window() {
        assert_eq!(send_window_cmd("@9", "$3"), "move-window -d -s @9 -t $3:");
        assert_eq!(refit_window_cmd("@9"), "resize-window -A -t @9");
    }

    #[test]
    fn the_window_list_parses_into_leaf_facts() {
        let text =
            "@0\u{1f}%0\u{1f}zsh\u{1f}zsh\u{1f}1\u{1f}80\u{1f}24\u{1f}/home/u\u{1f}4242\u{1f}k0\n\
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
                    path: "/home/u".into(),
                    pid: 4242,
                    key: "k0".into(),
                },
                WindowInfo {
                    window: "@3".into(),
                    pane: "%7".into(),
                    name: "my win".into(),
                    command: "htop".into(),
                    panes: 2,
                    width: 40,
                    height: 10,
                    path: String::new(),
                    pid: 0,
                    key: String::new(),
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

    fn reply(lines: &[&str]) -> Reply {
        Reply { lines: lines.iter().map(|l| l.as_bytes().to_vec()).collect(), error: false }
    }

    fn rows(parser: &vt100::Parser) -> Vec<String> {
        parser.screen().rows(0, parser.screen().size().1).collect()
    }

    #[test]
    fn a_seed_asks_for_both_screens_and_the_panes_state() {
        let cmds = seed_cmds("%4");
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0], "capture-pane -a -q -p -e -N -t %4");
        assert!(cmds[1].starts_with("display-message -p -t %4 '#{pane_width} "), "{}", cmds[1]);
        assert_eq!(cmds[2], "capture-pane -p -e -N -t %4", "what shows is read last");
    }

    #[test]
    fn a_seed_rebuilds_the_screen_tmux_shows() {
        // width height cursor_x cursor_y cursor alternate saved_x saved_y
        // bracketed-paste, mouse standard button any sgr utf8, keypad cursor,
        // keypad.
        let info = reply(&["20 4 3 1 1 0 4294967295 4294967295 1 1 0 0 1 0 0 0"]);
        let visible = reply(&["\x1b[31mred\x1b[39m plain", "%exit", "", ""]);
        let seed = parse_seed(&[reply(&[""]), info, visible]).expect("a seed");
        assert_eq!((seed.rows, seed.cols), (4, 20));

        let mut parser = vt100::Parser::new(4, 20, 0);
        parser.process(&seed.bytes);
        assert_eq!(rows(&parser), vec!["red plain", "%exit", "", ""]);
        let screen = parser.screen();
        assert_eq!(screen.cell(0, 0).unwrap().fgcolor(), vt100::Color::Idx(1));
        assert_eq!(screen.cell(0, 4).unwrap().fgcolor(), vt100::Color::Default);
        assert_eq!(screen.cursor_position(), (1, 3));
        assert!(!screen.hide_cursor());
        assert!(!screen.alternate_screen());
        // The modes the program set, so pastes and clicks follow them at once.
        assert!(screen.bracketed_paste());
        assert_eq!(screen.mouse_protocol_mode(), vt100::MouseProtocolMode::PressRelease);
        assert_eq!(screen.mouse_protocol_encoding(), vt100::MouseProtocolEncoding::Sgr);
    }

    #[test]
    fn a_seed_puts_a_full_screen_program_back_on_its_alternate_screen() {
        let info = reply(&["10 3 0 0 0 1 5 0 0 0 0 1 0 0 1 1"]);
        let visible = reply(&["vim", "~", "~"]);
        let primary = reply(&["$ vim", "", ""]);
        let seed = parse_seed(&[primary, info, visible]).expect("a seed");
        let mut parser = vt100::Parser::new(3, 10, 0);
        parser.process(&seed.bytes);
        assert_eq!(rows(&parser), vec!["vim", "~", "~"]);
        let screen = parser.screen();
        assert!(screen.alternate_screen());
        assert!(screen.hide_cursor());
        assert!(screen.application_cursor());
        assert!(screen.application_keypad());
        assert_eq!(screen.mouse_protocol_mode(), vt100::MouseProtocolMode::AnyMotion);
        // When the program exits, the shell it covered is still there, with
        // the cursor where the shell left it.
        parser.process(b"\x1b[?1049l");
        assert_eq!(rows(&parser)[0], "$ vim");
        assert_eq!(parser.screen().cursor_position(), (0, 5));
    }

    #[test]
    fn a_pane_that_is_gone_or_a_garbled_reply_seeds_nothing() {
        let gone = Reply { lines: vec![b"can't find pane: %9".to_vec()], error: true };
        assert!(parse_seed(&[gone.clone(), gone.clone(), gone]).is_none());
        assert!(parse_seed(&[reply(&[]), reply(&["nonsense"]), reply(&[])]).is_none());
        let empty = reply(&["0 0 0 0 1 0 0 0 0 0 0 0 0 0 0 0"]);
        assert!(parse_seed(&[reply(&[]), empty, reply(&[])]).is_none());
        assert!(parse_seed(&[]).is_none());
    }

    #[test]
    fn a_pane_from_the_environment_is_ours_only_on_the_same_server() {
        // $TMUX_PANE is a pane id on the server ttree-tile was started in. Pane
        // ids repeat across servers, so on another server (-L elsewhere) the
        // same id is somebody else's pane and must not be protected.
        let env = Some("/tmp/tmux-1000/default,4242,0");
        assert!(same_server(env, "/tmp/tmux-1000/default"));
        assert!(!same_server(env, "/tmp/tmux-1000/work"));
        assert!(!same_server(None, "/tmp/tmux-1000/default"));
        assert!(!same_server(Some(""), ""));
    }

    #[test]
    fn resume_has_its_tmux_spelling() {
        assert_eq!(resume_cmd("%4"), "refresh-client -A %4:continue");
    }
}
