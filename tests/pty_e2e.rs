//! End-to-end tests: the real binary, in a real PTY, against a real tmux.
//!
//! The binary is `ttree`, spawned with no subcommand, which is what makes
//! these the tests of the tiling mode: tiling is what a bare `ttree` runs.
//! They live in this package rather than `ttree-tile` because only the package
//! that owns a `[[bin]]` gets a `CARGO_BIN_EXE_*` path to it.
//!
//! Everything below runs on a **private tmux socket** and with
//! `XDG_CONFIG_HOME` pointed at a temporary directory, so the person running
//! the suite keeps their own sessions, layouts and coordination sockets
//! untouched.
//!
//! This is the only way to check the parts CLAUDE.md calls out as untestable
//! without a PTY: that the compositor actually paints panes and chrome, that a
//! keystroke reaches the program inside a pane and its output comes back, that
//! the keymap works through a terminal rather than only as a pure function,
//! and that a second instance follows the first instead of fighting it.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Once, RwLock};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};

static CONFIG_ONCE: Once = Once::new();
static COUNTER: AtomicU32 = AtomicU32::new(0);

fn isolate_config() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ttree-tile-e2e-cfg-{}", std::process::id()));
    CONFIG_ONCE.call_once(|| {
        let _ = std::fs::create_dir_all(&dir);
    });
    dir
}

/// A private tmux server, killed and cleaned up with the test.
struct TestTmux {
    name: String,
}

impl TestTmux {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        TestTmux { name: format!("ttree-tile-e2e-{}-{tag}-{n}", std::process::id()) }
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("tmux")
            .args(["-L", &self.name])
            .args(args)
            .output()
            .expect("running tmux");
        String::from_utf8_lossy(&out.stdout).to_string()
    }
}

impl Drop for TestTmux {
    fn drop(&mut self) {
        let _ = std::process::Command::new("tmux")
            .args(["-L", &self.name, "kill-server"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let uid = unsafe {
            extern "C" {
                fn getuid() -> u32;
            }
            getuid()
        };
        let _ = std::fs::remove_file(format!("/tmp/tmux-{uid}/{}", self.name));
    }
}

/// One ttree-tile process, with its screen parsed exactly as a terminal would.
struct TileProcess {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    screen: Arc<RwLock<vt100::Parser>>,
    /// Everything ttree-tile wrote to its terminal, for requests a screen
    /// cannot show (terminal modes it asked for).
    raw: Arc<Mutex<Vec<u8>>>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl TileProcess {
    fn spawn(tmux: &TestTmux, session: &str, cols: u16, rows: u16, extra: &[&str]) -> Self {
        Self::spawn_in("xterm-256color", tmux, session, cols, rows, extra)
    }

    /// In a terminal that says it is `term`.
    fn spawn_in(
        term: &str,
        tmux: &TestTmux,
        session: &str,
        cols: u16,
        rows: u16,
        extra: &[&str],
    ) -> Self {
        let config = isolate_config();
        // The server ttree-tile will attach to, started here so it carries
        // none of the user's tmux.conf and a plain shell: /bin/sh is at its
        // prompt as soon as it starts, where a login shell can still be
        // running rc files when a test looks at the pane.
        //
        // One invocation, with `exit-empty` off: a server with no sessions
        // exits as soon as the command that started it returns, so options
        // set by a second invocation would land on no server at all.
        tmux.tmux(&[
            "-f",
            "/dev/null",
            "start-server",
            ";",
            "set-option",
            "-g",
            "exit-empty",
            "off",
            ";",
            "set-option",
            "-g",
            "default-shell",
            "/bin/sh",
        ]);
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .expect("opening a pty");

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_ttree"));
        cmd.args(["-L", &tmux.name, "--session", session, "--no-animations"]);
        for arg in extra {
            cmd.arg(arg);
        }
        cmd.env("XDG_CONFIG_HOME", &config);
        cmd.env("TERM", term);
        if term != "xterm-256color" {
            // tmux refuses to start in a terminal the machine has no entry
            // for, and CI has none for Ghostty. One that says it is the same
            // as xterm is enough here.
            let source = config.join(format!("{term}.ti"));
            let entries = config.join("terminfo");
            std::fs::write(&source, format!("{term}|for tests,\n\tuse=xterm-256color,\n")).unwrap();
            let tic = std::process::Command::new("tic")
                .args(["-x", "-o"])
                .args([&entries, &source])
                .output()
                .expect("running tic");
            assert!(tic.status.success(), "{}", String::from_utf8_lossy(&tic.stderr));
            cmd.env("TERMINFO", entries);
        }
        // Not inside any tmux, whatever the suite was launched from.
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        let child = pair.slave.spawn_command(cmd).expect("spawning ttree");
        drop(pair.slave);

        let screen = Arc::new(RwLock::new(vt100::Parser::new(rows, cols, 0)));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        {
            let screen = screen.clone();
            let raw = raw.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut raw) = raw.lock() {
                        if raw.len() < 8 << 20 {
                            raw.extend_from_slice(&buf[..n]);
                        }
                    }
                    if let Ok(mut screen) = screen.write() {
                        screen.process(&buf[..n]);
                    }
                }
            });
        }
        let writer = pair.master.take_writer().expect("pty writer");
        TileProcess { child, writer, screen, raw, _master: pair.master }
    }

    fn wrote(&self, needle: &[u8]) -> bool {
        self.raw.lock().map(|r| r.windows(needle.len()).any(|w| w == needle)).unwrap_or(false)
    }

    /// Whether `then` was written somewhere after the first `first`.
    fn wrote_after(&self, first: &[u8], then: &[u8]) -> bool {
        let Ok(raw) = self.raw.lock() else { return false };
        let Some(at) = raw.windows(first.len()).position(|w| w == first) else { return false };
        raw[at + first.len()..].windows(then.len()).any(|w| w == then)
    }

    /// Wait for the process to exit, with its exit code.
    fn exit_code(&mut self, timeout: Duration) -> Option<u32> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status.exit_code());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        None
    }

    fn contents(&self) -> String {
        self.screen.read().map(|s| s.screen().contents()).unwrap_or_default()
    }

    /// The screen to the right of the sidebar, where the panes are.
    fn panes(&self) -> String {
        self.contents()
            .lines()
            .map(|l| l.chars().skip(SIDEBAR as usize).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Go into the focused pane, type a line, and come back out.
    fn type_in_pane(&mut self, line: &[u8]) {
        self.send(ENTER);
        assert!(self.wait_for("INTERACT", Duration::from_secs(10)), "{}", self.contents());
        self.send(line);
        self.send(b"\r");
    }

    /// Back to normal mode with the tmux prefix (C-b on the test server).
    fn leave_pane(&mut self) {
        self.send(PREFIX_D);
        assert!(self.wait_for("NORMAL", Duration::from_secs(10)), "{}", self.contents());
    }

    /// Quit from whatever mode it is in.
    fn quit(&mut self) {
        self.send(PREFIX_D);
        std::thread::sleep(Duration::from_millis(100));
        self.send(b"q");
        assert!(self.wait_for_exit(Duration::from_secs(10)), "ttree-tile did not exit");
    }

    fn send(&mut self, bytes: &[u8]) {
        // A write fails when ttree-tile has exited; its last screen says why.
        if let Err(e) = self.writer.write_all(bytes).and_then(|()| self.writer.flush()) {
            let raw = self.raw.lock().map(|r| r.clone()).unwrap_or_default();
            let tail = String::from_utf8_lossy(&raw[raw.len().saturating_sub(2000)..]).into_owned();
            panic!("writing to the pty: {e}\n{}\nlast output:\n{tail:?}", self.contents());
        }
    }

    /// Wait for the screen to contain `needle`.
    fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        self.wait_until(timeout, |screen| screen.contains(needle))
    }

    fn wait_until<F: Fn(&str) -> bool>(&self, timeout: Duration, ok: F) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if ok(&self.contents()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        false
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        false
    }
}

impl Drop for TileProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What ttree does to the terminal before its first frame, checked while the
/// process still runs, since exiting writes some of the same bytes again.
fn assert_terminal_prepared(tile: &TileProcess) {
    // An outer tmux or mosh can leave focus reporting on, and its `\e[I` /
    // `\e[O` then arrive split into Escape, `[` and `I` keypresses.
    assert!(tile.wrote(b"\x1b[?1004l"), "focus reporting was not turned off");
    // mosh and GNU screen do not clear the alternate screen on entry, and
    // ratatui only draws cells it thinks changed, so old output shows through.
    assert!(tile.wrote_after(b"\x1b[?1049h", b"\x1b[2J"), "the alternate screen was not cleared");
}

/// How many pane frames are on screen: every leaf draws a full border box, so
/// its top-left corner is one per pane.
fn pane_count(contents: &str) -> usize {
    // Every pane has one top-right corner: `┐` on a pane of its own and on
    // the loop that turns into the row naming a group's open pane, `┬` where
    // a pane in a group meets a divider, and `┤` where one meets the group's
    // right side. A group opening onto a split would count its loop as well,
    // which none of these tests build.
    contents.matches('┐').count() + contents.matches('┬').count() + contents.matches('┤').count()
}

/// Default sidebar width, so pane coordinates can be computed from it.
const SIDEBAR: u16 = 28;

const ENTER: &[u8] = b"\r";
const TAB: &[u8] = b"\t";
/// The tmux prefix (C-b on a server with no config of its own) then `d`.
const PREFIX_D: &[u8] = b"\x02d";

/// Wait for `read` to move off `before`, then for it to hold still, and
/// return where it settled (or what it reads after five seconds).
///
/// Holding still matters because one layout change is a `resize-window` per
/// pane: stopping at the first change read a total, or a pair of widths,
/// with only one of them applied, which failed on busy CI runners.
fn settled<T: PartialEq>(mut read: impl FnMut() -> T, before: T) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut now = read();
    while now == before && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(60));
        now = read();
    }
    let mut since = Instant::now();
    while Instant::now() < deadline && since.elapsed() < Duration::from_millis(300) {
        std::thread::sleep(Duration::from_millis(60));
        let next = read();
        if next != now {
            now = next;
            since = Instant::now();
        }
    }
    now
}

#[test]
fn it_starts_in_normal_mode_and_enter_types_into_the_pane() {
    let tmux = TestTmux::new("modes");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    // The sidebar is there from the start, on the workspace view.
    assert!(tile.contents().starts_with(" Workspace"), "{}", tile.contents());
    assert_terminal_prepared(&tile);

    // In normal mode, typing does not reach the pane. Digits are unbound, so
    // they would show up in the shell if they leaked.
    tile.send(b"8675309");
    std::thread::sleep(Duration::from_millis(800));
    assert!(!tile.contents().contains("8675309"), "normal mode typed into the pane");

    // Enter goes into the pane, where the same keys do reach it.
    tile.type_in_pane(b"printf 'IN-THE-PANE\\n'");
    assert!(tile.wait_for("IN-THE-PANE", Duration::from_secs(20)), "{}", tile.contents());

    // The prefix brings it back out, as in ttree's preview.
    tile.leave_pane();
    tile.quit();
}

#[test]
fn the_binary_composites_panes_and_carries_input_both_ways() {
    let tmux = TestTmux::new("compose");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(
        tile.wait_for("NORMAL", Duration::from_secs(20)),
        "no command bar:\n{}",
        tile.contents()
    );
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1),
        "{}",
        tile.contents()
    );

    // A keystroke reaches the shell in the pane, and its output comes back
    // through tmux control mode and onto the composited screen.
    tile.type_in_pane(b"printf 'HELLO-FROM-TILE\\n'");
    assert!(
        tile.wait_for("HELLO-FROM-TILE", Duration::from_secs(20)),
        "the pane never echoed our command:\n{}",
        tile.contents()
    );
    tile.leave_pane();

    // `%` opens a second pane beside the first: two frames, two windows in tmux.
    tile.send(b"%");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "expected two panes:\n{}",
        tile.contents()
    );
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id} #{window_width}"]);
    assert_eq!(windows.lines().count(), 2, "tmux should hold two windows: {windows}");
    // Each pane is sized to its own rect, not to the terminal or even to the
    // area right of the sidebar.
    let widths: Vec<u16> =
        windows.lines().filter_map(|l| l.split(' ').nth(1)?.parse().ok()).collect();
    assert!(widths.iter().all(|w| *w < 100 - SIDEBAR), "panes too wide: {windows}");

    // Typing goes to the new pane, which is the focused one.
    tile.type_in_pane(b"printf 'SECOND-PANE\\n'");
    assert!(tile.wait_for("SECOND-PANE", Duration::from_secs(20)), "{}", tile.contents());
    // And the first pane is still drawn: this is compositing, not switching.
    assert!(tile.contents().contains("HELLO-FROM-TILE"), "{}", tile.contents());
    tile.leave_pane();

    // `x` closes the focused pane, but asks first, and `n` keeps it.
    tile.send(b"x");
    assert!(
        tile.wait_for("[y/N]", Duration::from_secs(10)),
        "no confirmation:\n{}",
        tile.contents()
    );
    tile.send(b"n");
    assert!(tile.wait_until(Duration::from_secs(10), |s| !s.contains("[y/N]")));
    assert_eq!(pane_count(&tile.contents()), 2, "a cancelled close closed something");

    tile.send(b"x");
    assert!(tile.wait_for("[y/N]", Duration::from_secs(10)));
    tile.send(b"y");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 1),
        "the pane did not close:\n{}",
        tile.contents()
    );
    std::thread::sleep(Duration::from_millis(300));
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 1, "closing a pane should kill its window: {windows}");

    // `q` quits, and the pane that is left keeps running in tmux: ttree-tile is
    // a view, not the terminal itself.
    tile.quit();
    let survivors = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(survivors.lines().count(), 1, "quitting must not kill the panes: {survivors}");
}

#[test]
fn the_layout_keys_and_help_work_through_a_terminal() {
    let tmux = TestTmux::new("keys");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 120, 32, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // `v` splits below rather than beside.
    tile.send(b"v");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );
    let heights = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_height}"]);
    let heights: Vec<u16> = heights.lines().filter_map(|h| h.parse().ok()).collect();
    assert_eq!(heights.len(), 2);
    assert!(heights.iter().all(|h| *h < 30), "both panes should be short: {heights:?}");

    // `w` turns the container into tabs: one pane frame under a tab strip.
    tile.send(b"w");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 1),
        "a tabbed container should show one pane at a time:\n{}",
        tile.contents()
    );
    let top = tile.panes().lines().next().unwrap_or_default().to_string();
    // A strip is the box's top edge with a join between its names, where a
    // pane's own frame has `┌` and then its title.
    assert!(
        top.contains("┌─ ") && top.contains(" ──── "),
        "the top row should be a tab strip: {top:?}"
    );
    assert!(top.split_whitespace().count() >= 2, "a label per pane: {top:?}");
    // And the sidebar shows the container as tabbed.
    assert!(tile.contents().contains("tabbed (2)"), "{}", tile.contents());

    tile.send(b"h");
    std::thread::sleep(Duration::from_millis(300));

    // Help lists the bindings and any key dismisses it.
    tile.send(b"?");
    assert!(tile.wait_for("focus left", Duration::from_secs(10)), "{}", tile.contents());
    tile.send(b"z");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| !s.contains("focus left")),
        "help did not close:\n{}",
        tile.contents()
    );

    tile.quit();
}

#[test]
fn tab_shows_the_server_and_enter_imports_a_window_from_it() {
    let tmux = TestTmux::new("sessions");
    // Work already running elsewhere on the same server.
    tmux.tmux(&["new-session", "-d", "-s", "elsewhere", "-n", "busywork", "cat"]);
    let window = tmux.tmux(&["list-windows", "-t", "elsewhere", "-F", "#{window_id}"]);
    let window = window.trim().to_string();

    let mut tile = TileProcess::spawn(&tmux, "e2e", 110, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    tile.send(TAB);
    assert!(tile.wait_for(" Sessions", Duration::from_secs(10)), "{}", tile.contents());
    assert!(
        tile.wait_for("busywork", Duration::from_secs(10)),
        "the other session's window should be listed:\n{}",
        tile.contents()
    );
    // The workspace's own session is listed first, with its window marked as
    // already tiled.
    assert!(tile.contents().contains("●"), "{}", tile.contents());

    // Rows: e2e, its window, elsewhere, busywork. Walk down to busywork.
    for _ in 0..4 {
        tile.send(b"j");
        std::thread::sleep(Duration::from_millis(80));
    }
    tile.send(ENTER);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "importing should add a pane:\n{}",
        tile.contents()
    );
    // It moved into the workspace session rather than being copied.
    let ids = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert!(ids.lines().any(|l| l == window), "{window} should now be in e2e: {ids}");
    // And the sessions view marks it tiled now.
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| s.contains("busywork ●")),
        "{}",
        tile.contents()
    );

    // Tab goes back to the workspace view.
    tile.send(TAB);
    assert!(tile.wait_for(" Workspace", Duration::from_secs(10)), "{}", tile.contents());
    tile.quit();
}

#[test]
fn capital_a_attaches_another_session_here_and_detaching_comes_back() {
    let tmux = TestTmux::new("attach");
    // A session whose screen says which one it is, kept alive by `cat` so
    // there is something to attach to and detach from.
    tmux.tmux(&[
        "-f",
        "/dev/null",
        "new-session",
        "-d",
        "-s",
        "other",
        "-n",
        "marked",
        "sh -c 'echo ATTACHED-MARKER; exec cat'",
    ]);
    // Waited on in tmux itself, so a marker missing later is the attach's
    // fault and not a shell that had not printed yet.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !tmux.tmux(&["capture-pane", "-p", "-t", "other:marked"]).contains("ATTACHED-MARKER") {
        assert!(Instant::now() < deadline, "the other session never printed its marker");
        std::thread::sleep(Duration::from_millis(50));
    }
    let clients = |session: &str| {
        tmux.tmux(&["list-clients", "-t", session, "-F", "#{client_name}"]).trim().to_string()
    };

    let mut tile = TileProcess::spawn(&tmux, "e2e", 110, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    tile.send(TAB);
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| {
            let side = sidebar_of(s);
            side.starts_with(" Sessions") && side.contains("other")
        }),
        "{}",
        tile.contents()
    );
    // Rows: e2e, its window, other, marked. The first `j` selects row 0.
    for _ in 0..3 {
        tile.send(b"j");
        std::thread::sleep(Duration::from_millis(80));
    }
    tile.send(b"A");

    // The terminal is tmux's now: its own status line and the other session's
    // screen, with none of ttree-tile's chrome left underneath.
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| {
            s.contains("ATTACHED-MARKER") && s.contains("[other]") && !s.contains("NORMAL")
        }),
        "A did not attach the other session here:\n{}",
        tile.contents()
    );
    assert!(!clients("other").is_empty(), "tmux has no client on other");

    // Keys go to tmux, not to a reader ttree-tile left running: the prefix
    // detaches, and ttree-tile draws itself again on the same view.
    tile.send(PREFIX_D);
    // Nothing answers terminal queries here, as some terminals never do, so a
    // return that asked where the cursor was would stall and then draw only
    // the cells that changed since its last frame.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let screen = tile.contents();
        if screen.contains("NORMAL")
            && screen.starts_with(" Sessions")
            && !screen.contains("ATTACHED-MARKER")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ttree-tile did not come back after detaching:\n{screen}"
        );
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        !tile.wrote_after(b"[detached", b"\x1b[6n"),
        "taking the terminal back asked for the cursor position"
    );
    // A clean detach is not a failure worth a note in the bar.
    assert!(!tile.contents().contains("attach-session"), "{}", tile.contents());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !clients("other").is_empty() {
        assert!(Instant::now() < deadline, "a client stayed on other: {}", clients("other"));
        std::thread::sleep(Duration::from_millis(50));
    }

    // And it reads the keyboard again: Tab swaps the view and `%` splits.
    tile.send(TAB);
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| s.starts_with(" Workspace")),
        "{}",
        tile.contents()
    );
    tile.send(b"%");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "input did not come back after the attach:\n{}",
        tile.contents()
    );
    tile.quit();
}

#[test]
fn capital_w_lists_workspaces_and_switching_takes_the_tiling_and_the_socket_along() {
    let tmux = TestTmux::new("workspaces");
    let option = |session: &str, name: &str| {
        tmux.tmux(&["show-options", "-t", session, "-v", name]).trim().to_string()
    };
    let wait_option = |session: &str, name: &str, want: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while option(session, name) != want {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    };
    let socket_file = |session: &str| {
        ttree_tile::ipc::socket_path_in(
            &isolate_config().join("ttree"),
            session,
            &format!("L-{}", tmux.name),
        )
    };

    let mut tile = TileProcess::spawn(&tmux, "e2e", 110, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    let window = newest_window(&tmux, "e2e");
    // Cleared first: respawning keeps the old screen, and a CI runner's long
    // hostname makes its prompt wrap whatever is printed after it.
    run_in_window(
        &tmux,
        &window,
        "sh -c 'printf \"\\033[H\\033[2J\"; echo FIRST-WORKSPACE; exec cat'",
    );
    assert!(tile.wait_for("FIRST-WORKSPACE", Duration::from_secs(20)), "{}", tile.contents());
    assert!(socket_file("e2e").exists(), "no socket at {}", socket_file("e2e").display());

    tile.send(b"W");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| {
            let side = sidebar_of(s);
            side.starts_with(" Workspaces") && side.contains("1 e2e ●")
        }),
        "{}",
        tile.contents()
    );

    // `n` makes a workspace and switches to it.
    tile.send(b"n");
    assert!(tile.wait_for("New workspace", Duration::from_secs(10)), "{}", tile.contents());
    tile.send(b"second\r");
    assert!(wait_option("second", "window-size", "manual"), "second is not being tiled");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| {
            let side = sidebar_of(s);
            side.contains("2 second ●") && side.contains("1 e2e ") && !s.contains("FIRST-WORKSPACE")
        }),
        "the view did not move to the new workspace:\n{}",
        tile.contents()
    );
    assert!(wait_option("e2e", "window-size", ""), "e2e was not handed back");
    assert!(socket_file("second").exists(), "the socket did not follow the workspace");
    assert!(!socket_file("e2e").exists(), "the old workspace's socket was left behind");

    // `1` goes back, and the first workspace's pane shows what it had.
    tile.send(b"1");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| {
            sidebar_of(s).contains("1 e2e ●") && s.contains("FIRST-WORKSPACE")
        }),
        "{}",
        tile.contents()
    );
    assert!(wait_option("e2e", "window-size", "manual"));
    assert!(wait_option("second", "window-size", ""));
    assert!(socket_file("e2e").exists() && !socket_file("second").exists());

    // A workspace another instance holds is not taken from it.
    let mut other = TileProcess::spawn(&tmux, "second", 100, 26, &[]);
    assert!(other.wait_for("NORMAL", Duration::from_secs(20)), "{}", other.contents());
    assert!(wait_option("second", "window-size", "manual"));
    tile.send(b"2");
    assert!(
        tile.wait_for("second is open in another terminal", Duration::from_secs(10)),
        "{}",
        tile.contents()
    );
    other.quit();

    // Nor is a workspace left while another instance follows it.
    let mut follower = TileProcess::spawn(&tmux, "e2e", 100, 26, &[]);
    assert!(follower.wait_for("NORMAL", Duration::from_secs(20)), "{}", follower.contents());
    assert!(tile.wait_for("+1 watching", Duration::from_secs(15)), "{}", tile.contents());
    tile.send(b"2");
    assert!(
        tile.wait_for("another instance is watching this workspace", Duration::from_secs(10)),
        "{}",
        tile.contents()
    );
    follower.quit();
    // The counter, not the refusal: a note stays drawn until something else
    // redraws, since nothing wakes an idle loop just to clear it.
    assert!(tile.wait_until(Duration::from_secs(15), |s| !s.contains("+1 watching")));

    tile.send(b"2");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| sidebar_of(s).contains("2 second ●")),
        "{}",
        tile.contents()
    );
    tile.quit();
}

#[test]
fn a_second_instance_opens_with_the_first_ones_sidebar_and_then_keeps_its_own() {
    let tmux = TestTmux::new("followside");
    let mut first = TileProcess::spawn(&tmux, "shared", 110, 30, &["--fresh"]);
    assert!(first.wait_for("NORMAL", Duration::from_secs(20)), "{}", first.contents());
    first.send(TAB);
    assert!(
        first.wait_until(Duration::from_secs(10), |s| s.starts_with(" Sessions")),
        "{}",
        first.contents()
    );

    let mut second = TileProcess::spawn(&tmux, "shared", 100, 26, &[]);
    assert!(second.wait_for("NORMAL", Duration::from_secs(20)), "{}", second.contents());
    assert!(
        second.wait_until(Duration::from_secs(15), |s| s.starts_with(" Sessions")),
        "the follower did not open on the authority's view:\n{}",
        second.contents()
    );

    // Swapping the follower's view is its own business.
    second.send(TAB);
    assert!(
        second.wait_until(Duration::from_secs(10), |s| s.starts_with(" Workspace")),
        "{}",
        second.contents()
    );
    std::thread::sleep(Duration::from_millis(2500));
    assert!(
        second.contents().starts_with(" Workspace"),
        "a later snapshot put the authority's view back:\n{}",
        second.contents()
    );
    assert!(first.contents().starts_with(" Sessions"), "{}", first.contents());
    second.quit();
    first.quit();
}

#[test]
fn a_second_instance_follows_the_first_at_its_own_size() {
    let tmux = TestTmux::new("follow");
    let mut first = TileProcess::spawn(&tmux, "shared", 120, 34, &["--fresh"]);
    assert!(first.wait_for("NORMAL", Duration::from_secs(20)), "{}", first.contents());
    assert!(first.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // Two panes, with something recognizable in the first.
    first.type_in_pane(b"printf 'PANE-ONE-MARKER\\n'");
    assert!(first.wait_for("PANE-ONE-MARKER", Duration::from_secs(20)), "{}", first.contents());
    first.leave_pane();
    first.send(b"%");
    assert!(
        first.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        first.contents()
    );

    // A second instance, on a deliberately different terminal size, joins as a
    // follower rather than starting its own control connection.
    let mut second = TileProcess::spawn(&tmux, "shared", 100, 24, &[]);
    assert!(second.wait_for("NORMAL", Duration::from_secs(20)), "{}", second.contents());
    assert_terminal_prepared(&second);
    assert!(
        second.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "the follower should render the same two panes:\n{}",
        second.contents()
    );
    assert!(
        second.contents().lines().all(|l| l.chars().count() <= 100),
        "the follower drew wider than its own terminal"
    );
    // It was repainted with what the panes already held, not just what they do
    // next.
    assert!(
        second.wait_for("PANE-ONE-MARKER", Duration::from_secs(15)),
        "the follower never got a repaint of existing content:\n{}",
        second.contents()
    );

    // Still exactly one control client: the follower did not open its own.
    let clients = tmux.tmux(&["list-clients", "-t", "shared", "-F", "#{client_tty}"]);
    assert_eq!(clients.lines().count(), 1, "exactly one tmux client: {clients:?}");

    // Typing into the follower reaches the pane, and the authority shows it.
    second.type_in_pane(b"printf 'FROM-THE-FOLLOWER\\n'");
    assert!(second.wait_for("FROM-THE-FOLLOWER", Duration::from_secs(20)), "{}", second.contents());
    assert!(
        first.wait_for("FROM-THE-FOLLOWER", Duration::from_secs(20)),
        "the authority did not see the follower's input:\n{}",
        first.contents()
    );
    second.leave_pane();

    // A structural change made in the follower shows up in both.
    second.send(b"v");
    assert!(
        second.wait_until(Duration::from_secs(15), |s| pane_count(s) == 3),
        "the follower's split did not apply:\n{}",
        second.contents()
    );
    assert!(
        first.wait_until(Duration::from_secs(15), |s| pane_count(s) == 3),
        "the authority did not learn about the follower's split:\n{}",
        first.contents()
    );

    // The follower leaving does not disturb the authority.
    second.quit();
    assert!(
        first.wait_until(Duration::from_secs(10), |s| pane_count(s) == 3),
        "{}",
        first.contents()
    );
    first.quit();
}

#[test]
fn a_layout_and_the_sidebar_survive_quitting_and_starting_again() {
    let tmux = TestTmux::new("restore");
    let mut tile = TileProcess::spawn(&tmux, "keep", 110, 32, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    tile.send(b"%");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );
    tile.type_in_pane(b"printf 'BEFORE-RESTART\\n'");
    assert!(tile.wait_for("BEFORE-RESTART", Duration::from_secs(20)), "{}", tile.contents());
    tile.leave_pane();

    // Hide the sidebar before quitting.
    tile.send(b"t");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| !s.contains(" Workspace")),
        "{}",
        tile.contents()
    );
    tile.quit();
    drop(tile);

    // Starting again, without --fresh, comes back to the same two panes, with
    // their processes still running and the sidebar still hidden.
    let mut again = TileProcess::spawn(&tmux, "keep", 110, 32, &[]);
    assert!(again.wait_for("NORMAL", Duration::from_secs(20)), "{}", again.contents());
    assert!(
        again.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "the saved layout did not come back:\n{}",
        again.contents()
    );
    assert!(!again.contents().contains(" Workspace"), "the sidebar should have stayed hidden");
    again.type_in_pane(b"printf 'AFTER-RESTART\\n'");
    assert!(again.wait_for("AFTER-RESTART", Duration::from_secs(20)), "{}", again.contents());
    let windows = tmux.tmux(&["list-windows", "-t", "keep", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 2, "restoring should not have spawned extra windows");

    // And showing it again is remembered the other way too.
    again.leave_pane();
    again.send(b"t");
    assert!(again.wait_for(" Workspace", Duration::from_secs(10)), "{}", again.contents());
    again.quit();
}

#[test]
fn typing_exit_in_a_pane_closes_it() {
    let tmux = TestTmux::new("exit");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    tile.send(b"%");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );

    // The shell in the focused pane exits: the pane goes with it, with no
    // placeholder left behind to dismiss.
    tile.type_in_pane(b"exit");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 1),
        "the pane stayed after its shell exited:\n{}",
        tile.contents()
    );
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 1, "{windows}");
    // The pane that is left has focus; its sidebar row is the only pane row.
    assert!(!tile.contents().contains("dead"), "{}", tile.contents());
    tile.quit();
}

#[test]
fn exiting_the_last_pane_quits_and_leaves_other_sessions_alone() {
    let tmux = TestTmux::new("lastexit");
    tmux.tmux(&["new-session", "-d", "-s", "theirs", "cat"]);
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    tile.type_in_pane(b"exit");
    assert!(
        tile.wait_for_exit(Duration::from_secs(15)),
        "ttree-tile should end when its last pane does:\n{}",
        tile.contents()
    );
    // It said why on the way out, after restoring the terminal.
    assert!(tile.wait_for("session e2e ended", Duration::from_secs(5)), "{}", tile.contents());

    let sessions = tmux.tmux(&["list-sessions", "-F", "#{session_name}"]);
    assert_eq!(sessions.trim(), "theirs", "no fresh workspace, and theirs untouched: {sessions}");
    let clients = tmux.tmux(&["list-clients", "-F", "#{client_session}"]);
    assert!(clients.trim().is_empty(), "nothing should be attached anywhere: {clients}");
}

#[test]
fn a_terminate_signal_quits_the_way_q_does() {
    // Closing the terminal or a plain `kill` skipped every restore, leaving the
    // session stuck in `window-size manual` and the shell in raw mode.
    let tmux = TestTmux::new("sigterm");
    tmux.tmux(&["new-session", "-d", "-s", "e2e", "-x", "100", "-y", "30", "cat"]);
    tmux.tmux(&["set-option", "-t", "e2e", "window-size", "largest"]);
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    let option = |name: &str| tmux.tmux(&["show-options", "-t", "e2e", "-v", name]);
    assert_eq!(option("window-size").trim(), "manual");

    let pid = tile.child.process_id().expect("a pid for the child");
    let sent = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("running kill");
    assert!(sent.success());
    assert_eq!(tile.exit_code(Duration::from_secs(15)), Some(143), "{}", tile.contents());

    assert_eq!(option("window-size").trim(), "largest", "window-size was not put back");
    assert_eq!(option("detach-on-destroy").trim(), "", "detach-on-destroy was not put back");
    assert!(tile.wrote(b"\x1b[?1049l"), "the terminal was left on the alternate screen");
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 1, "the pane should outlive ttree-tile: {windows}");
}

/// CPU time a process has used, in clock ticks, or `None` if it cannot be read.
fn cpu_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the (possibly parenthesized) command name: utime is 14th,
    // stime 15th, counting from 1.
    let tail = stat.rsplit_once(") ")?.1;
    let mut fields = tail.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime + stime)
}

#[test]
fn an_idle_workspace_burns_no_cpu() {
    // Performance is an explicit requirement of this feature, and the concrete
    // rule is that an idle tiling view does no work: the loop blocks on a
    // single wake-up rather than polling on a timer. A busy-looping version of
    // this program would still pass every other test here, so this is the one
    // that pins the property down. The sidebar is on, in its default workspace
    // view, since that is what an idle screen normally looks like.
    let tmux = TestTmux::new("idle");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // Replace the shell with something silent: an interactive prompt can
    // redraw a clock on its own, which is output, which is work the loop is
    // supposed to do.
    tile.type_in_pane(b"exec sleep 600");
    std::thread::sleep(Duration::from_millis(600));
    tile.leave_pane();
    std::thread::sleep(Duration::from_millis(1000));

    let pid = tile.child.process_id().expect("a pid for the child");
    let Some(before) = cpu_ticks(pid) else {
        // Not Linux, or no procfs: nothing to measure, and failing here would
        // say nothing about the code.
        return;
    };
    std::thread::sleep(Duration::from_secs(3));
    let after = cpu_ticks(pid).expect("still readable");

    // Clock ticks are 10 ms each on Linux, so 3 seconds of genuine idling
    // should cost single-digit ticks. A 60 fps redraw loop would spend hundreds.
    let spent = after - before;
    eprintln!("idle CPU over 3 seconds: {spent} ticks");
    assert!(spent <= 15, "an idle workspace used {spent} ticks over 3 seconds");

    // And it is still alive and responsive afterwards, not wedged.
    tile.send(b"%");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "the idle loop did not wake up:\n{}",
        tile.contents()
    );
    tile.quit();
}

// ---------------------------------------------------------------------------
// Mouse
// ---------------------------------------------------------------------------
//
// ttree-tile turns on mouse reporting, so the test plays the part of the
// terminal and writes the SGR sequences a real one would. Coordinates in SGR
// are 1-based. With the sidebar at its default width the panes start at column
// SIDEBAR, and two side-by-side panes in a 100-column terminal split the
// remaining 72 columns evenly: 28..64 and 64..100.

fn sgr(button: u16, col: u16, row: u16, press: bool) -> Vec<u8> {
    format!("\x1b[<{button};{};{}{}", col + 1, row + 1, if press { 'M' } else { 'm' }).into_bytes()
}

fn press(col: u16, row: u16) -> Vec<u8> {
    sgr(0, col, row, true)
}

fn drag(col: u16, row: u16) -> Vec<u8> {
    sgr(32, col, row, true)
}

fn release(col: u16, row: u16) -> Vec<u8> {
    sgr(0, col, row, false)
}

/// Each window's width, by window id, as tmux currently has it.
fn widths(tmux: &TestTmux, session: &str) -> Vec<(String, u16)> {
    let mut out: Vec<(String, u16)> = tmux
        .tmux(&["list-windows", "-t", session, "-F", "#{window_id} #{window_width}"])
        .lines()
        .filter_map(|l| {
            let (id, w) = l.split_once(' ')?;
            Some((id.to_string(), w.parse().ok()?))
        })
        .collect();
    out.sort();
    out
}

/// A 100x30 workspace with two panes side by side, focus on the right one.
/// Run `command` in a window's pane through tmux instead of typing it at the
/// shell there. Typed keys race the shell's startup: under heavy load a shell
/// still initializing drops them, which showed up as the typed line echoed but
/// never run, with tmux still reporting `bash` as the pane's command.
fn run_in_window(tmux: &TestTmux, window: &str, command: &str) {
    // `exec`, because tmux runs the command with `sh -c`, and a dash that
    // does not exec its last command stays in front and is what
    // `#{pane_current_command}` reports.
    let command = format!("exec {command}");
    tmux.tmux(&["respawn-pane", "-k", "-t", window, &command]);
}

/// The session's newest window: the pane a split just made, which is the one
/// ttree-tile focuses.
fn newest_window(tmux: &TestTmux, session: &str) -> String {
    let windows = tmux.tmux(&["list-windows", "-t", session, "-F", "#{window_id}"]);
    windows.lines().last().unwrap_or_default().to_string()
}

/// Wait until a tmux format, expanded for `target`, reads `want`.
fn wait_tmux(tmux: &TestTmux, target: &str, format: &str, want: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if tmux.tmux(&["display-message", "-p", "-t", target, format]).trim() == want {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn two_panes(tag: &str) -> (TestTmux, TileProcess) {
    let tmux = TestTmux::new(tag);
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    tile.send(b"%");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );
    std::thread::sleep(Duration::from_millis(400));
    (tmux, tile)
}

#[test]
fn clicking_a_pane_focuses_it() {
    let (_tmux, mut tile) = two_panes("click");
    // Click into the left pane, then type: the text must land on the left.
    tile.send(&press(40, 10));
    tile.send(&release(40, 10));
    std::thread::sleep(Duration::from_millis(250));
    tile.type_in_pane(b"printf 'CLICKED-LEFT\\n'");
    assert!(tile.wait_for("CLICKED-LEFT", Duration::from_secs(20)), "{}", tile.contents());
    let line = tile
        .contents()
        .lines()
        .find(|l| l.contains("CLICKED-LEFT"))
        .map(str::to_string)
        .unwrap_or_default();
    let column = line.chars().collect::<String>().find("CLICKED-LEFT").unwrap_or(999);
    assert!((SIDEBAR as usize..64).contains(&column), "the click focused the wrong pane: {line:?}");
    tile.quit();
}

#[test]
fn clicking_a_sidebar_row_focuses_that_pane() {
    let (_tmux, mut tile) = two_panes("rowclick");
    // Sidebar rows: title, the root container, then the two panes on rows 2
    // and 3. Click the first pane's row.
    tile.send(&press(5, 2));
    tile.send(&release(5, 2));
    std::thread::sleep(Duration::from_millis(250));
    tile.type_in_pane(b"printf 'VIA-SIDEBAR\\n'");
    assert!(tile.wait_for("VIA-SIDEBAR", Duration::from_secs(20)), "{}", tile.contents());
    let line =
        tile.contents().lines().find(|l| l.contains("VIA-SIDEBAR")).unwrap_or_default().to_string();
    let column = line.find("VIA-SIDEBAR").unwrap_or(999);
    assert!((SIDEBAR as usize..64).contains(&column), "focused the wrong pane: {line:?}");
    tile.quit();
}

/// The sidebar's own columns of the screen, without the divider.
fn sidebar_of(contents: &str) -> String {
    contents
        .lines()
        .map(|l| l.chars().take(SIDEBAR as usize - 1).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn slash_narrows_the_sidebar_as_you_type_and_esc_brings_it_back() {
    let tmux = TestTmux::new("filter");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    // Two more sessions on this private server, so the sessions view has
    // something to narrow.
    tmux.tmux(&["new-session", "-d", "-s", "zebra"]);
    tmux.tmux(&["new-session", "-d", "-s", "otter"]);
    tile.send(TAB);
    assert!(
        tile.wait_until(Duration::from_secs(20), |s| {
            let side = sidebar_of(s);
            side.contains("zebra") && side.contains("otter") && side.contains("e2e")
        }),
        "{}",
        tile.contents()
    );

    tile.send(b"/zeb");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| {
            let side = sidebar_of(s);
            side.starts_with(" /zeb")
                && side.contains("zebra")
                && !side.contains("otter")
                && !side.contains("e2e")
        }),
        "the filter did not narrow the sidebar:\n{}",
        tile.contents()
    );

    // Esc takes it off and every session is back.
    tile.send(b"\x1b");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| {
            let side = sidebar_of(s);
            side.starts_with(" Sessions") && side.contains("otter") && side.contains("e2e")
        }),
        "{}",
        tile.contents()
    );
    tile.quit();
}

#[test]
fn the_wheel_over_the_workspace_sidebar_moves_the_selection() {
    let (_tmux, mut tile) = two_panes("wheelside");
    // The new pane on the right is selected. Rows: title, the root container,
    // then the two panes on rows 2 and 3. One notch up, over the tree, selects
    // the left pane, as the wheel moves ttree's own sidebar selection.
    tile.send(&sgr(64, 5, 3, true));
    std::thread::sleep(Duration::from_millis(250));
    tile.type_in_pane(b"printf 'VIA-THE-WHEEL\\n'");
    assert!(tile.wait_for("VIA-THE-WHEEL", Duration::from_secs(20)), "{}", tile.contents());
    let line = tile
        .contents()
        .lines()
        .find(|l| l.contains("VIA-THE-WHEEL"))
        .unwrap_or_default()
        .to_string();
    let column = line.find("VIA-THE-WHEEL").unwrap_or(999);
    assert!((SIDEBAR as usize..64).contains(&column), "the wheel did not move left: {line:?}");
    tile.quit();
}

#[test]
fn dragging_a_border_resizes_the_panes_and_only_tells_tmux_on_release() {
    let (tmux, mut tile) = two_panes("bdrag");
    let before = widths(&tmux, "e2e");
    assert_eq!(before.len(), 2);
    // An even split of 72 columns: 36 each, 34 of content inside the chrome.
    assert!(before.iter().all(|(_, w)| (32..=36).contains(w)), "not an even split: {before:?}");

    // Grab the boundary and drag it left, without letting go yet.
    tile.send(&press(64, 12));
    for col in [58u16, 52, 48, 44] {
        tile.send(&drag(col, 12));
        std::thread::sleep(Duration::from_millis(60));
    }
    // Mid-drag, tmux has heard nothing: the panes on screen are frozen frames,
    // which is the spec's rule about not resizing a live PTY per frame.
    assert_eq!(widths(&tmux, "e2e"), before, "tmux was resized during the drag");

    tile.send(&release(44, 12));
    let resized = settled(|| widths(&tmux, "e2e"), before.clone());
    assert_ne!(resized, before, "releasing the drag did not resize the panes");
    let (left, right) = (resized[0].1, resized[1].1);
    assert!(left < before[0].1, "the left pane should have shrunk: {resized:?}");
    assert!(right > before[1].1, "the right pane should have grown: {resized:?}");
    assert_eq!(left + right + 4, 100 - SIDEBAR, "the panes should still tile the width");
    tile.quit();
}

#[test]
fn dragging_the_sidebar_divider_gives_the_panes_more_room() {
    let (tmux, mut tile) = two_panes("divider");
    let before: u16 = widths(&tmux, "e2e").iter().map(|(_, w)| w).sum();
    // The divider is the sidebar's last column.
    tile.send(&press(SIDEBAR - 1, 10));
    tile.send(&drag(17, 10));
    tile.send(&release(17, 10));
    let after = settled(|| widths(&tmux, "e2e").iter().map(|(_, w)| w).sum::<u16>(), before);
    assert_eq!(after, before + 10, "a sidebar ten columns narrower gives the panes ten more");
    tile.quit();
}

#[test]
fn the_sidebar_edge_can_be_grabbed_from_the_pane_side() {
    // Aiming at the edge between the sidebar and the panes often lands on the
    // first pane's frame, one column right of the divider. That has to resize
    // the sidebar, not pick the pane up.
    let (tmux, mut tile) = two_panes("edgegrab");
    let before: u16 = widths(&tmux, "e2e").iter().map(|(_, w)| w).sum();
    tile.send(&press(SIDEBAR, 10));
    tile.send(&drag(SIDEBAR + 10, 10));
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !tile.contents().contains("join as tab") && !tile.contents().contains("split "),
        "grabbing the edge started a pane drag:\n{}",
        tile.contents()
    );
    tile.send(&release(SIDEBAR + 10, 10));
    let after = settled(|| widths(&tmux, "e2e").iter().map(|(_, w)| w).sum::<u16>(), before);
    assert_eq!(after + 10, before, "a sidebar ten columns wider leaves the panes ten fewer");
    assert_eq!(pane_count(&tile.contents()), 2, "no pane was moved");
    tile.quit();
}

#[test]
fn dragging_a_pane_onto_another_re_parents_it() {
    let (tmux, mut tile) = two_panes("pdrag");
    // Grab the right pane by its chrome (its top border) and drag it onto the
    // middle of the left pane, which means "join as a tab".
    tile.send(&press(80, 0));
    tile.send(&drag(70, 8));
    std::thread::sleep(Duration::from_millis(120));
    tile.send(&drag(46, 15));
    assert!(
        tile.wait_for("join as tab", Duration::from_secs(5)),
        "no drop preview while dragging a pane:\n{}",
        tile.contents()
    );
    tile.send(&release(46, 15));

    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 1),
        "the drop did not create a tab group:\n{}",
        tile.contents()
    );
    let top = tile.panes().lines().next().unwrap_or_default().to_string();
    assert!(
        top.contains("┌─ ") && top.contains(" ──── "),
        "the top row should be the tab strip: {top:?}"
    );
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 2, "a re-parent must not kill a window: {windows}");
    tile.quit();
}

#[test]
fn clicks_reach_a_program_that_asked_for_the_mouse() {
    let tmux = TestTmux::new("mousefwd");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // A program that turns on mouse reporting and prints what it receives,
    // started by tmux rather than typed (see `run_in_window`). One `sh -c`,
    // not a shell session: an interactive shell restores terminal modes
    // between commands, and fish turns mouse reporting straight back off.
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, "sh -c 'printf \"\\033[?1000h\"; cat -v'");
    assert!(
        wait_tmux(&tmux, &window, "#{mouse_standard_flag}", "1", Duration::from_secs(20)),
        "the program never turned mouse reporting on"
    );
    // Into the pane, so the Ctrl-C at the end reaches the program rather than
    // quitting ttree-tile.
    tile.send(ENTER);
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());

    // The pane's content starts one cell inside its frame, just right of the
    // sidebar: a click at column SIDEBAR+3, row 3 is local column 3, row 3.
    //
    // This program asked for tracking (`?1000h`) and never for SGR (`?1006h`),
    // so it must be told in the old form: `\e[M`, then button, column and row
    // each offset by 32, which `cat -v` shows as `^[[M ##`. Sent SGR, it
    // cannot parse the report and types it out instead, which is the leak
    // that put `65;46;5M` in a pane's prompt.
    //
    // Clicked repeatedly rather than once, because a click that arrives before
    // the program's own mouse request has come back through tmux is correctly
    // dropped, and there is no way from out here to know when that happened.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got = false;
    while Instant::now() < deadline {
        tile.send(&press(SIDEBAR + 3, 3));
        tile.send(&release(SIDEBAR + 3, 3));
        if tile.wait_until(Duration::from_millis(400), |s| s.contains("^[[M ##")) {
            got = true;
            break;
        }
    }
    assert!(
        !tile.contents().contains("[<0;3;3M"),
        "a program without SGR was sent an SGR report:\n{}",
        tile.contents()
    );
    // What tmux itself thinks, so a failure says which side dropped the click.
    let pane = tmux.tmux(&[
        "display-message",
        "-p",
        "-t",
        &window,
        "command=#{pane_current_command} mouse_standard=#{mouse_standard_flag} \
         mouse_any=#{mouse_any_flag} in_mode=#{pane_in_mode}",
    ]);
    tile.send(&[0x03]);
    assert!(
        got,
        "a mouse click never reached the program in the pane\ntmux: {pane}\n{}",
        tile.contents()
    );
    // Ctrl-C ended the session's only window, so ttree-tile exits by itself;
    // sending `q` after that raced its exit.
    assert!(
        tile.wait_for_exit(Duration::from_secs(10)),
        "ttree-tile did not exit with its last pane"
    );
}

#[test]
fn a_program_drawing_the_old_way_shows_lines_not_letters() {
    let tmux = TestTmux::new("linedraw");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // What ncurses, `dialog` and whiptail emit: designate the DEC graphics
    // set, draw the box, designate ASCII again. vt100 implements no character
    // sets, so this used to reach the screen as the letters `lqqqk`.
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, "sh -c 'printf \"\\033(0lqqqk\\033(Bx\\n\"; sleep 60'");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| s
            .contains("\u{250c}\u{2500}\u{2500}\u{2500}\u{2510}")),
        "the box never came out as lines:\n{}",
        tile.contents()
    );
    // And the `x` after ASCII was designated again is a letter, not a bar.
    assert!(tile.contents().contains("\u{2510}x"), "{}", tile.contents());
    tile.quit();
}

/// A session laid out with plain tmux: one window split into `cat` beside
/// `cat`. Returns each pane's id and process id.
fn split_session(tmux: &TestTmux, name: &str) -> Vec<String> {
    tmux.tmux(&["new-session", "-d", "-s", name, "-x", "100", "-y", "30", "cat"]);
    tmux.tmux(&["split-window", "-h", "-t", &format!("{name}:"), "cat"]);
    let mut panes: Vec<String> = tmux
        .tmux(&["list-panes", "-s", "-t", name, "-F", "#{pane_id}=#{pane_pid}"])
        .lines()
        .map(str::to_string)
        .collect();
    panes.sort();
    panes
}

fn panes_now(tmux: &TestTmux, name: &str) -> Vec<String> {
    let mut panes: Vec<String> = tmux
        .tmux(&["list-panes", "-s", "-t", name, "-F", "#{pane_id}=#{pane_pid}"])
        .lines()
        .map(str::to_string)
        .collect();
    panes.sort();
    panes
}

#[test]
fn converting_an_existing_session_with_unpack_keeps_its_processes() {
    let tmux = TestTmux::new("convert");
    let before = split_session(&tmux, "work");
    let windows_before = tmux.tmux(&["list-windows", "-t", "work", "-F", "#{window_id}"]);
    assert_eq!(windows_before.lines().count(), 1);

    let mut tile = TileProcess::spawn(&tmux, "work", 110, 30, &["--fresh", "--unpack"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "both tmux panes should have become tiles:\n{}",
        tile.contents()
    );
    // The same processes, each now in a window of its own.
    assert_eq!(panes_now(&tmux, "work"), before, "a process was restarted");
    let windows = tmux.tmux(&["list-windows", "-t", "work", "-F", "#{window_id} #{window_panes}"]);
    assert_eq!(windows.lines().count(), 2, "{windows}");
    assert!(windows.lines().all(|l| l.ends_with(" 1")), "one pane per window: {windows}");
    // tmux's side-by-side layout became a horizontal split in the sidebar.
    assert!(tile.contents().contains("splith (2)"), "{}", tile.contents());

    // They are live tiles: typing into one reaches its `cat`.
    tile.type_in_pane(b"CONVERTED-OK");
    assert!(tile.wait_for("CONVERTED-OK", Duration::from_secs(15)), "{}", tile.contents());
    tile.quit();
    // Quitting leaves the converted session running, processes and all.
    assert_eq!(panes_now(&tmux, "work"), before);
}

#[test]
fn u_unpacks_the_focused_window_and_the_title_says_it_can() {
    let tmux = TestTmux::new("ukey");
    let before = split_session(&tmux, "work");
    let mut tile = TileProcess::spawn(&tmux, "work", 110, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    // One tile standing for a two-pane window, and it says how to fix that.
    assert!(
        tile.wait_for("2 tmux panes, u unpacks", Duration::from_secs(10)),
        "{}",
        tile.contents()
    );

    tile.send(b"u");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "u should have unpacked the window:\n{}",
        tile.contents()
    );
    assert!(!tile.contents().contains("tmux panes, u unpacks"), "{}", tile.contents());
    assert_eq!(panes_now(&tmux, "work"), before, "a process was restarted");
    tile.quit();
}

#[test]
fn resize_mode_moves_the_shared_border_the_way_the_key_points() {
    // Keys are spatial: h moves the border between the two panes left and l
    // moves it right, whichever pane has focus. So from the left pane h
    // shrinks it, and from the right pane h grows it.
    let (tmux, mut tile) = two_panes("resizekeys");
    let width_of = |tmux: &TestTmux, index: usize| widths(tmux, "e2e")[index].1;
    let settle =
        |tmux: &TestTmux, before: u16, index: usize| settled(|| width_of(tmux, index), before);
    let press = |tile: &mut TileProcess, key: &[u8], times: usize| {
        for _ in 0..times {
            tile.send(key);
            std::thread::sleep(Duration::from_millis(80));
        }
    };

    // From the left pane: h shrinks it, l grows it back past the start.
    tile.send(b"h");
    std::thread::sleep(Duration::from_millis(200));
    let start = width_of(&tmux, 0);
    tile.send(b"r");
    assert!(tile.wait_for("RESIZE", Duration::from_secs(10)), "{}", tile.contents());
    press(&mut tile, b"h", 3);
    let shrunk = settle(&tmux, start, 0);
    assert!(shrunk < start, "h from the left pane should shrink it: {start} -> {shrunk}");
    press(&mut tile, b"l", 6);
    let grown = settle(&tmux, shrunk, 0);
    assert!(grown > start, "l from the left pane should grow it: {shrunk} -> {grown}");

    // From the right pane the same keys move the same border the same way,
    // which now grows or shrinks the other side.
    tile.send(b"\x1b");
    assert!(tile.wait_for("NORMAL", Duration::from_secs(10)), "{}", tile.contents());
    tile.send(b"l");
    std::thread::sleep(Duration::from_millis(200));
    let right_start = width_of(&tmux, 1);
    tile.send(b"r");
    assert!(tile.wait_for("RESIZE", Duration::from_secs(10)));
    press(&mut tile, b"h", 3);
    let right_grown = settle(&tmux, right_start, 1);
    assert!(
        right_grown > right_start,
        "h from the right pane moves the border left, growing it: {right_start} -> {right_grown}"
    );
    press(&mut tile, b"l", 6);
    let right_shrunk = settle(&tmux, right_grown, 1);
    assert!(
        right_shrunk < right_start,
        "l from the right pane moves the border right, shrinking it: {right_grown} -> {right_shrunk}"
    );
    // Wait for Esc to land before quitting: an Esc followed at once by the
    // prefix reads as a single Alt+C-b chord to the terminal parser.
    tile.send(b"\x1b");
    assert!(tile.wait_for("NORMAL", Duration::from_secs(10)), "{}", tile.contents());
    tile.quit();
}

#[test]
fn repeated_splits_give_every_pane_the_same_width() {
    // `%` three times: four panes, each a quarter of the area right of the
    // sidebar, rather than each split halving the one before it.
    let tmux = TestTmux::new("evensplit");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 128, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    for n in 2..=4 {
        tile.send(b"%");
        assert!(
            tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == n),
            "expected {n} panes:\n{}",
            tile.contents()
        );
    }
    // 128 - 28 sidebar = 100 columns, so 25 per pane and 23 inside the frame.
    let deadline = Instant::now() + Duration::from_secs(5);
    let sizes = loop {
        let now: Vec<u16> = widths(&tmux, "e2e").into_iter().map(|(_, w)| w).collect();
        if now.len() == 4 && now.iter().all(|w| *w == 23) || Instant::now() > deadline {
            break now;
        }
        std::thread::sleep(Duration::from_millis(60));
    };
    assert_eq!(sizes, vec![23, 23, 23, 23], "every pane should be the same width");
    tile.quit();
}

#[test]
fn comma_renames_a_pane_and_clicking_the_mode_label_switches_modes() {
    let tmux = TestTmux::new("renameclick");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // `,` opens the prompt on the current name; clear it and type a new one.
    tile.send(b",");
    assert!(tile.wait_for("Rename pane", Duration::from_secs(10)), "{}", tile.contents());
    tile.send(&[0x7f; 40]);
    tile.send(b"my logs\r");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| s.contains("┌ my logs")),
        "the pane's frame should carry the new name:\n{}",
        tile.contents()
    );
    // The sidebar row too, and tmux itself.
    assert!(tile.contents().contains("• my logs"), "{}", tile.contents());
    let names = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_name}"]);
    assert_eq!(names.trim(), "my logs", "tmux should know the name");

    // The mode label, on the bar's first columns, is a switch.
    tile.send(&press(3, 29));
    tile.send(&release(3, 29));
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());
    tile.send(&press(3, 29));
    tile.send(&release(3, 29));
    assert!(tile.wait_for("NORMAL", Duration::from_secs(10)), "{}", tile.contents());

    tile.quit();
}

#[test]
fn the_sidebar_width_and_visibility_change_from_the_keyboard() {
    let (tmux, mut tile) = two_panes("sidebarkeys");
    let total = |tmux: &TestTmux| -> u16 { widths(tmux, "e2e").iter().map(|(_, w)| w).sum() };
    let settle = |tmux: &TestTmux, before: u16| settled(|| total(tmux), before);
    let divider_column = |tile: &TileProcess| {
        tile.contents().lines().nth(5).and_then(|l| l.chars().position(|c| c == '█'))
    };
    let step = ttree_tile::sidebar::STEP;
    assert_eq!(divider_column(&tile), Some(SIDEBAR as usize - 1));
    let before = total(&tmux);

    // `>` three times: the edge moves right and the panes lose those columns.
    for _ in 0..3 {
        tile.send(b">");
        std::thread::sleep(Duration::from_millis(80));
    }
    let moved = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if divider_column(&tile) == Some((SIDEBAR + 3 * step) as usize - 1) {
                break true;
            }
            if Instant::now() > deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    };
    assert!(moved, "the sidebar edge should have moved right:\n{}", tile.contents());
    let narrower = settle(&tmux, before);
    assert_eq!(narrower + 3 * step, before, "the panes give up exactly what the sidebar took");

    // `<` gives it back.
    for _ in 0..3 {
        tile.send(b"<");
        std::thread::sleep(Duration::from_millis(80));
    }
    let restored = settle(&tmux, narrower);
    assert_eq!(restored, before);

    // `t` hides it and the panes take the whole width; `t` again brings it back.
    tile.send(b"t");
    assert!(
        tile.wait_until(Duration::from_secs(5), |s| !s.contains(" Workspace")),
        "{}",
        tile.contents()
    );
    let full = settle(&tmux, restored);
    assert_eq!(full, restored + SIDEBAR, "hidden, the sidebar's columns go to the panes");
    tile.send(b"t");
    assert!(tile.wait_for(" Workspace", Duration::from_secs(5)), "{}", tile.contents());
    tile.quit();
}

#[test]
fn clicking_a_stack_title_shows_that_pane() {
    let tmux = TestTmux::new("stackclick");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    let rename = |tile: &mut TileProcess, name: &str| {
        tile.send(b",");
        assert!(tile.wait_for("Rename pane", Duration::from_secs(10)), "{}", tile.contents());
        tile.send(&[0x7f; 40]);
        tile.send(format!("{name}\r").as_bytes());
        let frame = format!("┌ {name}");
        assert!(tile.wait_for(&frame, Duration::from_secs(10)), "{}", tile.contents());
    };
    rename(&mut tile, "alpha");
    tile.send(b"%");
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );
    rename(&mut tile, "beta");

    // A marker in each pane, printed rather than echoed so only output matches.
    tile.type_in_pane(b"printf 'BETA-%s\\n' OK");
    assert!(tile.wait_for("BETA-OK", Duration::from_secs(20)), "{}", tile.contents());
    tile.leave_pane();
    tile.send(b"h");
    std::thread::sleep(Duration::from_millis(250));
    tile.type_in_pane(b"printf 'ALPHA-%s\\n' OK");
    assert!(tile.wait_for("ALPHA-OK", Duration::from_secs(20)), "{}", tile.contents());
    tile.leave_pane();

    // Stacked, the focused pane shows and the other is only a title row.
    tile.send(b"s");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| s.contains("ALPHA-OK")
            && !s.contains("BETA-OK")),
        "{}",
        tile.contents()
    );
    let row = tile
        .panes()
        .lines()
        .position(|l| l.contains("beta") && pane_count(l) == 0)
        .expect("a title row for the hidden pane") as u16;
    tile.send(&press(SIDEBAR + 30, row));
    tile.send(&release(SIDEBAR + 30, row));
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| s.contains("BETA-OK")
            && !s.contains("ALPHA-OK")),
        "clicking the title should show that pane:\n{}",
        tile.contents()
    );

    // Once the effect settles, the revealed pane is whole and both titles stay.
    std::thread::sleep(Duration::from_millis(400));
    let panes = tile.panes();
    assert!(panes.contains("BETA-OK") && panes.contains(" beta ─"), "{panes}");
    assert!(panes.lines().any(|l| l.contains("alpha") && pane_count(l) == 0), "{panes}");
    tile.quit();
}

#[test]
fn a_tab_steps_out_of_its_group_and_a_selected_group_moves_whole() {
    let (tmux, mut tile) = two_panes("groupedge");
    // The sidebar's own columns of a screen row, apart from the panes.
    let sidebar_row = |tile: &TileProcess, row: usize| -> String {
        tile.contents()
            .lines()
            .nth(row)
            .map(|l| l.chars().take(SIDEBAR as usize).collect())
            .unwrap_or_default()
    };

    // Both panes in one tabbed group: one frame under a tab strip.
    tile.send(b"w");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1
            && s.contains("tabbed (2)")),
        "{}",
        tile.contents()
    );

    // The leftmost tab, moved left, steps out beside the group, which stays.
    tile.send(b"h");
    std::thread::sleep(Duration::from_millis(250));
    tile.send(b"H");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 2
            && s.contains("tabbed (1)")),
        "the tab should be beside its group now:\n{}",
        tile.contents()
    );
    // Rows: title, the root, the moved pane, then the group and its pane.
    assert!(sidebar_row(&tile, 1).contains("splith (2)"), "{}", tile.contents());
    assert!(sidebar_row(&tile, 2).contains('•'), "{}", tile.contents());
    assert!(sidebar_row(&tile, 3).contains("tabbed (1)"), "{}", tile.contents());
    // Rearranging is not closing: both windows are still there.
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 2, "{windows}");
    // The moved pane's frame starts at the left edge of the pane area.
    assert!(tile.panes().lines().next().unwrap_or_default().starts_with('┌'), "{}", tile.panes());

    // Into the group's pane, select the group, and move the whole of it left.
    tile.send(b"l");
    std::thread::sleep(Duration::from_millis(250));
    tile.send(b"a");
    std::thread::sleep(Duration::from_millis(250));
    tile.send(b"H");
    assert!(
        tile.wait_until(Duration::from_secs(10), |_| sidebar_row(&tile, 2).contains("tabbed (1)")),
        "the selected group should have moved left:\n{}",
        tile.contents()
    );
    // The tab strip is on the left now and the other pane's frame is right of it.
    assert_eq!(pane_count(&tile.contents()), 2, "{}", tile.contents());
    let top = tile.panes().lines().next().unwrap_or_default().to_string();
    // The strip opens its box with `┌` too, so the pane's own frame is the
    // corner with a title right after it.
    let frame = top.find("┌ ").map_or(0, |at| top[..at].chars().count());
    assert!(frame > 20, "the group's tab strip should come first: {top:?}");
    tile.quit();
}

#[test]
fn page_keys_reach_the_pane_from_normal_mode() {
    let (tmux, mut tile) = two_panes("pagekeys");
    // The terminal echoes what `cat -v` is sent, escape sequences spelled out.
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, "cat -v");
    assert!(wait_tmux(&tmux, &window, "#{pane_current_command}", "cat", Duration::from_secs(20)));

    tile.send(b"\x1b[5~");
    tile.send(b"\x1b[6~");
    assert!(
        tile.wait_for("^[[5~^[[6~", Duration::from_secs(10)),
        "PageUp and PageDown should reach the pane:\n{}",
        tile.contents()
    );
    assert!(tile.contents().contains("NORMAL"), "paging must not leave normal mode");
    tile.quit();
}

/// The thumbnail Claude Code draws inside tmux, as captured from it and cut to
/// two cells: the image's data in tmux's passthrough, then placeholder cells
/// colored with its id.
const THUMBNAIL: &str = r"\033Ptmux;\033\033_Ga=T,U=1,q=2,f=100,i=174,c=2,r=1,p=1;iVBORw0KGgo=\033\033\134\033\134\033[38;5;174m\364\216\273\256\314\205\314\205\364\216\273\256\314\205\314\215\033[39mEND\n";

#[test]
fn a_panes_image_reaches_a_terminal_that_draws_them_under_ttrees_own_id() {
    let tmux = TestTmux::new("images");
    let mut tile = TileProcess::spawn_in("xterm-ghostty", &tmux, "e2e", 100, 30, &[]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, &format!("sh -c 'printf \"{THUMBNAIL}\"; exec cat'"));
    assert!(tile.wait_for("END", Duration::from_secs(20)), "{}", tile.contents());

    let raw = String::from_utf8_lossy(&tile.raw.lock().unwrap()).into_owned();
    let (_, sent) = raw.split_once("\x1b_Ga=T,").expect("the image was not passed on");
    let (keys, sent) = sent.split_once(';').unwrap();
    assert_eq!(sent.split_once("\x1b\\").unwrap().0, "iVBORw0KGgo=");
    let id: u32 = keys.split(',').find_map(|k| k.strip_prefix("i=")).unwrap().parse().unwrap();
    assert_ne!(id, 174, "a pane's own id would clash with another pane's");
    // And the cells name that image, with their marks whole.
    let [_, r, g, b] = id.to_be_bytes();
    let color = format!("38;2;{r};{g};{b}");
    let (_, cells) = raw.rsplit_once(&color).expect("no cell carries the image's id");
    let cells: String = cells.chars().take(40).collect();
    assert!(cells.contains("\u{10EEEE}\u{305}\u{305}\u{10EEEE}\u{305}\u{30D}"), "{cells:?}");

    // A shell opened here tells Claude Code that images can be drawn.
    let env = tmux.tmux(&["show-environment", "-t", "e2e"]);
    assert!(env.contains("CLAUDE_CODE_FORCE_TERMINAL_IMAGES=1"), "{env}");
    // tmux before 3.3 has no such option.
    if !tmux.tmux(&["show-options", "-gwqv", "allow-passthrough"]).trim().is_empty() {
        let on = tmux.tmux(&["show-options", "-wv", "-t", &window, "allow-passthrough"]);
        assert_eq!(on.trim(), "on", "Claude Code's images would become the pane's title");
    }

    // A second instance, joining after the image went by, is given it too.
    let mut second = TileProcess::spawn_in("xterm-ghostty", &tmux, "e2e", 100, 30, &[]);
    assert!(second.wait_for("END", Duration::from_secs(20)), "{}", second.contents());
    let drawn = |s: &TileProcess| s.wrote(b"iVBORw0KGgo=") && s.wrote("\u{10EEEE}".as_bytes());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !drawn(&second) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(drawn(&second), "the follower shows no image");
    second.send(b"q");
    assert_eq!(second.exit_code(Duration::from_secs(10)), Some(0));

    tile.send(b"q");
    assert_eq!(tile.exit_code(Duration::from_secs(10)), Some(0));
    assert!(tile.wrote(b"\x1b_Ga=d,d=R,x="), "its images were left in the terminal");
}

#[test]
fn an_image_cell_is_blank_in_a_terminal_that_cannot_draw_it() {
    let (tmux, mut tile) = two_panes("noimages");
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, &format!("sh -c 'printf \"{THUMBNAIL}\"; exec cat'"));
    assert!(tile.wait_for("  END", Duration::from_secs(20)), "{}", tile.contents());
    assert!(!tile.wrote(b"\x1b_G") && !tile.wrote("\u{10EEEE}".as_bytes()));
    tile.quit();
}

#[test]
fn every_frame_is_one_synchronized_update_with_the_cursor_hidden() {
    // Written bare, a frame showed the cursor beside the last cell it changed
    // until the frame's end moved it back: it flickered up to a spinner.
    let (tmux, mut tile) = two_panes("frames");
    let window = newest_window(&tmux, "e2e");
    tile.send(ENTER);
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());
    let from = tile.raw.lock().unwrap().len();
    run_in_window(
        &tmux,
        &window,
        "sh -c 'for i in 1 2 3 4 5; do echo TICK$i; sleep 0.1; done; cat'",
    );
    assert!(tile.wait_for("TICK5", Duration::from_secs(20)), "{}", tile.contents());
    let raw = tile.raw.lock().unwrap()[from..].to_vec();
    let text = String::from_utf8_lossy(&raw);
    let mut outside = String::new();
    let mut rest: &str = &text;
    let mut frames = 0;
    while let Some((before, after)) = rest.split_once("\x1b[?2026h") {
        outside.push_str(before);
        // The last one may still be arriving.
        let Some((frame, after)) = after.split_once("\x1b[?2026l") else { break };
        assert!(frame.starts_with("\x1b[?25l"), "a frame drew with the cursor showing: {frame:?}");
        frames += 1;
        rest = after;
    }
    assert!(frames >= 2, "expected several frames, saw {frames}");
    assert!(!outside.contains("TICK") && !outside.contains("\x1b[?25h"), "drawn bare: {outside:?}");
    tile.send(&[0x03]);
    tile.quit();
}

#[test]
fn a_paste_event_is_read_back_from_the_terminal_and_typed_into_the_pane() {
    // The terminal side of OSC 5522, byte for byte as Ghostty or kitty sends
    // it, through crossterm's real parser: an offer, ttree's request for the
    // text with the offer's password, the data, and the text in the pane.
    let (tmux, mut tile) = two_panes("paste5522");
    assert!(tile.wrote(b"\x1b[?5522h"), "paste events were never turned on");
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, "cat -v");
    assert!(wait_tmux(&tmux, &window, "#{pane_current_command}", "cat", Duration::from_secs(20)));
    tile.send(ENTER);
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());

    // An Alt+] typed by hand is not a packet, and reaches the program.
    tile.send(b"\x1b]x");
    assert!(tile.wait_for("^[]x", Duration::from_secs(10)), "{}", tile.contents());

    // The offer: text only, password `secret123`.
    tile.send(b"\x1b]5522;type=read:status=OK:pw=c2VjcmV0MTIz\x1b\\");
    tile.send(b"\x1b]5522;type=read:status=DATA:mime=Lg==:pw=c2VjcmV0MTIz;dGV4dC9wbGFpbgo=\x1b\\");
    tile.send(b"\x1b]5522;type=read:status=DONE:pw=c2VjcmV0MTIz\x1b\\");
    let request =
        b"\x1b]5522;type=read:pw=c2VjcmV0MTIz:name=UGFzdGUgZXZlbnQ=;dGV4dC9wbGFpbg==\x1b\\";
    let deadline = Instant::now() + Duration::from_secs(10);
    while !tile.wrote(request) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(tile.wrote(request), "ttree did not ask for the text");
    // The terminal's reply: "VIA-OSC-5522".
    tile.send(b"\x1b]5522;type=read:status=OK\x1b\\");
    // In pieces that end on each ESC, as SSH may cut it: crossterm reads that
    // ESC as the Escape key.
    for piece in [
        b"\x1b".as_slice(),
        b"]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==;VklBLU9T",
        b"Qy01NTIy\x1b",
        b"\\",
    ] {
        tile.send(piece);
        std::thread::sleep(Duration::from_millis(5));
    }
    tile.send(b"\x1b]5522;type=read:status=DONE\x07");
    assert!(tile.wait_for("VIA-OSC-5522", Duration::from_secs(10)), "{}", tile.contents());
    assert!(
        !tile.contents().contains("5522;"),
        "a packet leaked into the pane:\n{}",
        tile.contents()
    );
    tile.send(&[0x03]);
    tile.quit();
}

#[test]
fn a_burst_of_input_is_read_to_its_end_without_another_key() {
    // crossterm's default reader takes 1024 bytes per wake-up and is not woken
    // again for what is left, so the end of a long paste waited for the next
    // key, and typing after it came out a slice of the backlog at a time.
    let (tmux, mut tile) = two_panes("burst");
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, "cat");
    assert!(wait_tmux(&tmux, &window, "#{pane_current_command}", "cat", Duration::from_secs(20)));
    tile.send(ENTER);
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());
    // In one write, and short enough for the pty to hold it whole.
    let mut burst = vec![b'x'; 2500];
    burst.extend_from_slice(b"THE-END");
    tile.send(&burst);
    assert!(tile.wait_for("THE-END", Duration::from_secs(10)), "{}", tile.contents());
    tile.send(&[0x03]);
    tile.quit();
}

#[test]
fn a_hundred_paragraphs_paste_whole() {
    // As one `send-keys` this was more arguments than tmux will parse, and
    // all of it was lost.
    let (tmux, mut tile) = two_panes("longpaste");
    let got = isolate_config().join("got");
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, &format!("sh -c 'stty raw -echo; exec cat > {}'", got.display()));
    assert!(wait_tmux(&tmux, &window, "#{pane_current_command}", "cat", Duration::from_secs(20)));
    tile.send(ENTER);
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());
    let text: String = (0..100)
        .map(|i| format!("{i} {}\n\n", "Lorem ipsum dolor sit am\u{e9}t. ".repeat(22)))
        .collect();
    tile.send(format!("\x1b[200~{text}\x1b[201~").as_bytes());
    // The shell before `cat` may have left bracketed paste on.
    let read = || {
        let got = std::fs::read_to_string(&got).unwrap_or_default();
        got.replace("\x1b[200~", "").replace("\x1b[201~", "")
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while read().len() < text.len() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(read() == text, "{} of {} bytes arrived", read().len(), text.len());
    tile.quit();
}

#[test]
fn a_paste_reaches_a_program_that_enabled_bracketed_paste_inside_the_markers() {
    // Pasting into nvim without the markers autoindented every line, because
    // to nvim the paste looked typed.
    let (tmux, mut tile) = two_panes("paste");
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, "sh -c 'printf \"\\033[?2004h\"; exec cat -v'");
    // Waits for `cat` rather than `#{bracket_paste_flag}`, which tmux before
    // 3.6 does not have; the paste below is repeated until the markers show
    // anyway.
    assert!(wait_tmux(&tmux, &window, "#{pane_current_command}", "cat", Duration::from_secs(20)));
    tile.send(ENTER);
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());

    // The terminal's own bracketed paste, which ttree-tile turned on. Pasted
    // again until the markers show, because a paste that lands before the
    // program's request has come back through tmux is correctly sent bare.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got = false;
    while Instant::now() < deadline {
        tile.send(b"\x1b[200~PASTED\x1b[201~");
        if tile.wait_until(Duration::from_millis(500), |s| s.contains("^[[200~PASTED^[[201~")) {
            got = true;
            break;
        }
    }
    assert!(got, "the paste did not arrive bracketed:\n{}", tile.contents());
    tile.send(&[0x03]);
    tile.quit();
}

#[test]
fn a_half_drawn_synchronized_frame_never_reaches_the_screen() {
    let (tmux, mut tile) = two_panes("syncupdate");
    // Each pass opens an update, draws half a frame, waits well inside the
    // timeout (50 ms of 150, leaving room for a slow runner to fork `sleep`),
    // then finishes it. `exec cat` keeps the pane open afterwards.
    let window = newest_window(&tmux, "e2e");
    run_in_window(
        &tmux,
        &window,
        "sh -c 'for i in 1 2 3 4 5 6 7 8 9 10 11 12; do printf \"\\033[?2026h\\rSYNC-HALF\"; sleep 0.05; printf \"\\r\\033[2KSYNC-DONE\\033[?2026l\"; sleep 0.03; done; printf \"\\nSYNC-END\\n\"; exec cat'",
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut samples = 0;
    loop {
        let screen = tile.contents();
        samples += 1;
        assert!(!screen.contains("SYNC-HALF"), "a half-drawn frame was shown:\n{screen}");
        if screen.contains("SYNC-END") {
            break;
        }
        assert!(Instant::now() < deadline, "the loop never finished:\n{screen}");
        std::thread::sleep(Duration::from_millis(3));
    }
    assert!(samples > 50, "sampled too rarely to mean anything: {samples}");
    tile.quit();
}

#[test]
fn the_real_cursor_shows_only_while_typing_into_a_pane() {
    let (_tmux, mut tile) = two_panes("cursor");
    let cursor = |tile: &TileProcess| {
        let parser = tile.screen.read().unwrap();
        let s = parser.screen();
        let (row, col) = s.cursor_position();
        // A painted cursor is a reversed cell over text, or a block glyph over
        // an empty cell (a prompt's cursor usually sits on an empty one).
        let painted = s.cell(row, col).map(|c| c.inverse() || c.contents() == "█").unwrap_or(false);
        (s.hide_cursor(), row, col, painted)
    };
    std::thread::sleep(Duration::from_millis(300));
    let (hidden, ..) = cursor(&tile);
    assert!(hidden, "normal mode should not show a cursor");

    tile.send(ENTER);
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());
    let deadline = Instant::now() + Duration::from_secs(5);
    let (hidden, row, col, painted) = loop {
        let c = cursor(&tile);
        if !c.0 || Instant::now() > deadline {
            break c;
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    assert!(!hidden, "typing into a pane should show the terminal's cursor");
    // The focused pane is the right one, below its frame's top edge.
    assert!(col as usize > SIDEBAR as usize + 36 && row >= 1, "cursor at {row},{col}");
    assert!(!painted, "a second, painted cursor would cancel the real one");
    tile.quit();
}

#[test]
fn shift_enter_reaches_a_pane_as_a_newline() {
    let (tmux, mut tile) = two_panes("shiftenter");
    // The request that makes a terminal tell Shift+Enter apart from Enter.
    assert!(tile.wrote(b"\x1b[>1u"), "ttree-tile never asked for disambiguated keys");

    // Echo off and carriage returns left alone, so what `cat -v` prints is
    // exactly what arrived: a newline ends a line, a carriage return is `^M`.
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, "sh -c 'stty -icrnl -echo; exec cat -v'");
    assert!(wait_tmux(&tmux, &window, "#{pane_current_command}", "cat", Duration::from_secs(20)));
    tile.send(ENTER);
    assert!(tile.wait_for("INTERACT", Duration::from_secs(10)), "{}", tile.contents());

    // In that mode a terminal sends Shift+Enter as `CSI 13;2u`.
    tile.send(b"one\x1b[13;2utwo\rthree\x1b[13;2u");
    assert!(tile.wait_for("two^Mthree", Duration::from_secs(10)), "{}", tile.contents());
    let screen = tile.contents();
    let row = |needle: &str| screen.lines().position(|l| l.contains(needle));
    assert!(
        row("one") < row("two^Mthree"),
        "Shift+Enter should have ended the line after `one`:\n{screen}"
    );
    tile.quit();
}

#[test]
fn a_named_snapshot_is_saved_with_s_and_listed_with_r() {
    let (_tmux, mut tile) = two_panes("snapshots");
    tile.send(b"S");
    assert!(tile.wait_for("Save snapshot", Duration::from_secs(10)), "{}", tile.contents());
    tile.send(&[0x7f; 40]);
    tile.send(b"e2e-snap\r");
    assert!(
        tile.wait_for("saved snapshot e2e-snap", Duration::from_secs(10)),
        "{}",
        tile.contents()
    );

    tile.send(b"R");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| s.contains(" Snapshots")
            && s.contains("e2e-snap")),
        "{}",
        tile.contents()
    );
    assert!(tile.contents().contains("2 panes"), "{}", tile.contents());
    tile.send(b"\x1b");
    assert!(tile.wait_for(" Workspace", Duration::from_secs(10)), "{}", tile.contents());
    tile.quit();
}

fn wheel_up(col: u16, row: u16) -> Vec<u8> {
    sgr(64, col, row, true)
}

fn wheel_down(col: u16, row: u16) -> Vec<u8> {
    sgr(65, col, row, true)
}

/// The numbers of the `LINE-<n>` rows on screen.
fn line_numbers(screen: &str) -> Vec<u32> {
    screen
        .lines()
        .filter_map(|l| {
            let at = l.find("LINE-")?;
            l[at + 5..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
        })
        .collect()
}

#[test]
fn the_wheel_over_a_shell_scrolls_its_tmux_history_and_the_chrome_says_so() {
    let tmux = TestTmux::new("history");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    let window = newest_window(&tmux, "e2e");
    run_in_window(
        &tmux,
        &window,
        "sh -c 'i=1; while [ $i -le 300 ]; do echo LINE-$i; i=$((i+1)); done; exec cat'",
    );
    assert!(tile.wait_for("LINE-300", Duration::from_secs(20)), "{}", tile.contents());
    std::thread::sleep(Duration::from_millis(300));
    let lowest = line_numbers(&tile.panes()).into_iter().min().expect("output on screen");
    assert!(lowest > 200, "not enough output to scroll through:\n{}", tile.contents());

    // A plain shell never asked for the mouse, so the wheel over it reads the
    // pane's tmux history. A notch sent while a capture is out is dropped, so
    // keep turning until an earlier line shows.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut back = false;
    while Instant::now() < deadline {
        tile.send(&wheel_up(SIDEBAR + 10, 10));
        if tile.wait_until(Duration::from_millis(300), |s| {
            line_numbers(s).iter().any(|n| *n < lowest) && s.contains("[history -")
        }) {
            back = true;
            break;
        }
    }
    assert!(back, "the wheel did not show earlier output:\n{}", tile.contents());

    // And all the way back down is the live screen again.
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && tile.contents().contains("[history -") {
        tile.send(&wheel_down(SIDEBAR + 10, 10));
        std::thread::sleep(Duration::from_millis(60));
    }
    assert!(
        tile.wait_until(Duration::from_secs(5), |s| !s.contains("[history -")
            && s.contains("LINE-300")),
        "never came back to the live screen:\n{}",
        tile.contents()
    );
    tile.quit();
}

#[test]
fn a_drag_inside_a_pane_copies_the_selection_to_the_terminals_clipboard() {
    let tmux = TestTmux::new("copy");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("NORMAL", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    let window = newest_window(&tmux, "e2e");
    run_in_window(&tmux, &window, "sh -c 'echo COPY-ME-PLEASE; exec cat'");
    assert!(tile.wait_for("COPY-ME-PLEASE", Duration::from_secs(20)), "{}", tile.contents());

    // Where it is drawn, in cells: the sidebar's glyphs are more than one
    // byte, so a byte offset is not a column.
    let contents = tile.contents();
    let (row, col) = contents
        .lines()
        .enumerate()
        .find_map(|(row, line)| {
            let at = line.find("COPY-ME-PLEASE")?;
            Some((row as u16, line[..at].chars().count() as u16))
        })
        .expect("the text is on screen");

    // A plain shell did not ask for the mouse, so dragging over `COPY-ME`
    // selects it and letting go copies it, as OSC 52 at ttree-tile's own
    // terminal: `c;` and the base64 of the seven cells.
    tile.send(&press(col, row));
    tile.send(&drag(col + 3, row));
    tile.send(&drag(col + 6, row));
    tile.send(&release(col + 6, row));
    let wanted = b"\x1b]52;c;Q09QWS1NRQ==\x07";
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !tile.wrote(wanted) {
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        tile.wrote(wanted),
        "no clipboard write for the selection; wrote OSC 52: {}\n{}",
        tile.wrote(b"\x1b]52;"),
        tile.contents()
    );
    tile.quit();
}
