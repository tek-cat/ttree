//! Tests that need a real tmux server.
//!
//! **Every test here runs on its own private tmux socket** (`tmux -L
//! ttree-tile-test-…`), created in the test and killed when it finishes. None
//! of them can see, resize, or otherwise disturb the sessions the person
//! running the suite is actually working in. The same goes for on-disk state:
//! `XDG_CONFIG_HOME` is pointed at a temporary directory, so saved layouts and
//! coordination sockets never land in the real `~/.config/ttree`.
//!
//! What is covered here is precisely what cannot be unit tested: that the
//! control-mode client really streams a pane's output, that `resize-window`
//! really gives each window its own size, that killing a window out of band is
//! noticed, that an imported window keeps its process, that a saved layout
//! reattaches to the windows that are still alive, and that a dropped
//! connection recovers.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ttree_core::control_mode::OutputSink;
use ttree_core::tmux_socket::{self, TmuxSocket};
use ttree_tile::engine::{Action, Engine, Status};
use ttree_tile::persist;
use ttree_tile::terms::Terms;
use ttree_tile::tree::{content_rect, Layout, NodeId};

static CONFIG_ONCE: Once = Once::new();
static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Keep the suite's config and socket files out of the real ones.
fn isolate_config() {
    CONFIG_ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("ttree-tile-test-cfg-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::env::set_var("XDG_CONFIG_HOME", &dir);
    });
}

/// A private tmux server that dies with the test.
struct TestTmux {
    socket: TmuxSocket,
    booted: std::sync::atomic::AtomicBool,
}

impl TestTmux {
    fn new(tag: &str) -> Self {
        isolate_config();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = format!("ttree-tile-test-{}-{tag}-{n}", std::process::id());
        TestTmux {
            socket: TmuxSocket::Name(name),
            booted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Start this test's server with none of the user's tmux.conf and a plain
    /// shell.
    ///
    /// `/bin/sh` is at its prompt as soon as it starts, where a login shell is
    /// still running rc files; under a parallel suite that was long enough to
    /// change what a test saw (a starter shell counted as busy).
    async fn boot(&self) {
        if self.booted.swap(true, Ordering::SeqCst) {
            return;
        }
        self.boot_now().await;
    }

    /// Boot even if this socket has had a server before: a test that kills the
    /// server gets a new one, and the options belonged to the old one. Without
    /// this the second server came up with the user's tmux.conf and login
    /// shell, whose prompt jobs make a pane look busy at odd moments.
    async fn boot_now(&self) {
        self.booted.store(true, Ordering::SeqCst);
        // One invocation: a server with no sessions exits as soon as the
        // command that started it returns (`exit-empty`), so options set by a
        // second invocation landed on no server at all, and the server the
        // test then started read the user's tmux.conf and login shell.
        let _ = tmux_socket::run(
            &self.socket,
            &[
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
            ],
        )
        .await;
    }

    async fn run(&self, args: &[&str]) -> String {
        self.boot().await;
        tmux_socket::run(&self.socket, args).await.unwrap_or_default()
    }

    async fn windows_of(&self, session: &str) -> Vec<String> {
        self.run(&[
            "list-windows",
            "-t",
            session,
            "-F",
            "#{window_id} #{window_width}x#{window_height}",
        ])
        .await
        .lines()
        .map(str::to_string)
        .collect()
    }
}

impl Drop for TestTmux {
    fn drop(&mut self) {
        // Only ever this socket's server: never the user's.
        let _ = self
            .socket
            .std_command()
            .arg("kill-server")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        // A dead server leaves its socket file behind, and a suite that ran a
        // few times would litter the tmux socket directory the user has to
        // look at. Take it with us.
        if let TmuxSocket::Name(name) = &self.socket {
            let uid = unsafe { libc_getuid() };
            let path = std::path::PathBuf::from(format!("/tmp/tmux-{uid}")).join(name);
            let _ = std::fs::remove_file(path);
        }
    }
}

/// tmux names its socket directory after the real uid; there is no std call for
/// it, and pulling in a crate for one number is not worth it.
unsafe fn libc_getuid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    getuid()
}

/// Start an engine on a private server.
async fn start(tmux: &TestTmux, session: &str, area: Rect, restore: bool) -> (Engine, Arc<Terms>) {
    tmux.boot_now().await;
    let terms = Terms::new();
    let sink: Arc<dyn OutputSink> = terms.clone();
    let engine = Engine::start(tmux.socket.clone(), session, area, restore, terms.clone(), sink)
        .await
        .expect("starting the engine");
    (engine, terms)
}

/// Poll a condition until it holds, pumping the engine as we go.
///
/// tmux is a separate process: everything here is eventually-consistent, and a
/// fixed sleep would be both slower and flakier than this.
async fn eventually<F>(engine: &mut Engine, timeout: Duration, mut done: F) -> bool
where
    F: FnMut(&mut Engine) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        engine.drain_notifications();
        engine.refresh_windows().await;
        if done(engine) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn first_leaf(engine: &Engine) -> NodeId {
    engine.tree.leaves().first().copied().expect("at least one leaf")
}

fn screen_of(terms: &Terms, pane: &str) -> String {
    terms
        .get(pane)
        .and_then(|t| t.lock().ok().map(|t| t.parser.screen().contents()))
        .unwrap_or_default()
}

#[tokio::test]
async fn a_fresh_workspace_creates_its_session_and_one_pane() {
    let tmux = TestTmux::new("fresh");
    let (mut engine, _terms) = start(&tmux, "tile", Rect::new(0, 0, 120, 40), false).await;

    // One leaf, backed by a real tmux window.
    assert_eq!(engine.tree.leaves().len(), 1);
    let leaf = first_leaf(&engine);
    let (window, pane) = {
        let l = engine.tree.leaf(leaf).unwrap();
        (l.window.clone(), l.pane.clone())
    };
    assert!(window.starts_with('@'), "window was {window:?}");
    assert!(pane.starts_with('%'), "pane was {pane:?}");
    assert_eq!(tmux.windows_of("tile").await.len(), 1);

    // The session is in manual sizing, which is what lets each window hold its
    // own size. Nothing else on the server is touched.
    let mode = tmux.run(&["show-options", "-t", "tile", "-v", "window-size"]).await;
    assert_eq!(mode.trim(), "manual");

    engine.shutdown();
    // Shutting down puts the option back rather than leaving the session
    // pinned for whoever attaches next.
    let after = tmux.run(&["show-options", "-t", "tile", "-v", "window-size"]).await;
    assert_ne!(after.trim(), "manual", "window-size should have been restored");
}

/// `:` runs a real tmux command on this server, since a control client never
/// sees tmux draw its own command prompt.
#[tokio::test]
async fn the_command_prompt_runs_a_real_tmux_command() {
    let tmux = TestTmux::new("command");
    let (mut engine, _terms) = start(&tmux, "tile", Rect::new(0, 0, 120, 40), false).await;

    // Something to read back out of tmux afterwards.
    engine.apply(Action::RunCommand("set-option -t tile @probe hello".into())).await.unwrap();
    assert_eq!(tmux.run(&["show-options", "-v", "-t", "tile", "@probe"]).await.trim(), "hello");

    // What the command printed is what the bar says.
    engine.apply(Action::RunCommand("display-message -p 42".into())).await.unwrap();
    assert_eq!(engine.current_message(), Some("42"));

    // And what it complained about, rather than failing silently.
    engine.apply(Action::RunCommand("no-such-command".into())).await.unwrap();
    let complaint = engine.current_message().unwrap_or_default().to_string();
    assert!(complaint.contains("no-such-command"), "{complaint}");

    // A command that changes the session is noticed: the window it made is
    // adopted rather than staying invisible.
    assert_eq!(engine.tree.leaves().len(), 1);
    engine.apply(Action::RunCommand("new-window -d -t tile:".into())).await.unwrap();
    engine.refresh_windows().await;
    assert_eq!(engine.tree.leaves().len(), 2, "the new window was never picked up");

    // A second line would be a second command, so it is refused whole and
    // said so in the bar, rather than running the first half of it.
    engine.apply(Action::RunCommand("display-message -p a\nkill-server".into())).await.unwrap();
    let refusal = engine.current_message().unwrap_or_default().to_string();
    assert!(refusal.contains("line break"), "{refusal}");
    assert_eq!(tmux.run(&["show-options", "-v", "-t", "tile", "@probe"]).await.trim(), "hello");
}

#[tokio::test]
async fn splitting_gives_each_pane_its_own_tmux_window_and_size() {
    let tmux = TestTmux::new("split");
    let area = Rect::new(0, 0, 120, 40);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;

    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    engine.apply(Action::Split { layout: Layout::SplitV, command: None }).await.unwrap();
    assert_eq!(engine.tree.leaves().len(), 3);
    engine.relayout(area);

    // What the tree computed is what tmux was told, chrome subtracted. This is
    // the assertion that the whole resize path is real.
    let mut expected: Vec<String> = engine
        .tree
        .leaves()
        .into_iter()
        .filter_map(|id| engine.tree.leaf(id))
        .map(|leaf| {
            let c = content_rect(leaf.rect);
            format!("{} {}x{}", leaf.window, c.width, c.height)
        })
        .collect();
    expected.sort();

    let ok = eventually(&mut engine, Duration::from_secs(3), |_| true).await;
    assert!(ok);
    let mut actual = tmux.windows_of("tile").await;
    actual.sort();
    assert_eq!(actual, expected, "tmux window sizes must match the computed layout");

    // Three windows, three distinct sizes: independent per-window sizing is the
    // property the whole design rests on.
    assert_eq!(actual.len(), 3);
    let sizes: std::collections::HashSet<&str> =
        actual.iter().map(|l| l.split(' ').nth(1).unwrap()).collect();
    assert!(sizes.len() >= 2, "windows should not all be the same size: {actual:?}");
}

#[tokio::test]
async fn an_unchanged_layout_sends_no_resizes_at_all() {
    let tmux = TestTmux::new("guard");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();

    // The first pass has work to do.
    assert!(engine.relayout(area) > 0);
    // Every pass after it, with nothing moved, must be silent. This is the
    // spec's "never issue a resize-window for a leaf whose rect is unchanged",
    // and it is where the cost of this design actually lives.
    for _ in 0..10 {
        assert_eq!(engine.relayout(area), 0, "an idle relayout must not touch tmux");
    }

    // Moving a border makes exactly the two affected panes dirty.
    let root = engine.tree.root;
    engine.apply(Action::SetSplit { container: root, index: 0, share: 0.7 }).await.unwrap();
    assert_eq!(engine.relayout(area), 2);
    assert_eq!(engine.relayout(area), 0);
}

#[tokio::test]
async fn a_pane_that_writes_shows_up_on_its_own_screen() {
    let tmux = TestTmux::new("output");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    engine.relayout(area);

    let leaves = engine.tree.leaves();
    let panes: Vec<String> =
        leaves.iter().filter_map(|id| engine.tree.leaf(*id)).map(|l| l.pane.clone()).collect();

    // Type into the second pane through the engine's own input path.
    engine.send_input(leaves[1], b"printf 'MARKER-TWO\\n'\n");

    let found = eventually(&mut engine, Duration::from_secs(5), |_| {
        screen_of(&terms, &panes[1]).contains("MARKER-TWO")
    })
    .await;
    assert!(found, "the pane's output never arrived: {:?}", screen_of(&terms, &panes[1]));

    // And it went to that pane only: output is routed by pane id, not
    // broadcast.
    assert!(
        !screen_of(&terms, &panes[0]).contains("MARKER-TWO"),
        "output leaked into the other pane"
    );
}

#[tokio::test]
async fn closing_a_pane_kills_its_window() {
    let tmux = TestTmux::new("close");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    assert_eq!(tmux.windows_of("tile").await.len(), 2);

    engine.apply(Action::Close).await.unwrap();
    assert_eq!(engine.tree.leaves().len(), 1);
    let gone = eventually(&mut engine, Duration::from_secs(3), |_| true).await;
    assert!(gone);
    // Give tmux a moment to actually reap it, then check.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(tmux.windows_of("tile").await.len(), 1, "the closed pane's window should be gone");
}

#[tokio::test]
async fn a_selected_group_splits_beside_itself_and_closes_with_every_pane_in_it() {
    let tmux = TestTmux::new("group");
    let area = Rect::new(0, 0, 120, 40);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    // x | tabbed[a, b]
    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    engine.apply(Action::Split { layout: Layout::SplitV, command: None }).await.unwrap();
    engine.apply(Action::Retype(Layout::Tabbed)).await.unwrap();
    let group = engine.tree.parent(engine.tree.focused).unwrap();
    assert_eq!(engine.tree.container(group).unwrap().layout, Layout::Tabbed);

    engine.apply(Action::FocusParent).await.unwrap();
    assert_eq!(engine.tree.focused, group);

    // A split goes beside the whole group, not into it.
    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    let added = engine.tree.focused;
    assert_eq!(engine.tree.parent(added), Some(engine.tree.root));
    assert_eq!(engine.tree.children(group).len(), 2);
    assert_eq!(tmux.windows_of("tile").await.len(), 4);

    // Unpacking asks for a pane, so a selected group sends tmux nothing.
    engine.apply(Action::FocusNode(group)).await.unwrap();
    engine.apply(Action::FocusParent).await.unwrap();
    assert_eq!(engine.tree.focused, group);
    engine.apply(Action::Unpack).await.unwrap();
    assert_eq!(engine.tree.leaves().len(), 4);

    // Closing it kills both of its windows and nothing else.
    engine.apply(Action::Close).await.unwrap();
    assert_eq!(engine.tree.leaves().len(), 2);
    assert!(eventually(&mut engine, Duration::from_secs(3), |_| true).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(tmux.windows_of("tile").await.len(), 2, "the group's windows should be gone");
}

#[tokio::test]
async fn importing_a_window_keeps_the_process_that_was_running_in_it() {
    let tmux = TestTmux::new("import");
    let area = Rect::new(0, 0, 100, 30);
    // A window doing real work somewhere else on the same server, exactly the
    // case sharing the ambient socket exists for.
    tmux.run(&["new-session", "-d", "-s", "other", "-x", "80", "-y", "24", "cat"]).await;
    let window = tmux.run(&["list-windows", "-t", "other", "-F", "#{window_id}"]).await;
    let window = window.trim().to_string();
    let pid_before = tmux.run(&["display-message", "-p", "-t", &window, "#{pane_pid}"]).await;

    let (mut engine, terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Import(window.clone())).await.unwrap();
    engine.relayout(area);

    // The window is ours now.
    let ids: Vec<String> = tmux
        .windows_of("tile")
        .await
        .iter()
        .map(|l| l.split(' ').next().unwrap().to_string())
        .collect();
    assert!(ids.contains(&window), "imported window missing from the session: {ids:?}");
    let leaf = engine.tree.leaf_by_window(&window).expect("a leaf for the imported window");

    // Same process, not a fresh one: importing must not restart anything.
    let pid_after = tmux.run(&["display-message", "-p", "-t", &window, "#{pane_pid}"]).await;
    assert_eq!(pid_before.trim(), pid_after.trim(), "the imported window was respawned");

    // And it is live in the tiling view: `cat` echoes what we type at it.
    let pane = engine.tree.leaf(leaf).unwrap().pane.clone();
    engine.send_input(leaf, b"STILL-RUNNING\n");
    let echoed = eventually(&mut engine, Duration::from_secs(5), |_| {
        screen_of(&terms, &pane).contains("STILL-RUNNING")
    })
    .await;
    assert!(echoed, "the imported process is not responding: {:?}", screen_of(&terms, &pane));

    // Its old session died when its only window left, and tmux announces that
    // with a close notification for a window that is very much alive. Panes
    // close when their window goes, so trusting that notification would close
    // the pane just imported. After everything settles there must still be
    // exactly one pane for it, alongside the one that was already there.
    let count_before = engine.tree.leaves().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    eventually(&mut engine, Duration::from_millis(500), |_| false).await;
    let for_window = engine
        .tree
        .leaves()
        .into_iter()
        .filter_map(|id| engine.tree.leaf(id))
        .filter(|l| l.window == window)
        .count();
    assert_eq!(for_window, 1, "the imported pane was closed or duplicated");
    assert_eq!(engine.tree.leaves().len(), count_before, "no pane appeared or vanished");
}

#[tokio::test]
async fn a_saved_layout_comes_back_and_reattaches_to_the_same_windows() {
    let tmux = TestTmux::new("persist");
    let area = Rect::new(0, 0, 120, 40);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;

    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    engine.apply(Action::Split { layout: Layout::SplitV, command: None }).await.unwrap();
    let root = engine.tree.root;
    engine.apply(Action::SetSplit { container: root, index: 0, share: 0.25 }).await.unwrap();
    engine.relayout(area);

    let before: Vec<String> = engine
        .tree
        .leaves()
        .into_iter()
        .filter_map(|id| engine.tree.leaf(id))
        .map(|l| l.window.clone())
        .collect();
    let shape_before = describe(&engine);
    engine.save_layout_now();
    let path = engine.layout_file.clone().expect("a layout path");
    assert!(path.exists(), "the layout file was not written");
    // Leave the windows running, as quitting ttree-tile does.
    drop(engine);

    let (mut engine2, terms2) = start(&tmux, "tile", area, true).await;
    let after: Vec<String> = engine2
        .tree
        .leaves()
        .into_iter()
        .filter_map(|id| engine2.tree.leaf(id))
        .map(|l| l.window.clone())
        .collect();
    // Both failures are read off the windows' keys, which is what a saved pane
    // is matched on, so a recurrence names its own cause instead of printing
    // two shapes and leaving the reader to guess.
    let keys =
        tmux.run(&["list-windows", "-t", "tile", "-F", "#{window_id} #{@ttree_tile_key}"]).await;
    assert_eq!(
        after, before,
        "the same windows should have been adopted, in the same order\n windows and keys:\n{keys}"
    );
    assert_eq!(
        describe(&engine2),
        shape_before,
        "the nesting and proportions should come back\n windows and keys:\n{keys}"
    );

    // The adopted panes are live, not just remembered.
    let leaf = engine2.tree.leaves()[2];
    let pane = engine2.tree.leaf(leaf).unwrap().pane.clone();
    engine2.relayout(area);
    engine2.send_input(leaf, b"printf 'RESTORED\\n'\n");
    let live = eventually(&mut engine2, Duration::from_secs(5), |_| {
        screen_of(&terms2, &pane).contains("RESTORED")
    })
    .await;
    assert!(live, "a restored pane is not live: {:?}", screen_of(&terms2, &pane));
}

/// A window carries its key by the time the action that made it returns.
///
/// The key is what a later start matches a saved pane on, and the layout can
/// be written at any moment after this, so a key that only tmux lacks is a
/// pane that comes back somewhere else. It used to be put on the window with
/// `ControlClient::send`, which queues the command for the writer task and
/// returns: a client dropped while it was still queued left the window
/// untagged, and the pane made just before quitting came back appended at the
/// root rather than where it had been.
#[tokio::test]
async fn a_window_carries_its_key_by_the_time_the_action_returns() {
    let tmux = TestTmux::new("keytag");
    let area = Rect::new(0, 0, 120, 40);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    engine.apply(Action::Split { layout: Layout::SplitV, command: None }).await.unwrap();

    let listed =
        tmux.run(&["list-windows", "-t", "tile", "-F", "#{window_id} #{@ttree_tile_key}"]).await;
    let tagged: Vec<(&str, &str)> = listed.lines().filter_map(|l| l.split_once(' ')).collect();
    for id in engine.tree.leaves() {
        let leaf = engine.tree.leaf(id).expect("a leaf");
        assert!(!leaf.key.is_empty(), "leaf {} has no key to save", leaf.window);
        assert_eq!(
            tagged.iter().find(|(w, _)| *w == leaf.window).map(|(_, k)| *k),
            Some(leaf.key.as_str()),
            "window {} does not carry the key the layout would save:\n{listed}",
            leaf.window
        );
    }
}

/// A stable description of the tree's shape, for comparing across a restart.
fn describe(engine: &Engine) -> String {
    fn walk(engine: &Engine, id: NodeId, out: &mut String) {
        if engine.tree.leaf(id).is_some() {
            out.push('L');
            return;
        }
        let Some(c) = engine.tree.container(id) else { return };
        out.push('(');
        out.push_str(c.layout.label());
        for (child, weight) in c.children.iter().zip(c.weights.iter()) {
            out.push_str(&format!(" {:.2}:", weight));
            walk(engine, *child, out);
        }
        out.push(')');
    }
    let mut out = String::new();
    walk(engine, engine.tree.root, &mut out);
    out
}

/// Wait until tmux itself shows `needle` in a pane, so a test knows a program
/// has finished printing before ttree-tile ever looks at it.
async fn wait_capture(tmux: &TestTmux, target: &str, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !tmux.run(&["capture-pane", "-p", "-t", target]).await.contains(needle) {
        assert!(Instant::now() < deadline, "{target} never printed {needle}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn adopted_and_imported_windows_show_what_they_printed_before() {
    // A pane's screen started empty and stayed blank until its program wrote
    // again, so a restored, imported or reconnected pane looked dead: an
    // editor or an idle prompt showed nothing at all.
    let tmux = TestTmux::new("seed");
    tmux.run(&[
        "new-session",
        "-d",
        "-s",
        "tile",
        "-x",
        "80",
        "-y",
        "24",
        "sh -c 'printf \"PRIOR-OUTPUT\\n\\033[31mIN-RED\\033[0m\\n\"; exec cat'",
    ])
    .await;
    // A full-screen program: what shows is its alternate screen.
    tmux.run(&[
        "new-window",
        "-d",
        "-t",
        "tile:",
        "sh -c 'printf \"UNDERNEATH\\n\\033[?1049h\\033[5;3HFULL-SCREEN\"; exec cat'",
    ])
    .await;
    tmux.run(&[
        "new-session",
        "-d",
        "-s",
        "other",
        "sh -c 'printf \"FROM-ELSEWHERE\\n\"; exec cat'",
    ])
    .await;
    // By id: the server reads the user's tmux config, whose base-index is not
    // necessarily 0.
    let ids = tmux.run(&["list-windows", "-t", "tile", "-F", "#{window_id}"]).await;
    let ids: Vec<&str> = ids.lines().collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    wait_capture(&tmux, ids[0], "IN-RED").await;
    wait_capture(&tmux, ids[1], "FULL-SCREEN").await;
    wait_capture(&tmux, "other:", "FROM-ELSEWHERE").await;

    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, terms) = start(&tmux, "tile", area, false).await;
    let panes: Vec<String> =
        engine.tree.leaves().iter().map(|id| engine.tree.leaf(*id).unwrap().pane.clone()).collect();
    assert_eq!(panes.len(), 2);

    let seeded = eventually(&mut engine, Duration::from_secs(5), |_| {
        screen_of(&terms, &panes[0]).contains("IN-RED")
            && screen_of(&terms, &panes[1]).contains("FULL-SCREEN")
    })
    .await;
    assert!(
        seeded,
        "adopted panes stayed blank: {:?} / {:?}",
        screen_of(&terms, &panes[0]),
        screen_of(&terms, &panes[1])
    );
    {
        let term = terms.get(&panes[0]).unwrap();
        let term = term.lock().unwrap();
        let screen = term.parser.screen();
        assert!(screen.contents().contains("PRIOR-OUTPUT"));
        // Colors and the cursor come across, not just the text.
        let red = screen.contents().lines().position(|l| l.contains("IN-RED")).unwrap() as u16;
        assert_eq!(screen.cell(red, 0).unwrap().fgcolor(), vt100::Color::Idx(1));
        assert_eq!(screen.cursor_position(), (red + 1, 0));
    }
    {
        let term = terms.get(&panes[1]).unwrap();
        let term = term.lock().unwrap();
        let screen = term.parser.screen();
        assert!(screen.alternate_screen(), "the program is on its alternate screen");
        assert_eq!(screen.cell(4, 2).unwrap().contents(), "F");
        assert!(!screen.contents().contains("UNDERNEATH"));
    }

    // Imported from another session, the same.
    let window = tmux.run(&["list-windows", "-t", "other", "-F", "#{window_id}"]).await;
    engine.apply(Action::Import(window.trim().to_string())).await.unwrap();
    let leaf = engine.tree.leaf_by_window(window.trim()).unwrap();
    let pane = engine.tree.leaf(leaf).unwrap().pane.clone();
    let imported = eventually(&mut engine, Duration::from_secs(5), |_| {
        screen_of(&terms, &pane).contains("FROM-ELSEWHERE")
    })
    .await;
    assert!(imported, "the imported pane stayed blank: {:?}", screen_of(&terms, &pane));

    // And a pane keeps what it gets next, after the seed.
    engine.send_input(leaf, b"AFTER-SEED\n");
    let live = eventually(&mut engine, Duration::from_secs(5), |_| {
        let s = screen_of(&terms, &pane);
        s.contains("FROM-ELSEWHERE") && s.contains("AFTER-SEED")
    })
    .await;
    assert!(live, "{:?}", screen_of(&terms, &pane));
}

#[tokio::test]
async fn the_window_ttree_tile_runs_in_is_never_imported() {
    // Started inside tmux on the same server, ttree-tile could import the very
    // window it is drawn in, and then tile itself drawing itself.
    let tmux = TestTmux::new("ownwindow");
    tmux.run(&["new-session", "-d", "-s", "outer", "-x", "80", "-y", "24", "cat"]).await;
    tmux.run(&["split-window", "-d", "-t", "outer:", "cat"]).await;
    let own = tmux.run(&["list-panes", "-t", "outer:", "-F", "#{pane_id}"]).await;
    let own = own.lines().last().unwrap().to_string();
    let window = tmux.run(&["display-message", "-p", "-t", &own, "#{window_id}"]).await;
    let window = window.trim().to_string();
    tmux.run(&["rename-window", "-t", &window, "home"]).await;
    tmux.run(&["new-session", "-d", "-s", "elsewhere", "cat"]).await;
    let other = tmux.run(&["list-windows", "-t", "elsewhere", "-F", "#{window_id}"]).await;
    let other = other.trim().to_string();

    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.own_pane = Some(own.clone());

    // By id and by name: either way it is the same window.
    for target in [window.clone(), "outer:home".to_string()] {
        let refused = engine.apply(Action::Import(target.clone())).await;
        let err = refused.expect_err("importing ttree-tile's own window should be refused");
        assert!(err.to_string().contains("ttree is running in it"), "{err}");
    }
    let still = tmux.run(&["list-windows", "-t", "outer", "-F", "#{window_id}"]).await;
    assert!(still.lines().any(|l| l == window), "the window moved anyway: {still}");
    assert!(engine.tree.leaf_by_window(&window).is_none());

    // Everything else imports as before.
    engine.apply(Action::Import(other.clone())).await.unwrap();
    assert!(engine.tree.leaf_by_window(&other).is_some());
}

/// The sessions view's `n`, `r` and `x`, on this test's own server: a session
/// is created detached, sessions and windows are renamed and killed by id.
#[tokio::test]
async fn the_sessions_view_creates_renames_and_kills_sessions_and_windows() {
    let tmux = TestTmux::new("manage");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;

    engine.apply(Action::NewSession("scratch".into())).await.unwrap();
    let id = tmux.run(&["display-message", "-p", "-t", "scratch:", "#{session_id}"]).await;
    let id = id.trim().to_string();
    assert!(id.starts_with('$'), "no session was created: {id:?}");
    // Detached: nothing is attached to it, and the workspace still has its own.
    let clients = tmux.run(&["list-clients", "-t", &id, "-F", "#{client_tty}"]).await;
    assert_eq!(clients.trim(), "", "the new session was attached somewhere");

    engine
        .apply(Action::RenameTarget { id: id.clone(), name: "renamed session".into() })
        .await
        .unwrap();
    let name = tmux.run(&["display-message", "-p", "-t", &id, "#{session_name}"]).await;
    assert_eq!(name.trim(), "renamed session");

    // A second window, so killing one leaves the session standing.
    tmux.run(&["new-window", "-d", "-t", &id]).await;
    let windows = tmux.run(&["list-windows", "-t", &id, "-F", "#{window_id}"]).await;
    let window = windows.lines().next().unwrap().to_string();
    engine
        .apply(Action::RenameTarget { id: window.clone(), name: "build logs".into() })
        .await
        .unwrap();
    let wname = tmux.run(&["display-message", "-p", "-t", &window, "#{window_name}"]).await;
    assert_eq!(wname.trim(), "build logs");

    engine.apply(Action::KillTarget(window.clone())).await.unwrap();
    let left = tmux.run(&["list-windows", "-t", &id, "-F", "#{window_id}"]).await;
    assert!(!left.lines().any(|l| l == window), "the window is still there: {left}");
    assert_eq!(left.lines().count(), 1, "only that window went: {left}");

    engine.apply(Action::KillTarget(id.clone())).await.unwrap();
    let sessions = tmux.run(&["list-sessions", "-F", "#{session_id}"]).await;
    assert!(!sessions.lines().any(|l| l == id), "the session is still there: {sessions}");
    assert!(sessions.lines().any(|l| l == engine.session.id), "the workspace went too");
}

#[tokio::test]
async fn the_workspace_session_and_bad_targets_are_refused() {
    let tmux = TestTmux::new("refuse");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    let own = engine.session.id.clone();
    let count = || async { tmux.run(&["list-sessions", "-F", "#{session_id}"]).await };
    let before = count().await;

    // Killing it would end the workspace under the person using it.
    let err = engine
        .apply(Action::KillTarget(own.clone()))
        .await
        .expect_err("killing the workspace's own session should be refused");
    assert!(err.to_string().contains("workspace"), "{err}");

    // A name is not an id: tmux would resolve it by prefix, maybe to
    // something nobody selected.
    assert!(engine.apply(Action::KillTarget("tile".into())).await.is_err());
    assert!(engine
        .apply(Action::RenameTarget { id: "tile".into(), name: "x".into() })
        .await
        .is_err());
    // A name tmux cannot hold is refused before tmux sees it, and a blank one
    // creates nothing.
    assert!(engine.apply(Action::NewSession("two\nlines".into())).await.is_err());
    engine.apply(Action::NewSession("   ".into())).await.unwrap();

    let after = count().await;
    assert_eq!(after, before, "a session was created or killed");
    assert!(after.lines().any(|l| l == own), "the workspace session is gone: {after}");
}

#[tokio::test]
async fn a_window_added_with_plain_tmux_is_adopted_rather_than_hidden() {
    let tmux = TestTmux::new("adopt");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;

    // Someone runs `tmux new-window` against our session from elsewhere.
    tmux.run(&["new-window", "-d", "-t", "tile:", "-n", "stranger"]).await;

    let adopted = eventually(&mut engine, Duration::from_secs(5), |e| {
        e.tree
            .leaves()
            .iter()
            .any(|id| e.tree.leaf(*id).map(|l| l.title == "stranger").unwrap_or(false))
    })
    .await;
    assert!(adopted, "a window added behind our back stayed invisible");
    assert_eq!(engine.tree.leaves().len(), 2);
}

#[tokio::test]
async fn a_saturated_pane_keeps_streaming_without_stalling_the_engine() {
    let tmux = TestTmux::new("throughput");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, terms) = start(&tmux, "tile", area, false).await;
    engine.relayout(area);
    let leaf = first_leaf(&engine);

    // The throughput spike said a few busy panes push tens of megabytes a
    // second. The point of this test is that the engine stays usable while
    // that happens, since output is parsed on the reader task rather than
    // queued.
    engine.send_input(leaf, b"cat /dev/urandom | base64\n");
    // Polled rather than timed: the shell in the pane has to start the command
    // first, and a fixed sleep makes this flaky when the suite runs several
    // tmux servers at once.
    let flooded =
        eventually(&mut engine, Duration::from_secs(15), |_| terms.write_count() > 200_000).await;
    let written = terms.write_count();
    assert!(flooded, "expected a real flood, saw {written} bytes");

    // Still responsive: a layout pass and a tmux round trip both complete.
    engine.apply(Action::Split { layout: Layout::SplitV, command: None }).await.unwrap();
    assert!(engine.relayout(area) > 0);
    assert_eq!(engine.tree.leaves().len(), 2);
    let windows = tmux.windows_of("tile").await;
    assert_eq!(windows.len(), 2, "tmux stopped answering under load: {windows:?}");

    engine.send_input(leaf, &[0x03]); // Ctrl-C, so the test tears down quickly.
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn the_layout_file_is_readable_and_survives_a_rewrite() {
    let tmux = TestTmux::new("layoutfile");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Split { layout: Layout::SplitV, command: None }).await.unwrap();
    engine.apply(Action::Retype(Layout::Tabbed)).await.unwrap();
    engine.save_layout_now();

    let path = engine.layout_file.clone().unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    // It is meant to be human-readable TOML, not an arena dump.
    assert!(text.contains("version = 1"), "{text}");
    assert!(text.contains("tabbed"), "{text}");
    assert!(text.contains("kind = \"leaf\""), "{text}");

    let reloaded = persist::load(&path).unwrap().expect("a layout");
    let tree = persist::from_saved(&reloaded);
    assert_eq!(tree.leaves().len(), 2);
    assert_eq!(tree.container(tree.root).unwrap().layout, Layout::Tabbed);

    // Saving again replaces it atomically, leaving no temp file behind.
    engine.save_layout_now();
    assert!(!path.with_extension("toml.tmp").exists());
}

#[tokio::test]
async fn a_program_asking_for_the_mouse_is_heard_through_control_mode() {
    // Mouse forwarding is gated on what the program in the pane asked for, and
    // that request arrives as an escape sequence in the pane's own output. If
    // tmux did not pass it through, every click would be silently swallowed,
    // so this checks the gate's input rather than trusting it.
    let tmux = TestTmux::new("mousemode");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, terms) = start(&tmux, "tile", area, false).await;
    // A plain `sh` to type into rather than the user's own interactive shell,
    // which under load can still be starting up (and discarding typed-ahead
    // input) when the test's keystrokes arrive.
    engine
        .apply(Action::Split { layout: Layout::SplitH, command: Some("sh".into()) })
        .await
        .unwrap();
    engine.relayout(area);
    let leaf = engine.tree.focused_leaf().unwrap();
    let pane = engine.tree.leaf(leaf).unwrap().pane.clone();

    // No program has asked for the mouse yet.
    let mode = terms
        .get(&pane)
        .and_then(|t| t.lock().ok().map(|t| t.parser.screen().mouse_protocol_mode()))
        .unwrap();
    assert_eq!(mode, vt100::MouseProtocolMode::None);

    // Run something that turns mouse reporting on. `sh -c` rather than the
    // user's shell, so the escape is interpreted the same way everywhere.
    engine.send_input(leaf, b"sh -c 'printf \"\\033[?1000h\"; cat -v'\n");
    let heard = eventually(&mut engine, Duration::from_secs(8), |_| {
        terms
            .get(&pane)
            .and_then(|t| t.lock().ok().map(|t| t.parser.screen().mouse_protocol_mode()))
            .map(|m| m != vt100::MouseProtocolMode::None)
            .unwrap_or(false)
    })
    .await;
    assert!(
        heard,
        "the pane's mouse-mode request never reached the parser; screen was {:?}",
        screen_of(&terms, &pane)
    );

    // And a click encoded for that pane reaches the program running in it.
    engine.send_input(leaf, b"\x1b[<0;3;3M");
    let echoed = eventually(&mut engine, Duration::from_secs(8), |_| {
        screen_of(&terms, &pane).contains("[<0;3;3M")
    })
    .await;
    engine.send_input(leaf, &[0x03]);
    assert!(echoed, "the click never reached the program: {:?}", screen_of(&terms, &pane));
}

#[tokio::test]
async fn a_pane_whose_process_exits_closes_on_its_own() {
    let tmux = TestTmux::new("exit");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, terms) = start(&tmux, "tile", area, false).await;
    // The pane that quits runs plain `sh`: the user's interactive shell can
    // drop input typed while it is still starting, which made this flaky under
    // load without saying anything about ttree-tile.
    engine
        .apply(Action::Split { layout: Layout::SplitH, command: Some("sh".into()) })
        .await
        .unwrap();
    engine.relayout(area);
    let leaves = engine.tree.leaves();
    let (keep, quits) = (leaves[0], leaves[1]);
    let pane = engine.tree.leaf(quits).unwrap().pane.clone();

    // The shell in the second pane exits, the way typing `exit` would.
    engine.send_input(quits, b"exit\n");
    let closed =
        eventually(&mut engine, Duration::from_secs(8), |e| e.tree.leaves().len() == 1).await;
    assert!(closed, "the pane stayed after its process exited");
    assert_eq!(engine.tree.leaves(), vec![keep], "the other pane must be untouched");
    assert_eq!(engine.tree.focused_leaf(), Some(keep), "focus moves to what is left");
    assert!(terms.get(&pane).is_none(), "the closed pane's screen is dropped");
    assert_eq!(engine.take_closed(), vec![quits], "the view is told, so it can animate");
    assert_eq!(tmux.windows_of("tile").await.len(), 1);
    assert!(engine.ended.is_none(), "one pane leaving does not end the workspace");
}

#[tokio::test]
async fn a_window_killed_from_outside_closes_its_pane_too() {
    let tmux = TestTmux::new("killed");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    engine.relayout(area);
    let victim = engine.tree.leaves()[1];
    let window = engine.tree.leaf(victim).unwrap().window.clone();
    tmux.run(&["kill-window", "-t", &window]).await;
    let closed =
        eventually(&mut engine, Duration::from_secs(8), |e| e.tree.leaf(victim).is_none()).await;
    assert!(closed, "a killed window's pane should close");
    assert_eq!(engine.tree.leaves().len(), 1);
}

#[tokio::test]
async fn the_last_pane_exiting_ends_the_workspace_without_touching_other_sessions() {
    // The case that used to be dangerous: when a session's last window closes,
    // tmux normally moves its clients to another session. Here there is one,
    // standing in for the user's own work.
    let tmux = TestTmux::new("lastexit");
    tmux.run(&["new-session", "-d", "-s", "theirs", "-x", "80", "-y", "24", "cat"]).await;
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.relayout(area);
    let only = first_leaf(&engine);

    engine.send_input(only, b"exit\n");
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.ended.is_none() && Instant::now() < deadline {
        engine.drain_notifications();
        engine.refresh_windows().await;
        engine.tick_reconnect().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let why = engine.ended.clone().expect("the workspace should have ended");
    assert!(why.contains("session tile ended"), "{why}");

    // Nothing is attached to the other session: ttree-tile was not quietly
    // moved onto it.
    let clients = tmux.run(&["list-clients", "-t", "theirs", "-F", "#{client_name}"]).await;
    assert!(clients.trim().is_empty(), "a client ended up on the other session: {clients}");
    // And ttree-tile did not recreate its session with a fresh shell.
    let sessions = tmux.run(&["list-sessions", "-F", "#{session_name}"]).await;
    assert_eq!(sessions.trim(), "theirs", "only the other session should remain: {sessions}");
    // The other session's windows kept their own sizing.
    let size = tmux.run(&["show-options", "-t", "theirs", "-v", "window-size"]).await;
    assert_ne!(size.trim(), "manual", "ttree-tile must never pin someone else's session");
}

#[tokio::test]
async fn a_dropped_connection_with_the_session_alive_reattaches_to_the_same_panes() {
    let tmux = TestTmux::new("reattach");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Split { layout: Layout::SplitH, command: None }).await.unwrap();
    engine.relayout(area);
    let windows_before: Vec<String> = engine
        .tree
        .leaves()
        .iter()
        .map(|id| engine.tree.leaf(*id).unwrap().window.clone())
        .collect();

    // Kick every client off the session. The session and its processes stay.
    tmux.run(&["detach-client", "-s", "tile"]).await;
    let noticed = eventually(&mut engine, Duration::from_secs(5), |e| {
        matches!(e.status, Status::Reconnecting { .. })
    })
    .await;
    assert!(noticed, "the engine did not notice the connection dropping");

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && engine.status != Status::Live {
        engine.tick_reconnect().await;
        engine.drain_notifications();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(engine.status, Status::Live, "never reattached");
    assert!(engine.ended.is_none());
    let windows_after: Vec<String> = engine
        .tree
        .leaves()
        .iter()
        .map(|id| engine.tree.leaf(*id).unwrap().window.clone())
        .collect();
    assert_eq!(windows_after, windows_before, "the same windows, not respawned ones");

    engine.relayout(area);
    let leaf = engine.tree.leaves()[0];
    let pane = engine.tree.leaf(leaf).unwrap().pane.clone();
    engine.send_input(leaf, b"printf 'AFTER-REATTACH\\n'\n");
    let live = eventually(&mut engine, Duration::from_secs(6), |_| {
        screen_of(&terms, &pane).contains("AFTER-REATTACH")
    })
    .await;
    assert!(live, "panes are not live after reattaching: {:?}", screen_of(&terms, &pane));
}

/// Wait until the starter shell of a fresh workspace sits at its prompt, which
/// is when restoring a snapshot may replace it.
async fn wait_for_idle_starter(tmux: &TestTmux, engine: &Engine) {
    let window = engine.tree.leaf(first_leaf(engine)).unwrap().window.clone();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last = String::new();
    while Instant::now() < deadline {
        last = tmux
            .run(&[
                "display-message",
                "-p",
                "-t",
                &window,
                "#{pane_pid} #{pane_current_command} #{window_id}",
            ])
            .await;
        let pid: u32 = last.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
        if ttree_tile::procinfo::is_idle(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let pid: u32 = last.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
    panic!(
        "the starter shell never went idle: tmux says {last:?}, argv {:?}",
        ttree_tile::procinfo::foreground_argv(pid)
    );
}

/// Kill the private server and let the engine notice.
async fn kill_tmux_under(tmux: &TestTmux, engine: &mut Engine) {
    tmux.run(&["kill-server"]).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.ended.is_none() && Instant::now() < deadline {
        engine.drain_notifications();
        engine.tick_reconnect().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn after_tmux_dies_panes_come_back_only_when_a_snapshot_is_restored() {
    let tmux = TestTmux::new("serverdeath");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.apply(Action::Split { layout: Layout::SplitV, command: None }).await.unwrap();
    engine.relayout(area);
    let shape = describe(&engine);
    engine.apply(Action::SaveSnapshot("serverdeath".into())).await.unwrap();

    kill_tmux_under(&tmux, &mut engine).await;
    assert_eq!(engine.ended.as_deref(), Some("tmux exited"));
    // Ending does not start a tmux server behind the user's back.
    assert!(
        !tmux_socket::server_running(&tmux.socket).await,
        "a server was started after tmux died"
    );
    engine.shutdown();
    drop(engine);

    // Next start: nothing comes back by itself, and it says how to get it back.
    let (mut again, terms) = start(&tmux, "tile", area, true).await;
    assert_eq!(again.tree.leaves().len(), 1, "panes came back unasked: {}", describe(&again));
    let note = again.current_message().unwrap_or_default().to_string();
    assert!(note.contains("press R"), "{note}");

    // Asked: the saved shape comes back, live, in place of the starter shell.
    wait_for_idle_starter(&tmux, &again).await;
    again.apply(Action::RestoreSnapshot("serverdeath".into())).await.unwrap();
    again.relayout(area);
    assert_eq!(describe(&again), shape, "the snapshot's layout should come back");
    for id in again.tree.leaves() {
        assert!(!again.tree.leaf(id).unwrap().window.is_empty(), "a pane came back windowless");
    }
    let windows = tmux.windows_of("tile").await;
    assert_eq!(windows.len(), again.tree.leaves().len(), "extra windows: {windows:?}");
    let leaf = again.tree.leaves()[1];
    let pane = again.tree.leaf(leaf).unwrap().pane.clone();
    again.send_input(leaf, b"printf 'RESPAWNED\\n'\n");
    let live = eventually(&mut again, Duration::from_secs(6), |_| {
        screen_of(&terms, &pane).contains("RESPAWNED")
    })
    .await;
    assert!(live, "a respawned pane is not live: {:?}", screen_of(&terms, &pane));
}

#[tokio::test]
async fn adopting_an_existing_session_and_leaving_restores_it_exactly() {
    // A session somebody made with plain tmux, with its own options set. After
    // ttree-tile has tiled it and exited, the session should be as it was:
    // same windows, same processes, its option values back, and every window
    // sized by tmux again rather than stuck at a tiled pane's size.
    let tmux = TestTmux::new("adoptexit");
    tmux.run(&["new-session", "-d", "-s", "work", "-x", "120", "-y", "40", "cat"]).await;
    tmux.run(&["new-window", "-d", "-t", "work:", "cat"]).await;
    tmux.run(&["set-option", "-t", "work", "window-size", "largest"]).await;
    tmux.run(&["set-option", "-t", "work", "detach-on-destroy", "off"]).await;
    let pids = || async {
        tmux.run(&["list-panes", "-s", "-t", "work", "-F", "#{pane_id}=#{pane_pid}"]).await
    };
    let before = pids().await;

    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "work", area, false).await;
    assert_eq!(engine.tree.leaves().len(), 2, "both existing windows become panes");
    engine.relayout(area);
    eventually(&mut engine, Duration::from_millis(300), |_| false).await;
    let tiled = tmux.windows_of("work").await;
    assert!(
        tiled.iter().all(|l| !l.ends_with("120x40")),
        "windows should be tiled sizes: {tiled:?}"
    );

    engine.shutdown();
    drop(engine);
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(pids().await, before, "adopting and leaving must not touch a process");
    let size = tmux.run(&["show-options", "-t", "work", "-v", "window-size"]).await;
    assert_eq!(size.trim(), "largest");
    let dod = tmux.run(&["show-options", "-t", "work", "-v", "detach-on-destroy"]).await;
    assert_eq!(dod.trim(), "off");
    // With no client attached, tmux sizes windows from the session's default,
    // which is what they were created at.
    let after = tmux.windows_of("work").await;
    assert!(
        after.iter().all(|l| !tiled.contains(l)),
        "every window, not just the visible one, should be re-fitted: {after:?}"
    );
}

/// Every pane in a session, with the process running in it and the window it
/// is in.
async fn pane_map(tmux: &TestTmux, session: &str) -> Vec<(String, String, String)> {
    let mut rows: Vec<(String, String, String)> = tmux
        .run(&["list-panes", "-s", "-t", session, "-F", "#{pane_id} #{pane_pid} #{window_id}"])
        .await
        .lines()
        .filter_map(|l| {
            let mut it = l.split(' ');
            Some((it.next()?.to_string(), it.next()?.to_string(), it.next()?.to_string()))
        })
        .collect();
    rows.sort();
    rows
}

#[tokio::test]
async fn unpacking_a_split_window_keeps_every_process_and_tmuxs_layout() {
    // A session laid out with plain tmux: one window, `cat` beside a stack of
    // two more `cat`s.
    let tmux = TestTmux::new("unpack");
    tmux.run(&["new-session", "-d", "-s", "work", "-x", "120", "-y", "40", "cat"]).await;
    tmux.run(&["split-window", "-h", "-t", "work:", "cat"]).await;
    tmux.run(&["split-window", "-v", "-t", "work:", "cat"]).await;
    let before = pane_map(&tmux, "work").await;
    assert_eq!(before.len(), 3);
    assert!(before.iter().all(|(_, _, w)| *w == before[0].2), "all three share one window");

    let area = Rect::new(0, 0, 120, 40);
    let (mut engine, terms) = start(&tmux, "work", area, false).await;
    assert_eq!(engine.tree.leaves().len(), 1, "adopted as one leaf holding three panes");
    assert_eq!(engine.tree.leaf(first_leaf(&engine)).unwrap().panes, 3);

    engine.apply(Action::Unpack).await.unwrap();

    // Same panes, same processes, now one window each.
    let after = pane_map(&tmux, "work").await;
    let ids_pids = |rows: &[(String, String, String)]| -> Vec<(String, String)> {
        rows.iter().map(|(p, pid, _)| (p.clone(), pid.clone())).collect()
    };
    assert_eq!(ids_pids(&after), ids_pids(&before), "unpacking must not touch a process");
    let windows: std::collections::HashSet<&String> = after.iter().map(|(_, _, w)| w).collect();
    assert_eq!(windows.len(), 3, "each pane should head its own window: {after:?}");

    // The tree is tmux's layout: a pane beside a vertical stack of two.
    assert_eq!(engine.tree.leaves().len(), 3);
    assert_eq!(
        describe(&engine).replace(|c: char| c.is_ascii_digit() || c == '.', ""),
        "(splith :L :(splitv :L :L))"
    );
    for id in engine.tree.leaves() {
        let leaf = engine.tree.leaf(id).unwrap();
        assert_eq!(leaf.panes, 1);
        assert!(
            after.iter().any(|(p, _, w)| *p == leaf.pane && *w == leaf.window),
            "leaf {} / {} does not match tmux",
            leaf.window,
            leaf.pane
        );
    }

    // And every one of them is live: each `cat` echoes what it is sent.
    engine.relayout(area);
    for (n, id) in engine.tree.leaves().into_iter().enumerate() {
        let pane = engine.tree.leaf(id).unwrap().pane.clone();
        let marker = format!("UNPACKED-{n}");
        engine.send_input(id, format!("{marker}\n").as_bytes());
        let seen = eventually(&mut engine, Duration::from_secs(6), |_| {
            screen_of(&terms, &pane).contains(&marker)
        })
        .await;
        assert!(seen, "{pane} is not live after unpacking: {:?}", screen_of(&terms, &pane));
    }

    // Unpacking a single pane is a no-op, not an error.
    engine.apply(Action::Unpack).await.unwrap();
    assert_eq!(engine.tree.leaves().len(), 3);
    assert_eq!(pane_map(&tmux, "work").await.len(), 3);
}

#[tokio::test]
async fn unpack_all_converts_every_split_window_in_a_session() {
    let tmux = TestTmux::new("unpackall");
    tmux.run(&["new-session", "-d", "-s", "work", "-x", "120", "-y", "40", "cat"]).await;
    tmux.run(&["split-window", "-h", "-t", "work:", "cat"]).await;
    tmux.run(&["new-window", "-d", "-t", "work:", "cat"]).await;
    // The second window, split top and bottom.
    let second = tmux.run(&["list-windows", "-t", "work", "-F", "#{window_id}"]).await;
    let second = second.lines().last().unwrap().to_string();
    tmux.run(&["split-window", "-v", "-d", "-t", &second, "cat"]).await;
    tmux.run(&["new-window", "-d", "-t", "work:", "cat"]).await; // and a plain one
    let before = pane_map(&tmux, "work").await;
    assert_eq!(before.len(), 5);

    let area = Rect::new(0, 0, 120, 40);
    let (mut engine, _terms) = start(&tmux, "work", area, false).await;
    assert_eq!(engine.tree.leaves().len(), 3, "three windows adopted");
    engine.apply(Action::UnpackAll).await.unwrap();

    assert_eq!(engine.tree.leaves().len(), 5, "one tile per pane");
    let after = pane_map(&tmux, "work").await;
    assert_eq!(
        after.iter().map(|(p, pid, _)| (p, pid)).collect::<Vec<_>>(),
        before.iter().map(|(p, pid, _)| (p, pid)).collect::<Vec<_>>(),
        "no process restarted"
    );
    let windows: std::collections::HashSet<&String> = after.iter().map(|(_, _, w)| w).collect();
    assert_eq!(windows.len(), 5);
    // Both split shapes came through: a horizontal and a vertical container.
    let shape = describe(&engine);
    assert!(shape.contains("(splith") && shape.contains("(splitv"), "{shape}");
    assert!(engine.tree.leaves().iter().all(|id| engine.tree.leaf(*id).unwrap().panes == 1));
}

#[tokio::test]
async fn renaming_a_pane_renames_its_tmux_window_and_the_name_sticks() {
    let tmux = TestTmux::new("rename");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    let leaf = first_leaf(&engine);
    let window = engine.tree.leaf(leaf).unwrap().window.clone();
    let tmux_name = |tmux: &TestTmux, window: &str| {
        let (tmux, window) = (tmux.socket.clone(), window.to_string());
        async move {
            tmux_socket::run(&tmux, &["display-message", "-p", "-t", &window, "#{window_name}"])
                .await
                .unwrap_or_default()
        }
    };

    // A name that would break naive quoting: spaces, a quote, a semicolon
    // (tmux's command separator) and a leading dash (read as a flag).
    let tricky = "-build 'logs'; tail";
    engine.apply(Action::Rename { node: leaf, name: tricky.into() }).await.unwrap();
    assert_eq!(engine.tree.leaf(leaf).unwrap().title, tricky, "the tile shows it at once");
    let deadline = Instant::now() + Duration::from_secs(5);
    while tmux_name(&tmux, &window).await != tricky && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(tmux_name(&tmux, &window).await, tricky, "tmux's own name for the window");
    let auto = tmux.run(&["show-options", "-w", "-t", &window, "-v", "automatic-rename"]).await;
    assert_eq!(auto.trim(), "off", "renaming must stop tmux renaming it back");

    // The name survives the running command changing, which is exactly when
    // automatic naming would have replaced it.
    engine.send_input(leaf, b"sleep 2\n");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    engine.drain_notifications();
    assert_eq!(tmux_name(&tmux, &window).await, tricky);
    assert_eq!(engine.tree.leaf(leaf).unwrap().title, tricky);

    // An empty name hands naming back to tmux, and the tile follows it.
    engine.apply(Action::Rename { node: leaf, name: String::new() }).await.unwrap();
    let auto = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let v =
                tmux.run(&["show-options", "-w", "-t", &window, "-v", "automatic-rename"]).await;
            if v.trim() == "on" || Instant::now() > deadline {
                break v;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert_eq!(auto.trim(), "on");
    let followed = eventually(&mut engine, Duration::from_secs(10), |e| {
        e.tree.leaf(leaf).map(|l| l.title != tricky && !l.title.is_empty()).unwrap_or(false)
    })
    .await;
    assert!(followed, "the title should follow tmux's automatic name again");
    assert_ne!(tmux_name(&tmux, &window).await, tricky);
}

#[tokio::test]
async fn a_window_is_named_after_the_claude_session_in_it() {
    let tmux = TestTmux::new("claudename");
    let area = Rect::new(0, 0, 100, 30);
    // A `claude` that sets a title and then says nothing more, as one waiting
    // for its user does: this binary under that name, run as `probe_sleeps`.
    let dir = std::env::temp_dir().join(format!("ttree-claude-name-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let claude = dir.join("claude");
    std::fs::copy(std::env::current_exe().unwrap(), &claude).unwrap();
    let titled = |title: &str| {
        format!(
            "printf '\\033]0;%s\\007' '{title}'; exec {} {}",
            claude.display(),
            PROBE_ARGS.join(" ")
        )
    };
    // Already running, and quiet, before ttree-tile starts.
    let first = titled("\u{2733} waymux");
    tmux.run(&["new-session", "-d", "-s", "tile", "-x", "100", "-y", "30", &first]).await;
    for title in ["\u{2733} Claude Code", "\u{2802} fix, the #{pane_id} bug", "no-mark"] {
        tmux.run(&["new-window", "-d", "-t", "tile:", &titled(title)]).await;
    }
    let by_hand = titled("\u{2733} other");
    tmux.run(&["new-window", "-d", "-t", "tile:", "-n", "mine", &by_hand]).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let running =
            tmux.run(&["list-windows", "-t", "tile", "-F", "#{pane_current_command}"]).await;
        if running.lines().filter(|c| *c == "claude").count() == 5 {
            break;
        }
        assert!(Instant::now() < deadline, "the stand-ins never started: {running}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    let titles = |e: &Engine| {
        let leaves = e.tree.leaves();
        leaves.iter().map(|id| e.tree.leaf(*id).unwrap().title.clone()).collect::<Vec<_>>()
    };
    let want = ["waymux", "claude", "fix, the #{pane_id} bug", "claude", "mine"];
    // tmux 3.7 can sit on a rename that is due until something wakes its event
    // loop. Any key or output does, but these programs are silent, so the test
    // asks it something each time round.
    let deadline = Instant::now() + Duration::from_secs(10);
    while titles(&engine) != want && Instant::now() < deadline {
        tmux.run(&["display-message", "-p", "awake"]).await;
        eventually(&mut engine, Duration::from_millis(100), |e| titles(e) == want).await;
    }
    assert_eq!(titles(&engine), want);

    // A new pane too, and a renamed session is followed: the program sets
    // another title.
    let renamed = format!(
        "printf '\\033]0;\u{2733} one\\007'; (sleep 1; printf '\\033]0;\u{2733} two\\007') & exec {} {}",
        claude.display(),
        PROBE_ARGS.join(" ")
    );
    tmux.run(&["new-window", "-d", "-t", "tile:", &renamed]).await;
    let last = |e: &Engine| titles(e).last().cloned().unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(10);
    while last(&engine) != "two" && Instant::now() < deadline {
        tmux.run(&["display-message", "-p", "awake"]).await;
        eventually(&mut engine, Duration::from_millis(100), |e| last(e) == "two").await;
    }
    assert_eq!(last(&engine), "two");
    engine.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// How the restore test runs its probe: this binary, told to run only
/// [`probe_sleeps`].
const PROBE_ARGS: [&str; 3] = ["probe_sleeps", "--exact", "--ignored"];

/// The restore test's probe program. Ignored, so a normal run skips it, and
/// it sleeps only when this binary was started as `ttree-probe` (or as the
/// `claude` of the naming test), so asking for ignored tests does not hang
/// either.
#[test]
#[ignore = "run only as the restore test's probe"]
fn probe_sleeps() {
    let me = std::env::args().next().unwrap_or_default();
    if me.ends_with("/ttree-probe") || me.ends_with("/claude") {
        std::thread::sleep(Duration::from_secs(600));
    }
}

#[tokio::test]
async fn a_restored_pane_comes_back_in_its_directory_running_what_its_rule_says() {
    let tmux = TestTmux::new("restorerule");
    let area = Rect::new(0, 0, 100, 30);

    // A program with a name no other test uses: this test binary, copied as
    // `ttree-probe` and run as `probe_sleeps` below. It used to be a copy of
    // `sleep`, which is no program at all where coreutils are one binary that
    // picks its tool by the name it was started as (uutils, Ubuntu 26.04 and
    // GitHub's ubuntu-latest): the copy exited at once and the test waited
    // for it in vain.
    let dir = std::env::temp_dir().join(format!("ttree-restore-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let probe = dir.join("ttree-probe");
    std::fs::copy(std::env::current_exe().unwrap(), &probe).unwrap();
    let dir_str = dir.to_string_lossy().to_string();
    let probe_str = probe.to_string_lossy().to_string();
    let probe_args = PROBE_ARGS.join(" ");

    // The user's rule for it, in the test's own config directory, private.
    let config = std::path::PathBuf::from(std::env::var("XDG_CONFIG_HOME").unwrap()).join("ttree");
    std::fs::create_dir_all(&config).unwrap();
    let rules = config.join("tile.toml");
    std::fs::write(
        &rules,
        format!("[[restore]]\nprogram = \"ttree-probe\"\nrun = \"{probe_str} {{args}}\"\n"),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&rules, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let (mut engine, _terms) = start(&tmux, "tile", area, false).await;
    engine.relayout(area);
    let leaf = first_leaf(&engine);
    let window = engine.tree.leaf(leaf).unwrap().window.clone();
    // Started by tmux in that directory, as if typed there. `exec`, because
    // tmux runs it with `sh -c` and a dash that does not exec its last
    // command would be the foreground program the snapshot reads.
    tmux.run(&[
        "respawn-pane",
        "-k",
        "-c",
        &dir_str,
        "-t",
        &window,
        &format!("exec {probe_str} {probe_args}"),
    ])
    .await;
    // Saving a snapshot reads what is running now; keep saving until the probe
    // has started.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        engine.drain_notifications();
        engine.refresh_windows().await;
        engine.apply(Action::SaveSnapshot("restorerule".into())).await.unwrap();
        let l = engine.tree.leaf(leaf).unwrap();
        if l.argv.as_ref().is_some_and(|a| a.first() == Some(&probe_str)) {
            break;
        }
        assert!(Instant::now() < deadline, "the probe was never seen running: {:?}", l.argv);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let l = engine.tree.leaf(leaf).unwrap().clone();
    assert_eq!(l.cwd.as_deref(), Some(dir_str.as_str()));
    let wanted: Vec<String> = std::iter::once(probe_str.clone())
        .chain(PROBE_ARGS.iter().map(|a| a.to_string()))
        .collect();
    assert_eq!(l.argv.as_deref(), Some(&wanted[..]));
    let key = l.key.clone();
    assert_eq!(key.len(), 16);

    // tmux dies; restoring the snapshot brings the pane back through the rule.
    kill_tmux_under(&tmux, &mut engine).await;
    engine.shutdown();
    drop(engine);

    let (mut again, _terms) = start(&tmux, "tile", area, true).await;
    wait_for_idle_starter(&tmux, &again).await;
    again.apply(Action::RestoreSnapshot("restorerule".into())).await.unwrap();
    let restored = again
        .tree
        .leaves()
        .into_iter()
        .find(|id| again.tree.leaf(*id).is_some_and(|l| l.key == key))
        .expect("the snapshot's pane is in the workspace");
    let window = again.tree.leaf(restored).unwrap().window.clone();
    assert!(!window.is_empty(), "the pane was not respawned");
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut command, mut path, mut pid) = (String::new(), String::new(), String::new());
    while Instant::now() < deadline {
        let out = tmux
            .run(&[
                "display-message",
                "-p",
                "-t",
                &window,
                // `|`, not a tab: tmux before 3.7 prints a tab as `_`.
                "#{pane_current_command}|#{pane_current_path}|#{pane_pid}",
            ])
            .await;
        let mut parts = out.trim().split('|');
        command = parts.next().unwrap_or_default().to_string();
        path = parts.next().unwrap_or_default().to_string();
        pid = parts.next().unwrap_or_default().to_string();
        if command == "ttree-probe" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(command, "ttree-probe", "the rule did not bring the program back");
    assert_eq!(path, dir_str, "the pane did not come back in its directory");
    // The same id, handed to the pane.
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
    let wanted = format!("TTREE_TILE_PANE={key}");
    assert!(
        environ.split(|b| *b == 0).any(|v| v == wanted.as_bytes()),
        "the pane was not given its id"
    );

    // Nothing else came back with it: the shell tmux had to create along with
    // the new session is gone.
    let windows = tmux.windows_of("tile").await;
    assert_eq!(windows.len(), again.tree.leaves().len(), "extra windows: {windows:?}");

    let _ = std::fs::remove_file(&rules);
    drop(again);
    drop(tmux);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each row of what a pane draws: its history view when one is open.
fn shown_rows(terms: &Terms, pane: &str) -> Vec<String> {
    terms
        .get(pane)
        .and_then(|t| {
            t.lock().ok().map(|t| {
                let cols = t.shown().size().1;
                t.shown().rows(0, cols).collect()
            })
        })
        .unwrap_or_default()
}

fn live_rows(terms: &Terms, pane: &str) -> Vec<String> {
    terms
        .get(pane)
        .and_then(|t| {
            t.lock().ok().map(|t| {
                let cols = t.parser.screen().size().1;
                t.parser.screen().rows(0, cols).collect()
            })
        })
        .unwrap_or_default()
}

/// The number in a `LINE-<n>` row.
fn line_number(row: &str) -> Option<u32> {
    row.trim().strip_prefix("LINE-")?.parse().ok()
}

#[tokio::test]
async fn the_wheel_reads_a_panes_tmux_history_and_comes_back_to_the_live_screen() {
    let tmux = TestTmux::new("history");
    let area = Rect::new(0, 0, 80, 24);
    let (mut engine, terms) = start(&tmux, "tile", area, false).await;
    let _ = engine.relayout(area);
    let leaf = first_leaf(&engine);
    let (window, pane) = {
        let l = engine.tree.leaf(leaf).unwrap();
        (l.window.clone(), l.pane.clone())
    };
    // A few hundred lines of output, then a program that sits there, started
    // by tmux rather than typed at a shell that may still be starting.
    tmux.run(&[
        "respawn-pane",
        "-k",
        "-t",
        &window,
        "sh -c 'i=1; while [ $i -le 300 ]; do echo LINE-$i; i=$((i+1)); done; exec cat'",
    ])
    .await;
    assert!(
        eventually(&mut engine, Duration::from_secs(20), |_| {
            live_rows(&terms, &pane).iter().any(|r| r.trim() == "LINE-300")
        })
        .await,
        "the output never arrived: {:?}",
        live_rows(&terms, &pane)
    );
    let live = live_rows(&terms, &pane);
    let top = line_number(&live[0]).expect("the screen starts with a line of output");
    assert!(top > 200, "not enough output to scroll through: {live:?}");

    // Up one step: the three lines above the screen come into view at the top.
    engine.apply(Action::ScrollHistory { node: leaf, lines: 3 }).await.unwrap();
    assert!(
        eventually(&mut engine, Duration::from_secs(10), |_| terms.history_offset(&pane)
            == Some(3))
        .await,
        "the history view never opened"
    );
    let shown = shown_rows(&terms, &pane);
    assert_eq!(line_number(&shown[0]), Some(top - 3), "{shown:?}");
    assert_eq!(shown.len(), live.len(), "exactly the rows the pane shows");

    // Output keeps arriving into the live screen underneath, and the view
    // stays where it is.
    tmux.run(&["send-keys", "-t", &pane, "-l", "TYPED-WHILE-BACK"]).await;
    assert!(
        eventually(&mut engine, Duration::from_secs(10), |_| {
            live_rows(&terms, &pane).iter().any(|r| r.contains("TYPED-WHILE-BACK"))
        })
        .await,
        "live output stopped while the history view was open"
    );
    assert_eq!(shown_rows(&terms, &pane), shown, "live output disturbed the view");

    // Far past the oldest line is the oldest line, not a nearly empty screen.
    engine.apply(Action::ScrollHistory { node: leaf, lines: 100_000 }).await.unwrap();
    assert!(
        eventually(&mut engine, Duration::from_secs(10), |_| {
            shown_rows(&terms, &pane).first().map(|r| r.trim().to_string()).as_deref()
                == Some("LINE-1")
        })
        .await,
        "the top of history was not shown: {:?}",
        shown_rows(&terms, &pane)
    );
    assert_eq!(line_number(&shown_rows(&terms, &pane)[1]), Some(2));

    // All the way back down is the live screen again, as it is by now.
    engine.apply(Action::ScrollHistory { node: leaf, lines: -100_000 }).await.unwrap();
    assert_eq!(terms.history_offset(&pane), None);
    let back = shown_rows(&terms, &pane);
    assert!(back.iter().any(|r| r.trim() == "LINE-300"), "{back:?}");
    assert!(back.iter().any(|r| r.contains("TYPED-WHILE-BACK")), "{back:?}");

    // A key sent to the pane leaves its history too.
    engine.apply(Action::ScrollHistory { node: leaf, lines: 3 }).await.unwrap();
    assert!(
        eventually(&mut engine, Duration::from_secs(10), |_| terms.history_offset(&pane)
            == Some(3))
        .await
    );
    engine.apply(Action::InputTo { node: leaf, bytes: b"x".to_vec() }).await.unwrap();
    assert_eq!(terms.history_offset(&pane), None, "typing is about the live screen");

    engine.shutdown();
}

// ---------------------------------------------------------------------------
// Workspaces
// ---------------------------------------------------------------------------

/// One session option's own value, empty when it is inherited.
async fn option_of(tmux: &TestTmux, session: &str, name: &str) -> String {
    tmux.run(&["show-options", "-t", session, "-v", name]).await.trim().to_string()
}

fn windows_in_tree(engine: &Engine) -> Vec<String> {
    engine.tree.leaves().iter().map(|id| engine.tree.leaf(*id).unwrap().window.clone()).collect()
}

fn panes_in_tree(engine: &Engine) -> Vec<String> {
    engine.tree.leaves().iter().map(|id| engine.tree.leaf(*id).unwrap().pane.clone()).collect()
}

#[tokio::test]
async fn setting_up_a_session_marks_it_as_a_workspace_and_leaving_keeps_the_mark() {
    let tmux = TestTmux::new("marker");
    tmux.run(&["new-session", "-d", "-s", "plain"]).await;
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, _terms) = start(&tmux, "zulu", area, false).await;
    assert_eq!(option_of(&tmux, "zulu", ttree_tile::workspaces::MARKER).await, "1");

    engine.switch_to("alpha").await.expect("switching to a new workspace");
    let names = |list: Vec<ttree_tile::workspaces::Workspace>| {
        list.into_iter().map(|w| w.name).collect::<Vec<_>>()
    };
    // The session nobody tiled is not one, and the list is in name order.
    let listed = names(ttree_tile::workspaces::list(&tmux.socket).await);
    assert_eq!(listed, vec!["alpha", "zulu"]);

    // Leaving is not forgetting: it is still a workspace to come back to.
    engine.shutdown();
    let listed = names(ttree_tile::workspaces::list(&tmux.socket).await);
    assert_eq!(listed, vec!["alpha", "zulu"]);
}

#[tokio::test]
async fn switching_workspaces_brings_each_layout_back_and_streams_only_the_one_shown() {
    let tmux = TestTmux::new("switch");
    // Two sessions with window sizing of their own, which ttree-tile has to
    // hand back whenever it moves off one.
    tmux.run(&["new-session", "-d", "-s", "alpha", "-x", "100", "-y", "30"]).await;
    tmux.run(&["set-option", "-t", "alpha", "window-size", "largest"]).await;
    tmux.run(&[
        "new-session",
        "-d",
        "-s",
        "beta",
        "-x",
        "100",
        "-y",
        "30",
        "sh -c 'echo BETA-SEED; exec cat'",
    ])
    .await;
    tmux.run(&["set-option", "-t", "beta", "window-size", "smallest"]).await;
    wait_capture(&tmux, "beta:", "BETA-SEED").await;

    let area = Rect::new(0, 0, 120, 40);
    let (mut engine, terms) = start(&tmux, "alpha", area, false).await;
    engine
        .apply(Action::Split { layout: Layout::SplitH, command: Some("cat".into()) })
        .await
        .unwrap();
    let root = engine.tree.root;
    engine.apply(Action::SetSplit { container: root, index: 0, share: 0.3 }).await.unwrap();
    engine.relayout(area);
    let alpha_shape = describe(&engine);
    let alpha_windows = windows_in_tree(&engine);
    let alpha_panes = panes_in_tree(&engine);
    assert_eq!(option_of(&tmux, "alpha", "window-size").await, "manual");

    engine.switch_to("beta").await.expect("switching to beta");
    engine.relayout(area);
    assert_eq!(engine.session.name, "beta");
    assert_eq!(engine.current_session.lock().unwrap().name, "beta", "a crash now restores beta");
    // alpha is its own again, and beta is the one being tiled.
    assert_eq!(option_of(&tmux, "alpha", "window-size").await, "largest");
    assert_eq!(option_of(&tmux, "alpha", "detach-on-destroy").await, "");
    assert_eq!(option_of(&tmux, "beta", "window-size").await, "manual");
    assert_eq!(engine.tree.leaves().len(), 1, "beta's one window: {}", describe(&engine));
    for pane in &alpha_panes {
        assert!(terms.get(pane).is_none(), "alpha's {pane} kept a screen");
    }
    let beta_leaf = first_leaf(&engine);
    let beta_pane = engine.tree.leaf(beta_leaf).unwrap().pane.clone();
    assert!(
        eventually(&mut engine, Duration::from_secs(5), |_| {
            screen_of(&terms, &beta_pane).contains("BETA-SEED")
        })
        .await,
        "beta's pane was not seeded: {:?}",
        screen_of(&terms, &beta_pane)
    );

    // alpha's panes keep running where nobody is looking, and none of what
    // they print arrives here; beta's output does.
    tmux.run(&["send-keys", "-t", &alpha_panes[1], "ALPHA-HIDDEN", "Enter"]).await;
    wait_capture(&tmux, &alpha_panes[1], "ALPHA-HIDDEN").await;
    engine.send_input(beta_leaf, b"BETA-LIVE\n");
    assert!(
        eventually(&mut engine, Duration::from_secs(5), |_| {
            screen_of(&terms, &beta_pane).contains("BETA-LIVE")
        })
        .await,
        "beta is not live: {:?}",
        screen_of(&terms, &beta_pane)
    );
    assert!(terms.get(&alpha_panes[1]).is_none(), "a hidden workspace's pane got a screen");

    // beta gets an arrangement of its own.
    engine
        .apply(Action::Split { layout: Layout::SplitV, command: Some("cat".into()) })
        .await
        .unwrap();
    engine.relayout(area);
    let beta_shape = describe(&engine);

    engine.switch_to("alpha").await.expect("switching back to alpha");
    engine.relayout(area);
    assert_eq!(describe(&engine), alpha_shape, "alpha's layout should come back");
    assert_eq!(windows_in_tree(&engine), alpha_windows, "the same windows, not new ones");
    assert_eq!(option_of(&tmux, "beta", "window-size").await, "smallest");
    assert_eq!(option_of(&tmux, "alpha", "window-size").await, "manual");
    let alpha_leaf = engine.tree.leaves()[1];
    assert!(
        eventually(&mut engine, Duration::from_secs(5), |_| {
            screen_of(&terms, &alpha_panes[1]).contains("ALPHA-HIDDEN")
        })
        .await,
        "what alpha printed while hidden should show: {:?}",
        screen_of(&terms, &alpha_panes[1])
    );
    engine.send_input(alpha_leaf, b"ALPHA-AGAIN\n");
    assert!(
        eventually(&mut engine, Duration::from_secs(5), |_| {
            screen_of(&terms, &alpha_panes[1]).contains("ALPHA-AGAIN")
        })
        .await,
        "alpha is not live again: {:?}",
        screen_of(&terms, &alpha_panes[1])
    );

    engine.switch_to("beta").await.expect("and to beta once more");
    assert_eq!(describe(&engine), beta_shape, "beta's layout should come back too");
    engine.shutdown();
    assert_eq!(option_of(&tmux, "beta", "window-size").await, "smallest");
    assert_eq!(option_of(&tmux, "alpha", "window-size").await, "largest");
}

#[tokio::test]
async fn a_switch_that_cannot_attach_leaves_the_old_workspace_working() {
    let tmux = TestTmux::new("failswitch");
    tmux.run(&["new-session", "-d", "-s", "alpha", "-x", "100", "-y", "30", "cat"]).await;
    tmux.run(&["set-option", "-t", "alpha", "window-size", "largest"]).await;
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, terms) = start(&tmux, "alpha", area, false).await;
    engine.relayout(area);
    let windows = windows_in_tree(&engine);

    // A session that is killed the moment a client attaches to it: the
    // attach itself succeeds, and the connection is gone straight after.
    tmux.run(&["new-session", "-d", "-s", "doomed", "cat"]).await;
    tmux.run(&["set-hook", "-t", "doomed", "client-attached", "kill-session -t doomed"]).await;
    let err = engine.switch_to("doomed").await.expect_err("the switch cannot work");
    assert!(err.to_string().contains("doomed"), "{err}");

    assert_eq!(engine.session.name, "alpha");
    assert_eq!(engine.current_session.lock().unwrap().name, "alpha");
    assert_eq!(engine.status, Status::Live);
    assert_eq!(windows_in_tree(&engine), windows);
    assert_eq!(option_of(&tmux, "alpha", "window-size").await, "manual");
    // Sizes were handed back while switching, so they are pushed again.
    assert!(engine.relayout(area) > 0, "the panes' sizes should be pushed again");

    let leaf = first_leaf(&engine);
    let pane = engine.tree.leaf(leaf).unwrap().pane.clone();
    engine.send_input(leaf, b"STILL-HERE\n");
    let live = eventually(&mut engine, Duration::from_secs(5), |e| {
        e.ended.is_none() && screen_of(&terms, &pane).contains("STILL-HERE")
    })
    .await;
    assert!(live, "alpha stopped working: {:?}", screen_of(&terms, &pane));
    tokio::time::sleep(Duration::from_millis(300)).await;
    eventually(&mut engine, Duration::from_millis(300), |_| false).await;
    assert_eq!(engine.status, Status::Live, "the dead connection was taken for alpha's");

    // And a switch that can work still does.
    engine.switch_to("beta").await.expect("switching after a failure");
    assert_eq!(engine.session.name, "beta");
    engine.shutdown();
    assert_eq!(option_of(&tmux, "alpha", "window-size").await, "largest");
}

#[tokio::test]
async fn sending_a_pane_to_another_workspace_moves_its_window_with_its_process() {
    let tmux = TestTmux::new("send");
    let area = Rect::new(0, 0, 100, 30);
    let (mut engine, terms) = start(&tmux, "alpha", area, false).await;
    engine
        .apply(Action::Split { layout: Layout::SplitH, command: Some("cat".into()) })
        .await
        .unwrap();
    engine.relayout(area);
    // A second workspace, made the way `W` then `n` makes one.
    engine.switch_to("beta").await.expect("making beta");
    engine.switch_to("alpha").await.expect("back to alpha");
    engine.relayout(area);
    let leaves = engine.tree.leaves();
    assert_eq!(leaves.len(), 2, "{}", describe(&engine));
    let moving = leaves[1];
    let (window, pane) = {
        let l = engine.tree.leaf(moving).unwrap();
        (l.window.clone(), l.pane.clone())
    };
    let pid = tmux.run(&["display-message", "-p", "-t", &pane, "#{pane_pid}"]).await;

    // To the workspace it is already in: nothing changes.
    engine.apply(Action::SendToWorkspace { node: moving, target: "alpha".into() }).await.unwrap();
    assert_eq!(engine.tree.leaves().len(), 2);
    let note = engine.current_message().unwrap_or_default().to_string();
    assert!(note.contains("already"), "{note}");

    // By number: alpha is 1 and beta is 2, in name order.
    engine.apply(Action::SendToWorkspace { node: moving, target: "2".into() }).await.unwrap();
    assert!(engine.tree.leaf(moving).is_none(), "the pane should have left this layout");
    assert_eq!(engine.tree.leaves().len(), 1);
    assert!(terms.get(&pane).is_none(), "its screen goes with it");
    let in_beta = tmux.run(&["list-windows", "-t", "beta", "-F", "#{window_id}"]).await;
    assert!(in_beta.lines().any(|l| l == window), "{window} is not in beta: {in_beta}");
    let moved = tmux.run(&["display-message", "-p", "-t", &window, "#{pane_id} #{pane_pid}"]).await;
    assert_eq!(moved.trim(), format!("{pane} {}", pid.trim()), "the same pane and process");

    // What tmux says about the move afterwards closes nothing else.
    tokio::time::sleep(Duration::from_millis(300)).await;
    eventually(&mut engine, Duration::from_millis(300), |_| false).await;
    assert_eq!(engine.tree.leaves().len(), 1);
    assert_eq!(tmux.windows_of("alpha").await.len(), 1);

    // Every pane at once would leave this workspace with nothing in it.
    let root = engine.tree.root;
    engine.apply(Action::SendToWorkspace { node: root, target: "beta".into() }).await.unwrap();
    assert_eq!(engine.tree.leaves().len(), 1);
    assert_eq!(tmux.windows_of("alpha").await.len(), 1, "the last window was moved anyway");

    // In beta it is adopted as a new window the next time beta is shown.
    engine.switch_to("beta").await.expect("showing beta");
    engine.relayout(area);
    let leaf = engine.tree.leaf_by_window(&window).expect("beta adopted the moved window");
    engine.send_input(leaf, b"MOVED-LIVE\n");
    let live = eventually(&mut engine, Duration::from_secs(5), |_| {
        screen_of(&terms, &pane).contains("MOVED-LIVE")
    })
    .await;
    assert!(live, "the moved pane is not live: {:?}", screen_of(&terms, &pane));
}
