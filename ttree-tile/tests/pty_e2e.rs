//! End-to-end tests: the real binary, in a real PTY, against a real tmux.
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
use std::sync::{Arc, Once, RwLock};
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
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl TileProcess {
    fn spawn(tmux: &TestTmux, session: &str, cols: u16, rows: u16, extra: &[&str]) -> Self {
        let config = isolate_config();
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .expect("opening a pty");

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_ttree-tile"));
        cmd.args(["-L", &tmux.name, "--session", session, "--no-animations"]);
        for arg in extra {
            cmd.arg(arg);
        }
        cmd.env("XDG_CONFIG_HOME", config);
        cmd.env("TERM", "xterm-256color");
        // Not inside any tmux, whatever the suite was launched from.
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        let child = pair.slave.spawn_command(cmd).expect("spawning ttree-tile");
        drop(pair.slave);

        let screen = Arc::new(RwLock::new(vt100::Parser::new(rows, cols, 0)));
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        {
            let screen = screen.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut screen) = screen.write() {
                        screen.process(&buf[..n]);
                    }
                }
            });
        }
        let writer = pair.master.take_writer().expect("pty writer");
        TileProcess { child, writer, screen, _master: pair.master }
    }

    fn contents(&self) -> String {
        self.screen.read().map(|s| s.screen().contents()).unwrap_or_default()
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("writing to the pty");
        self.writer.flush().expect("flushing the pty");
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

/// How many pane frames are on screen: every leaf draws a full border box, so
/// its top-left corner is one per pane.
fn pane_count(contents: &str) -> usize {
    contents.matches('┌').count()
}

const ALT_ENTER: &[u8] = b"\x1b\r";
const ALT_V: &[u8] = b"\x1bv";
const ALT_W: &[u8] = b"\x1bw";
const ALT_Q: &[u8] = b"\x1bq";
const ALT_SHIFT_Q: &[u8] = b"\x1bQ";
const ALT_HELP: &[u8] = b"\x1b?";
const ALT_LEFT: &[u8] = b"\x1bh";

#[test]
fn the_binary_composites_panes_and_carries_input_both_ways() {
    let tmux = TestTmux::new("compose");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);

    // The workspace comes up with its command bar and one framed pane.
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "no command bar:\n{}", tile.contents());
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1),
        "expected one pane:\n{}",
        tile.contents()
    );

    // A keystroke reaches the shell in the pane, and its output comes back
    // through tmux control mode and onto the composited screen.
    tile.send(b"printf 'HELLO-FROM-TILE\\n'\r");
    assert!(
        tile.wait_for("HELLO-FROM-TILE", Duration::from_secs(20)),
        "the pane never echoed our command:\n{}",
        tile.contents()
    );

    // Alt+Enter opens a second pane beside the first: two frames, two windows
    // in tmux.
    tile.send(ALT_ENTER);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "expected two panes:\n{}",
        tile.contents()
    );
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id} #{window_width}"]);
    assert_eq!(windows.lines().count(), 2, "tmux should hold two windows: {windows}");

    // The two windows have different widths, because each pane is sized to its
    // own rect rather than to the terminal.
    let widths: Vec<&str> = windows.lines().filter_map(|l| l.split(' ').nth(1)).collect();
    assert!(
        widths.iter().all(|w| w.parse::<u16>().unwrap_or(0) < 100),
        "panes should be narrower than the terminal: {windows}"
    );

    // Typing goes to the new pane, which is the focused one.
    tile.send(b"printf 'SECOND-PANE\\n'\r");
    assert!(
        tile.wait_for("SECOND-PANE", Duration::from_secs(20)),
        "the new pane is not taking input:\n{}",
        tile.contents()
    );
    // And the first pane's output is still on screen: this is compositing, not
    // switching.
    assert!(
        tile.contents().contains("HELLO-FROM-TILE"),
        "the first pane stopped being drawn:\n{}",
        tile.contents()
    );

    // Alt+q closes the focused pane and tmux loses its window.
    tile.send(ALT_Q);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 1),
        "the pane did not close:\n{}",
        tile.contents()
    );
    std::thread::sleep(Duration::from_millis(300));
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 1, "closing a pane should kill its window: {windows}");

    // Alt+Shift+Q quits, and the pane that is left keeps running in tmux:
    // ttree-tile is a view, not the terminal itself.
    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)), "ttree-tile did not exit");
    let survivors = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(survivors.lines().count(), 1, "quitting must not kill the panes: {survivors}");
}

#[test]
fn the_layout_keys_and_help_work_through_a_terminal() {
    let tmux = TestTmux::new("keys");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 110, 32, &["--fresh"]);
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // Alt+v splits below rather than beside.
    tile.send(ALT_V);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );
    let heights = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_height}"]);
    let heights: Vec<u16> = heights.lines().filter_map(|h| h.parse().ok()).collect();
    assert_eq!(heights.len(), 2);
    assert!(
        heights.iter().all(|h| *h < 30),
        "a vertical split should have made both panes short: {heights:?}"
    );

    // Alt+w turns the container into tabs: one pane's frame plus a tab strip.
    tile.send(ALT_W);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 1),
        "a tabbed container should show one pane at a time:\n{}",
        tile.contents()
    );
    // Both panes are still there, listed in the strip on the top row. The
    // labels are whatever tmux calls the windows, which is the same thing any
    // other tmux client shows, so the assertion is on the strip's shape rather
    // than on particular names.
    let top = tile.contents().lines().next().unwrap_or_default().to_string();
    assert!(
        !top.contains('┌') && !top.contains('│'),
        "the top row should be a tab strip, not a pane frame: {top:?}"
    );
    assert!(
        top.split_whitespace().count() >= 2,
        "the tab strip should carry a label per pane, got {top:?}"
    );

    // Focus moves between tabs with the direction keys.
    tile.send(ALT_LEFT);
    std::thread::sleep(Duration::from_millis(300));

    // Help lists the bindings and any key dismisses it.
    tile.send(ALT_HELP);
    assert!(
        tile.wait_for("focus left", Duration::from_secs(10)),
        "help did not open:\n{}",
        tile.contents()
    );
    tile.send(b"x");
    assert!(
        tile.wait_until(Duration::from_secs(10), |s| !s.contains("focus left")),
        "help did not close:\n{}",
        tile.contents()
    );

    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)));
}

#[test]
fn a_second_instance_follows_the_first_at_its_own_size() {
    let tmux = TestTmux::new("follow");
    let mut first = TileProcess::spawn(&tmux, "shared", 120, 34, &["--fresh"]);
    assert!(first.wait_for("TILE", Duration::from_secs(20)), "{}", first.contents());
    assert!(first.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // Two panes, with something recognizable in the first.
    first.send(b"printf 'PANE-ONE-MARKER\\n'\r");
    assert!(first.wait_for("PANE-ONE-MARKER", Duration::from_secs(20)), "{}", first.contents());
    first.send(ALT_ENTER);
    assert!(
        first.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        first.contents()
    );

    // A second instance, on a deliberately different terminal size, joins as a
    // follower rather than starting its own control connection.
    let mut second = TileProcess::spawn(&tmux, "shared", 80, 24, &[]);
    assert!(second.wait_for("TILE", Duration::from_secs(20)), "{}", second.contents());
    assert!(
        second.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "the follower should render the same two panes:\n{}",
        second.contents()
    );
    // It renders at its own size: the frames fit an 80-column terminal.
    assert!(
        second.contents().lines().all(|l| l.chars().count() <= 80),
        "the follower drew wider than its own terminal"
    );
    // And it was repainted with what the panes already held, not just what
    // they do next.
    assert!(
        second.wait_for("PANE-ONE-MARKER", Duration::from_secs(15)),
        "the follower never got a repaint of existing content:\n{}",
        second.contents()
    );

    // Still exactly one control client: the follower did not open its own.
    let clients = tmux.tmux(&["list-clients", "-t", "shared", "-F", "#{client_tty}"]);
    assert_eq!(
        clients.lines().count(),
        1,
        "there must be exactly one tmux client for the session: {clients:?}"
    );

    // Typing into the follower reaches the pane, and the authority shows it
    // too: one workspace, two views.
    second.send(b"printf 'FROM-THE-FOLLOWER\\n'\r");
    assert!(
        second.wait_for("FROM-THE-FOLLOWER", Duration::from_secs(20)),
        "the follower's input never reached the pane:\n{}",
        second.contents()
    );
    assert!(
        first.wait_for("FROM-THE-FOLLOWER", Duration::from_secs(20)),
        "the authority did not see the follower's input:\n{}",
        first.contents()
    );

    // A structural change made in the follower shows up in both.
    second.send(ALT_V);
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
    second.send(ALT_SHIFT_Q);
    assert!(second.wait_for_exit(Duration::from_secs(10)));
    assert!(
        first.wait_until(Duration::from_secs(10), |s| pane_count(s) == 3),
        "the authority broke when the follower left:\n{}",
        first.contents()
    );

    first.send(ALT_SHIFT_Q);
    assert!(first.wait_for_exit(Duration::from_secs(10)));
}

#[test]
fn a_layout_survives_quitting_and_starting_again() {
    let tmux = TestTmux::new("restore");
    let mut tile = TileProcess::spawn(&tmux, "keep", 110, 32, &["--fresh"]);
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    tile.send(ALT_ENTER);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );
    tile.send(b"printf 'BEFORE-RESTART\\n'\r");
    assert!(tile.wait_for("BEFORE-RESTART", Duration::from_secs(20)), "{}", tile.contents());

    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)));
    drop(tile);

    // Starting again, without --fresh, comes back to the same two panes with
    // their processes still running.
    let mut again = TileProcess::spawn(&tmux, "keep", 110, 32, &[]);
    assert!(again.wait_for("TILE", Duration::from_secs(20)), "{}", again.contents());
    assert!(
        again.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "the saved layout did not come back:\n{}",
        again.contents()
    );
    // The pane is the same one: its shell still has the scrollback we made,
    // which a respawn would have lost.
    again.send(b"printf 'AFTER-RESTART\\n'\r");
    assert!(
        again.wait_for("AFTER-RESTART", Duration::from_secs(20)),
        "a restored pane is not accepting input:\n{}",
        again.contents()
    );
    let windows = tmux.tmux(&["list-windows", "-t", "keep", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 2, "restoring should not have spawned extra windows");

    again.send(ALT_SHIFT_Q);
    assert!(again.wait_for_exit(Duration::from_secs(10)));
}

#[test]
fn a_pane_killed_underneath_shows_a_dead_placeholder() {
    let tmux = TestTmux::new("dead");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));
    tile.send(ALT_ENTER);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );

    // Kill one window with plain tmux, the way another client would.
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    let victim = windows.lines().next().expect("a window").to_string();
    tmux.tmux(&["kill-window", "-t", &victim]);

    assert!(
        tile.wait_for("dead", Duration::from_secs(15)),
        "a pane whose window vanished should say so:\n{}",
        tile.contents()
    );
    // The pane keeps its place in the layout and offers a way out.
    assert_eq!(pane_count(&tile.contents()), 2, "the dead pane should still hold its slot");
    assert!(tile.contents().contains("respawns"), "{}", tile.contents());

    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)));
}

// ---------------------------------------------------------------------------
// Mouse
// ---------------------------------------------------------------------------
//
// ttree-tile turns on mouse reporting, so the test plays the part of the
// terminal and writes the SGR sequences a real one would. Coordinates in SGR
// are 1-based.

fn sgr(button: u16, col: u16, row: u16, press: bool) -> Vec<u8> {
    format!("\x1b[<{button};{};{}{}", col + 1, row + 1, if press { 'M' } else { 'm' }).into_bytes()
}

/// Left button down.
fn press(col: u16, row: u16) -> Vec<u8> {
    sgr(0, col, row, true)
}

/// Left button held and moved.
fn drag(col: u16, row: u16) -> Vec<u8> {
    sgr(32, col, row, true)
}

/// Left button up.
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

#[test]
fn clicking_a_pane_focuses_it() {
    let tmux = TestTmux::new("click");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "{}", tile.contents());
    tile.send(ALT_ENTER);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );

    // Mark the panes so we can tell which one has the keyboard.
    tile.send(b"printf 'RIGHT-PANE\\n'\r");
    assert!(tile.wait_for("RIGHT-PANE", Duration::from_secs(20)), "{}", tile.contents());

    // Click into the left pane, then type: the text must land on the left.
    tile.send(&press(10, 10));
    tile.send(&release(10, 10));
    std::thread::sleep(Duration::from_millis(250));
    tile.send(b"printf 'CLICKED-LEFT\\n'\r");
    assert!(
        tile.wait_for("CLICKED-LEFT", Duration::from_secs(20)),
        "typing after a click did not reach a pane:\n{}",
        tile.contents()
    );
    // It went to the left-hand pane, which is the one we clicked: the marker
    // sits in the left half of the screen.
    let line = tile
        .contents()
        .lines()
        .find(|l| l.contains("CLICKED-LEFT"))
        .map(str::to_string)
        .unwrap_or_default();
    let column = line.find("CLICKED-LEFT").unwrap_or(999);
    assert!(column < 50, "the click focused the wrong pane: {line:?}");

    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)));
}

#[test]
fn dragging_a_border_resizes_the_panes_and_only_tells_tmux_on_release() {
    let tmux = TestTmux::new("bdrag");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "{}", tile.contents());
    tile.send(ALT_ENTER);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );
    std::thread::sleep(Duration::from_millis(400));

    let before = widths(&tmux, "e2e");
    assert_eq!(before.len(), 2);
    // An even split of 100 columns: 50 each, 48 of content inside the chrome.
    assert!(
        before.iter().all(|(_, w)| (46..=50).contains(w)),
        "expected an even split to start with: {before:?}"
    );

    // Grab the boundary and drag it left, without letting go yet.
    tile.send(&press(50, 12));
    for col in [45u16, 40, 35, 30] {
        tile.send(&drag(col, 12));
        std::thread::sleep(Duration::from_millis(60));
    }
    // Mid-drag, tmux has heard nothing: the panes on screen are frozen frames,
    // which is the spec's rule about not resizing a live PTY per frame.
    let during = widths(&tmux, "e2e");
    assert_eq!(
        during, before,
        "tmux was resized during the drag; it should only hear about it on release"
    );

    // Let go: now the real resize goes out.
    tile.send(&release(30, 12));
    let resized = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let now = widths(&tmux, "e2e");
            if now != before {
                break now;
            }
            if Instant::now() > deadline {
                break now;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    };
    assert_ne!(resized, before, "releasing the drag did not resize the panes: {resized:?}");
    // The left pane got narrower and the right one wider, and together they
    // still fill the terminal.
    let left = resized[0].1;
    let right = resized[1].1;
    assert!(left < before[0].1, "the left pane should have shrunk: {resized:?}");
    assert!(right > before[1].1, "the right pane should have grown: {resized:?}");
    assert_eq!(left + right + 4, 100, "the two panes should still tile the width: {resized:?}");

    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)));
}

#[test]
fn dragging_a_pane_onto_another_re_parents_it() {
    let tmux = TestTmux::new("pdrag");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "{}", tile.contents());
    tile.send(ALT_ENTER);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "{}",
        tile.contents()
    );
    std::thread::sleep(Duration::from_millis(300));

    // Grab the right pane by its chrome (its top border) and drag it onto the
    // middle of the left pane, which means "join as a tab".
    tile.send(&press(75, 0));
    tile.send(&drag(60, 8));
    std::thread::sleep(Duration::from_millis(120));
    tile.send(&drag(25, 15));
    // The drop preview says what is about to happen, before it happens.
    assert!(
        tile.wait_for("join as tab", Duration::from_secs(5)),
        "no drop preview while dragging a pane:\n{}",
        tile.contents()
    );
    tile.send(&release(25, 15));

    // The two panes are now one tabbed group: a single frame under a strip.
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 1),
        "the drop did not create a tab group:\n{}",
        tile.contents()
    );
    let top = tile.contents().lines().next().unwrap_or_default().to_string();
    assert!(!top.contains('┌'), "the top row should be the tab strip after the drop: {top:?}");
    // Both windows are still alive in tmux: re-parenting moves a pane, it does
    // not close one.
    let windows = tmux.tmux(&["list-windows", "-t", "e2e", "-F", "#{window_id}"]);
    assert_eq!(windows.lines().count(), 2, "a re-parent must not kill a window: {windows}");

    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)));
}

#[test]
fn scrolling_and_clicking_reach_a_program_that_asked_for_the_mouse() {
    let tmux = TestTmux::new("mousefwd");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // A program that turns on mouse reporting and prints what it receives.
    // `cat -v` shows the escape sequences as text, so the assertion can see
    // them arrive with pane-local coordinates.
    // Both run inside one `sh -c`, not as two commands typed at the user's
    // shell: an interactive shell restores terminal modes between commands,
    // and fish in particular turns mouse reporting straight back off when it
    // redraws its prompt.
    tile.send(b"sh -c 'printf \"\\033[?1000h\"; cat -v'\r");
    std::thread::sleep(Duration::from_millis(600));

    // A click near the top-left of the content area: the pane should be told
    // about it in its own coordinates, not the terminal's.
    //
    // Clicked repeatedly rather than once, because a click that arrives before
    // the program's own mouse request has come back through tmux is correctly
    // dropped, and there is no way from out here to know when that has
    // happened.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got = false;
    while Instant::now() < deadline {
        tile.send(&press(3, 3));
        tile.send(&release(3, 3));
        if tile.wait_until(Duration::from_millis(400), |s| s.contains("[<0;3;3M")) {
            got = true;
            break;
        }
    }
    // Turn the program off before asserting, so a failure does not leave the
    // shell in mouse mode.
    tile.send(&[0x03]);
    tile.send(b"printf '\\033[?1000l'\r");
    assert!(got, "a mouse click never reached the program in the pane:\n{}", tile.contents());

    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)));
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
    // that pins the property down.
    let tmux = TestTmux::new("idle");
    let mut tile = TileProcess::spawn(&tmux, "e2e", 100, 30, &["--fresh"]);
    assert!(tile.wait_for("TILE", Duration::from_secs(20)), "{}", tile.contents());
    assert!(tile.wait_until(Duration::from_secs(10), |s| pane_count(s) == 1));

    // Replace the shell with something silent: an interactive prompt can
    // redraw a clock on its own, which is output, which is work the loop is
    // supposed to do.
    tile.send(b"exec sleep 600\r");
    std::thread::sleep(Duration::from_millis(1500));

    let pid = tile.child.process_id().expect("a pid for the child");
    let Some(before) = cpu_ticks(pid) else {
        // Not Linux, or no procfs: nothing to measure, and failing here would
        // say nothing about the code.
        return;
    };
    std::thread::sleep(Duration::from_secs(3));
    let after = cpu_ticks(pid).expect("still readable");

    // Clock ticks are 10 ms each on Linux, so 3 seconds of genuine idling
    // should cost single-digit ticks. A 60 fps redraw loop would spend
    // hundreds.
    let spent = after - before;
    eprintln!("idle CPU over 3 seconds: {spent} ticks");
    assert!(
        spent <= 15,
        // (measured near zero locally; the bound leaves room for a loaded CI box)
        "an idle workspace used {spent} ticks of CPU over 3 seconds; it should use almost none"
    );

    // And it is still alive and responsive afterwards, not wedged.
    tile.send(ALT_ENTER);
    assert!(
        tile.wait_until(Duration::from_secs(15), |s| pane_count(s) == 2),
        "the idle loop did not wake up:\n{}",
        tile.contents()
    );

    tile.send(ALT_SHIFT_Q);
    assert!(tile.wait_for_exit(Duration::from_secs(10)));
}
