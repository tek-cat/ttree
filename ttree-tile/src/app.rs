//! The application: terminal setup, the event loop, and the input handling
//! both roles share.

use anyhow::{Context, Result};
use crossterm::{
    cursor::Hide,
    event::{
        self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
        KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    terminal::{
        disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, Clear, ClearType,
        EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use ratatui::{backend::CrosstermBackend, layout::Rect, Terminal};
use slotmap::SecondaryMap;
use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::Signal;
use tokio::sync::mpsc;

use crate::engine::{Action, Engine, Status};
use crate::fx::Animations;
use crate::guard;
use crate::hit::{Drag, Hit};
use crate::keymap::{Command, Mode};
use crate::render::{Areas, Prompt, RenderCtx, SidebarCtx};
use crate::sidebar::{self, RowKind, View};
use crate::terms::{Terms, Wake};
use crate::tree::{content_rect, Layout, NodeId, Tree};
use ttree_core::control_mode::OutputSink;
use ttree_core::input::{encode_key, encode_mouse, encode_paste, should_forward_mouse, Prefix};
use ttree_core::theme::Theme;
use ttree_core::tmux_socket::{self, TmuxSocket};

/// The tiling mode's options. Parsed by the `ttree` binary, either at the top
/// level (tiling is what a bare `ttree` does) or under `ttree tile`, so this
/// crate never touches the command line itself.
#[derive(clap::Args, Debug)]
pub struct Options {
    /// The tmux session holding the tiled windows. Created if it does not exist.
    #[arg(long, default_value = "ttree-tile")]
    session: String,

    /// tmux socket name, like `tmux -L`. Defaults to the server your other
    /// sessions are already on (the one ttree is running inside, if any),
    /// which is what makes importing them possible.
    #[arg(short = 'L', long = "socket-name")]
    socket_name: Option<String>,

    /// tmux socket path, like `tmux -S`.
    #[arg(short = 'S', long = "socket-path")]
    socket_path: Option<PathBuf>,

    /// Ignore the saved layout and start from a single pane.
    #[arg(long)]
    fresh: bool,

    /// Do not animate transitions.
    #[arg(long)]
    no_animations: bool,

    /// Pull these tmux windows (ids like `@4`, or names) into the workspace on
    /// startup, preserving what is running in them.
    #[arg(long = "import", value_name = "WINDOW")]
    imports: Vec<String>,

    /// Turn every window that holds several tmux panes into tiles, one per
    /// pane, keeping tmux's split layout. With `--session <existing>` this
    /// converts a session laid out with plain tmux into a tiled workspace;
    /// processes are untouched, only which window each pane lives in changes.
    #[arg(long)]
    unpack: bool,
}

/// Run the tiling mode, as either the authority or a follower.
///
/// Returns how the process should exit: success after quitting, or 128 plus
/// the signal's number when SIGTERM, SIGHUP or SIGINT ended it.
pub async fn run(opts: Options) -> Result<ExitCode> {
    // Registered before anything else, so a signal that arrives during
    // startup waits for the loop instead of killing the process half set up.
    let mut signals = Signals::new();
    let socket = TmuxSocket::from_flags(opts.socket_name.clone(), opts.socket_path.clone())
        .resolve_ambient(std::env::var("TMUX").ok().as_deref());

    if which_tmux().is_none() {
        anyhow::bail!("tmux is not on PATH; ttree needs it as the terminal engine");
    }

    let mut sock_path = crate::ipc::socket_path(&opts.session, &socket.slug())
        .context("resolving ttree's config directory for the coordination socket")?;

    let signal = match crate::ipc::claim_or_connect(&sock_path).await? {
        crate::ipc::Role::Server(listener) => {
            let result = run_server(&opts, socket, listener, &mut sock_path, &mut signals).await;
            // The socket file is ours: leave nothing for the next run to
            // reclaim. After a switch it is the last workspace's, since the
            // first one's may belong to another instance by now.
            let _ = std::fs::remove_file(&sock_path);
            result?
        }
        crate::ipc::Role::Client(stream) => run_client(&opts, socket, stream, &mut signals).await?,
    };
    Ok(signal.map(ExitCode::from).unwrap_or(ExitCode::SUCCESS))
}

/// The signals that end ttree-tile the way `q` does.
///
/// Without them, closing the terminal window (SIGHUP) or a plain `kill` ended
/// the process on the spot: the session stayed in `window-size manual`, the
/// layout went unsaved, followers hung, and the shell was left in raw mode.
/// ttree restores its own pins on the same three signals.
struct Signals {
    streams: Option<(Signal, Signal, Signal)>,
}

impl Signals {
    fn new() -> Self {
        use tokio::signal::unix::{signal, SignalKind};
        let streams = match (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(term), Ok(hup), Ok(int)) => Some((term, hup, int)),
            _ => None,
        };
        Signals { streams }
    }

    /// The next signal, as the exit code a shell reports for a process it
    /// killed: 128 plus the signal's number.
    async fn next(&mut self) -> u8 {
        let Some((term, hup, int)) = &mut self.streams else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => 143,
            _ = hup.recv() => 129,
            _ = int.recv() => 130,
        }
    }
}

fn which_tmux() -> Option<PathBuf> {
    std::env::var_os("PATH")
        .and_then(|path| std::env::split_paths(&path).map(|p| p.join("tmux")).find(|p| p.is_file()))
}

// ---------------------------------------------------------------------------
// Terminal lifecycle
// ---------------------------------------------------------------------------

/// Owns the terminal's raw and alternate-screen state, so every exit path puts
/// it back.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enter_terminal()?;
        Ok(TerminalGuard)
    }
}

/// Put the terminal in the state ttree-tile draws in. Apart from the guard so
/// the terminal can be taken back after `tmux attach-session` had it.
fn enter_terminal() -> Result<()> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    // Nothing here uses focus reporting, but an outer tmux, mosh or the
    // terminal itself can leave mode 1004 on. Over a slow link crossterm
    // can then split `\e[I` / `\e[O` into Escape, `[` and `I` keypresses,
    // which in interactive mode reach the pane. ttree turns it off too.
    let _ = execute!(io::stdout(), DisableFocusChange);
    // Blank the alternate screen before the first frame. ratatui diffs
    // against a buffer it assumes is empty and writes only the cells it
    // paints, and mosh and GNU screen do not clear the alternate screen on
    // entry, so whatever was there (a login greeting) showed through.
    // ttree clears it for the same reason. A plain erase rather than
    // `Terminal::clear`, which first asks the terminal where its cursor is
    // and fails on one that does not answer.
    execute!(io::stdout(), Clear(ClearType::All))?;
    // Ask the terminal to report modified keys unambiguously, as ttree
    // does. Without it Shift+Enter arrives as a plain `\r`, and Claude Code
    // in a pane submits instead of starting a new line. A terminal that
    // does not know the request ignores it.
    let _ = execute!(
        io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    // Paste events (OSC 5522), so an image on the terminal's clipboard can
    // be pasted into a pane over SSH: see `paste.rs`. Ignored by a terminal
    // that does not know the mode, which keeps sending bracketed pastes.
    let _ = write_terminal(crate::paste::ENABLE);
    Ok(())
}

/// Write straight to the terminal, outside any frame.
fn write_terminal(bytes: &str) -> io::Result<()> {
    use std::io::Write;
    let mut out = io::stdout().lock();
    out.write_all(bytes.as_bytes())?;
    out.flush()
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    // First, so a shell (or tmux, when attaching) gets plain bracketed
    // pastes back.
    let _ = write_terminal(crate::paste::DISABLE);
    if crate::graphics::supported() {
        let _ = write_terminal(&crate::graphics::delete_every_image());
    }
    // A panic can land inside a frame.
    let _ = execute!(io::stdout(), EndSynchronizedUpdate);
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        PopKeyboardEnhancementFlags,
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste,
        DisableFocusChange
    );
}

/// Restore the terminal, and whatever tmux options we changed, before the
/// default panic handler prints: a crash must not leave an unusable shell or a
/// session stuck in `window-size manual`.
fn install_panic_hook(cleanup: Arc<dyn Fn() + Send + Sync>) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        cleanup();
        default_hook(info);
    }));
}

/// Read terminal events on a dedicated thread.
///
/// The loop has to wait on tmux output and socket traffic at the same time,
/// so input arrives as messages like everything else. The thread blocks in
/// `event::read`, so an idle workspace wakes nothing at all; when the terminal
/// is handed to `tmux attach-session`, [`InputGate::pause`] gets it out of that
/// read and parks it, so it cannot take keystrokes meant for tmux.
fn spawn_input_thread(wake: Arc<Wake>, gate: Arc<InputGate>) -> mpsc::UnboundedReceiver<Event> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("ttree-tile-input".into())
        .spawn(move || {
            // Turns the keys crossterm makes of an OSC 5522 reply back into
            // the packet (see `paste.rs`).
            let mut packets = crate::paste::Assembler::default();
            loop {
                gate.hold();
                // While keys that may be a packet are held, wait only so long
                // for the rest: an Escape or Alt+] typed by hand goes on after.
                if packets.patience().is_some_and(|wait| !event::poll(wait).unwrap_or(false)) {
                    let held = packets.flush();
                    if held.into_iter().any(|ev| tx.send(ev).is_err()) {
                        break;
                    }
                    wake.notify();
                    continue;
                }
                match event::read() {
                    Ok(ev) => {
                        let out = packets.feed(ev);
                        if out.is_empty() {
                            continue;
                        }
                        if out.into_iter().any(|ev| tx.send(ev).is_err()) {
                            break;
                        }
                        wake.notify();
                    }
                    Err(_) => break,
                }
            }
        })
        .expect("spawning the input thread");
    rx
}

/// Lets the loop stop the input thread reading the terminal, so a program the
/// terminal is handed to is its only reader.
#[derive(Default)]
struct InputGate {
    /// The loop wants the terminal left alone.
    paused: Mutex<bool>,
    /// Wakes a parked reader when the terminal comes back.
    resumed: Condvar,
    /// The reader has seen the pause and is not reading.
    parked: AtomicBool,
}

impl InputGate {
    /// Ask the reader to stop, and wait until it has.
    ///
    /// A reader mid-poll finishes that wait, and if a key was there reads it
    /// first; that key was typed at ttree-tile, so it is ttree-tile's. `false`
    /// if it never parked, which only happens when the thread is gone and so
    /// is not reading either.
    fn pause(&self, timeout: Duration) -> bool {
        *self.paused.lock().unwrap_or_else(|e| e.into_inner()) = true;
        wake_reader();
        let deadline = Instant::now() + timeout;
        while !self.parked.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }

    fn resume(&self) {
        *self.paused.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.resumed.notify_all();
    }

    #[cfg(test)]
    fn is_paused(&self) -> bool {
        *self.paused.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The reader's side: whether to leave the terminal alone for now.
    ///
    /// Clears `parked` before looking, so a `true` the loop sees can only be
    /// one stored after this reader saw the pause, never a stale one from
    /// before it went back to reading.
    fn hold(&self) -> bool {
        self.parked.store(false, Ordering::SeqCst);
        let mut paused = self.paused.lock().unwrap_or_else(|e| e.into_inner());
        if !*paused {
            return false;
        }
        // Parked on the condition variable, not a sleep loop: nothing wakes
        // for as long as tmux has the terminal.
        self.parked.store(true, Ordering::SeqCst);
        while *paused {
            paused = self.resumed.wait(paused).unwrap_or_else(|e| e.into_inner());
        }
        self.parked.store(false, Ordering::SeqCst);
        true
    }
}

/// Get the input thread out of a blocked `event::read`.
///
/// crossterm's Unix event source waits for SIGWINCH on the same poll as the
/// terminal, so raising it on this process returns that read with a resize,
/// which costs one relayout. A signal is the only way in: the read offers no
/// way to be called off.
fn wake_reader() {
    #[cfg(unix)]
    {
        extern "C" {
            fn raise(sig: i32) -> i32;
        }
        // The same number on Linux, macOS and the BSDs.
        const SIGWINCH: i32 = 28;
        // Delivers the signal to this process only. crossterm handles it, and
        // where no handler is installed (a test) its default action is to be
        // ignored.
        unsafe {
            raise(SIGWINCH);
        }
    }
}

/// How to show another session from this terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachPlan {
    /// Inside tmux on this workspace's server: move the client ttree-tile is
    /// shown in, as ttree does, and leave the terminal alone.
    SwitchClient,
    /// Anywhere else: hand this terminal to a real `tmux attach-session` and
    /// take it back when that detaches.
    Attach,
}

/// `own_pane` is only set when ttree-tile runs in a pane on its own server,
/// which is exactly when its client can simply be switched.
fn attach_plan(own_pane: Option<&str>) -> AttachPlan {
    match own_pane {
        Some(_) => AttachPlan::SwitchClient,
        None => AttachPlan::Attach,
    }
}

fn attach_args(plan: AttachPlan, target: &str) -> [&str; 3] {
    match plan {
        AttachPlan::SwitchClient => ["switch-client", "-t", target],
        AttachPlan::Attach => ["attach-session", "-t", target],
    }
}

/// Hand the terminal to `run` and take it back afterwards.
///
/// The steps come in as arguments so their order is tested without a terminal:
/// input stops before anything else can read the keys, the terminal is plain
/// before tmux draws on it, and it is reclaimed, with input resumed, whatever
/// `run` returned. ttree restores its terminal on every path the same way.
async fn hand_over<T, Fut>(
    gate: &InputGate,
    release: impl FnOnce(),
    run: impl FnOnce() -> Fut,
    reclaim: impl FnOnce(),
) -> T
where
    Fut: std::future::Future<Output = T>,
{
    gate.pause(Duration::from_secs(1));
    release();
    let out = run().await;
    reclaim();
    gate.resume();
    out
}

/// Show another session from this terminal, then carry on here. `Err` is a
/// note for the bar.
async fn show_session(
    socket: &TmuxSocket,
    target: &str,
    own_pane: Option<&str>,
    gate: &InputGate,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) -> std::result::Result<(), String> {
    let plan = attach_plan(own_pane);
    let args = attach_args(plan, target);
    match plan {
        AttachPlan::SwitchClient => {
            tmux_socket::run(socket, &args).await.map(|_| ()).map_err(|e| e.to_string())
        }
        AttachPlan::Attach => {
            let status = hand_over(
                gate,
                restore_terminal,
                || {
                    let mut cmd = socket.command();
                    // The socket already names the server; without these tmux
                    // would refuse to nest inside whatever tmux this runs in.
                    cmd.env_remove("TMUX").env_remove("TMUX_PANE").args(args);
                    async move { cmd.status().await }
                },
                || {
                    // This erases the screen too.
                    let _ = enter_terminal();
                    // Every cell is tmux's now, not what ratatui last drew, so
                    // both of its buffers start blank and the next frame is
                    // drawn whole. Not `Terminal::clear`: it asks the terminal
                    // where its cursor is first, and on a terminal that never
                    // answers it gave up two seconds later without resetting
                    // anything, leaving tmux's screen under a partial frame.
                    terminal.current_buffer_mut().reset();
                    terminal.swap_buffers();
                },
            )
            .await;
            match status {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => Err(format!("tmux attach-session {target} ended with {s}")),
                Err(e) => Err(format!("could not run tmux attach-session: {e}")),
            }
        }
    }
}

/// After another program had the terminal: its size may have changed, every
/// cell has to be drawn again, and the sessions view is out of date.
fn after_handover(
    terminal: &Terminal<CrosstermBackend<io::Stdout>>,
    ui: &mut UiState,
    term_area: &mut Rect,
) {
    if let Ok(size) = terminal.size() {
        *term_area = Rect::new(0, 0, size.width, size.height);
    }
    ui.dirty = true;
    ui.server_stale = true;
    ui.last_draw = Instant::now() - FRAME;
}

// ---------------------------------------------------------------------------
// The two roles: one owns tmux, the other follows over the socket
// ---------------------------------------------------------------------------

/// What the shared input handling needs, whichever role this process has.
///
/// Written once for both on purpose: a follower that behaved subtly differently
/// from the authority would be worse than having no followers at all.
trait Workspace {
    fn tree(&self) -> &Tree;
    fn terms(&self) -> &Arc<Terms>;
    /// Ask for a change. The authority applies it; a follower forwards it.
    fn request(&mut self, action: Action);
    fn session(&self) -> &str;
    fn status(&self) -> Status;
    fn message(&self) -> Option<String>;
    /// Put a short line in this instance's bar.
    fn note(&mut self, text: String);
    /// When the note in the bar ages out, if one is showing.
    fn message_expires(&self) -> Option<Instant> {
        None
    }
    /// Scroll a pane through its tmux history, positive going back.
    fn scroll_history(&mut self, node: NodeId, lines: i32);
}

struct ServerWs {
    engine: Engine,
    pending: Vec<Action>,
}

impl Workspace for ServerWs {
    fn tree(&self) -> &Tree {
        &self.engine.tree
    }
    fn terms(&self) -> &Arc<Terms> {
        &self.engine.terms
    }
    fn request(&mut self, action: Action) {
        self.pending.push(action);
    }
    fn session(&self) -> &str {
        &self.engine.session.name
    }
    fn status(&self) -> Status {
        self.engine.status.clone()
    }
    fn message(&self) -> Option<String> {
        self.engine.current_message().map(str::to_string)
    }
    fn message_expires(&self) -> Option<Instant> {
        self.engine.message_expires()
    }
    fn note(&mut self, text: String) {
        self.engine.note(text);
    }
    fn scroll_history(&mut self, node: NodeId, lines: i32) {
        self.pending.push(Action::ScrollHistory { node, lines });
    }
}

struct ClientWs {
    tree: Tree,
    terms: Arc<Terms>,
    session: String,
    pending: Vec<Action>,
    note: Option<(String, Instant)>,
    /// The authority's sidebar from the first snapshot, waiting for the loop
    /// to adopt it.
    first_prefs: Option<sidebar::Prefs>,
    /// Whether a snapshot has arrived yet. Later ones carry the authority's
    /// sidebar too, and are ignored for it: this instance's is its own.
    got_prefs: bool,
}

impl Workspace for ClientWs {
    fn tree(&self) -> &Tree {
        &self.tree
    }
    fn terms(&self) -> &Arc<Terms> {
        &self.terms
    }
    fn request(&mut self, action: Action) {
        self.pending.push(action);
    }
    fn session(&self) -> &str {
        &self.session
    }
    fn status(&self) -> Status {
        Status::Live
    }
    fn message(&self) -> Option<String> {
        match &self.note {
            Some((text, at)) if at.elapsed() < Duration::from_secs(4) => Some(text.clone()),
            _ => None,
        }
    }
    fn message_expires(&self) -> Option<Instant> {
        let (_, at) = self.note.as_ref()?;
        let until = *at + Duration::from_secs(4);
        (until > Instant::now()).then_some(until)
    }
    fn note(&mut self, text: String) {
        self.note = Some((text, Instant::now()));
    }
    /// History stays with the authority. Reading it takes `capture-pane`,
    /// which only the one control connection may send, and the view is this
    /// instance's own, so the authority would have to keep a view per follower
    /// and ship each screen back. A follower stays on the live screen and says
    /// where the wheel does work.
    fn scroll_history(&mut self, _node: NodeId, _lines: i32) {
        self.note("scrolling history works in the instance holding this workspace".into());
    }
}

// ---------------------------------------------------------------------------
// UI state and input handling, shared by both roles
// ---------------------------------------------------------------------------

/// What an open prompt is for, decided when it opens.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PromptFor {
    Import,
    /// A tmux command to run on this server.
    Command,
    Rename(NodeId),
    Snapshot,
    /// A name for a new tmux session, from the sessions view.
    NewSession,
    /// A new name for the tmux session or window with this id.
    RenameTarget(String),
    /// A name for a workspace to make and switch to, from the workspaces view.
    NewWorkspace,
    /// Which workspace to send this node's panes to.
    Send(NodeId),
}

/// Where a switch goes, as the key that asked for it said it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SwitchTo {
    /// The nth workspace in name order, from a number key.
    Nth(usize),
    /// A workspace by name, created if it does not exist.
    Named(String),
}

struct UiState {
    mode: Mode,
    prompt_for: PromptFor,
    /// Where resize mode goes back to when it ends.
    resize_from: Mode,
    show_help: bool,
    drag: Option<Drag>,
    /// The pane a press inside it went to, which gets the drag and the release
    /// that follow wherever the pointer is by then.
    mouse_owner: Option<NodeId>,
    /// Text being selected, or just copied, in a pane: drawn highlighted until
    /// the next click or key. This instance's own; see [`crate::copy`].
    selection: Option<crate::copy::Selection>,
    prompt: Option<Prompt>,
    /// A yes/no question and what a yes does.
    confirm: Option<(String, Action)>,
    fx: Animations,
    prefix: Prefix,
    prefix_label: String,
    theme: Theme,
    /// Where the sidebar, the panes and the bar are on this terminal.
    areas: Areas,
    /// Rects for *this* terminal's size: what is drawn here and what the mouse
    /// hits here, which for a follower is not what tmux was told.
    rects: SecondaryMap<NodeId, Rect>,
    sidebar: sidebar::Prefs,
    /// The server's sessions and windows, for the sessions view.
    server: Vec<sidebar::Session>,
    /// Refetch the server tree before the next draw of the sessions view.
    server_stale: bool,
    server_fetched: Option<Instant>,
    /// The sessions view's cursor, kept by row id so a refresh cannot move it.
    browse: Option<String>,
    /// The snapshots view's list, read from disk when it is opened.
    snapshots: Vec<crate::persist::SnapshotInfo>,
    snapshot_dir: Option<std::path::PathBuf>,
    /// The sidebar's fuzzy filter. `Some("")` is a filter just opened, which
    /// hides nothing yet. Not persisted: a filter is where you are looking
    /// right now, as ttree's is.
    filter: Option<String>,
    /// Keys are going into the filter rather than to commands.
    filter_typing: bool,
    /// A session to attach in this terminal, by id, for the loop to do: it
    /// owns the terminal, which has to be handed over and taken back.
    attach: Option<String>,
    /// A workspace to switch to, for the loop to do: switching moves the
    /// coordination socket, which the loop owns.
    switch: Option<SwitchTo>,
    /// The workspaces view's list, read from tmux when that view opens and
    /// again when tmux says something changed.
    workspaces: Vec<crate::workspaces::Workspace>,
    sidebar_offset: usize,
    dragging_divider: bool,
    /// Where on the edge the drag started, relative to the divider, so the
    /// edge follows the pointer without jumping a column on the first move.
    divider_grab: i32,
    followers: usize,
    /// The tmux pane this process runs in, when it is on the same server.
    own_pane: Option<String>,
    quit: bool,
    /// Panes to snapshot from the last drawn frame before the next draw.
    ///
    /// A border drag deliberately does not resize the live PTYs on every
    /// frame, so the panes either side of the boundary are captured once and
    /// their frozen cells are what moves until the drag ends.
    freeze: Vec<NodeId>,
    /// A clicked tab or stack title: (group, child, when). Its effect waits for
    /// the layout that actually shows the child, because until then there is
    /// no rect to animate, and animating the old one would flash the wrong pane.
    switching: Option<(NodeId, NodeId, Instant)>,
    /// Something happened that the screen does not show yet.
    dirty: bool,
    last_writes: u64,
    /// The note the bar showed last, so its expiry redraws.
    shown_note: Option<String>,
    last_draw: Instant,
    /// The OSC 5522 paste in flight, from the terminal's offer to its data.
    paste: crate::paste::Session,
    /// Bytes for the terminal itself (a paste's read request), written by
    /// the loop between frames so they never land inside one.
    to_terminal: String,
}

/// How long the sessions view trusts its copy of the server tree while it is
/// on screen. Only that view polls; the workspace view stays event-driven.
const SERVER_REFRESH: Duration = Duration::from_secs(3);

impl UiState {
    fn new(theme: Theme, prefix: Prefix, animate: bool, sidebar: sidebar::Prefs) -> Self {
        // Where the sessions view's cursor was left, so a restart opens on it.
        let browse = sidebar.browse.clone();
        UiState {
            // Normal mode first, as ttree starts in its tree: nothing typed
            // reaches a pane until Enter says so.
            mode: Mode::Normal,
            prompt_for: PromptFor::Import,
            resize_from: Mode::Normal,
            show_help: false,
            drag: None,
            mouse_owner: None,
            selection: None,
            prompt: None,
            confirm: None,
            fx: if animate { Animations::new() } else { Animations::disabled() },
            prefix_label: format!("C-{}", prefix.ch),
            prefix,
            theme,
            areas: crate::render::areas(Rect::new(0, 0, 80, 24), &sidebar),
            rects: SecondaryMap::new(),
            sidebar,
            server: Vec::new(),
            server_stale: true,
            server_fetched: None,
            browse,
            snapshots: Vec::new(),
            snapshot_dir: crate::persist::snapshot_dir(),
            filter: None,
            filter_typing: false,
            attach: None,
            switch: None,
            workspaces: Vec::new(),
            sidebar_offset: 0,
            dragging_divider: false,
            divider_grab: 0,
            freeze: Vec::new(),
            switching: None,
            followers: 0,
            own_pane: None,
            quit: false,
            dirty: true,
            last_writes: 0,
            shown_note: None,
            last_draw: Instant::now() - FRAME,
            paste: crate::paste::Session::default(),
            to_terminal: String::new(),
        }
    }

    /// Recompute where things go for a terminal of this size.
    fn place(&mut self, terminal: Rect) {
        self.areas = crate::render::areas(terminal, &self.sidebar);
    }

    fn sessions_view(&self) -> bool {
        self.sidebar.visible && self.sidebar.view == View::Sessions && self.areas.sidebar.is_some()
    }

    fn snapshots_view(&self) -> bool {
        self.sidebar.visible && self.sidebar.view == View::Snapshots && self.areas.sidebar.is_some()
    }

    fn workspaces_view(&self) -> bool {
        self.sidebar.visible
            && self.sidebar.view == View::Workspaces
            && self.areas.sidebar.is_some()
    }

    /// Take a freshly read workspaces list, keeping the cursor on its row if
    /// that workspace is still listed and otherwise putting it on the one in
    /// use, which is where the view opens.
    fn set_workspaces(&mut self, list: Vec<crate::workspaces::Workspace>, current: &str) {
        self.workspaces = list;
        let rows = sidebar::workspace_list_rows(&self.workspaces, current);
        let kept = self.browse.as_deref().filter(|id| rows.iter().any(|r| r.id() == *id));
        self.browse = kept.map(str::to_string).or_else(|| {
            rows.iter()
                .find(|r| matches!(r.kind, RowKind::Workspace { current: true, .. }))
                .or(rows.first())
                .map(|r| r.id())
        });
    }

    /// Open the way another instance's sidebar looks.
    ///
    /// A follower has no layout file of its own to read the sidebar from, and
    /// starting on defaults made a second window onto the same workspace look
    /// like a different one. Taken once, when the follower joins.
    fn adopt_sidebar(&mut self, prefs: sidebar::Prefs) {
        self.browse = prefs.browse.clone();
        if prefs.view == View::Sessions {
            self.server_stale = true;
        }
        self.sidebar = prefs;
        self.dirty = true;
    }

    /// Keep the sessions view's cursor in the saved prefs.
    ///
    /// One live cursor serves the sessions and snapshots views, but only the
    /// sessions one is worth keeping: the snapshots list is read from disk
    /// again every time it opens, and starts on the newest.
    fn remember_browse(&mut self) {
        if self.sidebar.view == View::Sessions {
            self.sidebar.browse = self.browse.clone();
        }
    }

    /// Read the saved snapshots again, keeping the cursor where it was if that
    /// snapshot still exists and otherwise putting it on the newest.
    fn reload_snapshots(&mut self) {
        self.snapshots =
            self.snapshot_dir.as_deref().map(crate::persist::list_snapshots).unwrap_or_default();
        let rows = sidebar::snapshot_rows(&self.snapshots, std::time::SystemTime::now());
        let kept = self.browse.as_deref().filter(|id| rows.iter().any(|r| r.id() == *id));
        self.browse = kept.map(str::to_string).or_else(|| rows.first().map(|r| r.id()));
    }

    /// Whether the server tree, or the workspaces list, should be fetched now.
    fn wants_server(&self) -> bool {
        // The workspaces list is read when its view opens and when tmux says
        // something changed, never on a timer.
        if self.workspaces_view() {
            return self.server_stale;
        }
        self.sessions_view()
            && (self.server_stale
                || self.server_fetched.map(|at| at.elapsed() >= SERVER_REFRESH).unwrap_or(true))
    }
}

/// The rows the sidebar currently shows.
fn sidebar_rows(ws: &dyn Workspace, ui: &UiState) -> Vec<sidebar::Row> {
    let rows = match ui.sidebar.view {
        View::Workspace => sidebar::workspace_rows(ws.tree()),
        View::Sessions => {
            let tiled: HashSet<String> = ws
                .tree()
                .leaves()
                .into_iter()
                .filter_map(|id| ws.tree().leaf(id))
                .map(|l| l.window.clone())
                .filter(|w| !w.is_empty())
                .collect();
            sidebar::session_rows(&ui.server, ws.session(), &tiled, &ui.sidebar.collapsed)
        }
        View::Snapshots => sidebar::snapshot_rows(&ui.snapshots, std::time::SystemTime::now()),
        View::Workspaces => sidebar::workspace_list_rows(&ui.workspaces, ws.session()),
    };
    // Filtered here, so drawing, clicks, the cursor and scrolling all agree
    // on which rows exist.
    match ui.filter.as_deref() {
        Some(query) => sidebar::filter_rows(rows, query),
        None => rows,
    }
}

/// Keep the selection on something the filter matches.
///
/// Each edit moves it to the first row matching the query itself, unless the
/// row it is on still matches, so refining a search never jumps away from
/// what it already found. Every action reads the selection, so it must not be
/// left on a row the filter hid; ttree's own filter keeps the same rule.
fn follow_filter(ws: &mut dyn Workspace, ui: &mut UiState) {
    let Some(query) = ui.filter.clone() else { return };
    let rows = sidebar_rows(ws, ui);
    if sidebar_selected(ws, ui, &rows).is_some_and(|i| sidebar::matches(&rows[i], &query)) {
        return;
    }
    let mut found = rows.iter().filter(|r| sidebar::matches(r, &query));
    match ui.sidebar.view {
        View::Workspace => {
            // A pane before the container around it: Enter goes into a pane,
            // and a container matching by its layout name is rarely the aim.
            let row = found.min_by_key(|r| !matches!(r.kind, RowKind::Leaf(_)));
            if let Some(RowKind::Leaf(id) | RowKind::Container(id)) = row.map(|r| r.kind.clone()) {
                if id != ws.tree().focused {
                    ws.request(Action::FocusNode(id));
                }
            }
        }
        View::Sessions | View::Snapshots | View::Workspaces => {
            if let Some(row) = found.next() {
                ui.browse = Some(row.id());
                ui.remember_browse();
            }
        }
    }
}

/// Index of the highlighted sidebar row.
fn sidebar_selected(ws: &dyn Workspace, ui: &UiState, rows: &[sidebar::Row]) -> Option<usize> {
    match ui.sidebar.view {
        View::Workspace => sidebar::workspace_selected(ws.tree(), rows),
        View::Sessions | View::Snapshots | View::Workspaces => {
            let id = ui.browse.as_deref()?;
            rows.iter().position(|r| r.id() == id)
        }
    }
}

/// Fetch the server's sessions and windows for the sessions view, or the
/// workspaces for the workspaces view, `current` being the one on screen. One
/// tmux process, and only while that view is on screen.
async fn refresh_server(ui: &mut UiState, socket: &TmuxSocket, current: &str) {
    if !ui.wants_server() {
        return;
    }
    if ui.workspaces_view() {
        let list = crate::workspaces::list(socket).await;
        ui.set_workspaces(list, current);
    } else {
        let args = sidebar::server_query_args();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if let Ok(text) = tmux_socket::run(socket, &args).await {
            ui.server = sidebar::parse_server(&text);
        }
    }
    ui.server_stale = false;
    ui.server_fetched = Some(Instant::now());
    ui.dirty = true;
}

fn on_key(ws: &mut dyn Workspace, ui: &mut UiState, key: KeyEvent) {
    // Releases would double every keystroke on terminals that report them.
    if key.kind == KeyEventKind::Release {
        return;
    }
    ui.dirty = true;
    // The next key clears a selection, as the next click does.
    ui.selection = None;

    // A confirmation owns the keyboard, and only an explicit yes goes ahead.
    if let Some((_, action)) = ui.confirm.take() {
        if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
            if let Action::CloseNode(id) = &action {
                if let Some(rect) = ui.rects.get(*id).copied() {
                    ui.fx.closed(rect);
                }
            }
            if matches!(action, Action::KillTarget(_)) {
                ui.server_stale = true;
            }
            if let Action::DeleteSnapshot(name) = &action {
                // The list shows it gone now; the file goes when the request lands.
                ui.snapshots.retain(|s| &s.name != name);
                ui.browse = None;
                let rows = sidebar::snapshot_rows(&ui.snapshots, std::time::SystemTime::now());
                ui.browse = rows.first().map(|r| r.id());
            }
            ws.request(action);
        }
        return;
    }

    // A prompt owns the keyboard while it is open.
    if let Some(prompt) = &mut ui.prompt {
        match key.code {
            KeyCode::Esc => ui.prompt = None,
            KeyCode::Enter => {
                let value = prompt.input.trim().to_string();
                ui.prompt = None;
                match ui.prompt_for.clone() {
                    PromptFor::Import if !value.is_empty() => {
                        ui.server_stale = true;
                        ws.request(Action::Import(value));
                    }
                    PromptFor::Import => {}
                    // An empty name is a real answer: it hands naming back
                    // to tmux.
                    PromptFor::Rename(node) => ws.request(Action::Rename { node, name: value }),
                    // An empty name saves under the session's name.
                    PromptFor::Snapshot => ws.request(Action::SaveSnapshot(value)),
                    // This is the one place ttree-tile runs a command it did
                    // not compose, and some of tmux's end what is running, so
                    // those are put as the question `x` asks before a close.
                    // Here rather than in the engine: only the instance holding
                    // the keyboard can get an answer.
                    PromptFor::Command if !value.is_empty() => {
                        let danger = guard::danger(&value, ws.session(), ws.tree().leaves().len());
                        match danger {
                            Some(danger) => {
                                ui.confirm = Some((danger.question, Action::RunCommand(value)));
                            }
                            None => ws.request(Action::RunCommand(value)),
                        }
                    }
                    PromptFor::Command => {}
                    // Unlike a pane, a session or window from this view has no
                    // automatic name to hand back to, so empty means never mind.
                    PromptFor::NewSession if !value.is_empty() => {
                        ui.server_stale = true;
                        ws.request(Action::NewSession(value));
                    }
                    PromptFor::RenameTarget(id) if !value.is_empty() => {
                        ui.server_stale = true;
                        ws.request(Action::RenameTarget { id, name: value });
                    }
                    // The loop switches, as it attaches: the socket moves.
                    PromptFor::NewWorkspace if !value.is_empty() => {
                        ui.switch = Some(SwitchTo::Named(value));
                    }
                    PromptFor::Send(node) if !value.is_empty() => {
                        ui.server_stale = true;
                        ws.request(Action::SendToWorkspace { node, target: value });
                    }
                    PromptFor::NewSession
                    | PromptFor::RenameTarget(_)
                    | PromptFor::NewWorkspace
                    | PromptFor::Send(_) => {}
                }
            }
            KeyCode::Backspace => {
                prompt.input.pop();
            }
            // A chord is not a letter: C-w or M-b typed `w` or `b` into the
            // name, as ttree's own rename prompt once did.
            KeyCode::Char(c)
                if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                prompt.input.push(c)
            }
            _ => {}
        }
        return;
    }

    // Help is dismissed by anything, so it can never trap anyone.
    if ui.show_help {
        ui.show_help = false;
        return;
    }

    // A filter being typed owns the keyboard, as a prompt does, except that
    // Enter goes on to do whatever Enter does in this view.
    if ui.filter_typing {
        match key.code {
            KeyCode::Esc => {
                ui.filter = None;
                ui.filter_typing = false;
                return;
            }
            KeyCode::Enter => {
                ui.filter_typing = false;
                if ui.filter.as_deref() == Some("") {
                    ui.filter = None;
                }
            }
            KeyCode::Backspace => {
                if let Some(query) = &mut ui.filter {
                    query.pop();
                }
                follow_filter(ws, ui);
                return;
            }
            KeyCode::Char(c)
                if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                ui.filter.get_or_insert_with(String::new).push(c);
                follow_filter(ws, ui);
                return;
            }
            _ => return,
        }
    }

    // An applied filter is why rows are missing, so Esc takes it off before it
    // means anything else in the view.
    if ui.mode == Mode::Normal && key.code == KeyCode::Esc && ui.filter.is_some() {
        ui.filter = None;
        return;
    }

    // The prefix is reserved only inside a pane, exactly as ttree's preview
    // reserves it; in normal mode nothing is going to a pane anyway.
    if ui.mode == Mode::Interactive && ui.prefix.matches(&key) {
        ui.mode = Mode::Prefix;
        return;
    }

    // The sessions view is for browsing, so in normal mode its movement keys
    // move its cursor rather than pane focus.
    if ui.mode == Mode::Normal
        && (ui.sessions_view() || ui.snapshots_view() || ui.workspaces_view())
    {
        let rows = sidebar_rows(ws, ui);
        match crate::keymap::resolve_browse(ui.sidebar.view, &key) {
            crate::keymap::Browse::Other => {}
            browse => {
                on_browse(ws, ui, browse, &rows);
                return;
            }
        }
    }

    let command = crate::keymap::resolve(ui.mode, &key);
    let after_prefix = ui.mode == Mode::Prefix;
    if after_prefix {
        // One command per prefix, then back to typing into the pane.
        ui.mode = Mode::Interactive;
    }

    match command {
        Command::Do(action) => {
            if action == Action::Unpack && container_selected(ws.tree()) {
                ws.note("u unpacks a pane; d goes back down to one".into());
                return;
            }
            // A pane appearing gets an animation, which needs the rect it is
            // happening at before the tree changes.
            if let Action::Split { .. } = &action {
                if let Some(rect) = focused_rect(ws, ui) {
                    ui.fx.opened(ws.tree().focused, rect);
                }
            }
            ws.request(action);
        }
        Command::Forward => {
            let mut bytes = Vec::new();
            // The prefix was swallowed waiting for a command. With none for
            // this key it goes through first, as ttree's preview sends it, or
            // a nested tmux sees `c` instead of `prefix c`. A doubled prefix is
            // the one exception: it sends exactly one.
            if after_prefix && !ui.prefix.matches(&key) {
                bytes.push(ui.prefix.byte);
            }
            encode_key(&key, &mut bytes);
            if !bytes.is_empty() {
                if let Some(node) = ws.tree().focused_leaf() {
                    ws.request(Action::InputTo { node, bytes });
                }
            }
        }
        Command::ToggleSplit => {
            let tree = ws.tree();
            // A selected container flips itself; a pane flips the one it is in.
            let container = if tree.is_leaf(tree.focused) {
                tree.parent(tree.focused)
            } else {
                Some(tree.focused)
            };
            let current = container
                .and_then(|c| tree.container(c))
                .map(|c| c.layout)
                .unwrap_or(Layout::SplitH);
            ws.request(Action::Retype(crate::keymap::toggle_split(current)));
        }
        Command::Close => {
            let tree = ws.tree();
            let id = tree.focused;
            let question = match (tree.leaf(id), tree.container(id)) {
                (Some(leaf), _) => {
                    let name = if leaf.title.is_empty() {
                        leaf.window.clone()
                    } else {
                        leaf.title.clone()
                    };
                    format!("Close {name}? This stops what is running in it.")
                }
                // Everything inside goes too, so the question says how much.
                (None, Some(c)) => {
                    let label = c.called();
                    match tree.subtree(id).into_iter().filter(|n| tree.is_leaf(*n)).count() {
                        0 => return,
                        1 => format!("Close {label} and its 1 pane? What runs in it stops."),
                        n => format!("Close {label} and its {n} panes? What runs in them stops."),
                    }
                }
                (None, None) => return,
            };
            ui.confirm = Some((question, Action::CloseNode(id)));
        }
        Command::PromptSnapshot => {
            ui.prompt_for = PromptFor::Snapshot;
            ui.prompt = Some(Prompt {
                title: "Save snapshot".into(),
                input: ws.session().to_string(),
                hint: "name it; saving under an existing name replaces that snapshot".into(),
            })
        }
        Command::BrowseSnapshots => {
            ui.sidebar.visible = true;
            ui.sidebar.view = View::Snapshots;
            // A query typed for one view rarely means anything in another.
            ui.filter = None;
            ui.browse = None;
            ui.reload_snapshots();
        }
        Command::BrowseWorkspaces => {
            ui.sidebar.visible = true;
            ui.sidebar.view = View::Workspaces;
            ui.filter = None;
            // Read from tmux on the way in, and opened on the one in use.
            ui.browse = None;
            ui.server_stale = true;
        }
        Command::SwitchWorkspace(n) => ui.switch = Some(SwitchTo::Nth(n)),
        Command::PromptSend => {
            // An empty workspace's selection is its root, with nothing to send.
            if ws.tree().focused_leaf().is_none() {
                return;
            }
            ui.prompt_for = PromptFor::Send(ws.tree().focused);
            ui.prompt = Some(Prompt {
                title: "Send to workspace".into(),
                input: String::new(),
                hint: "a workspace's name, or its number in W's list; the panes keep running there"
                    .into(),
            })
        }
        Command::EnterInteractive => enter_pane(ws, ui),
        Command::LeaveInteractive => ui.mode = Mode::Normal,
        Command::EnterResize => {
            ui.resize_from = if ui.mode == Mode::Resize { ui.resize_from } else { ui.mode };
            ui.mode = Mode::Resize;
        }
        Command::LeaveMode => ui.mode = ui.resize_from,
        Command::ToggleHelp => ui.show_help = !ui.show_help,
        Command::PromptImport => {
            ui.prompt_for = PromptFor::Import;
            ui.prompt = Some(Prompt {
                title: "Import a tmux window".into(),
                input: String::new(),
                hint: "window id (@4) or name, from anywhere on this tmux server".into(),
            })
        }
        Command::PromptRename => {
            // A selected container is named in ttree-tile itself: it has no
            // tmux window to carry a name, and `splitv (2)` says what it is
            // rather than what it is for.
            if let Some(container) = ws.tree().container(ws.tree().focused) {
                let node = ws.tree().focused;
                let default =
                    format!("{} ({})", container.layout.label(), container.children.len());
                ui.prompt_for = PromptFor::Rename(node);
                ui.prompt = Some(Prompt {
                    title: "Name this container".into(),
                    input: container.name.clone(),
                    hint: format!(
                        "shown in its tab, its title and the sidebar; empty leaves it {default}"
                    ),
                });
                return;
            }
            let Some(node) = ws.tree().focused_leaf() else { return };
            // Starts from the current name, so a small fix is a small edit.
            let current = ws.tree().leaf(node).map(|l| l.title.clone()).unwrap_or_default();
            ui.prompt_for = PromptFor::Rename(node);
            ui.prompt = Some(Prompt {
                title: "Rename pane".into(),
                input: current,
                hint: "names its tmux window; leave empty for automatic naming".into(),
            })
        }
        Command::PromptCommand => {
            ui.prompt_for = PromptFor::Command;
            ui.prompt = Some(Prompt {
                title: "tmux command".into(),
                input: String::new(),
                hint: "run on this server, as tmux's own : prompt does".into(),
            })
        }
        Command::ToggleSidebar => ui.sidebar.visible = !ui.sidebar.visible,
        Command::NarrowSidebar => ui.sidebar.nudge(-(sidebar::STEP as i16), ui.areas.bar.width),
        Command::WidenSidebar => ui.sidebar.nudge(sidebar::STEP as i16, ui.areas.bar.width),
        Command::SwitchSidebarView => {
            ui.sidebar.visible = true;
            ui.filter = None;
            ui.sidebar.view = match ui.sidebar.view {
                View::Workspace => View::Sessions,
                View::Sessions | View::Snapshots | View::Workspaces => View::Workspace,
            };
            if ui.sidebar.view == View::Sessions {
                ui.server_stale = true;
                // Back on the row it was left on, not on whatever the
                // snapshots view last pointed at.
                ui.browse = ui.sidebar.browse.clone();
            }
        }
        Command::StartFilter => {
            // A filter over nothing on screen would be no use.
            ui.sidebar.visible = true;
            // `/` again edits the filter already on rather than losing it.
            ui.filter.get_or_insert_with(String::new);
            ui.filter_typing = true;
        }
        Command::Quit => ui.quit = true,
        Command::Ignore => {}
    }
}

/// A browsing key in the sessions view.
fn on_browse(
    ws: &mut dyn Workspace,
    ui: &mut UiState,
    browse: crate::keymap::Browse,
    rows: &[sidebar::Row],
) {
    use crate::keymap::Browse;
    let selected = ui.browse.as_deref().and_then(|id| rows.iter().find(|r| r.id() == id)).cloned();
    if ui.sidebar.view == View::Workspaces {
        match browse {
            Browse::Down => ui.browse = sidebar::step(rows, ui.browse.as_deref(), 1),
            Browse::Up => ui.browse = sidebar::step(rows, ui.browse.as_deref(), -1),
            Browse::Import => match selected.map(|r| r.kind) {
                Some(RowKind::Workspace { name, current: true }) => {
                    ws.note(format!("already on {name}"))
                }
                Some(RowKind::Workspace { name, .. }) => ui.switch = Some(SwitchTo::Named(name)),
                _ => {}
            },
            Browse::Back => ui.sidebar.view = View::Workspace,
            Browse::New => {
                ui.prompt_for = PromptFor::NewWorkspace;
                ui.prompt = Some(Prompt {
                    title: "New workspace".into(),
                    input: String::new(),
                    hint: "a tmux session to tile, made now and switched to".into(),
                });
            }
            _ => {}
        }
        return;
    }
    if ui.sidebar.view == View::Snapshots {
        match browse {
            Browse::Down => ui.browse = sidebar::step(rows, ui.browse.as_deref(), 1),
            Browse::Up => ui.browse = sidebar::step(rows, ui.browse.as_deref(), -1),
            Browse::Import => {
                if let Some(RowKind::Snapshot(name)) = selected.map(|r| r.kind) {
                    ui.confirm = Some((
                        format!(
                            "Restore snapshot {name}? Panes that are gone come back, and your \
                             restore rules may start programs in them."
                        ),
                        Action::RestoreSnapshot(name),
                    ));
                }
            }
            Browse::Back => ui.sidebar.view = View::Workspace,
            Browse::Kill => {
                if let Some(RowKind::Snapshot(name)) = selected.map(|r| r.kind) {
                    ui.confirm = Some((
                        format!("Delete snapshot {name}? Running panes are not touched."),
                        Action::DeleteSnapshot(name),
                    ));
                }
            }
            _ => {}
        }
        return;
    }
    match browse {
        Browse::Down => ui.browse = sidebar::step(rows, ui.browse.as_deref(), 1),
        Browse::Up => ui.browse = sidebar::step(rows, ui.browse.as_deref(), -1),
        Browse::Collapse | Browse::Expand | Browse::Toggle => match selected.map(|r| r.kind) {
            Some(RowKind::Session(id)) => {
                let collapse = match browse {
                    Browse::Collapse => true,
                    Browse::Expand => false,
                    _ => !ui.sidebar.collapsed.contains(&id),
                };
                if collapse {
                    ui.sidebar.collapsed.insert(id);
                } else {
                    ui.sidebar.collapsed.remove(&id);
                }
            }
            Some(RowKind::Window { id, .. }) if browse == Browse::Collapse => {
                // From a window, left goes up to the session it belongs to.
                let parent = ui
                    .server
                    .iter()
                    .find(|s| s.windows.iter().any(|w| w.id == id))
                    .map(|s| s.id.clone());
                if parent.is_some() {
                    ui.browse = parent;
                }
            }
            _ => {}
        },
        Browse::Import => match selected.map(|r| r.kind) {
            Some(RowKind::Window { id, tiled: false }) => {
                // Never the window ttree-tile itself is drawn in.
                let own =
                    ui.own_pane.as_deref().and_then(|p| sidebar::window_holding(&ui.server, p));
                if own.is_some_and(|w| w.id == id) {
                    ws.note(format!(
                        "not importing {id}: {}",
                        crate::tmux_tile::OWN_WINDOW_REFUSAL
                    ));
                    return;
                }
                ui.server_stale = true;
                ws.request(Action::Import(id));
            }
            Some(RowKind::Window { id, tiled: true }) => {
                // Already tiled: go to it instead of importing it twice.
                if let Some(leaf) = ws.tree().leaf_by_window(&id) {
                    ws.request(Action::FocusNode(leaf));
                    ui.sidebar.view = View::Workspace;
                }
            }
            // Enter on a session folds or unfolds it.
            Some(RowKind::Session(id)) if !ui.sidebar.collapsed.remove(&id) => {
                ui.sidebar.collapsed.insert(id);
            }
            _ => {}
        },
        Browse::Back => ui.sidebar.view = View::Workspace,
        Browse::New => {
            ui.prompt_for = PromptFor::NewSession;
            ui.prompt = Some(Prompt {
                title: "New session".into(),
                input: String::new(),
                hint: "created detached; Enter on one of its windows imports it".into(),
            });
        }
        Browse::Rename => {
            let Some(id) = selected.map(|r| r.id()) else { return };
            let Some((session, window)) = sidebar::locate(&ui.server, &id) else { return };
            // Starts from the current name, so a small fix is a small edit.
            let (title, current) = match window {
                Some(w) => ("Rename window", w.name.clone()),
                None => ("Rename session", session.name.clone()),
            };
            ui.prompt_for = PromptFor::RenameTarget(id);
            ui.prompt = Some(Prompt {
                title: title.into(),
                input: current,
                hint: "renamed in tmux, for every client".into(),
            });
        }
        Browse::Kill => {
            let Some(id) = selected.map(|r| r.id()) else { return };
            let Some((session, window)) = sidebar::locate(&ui.server, &id) else { return };
            let own = is_own_session(ws, session);
            let question = match window {
                None if own => Err(format!(
                    "not killing {}: it is this workspace's own session, with every pane here in it",
                    session.name
                )),
                None => {
                    let n = session.windows.len();
                    let windows = if n == 1 { "1 window".to_string() } else { format!("{n} windows") };
                    let them = if n == 1 { "it" } else { "them" };
                    Ok(format!(
                        "Kill session {} and its {windows}? What runs in {them} stops.",
                        session.name
                    ))
                }
                Some(w) => Ok(format!(
                    "Kill window {} in session {}? What runs in it stops.",
                    w.name, session.name
                )),
            };
            match question {
                Ok(question) => ui.confirm = Some((question, Action::KillTarget(id))),
                Err(refusal) => ws.note(refusal),
            }
        }
        Browse::Attach => {
            let Some(id) = selected.map(|r| r.id()) else { return };
            let Some((session, _)) = sidebar::locate(&ui.server, &id) else { return };
            // A window row attaches the session it is in.
            if is_own_session(ws, session) {
                ws.note(format!(
                    "not attaching {}: it is this workspace's own session, already on screen here",
                    session.name
                ));
                return;
            }
            // The loop does it: it owns the terminal being handed over.
            ui.attach = Some(session.id.clone());
        }
        Browse::Other => {}
    }
    ui.remember_browse();
}

/// Whether a session on the server is the one this workspace lives in. The
/// workspace knows itself by name, which is how the sessions view already
/// puts it first.
fn is_own_session(ws: &dyn Workspace, session: &sidebar::Session) -> bool {
    session.id == ws.session() || session.name == ws.session()
}

/// Where the selection is on screen: a pane, or a whole selected container.
fn focused_rect(ws: &dyn Workspace, ui: &UiState) -> Option<Rect> {
    ui.rects.get(ws.tree().focused).copied()
}

/// Whether `a` has put the selection on a container rather than a pane.
fn container_selected(tree: &Tree) -> bool {
    tree.focused_leaf().is_some_and(|leaf| leaf != tree.focused)
}

/// Go into the focused pane. A selected container hands the selection back to
/// that pane first, since it is the one the keys will reach.
fn enter_pane(ws: &mut dyn Workspace, ui: &mut UiState) {
    let Some(leaf) = ws.tree().focused_leaf() else { return };
    // Typing is about the live screen, so going in leaves the pane's history.
    if let Some(pane) = ws.tree().leaf(leaf).map(|l| l.pane.clone()) {
        ws.terms().close_history(&pane);
    }
    if ws.tree().focused != leaf {
        ws.request(Action::FocusNode(leaf));
    }
    ui.mode = Mode::Interactive;
}

fn on_mouse(ws: &mut dyn Workspace, ui: &mut UiState, m: MouseEvent) {
    on_mouse_n(ws, ui, m, 1)
}

/// One mouse event, or a run of identical wheel notches handled as one.
///
/// A touch scroll on a phone sends notches faster than anything downstream
/// reads them, and each one was its own mouse report, its own `send-keys` and
/// its own history capture. `notches` is how many the run held, so the work
/// happens once for the distance it covered: one write to the program, one
/// step of the history, one move of the sidebar.
fn on_mouse_n(ws: &mut dyn Workspace, ui: &mut UiState, m: MouseEvent, notches: u16) {
    // A press inside a pane owns the pointer until its button comes up, as
    // ttree's preview keeps a drag clamped into its grid. Before this, a
    // selection dragged past the pane's edge never ended: the release landed
    // on another pane, the bar or the sidebar and was dropped. Checked first,
    // so nothing else can swallow the release.
    if matches!(m.kind, MouseEventKind::Down(_)) {
        ui.mouse_owner = None;
        // The next click clears what was selected, wherever it lands.
        if ui.selection.take().is_some() {
            ui.dirty = true;
        }
    } else if let (Some(owner), MouseEventKind::Drag(_) | MouseEventKind::Up(_)) =
        (ui.mouse_owner, m.kind)
    {
        if matches!(m.kind, MouseEventKind::Up(_)) {
            ui.mouse_owner = None;
        }
        let content = ui.rects.get(owner).map(|r| content_rect(*r));
        if let Some(c) = content.filter(|c| c.width > 0 && c.height > 0) {
            let local = (
                m.column.saturating_sub(c.x).min(c.width - 1),
                m.row.saturating_sub(c.y).min(c.height - 1),
            );
            if ui.selection.is_some_and(|s| s.id == owner) {
                select_to(ws, ui, local, m);
            } else {
                forward_mouse(ws, owner, local, m);
            }
        }
        return;
    }
    if ui.prompt.is_some() || ui.show_help || ui.confirm.is_some() {
        return;
    }
    // The mode label is a switch.
    if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
        let pill = crate::render::mode_pill(ui.areas.bar, ui.mode);
        if m.row == pill.y && m.column >= pill.x && m.column < pill.x + pill.width {
            toggle_mode(ws, ui);
            return;
        }
    }
    if on_sidebar_mouse(ws, ui, m, notches) {
        return;
    }

    // A drag owns the pointer until the button comes up.
    if let Some(drag) = ui.drag {
        match m.kind {
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Moved => {
                ui.dirty = true;
                update_drag(ws, ui, drag, m);
                return;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                ui.dirty = true;
                finish_drag(ws, ui, drag, m);
                return;
            }
            _ => {}
        }
    }

    let hit = crate::hit::hit_test(ws.tree(), &ui.rects, m.column, m.row);
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            ui.dirty = true;
            match hit {
                Hit::Border { container, index, axis } => {
                    // Freeze the panes either side: the drag animates chrome
                    // and frozen content, and tmux hears about the new size
                    // once, on release.
                    let children = ws.tree().children(container).to_vec();
                    ui.freeze = children
                        .iter()
                        .skip(index)
                        .take(2)
                        .flat_map(|c| ws.tree().subtree(*c))
                        .filter(|n| ws.tree().is_leaf(*n))
                        .collect();
                    ui.drag = Some(Drag::Border { container, index, axis });
                }
                Hit::Tab { container, index } => {
                    if let Some(child) = ws.tree().children(container).get(index).copied() {
                        // Clicking the title already showing changes nothing,
                        // so it animates nothing.
                        if !is_shown(&ui.rects, child) {
                            ui.switching = Some((container, child, Instant::now()));
                        }
                        ws.request(Action::FocusNode(child));
                    }
                }
                Hit::Chrome { id } => {
                    // The chrome is the drag handle, so a drag *inside* a pane
                    // can still be a text selection in the program running
                    // there.
                    ws.request(Action::FocusNode(id));
                    ui.drag = Some(Drag::Pane { id, over: None });
                }
                Hit::Leaf { id, local } => {
                    ws.request(Action::FocusNode(id));
                    if m.modifiers.contains(KeyModifiers::ALT) {
                        // i3 moves a window with mod+drag; same here, so a
                        // re-parent does not require aiming at a border.
                        ui.drag = Some(Drag::Pane { id, over: None });
                    } else {
                        ui.mouse_owner = Some(id);
                        // A press the program did not ask for selects text,
                        // as tmux does with `mouse on`. Asked of the pane, not
                        // of whether a report could be built for this column.
                        if program_owns_mouse(ws, id, &m.kind) {
                            forward_mouse(ws, id, local, m);
                        } else {
                            ui.selection = Some(crate::copy::Selection::new(id, local));
                        }
                    }
                }
                Hit::None => {}
            }
        }
        MouseEventKind::ScrollUp
        | MouseEventKind::ScrollDown
        | MouseEventKind::ScrollLeft
        | MouseEventKind::ScrollRight => match hit {
            Hit::Leaf { id, local } => wheel(ws, ui, id, local, m, notches),
            // A header has nothing of its own to scroll, so the wheel there
            // scrolls the pane in use, as if over the middle of it.
            Hit::Tab { .. } | Hit::Chrome { .. } => {
                if let Some(id) = ws.tree().focused_leaf() {
                    if let Some(content) = ui.rects.get(id).map(|r| content_rect(*r)) {
                        let local = (content.width / 2, content.height / 2);
                        wheel(ws, ui, id, local, m, notches);
                    }
                }
            }
            Hit::Border { .. } | Hit::None => {}
        },
        MouseEventKind::Down(_) | MouseEventKind::Up(_) | MouseEventKind::Drag(_) => {
            if let Hit::Leaf { id, local } = hit {
                if matches!(m.kind, MouseEventKind::Down(_)) {
                    ui.mouse_owner = Some(id);
                }
                forward_mouse(ws, id, local, m);
            }
        }
        MouseEventKind::Moved => {}
    }
}

/// Clicking the mode label switches modes: from normal into the focused pane
/// (as Enter does), from inside a pane back to normal (as `prefix d` does), and
/// out of resize mode to wherever resizing started.
fn toggle_mode(ws: &mut dyn Workspace, ui: &mut UiState) {
    ui.dirty = true;
    match ui.mode {
        Mode::Normal => enter_pane(ws, ui),
        Mode::Interactive | Mode::Prefix => ui.mode = Mode::Normal,
        Mode::Resize => ui.mode = ui.resize_from,
    }
}

/// The sidebar's share of the mouse: its divider first, then its rows.
/// Returns whether it took the event, which mirrors ttree's own priority of
/// separator drag, then sidebar, then the panes.
fn on_sidebar_mouse(ws: &mut dyn Workspace, ui: &mut UiState, m: MouseEvent, notches: u16) -> bool {
    if ui.dragging_divider {
        match m.kind {
            MouseEventKind::Drag(MouseButton::Left) => {
                let divider = (m.column as i32 - ui.divider_grab).max(0);
                ui.sidebar.width = (divider as u16).saturating_add(1).max(sidebar::MIN_WIDTH);
                ui.dirty = true;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                // The panes reflow now, once, rather than on every step.
                ui.dragging_divider = false;
                for id in ws.tree().leaves() {
                    ui.fx.thaw(id);
                }
                ui.freeze.clear();
                ui.dirty = true;
            }
            _ => {}
        }
        return true;
    }
    let Some(rect) = ui.areas.sidebar else { return false };
    let divider = rect.x + rect.width.saturating_sub(1);
    let in_rows = m.row >= rect.y && m.row < rect.y + rect.height;
    // The divider is one column and the first pane's border sits right against
    // it, so aiming at "the edge" lands on either. Both grab the divider, as
    // ttree's own separator allows a column either side: otherwise a slightly
    // off click grabs the pane's frame and starts moving the pane instead.
    let on_edge = in_rows && m.column.abs_diff(divider) <= 1;
    if on_edge && matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
        ui.dragging_divider = true;
        ui.divider_grab = m.column as i32 - divider as i32;
        // Every pane changes width with the sidebar, so all of them show
        // frozen frames until the drag ends, exactly as a border drag does.
        ui.freeze = ws.tree().leaves();
        ui.dirty = true;
        return true;
    }
    let inside = in_rows && m.column >= rect.x && m.column < divider.saturating_sub(1);
    if !inside {
        // Other events on the edge column belong to nothing; elsewhere, not ours.
        return on_edge;
    }
    ui.dirty = true;

    let rows = sidebar_rows(ws, ui);
    let area = crate::render::sidebar_rows_area(rect);
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) if m.row >= area.y => {
            let index = ui.sidebar_offset + (m.row - area.y) as usize;
            let Some(row) = rows.get(index) else { return true };
            match &row.kind {
                RowKind::Container(id) | RowKind::Leaf(id) => ws.request(Action::FocusNode(*id)),
                RowKind::Session(id) => {
                    ui.browse = Some(id.clone());
                    if !ui.sidebar.collapsed.remove(id) {
                        ui.sidebar.collapsed.insert(id.clone());
                    }
                }
                RowKind::Window { .. } | RowKind::Snapshot(_) | RowKind::Workspace { .. } => {
                    ui.browse = Some(row.id())
                }
            }
        }
        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
            let delta = if m.kind == MouseEventKind::ScrollDown { 1 } else { -1 };
            // A run of notches moves that many rows and asks once, for the row
            // it ends on: `step` clamps at either end, so a long flick stops at
            // the list's edge rather than wrapping or overshooting.
            let steps = |rows: &[sidebar::Row], from: Option<String>| {
                let mut at = from;
                for _ in 0..notches.max(1) {
                    at = sidebar::step(rows, at.as_deref(), delta);
                }
                at
            };
            if ui.sidebar.view == View::Workspace {
                // This view's highlight is the selection itself, so the wheel
                // moves that, the way it moves ttree's own sidebar selection.
                let current = sidebar_selected(ws, ui, &rows).map(|i| rows[i].id());
                let next = steps(&rows, current.clone());
                if next.is_some() && next != current {
                    let target = rows.iter().find(|r| Some(r.id()) == next).map(|r| r.kind.clone());
                    if let Some(RowKind::Leaf(id) | RowKind::Container(id)) = target {
                        ws.request(Action::FocusNode(id));
                    }
                }
            } else {
                ui.browse = steps(&rows, ui.browse.clone());
            }
        }
        _ => {}
    }
    ui.remember_browse();
    true
}

/// The mouse mode the program in a pane asked for.
fn mouse_mode(ws: &dyn Workspace, id: NodeId) -> vt100::MouseProtocolMode {
    ws.tree()
        .leaf(id)
        .and_then(|l| ws.terms().get(&l.pane))
        .and_then(|t| t.lock().ok().map(|t| t.parser.screen().mouse_protocol_mode()))
        .unwrap_or(vt100::MouseProtocolMode::None)
}

/// The form that program wants its reports in: SGR when it enabled `?1006h`,
/// and otherwise the original one, whose numbers are single characters.
fn mouse_encoding(ws: &dyn Workspace, id: NodeId) -> vt100::MouseProtocolEncoding {
    ws.tree()
        .leaf(id)
        .and_then(|l| ws.terms().get(&l.pane))
        .and_then(|t| t.lock().ok().map(|t| t.parser.screen().mouse_protocol_encoding()))
        .unwrap_or(vt100::MouseProtocolEncoding::Default)
}

/// A wheel over a pane: the program's when it asked for the mouse, and
/// otherwise a scroll through the pane's tmux history, which over a shell or a
/// build log used to do nothing at all.
fn wheel(
    ws: &mut dyn Workspace,
    ui: &mut UiState,
    id: NodeId,
    local: (u16, u16),
    m: MouseEvent,
    notches: u16,
) {
    let notches = notches.max(1);
    match crate::history::wheel(&m.kind, mouse_mode(ws, id)) {
        crate::history::Wheel::Forward => {
            forward_mouse_n(ws, id, local, m, notches);
        }
        crate::history::Wheel::Scroll(lines) => {
            ui.dirty = true;
            // One capture for the run: only one is out at a time and a step
            // meanwhile is dropped, so a burst of notches used to scroll about
            // as far as a single one.
            ws.scroll_history(id, lines.saturating_mul(i32::from(notches)));
        }
        crate::history::Wheel::Ignore => {}
    }
}

/// Hand a mouse event to the program in a pane, in that pane's own
/// coordinates, but only if it asked for mouse events at all. Returns whether
/// it did.
fn forward_mouse(ws: &mut dyn Workspace, id: NodeId, local: (u16, u16), m: MouseEvent) -> bool {
    forward_mouse_n(ws, id, local, m, 1)
}

/// Whether the program in a pane owns this event at all.
///
/// Asked separately from sending it, because the two are different questions:
/// a coordinate the program's chosen encoding cannot name (the original form
/// stops at column 223) is a report ttree-tile cannot send, not permission to
/// start selecting text in a pane whose program is tracking the mouse. Read
/// off the send, a press past that column turned into a ttree-tile selection
/// while a press beside it went to the program, so one pane behaved as two.
fn program_owns_mouse(ws: &dyn Workspace, id: NodeId, kind: &MouseEventKind) -> bool {
    let Some(leaf) = ws.tree().leaf(id) else { return false };
    !leaf.pane.is_empty() && should_forward_mouse(kind, mouse_mode(ws, id))
}

/// Hand a mouse event to the program in a pane, `times` times over, as one
/// write. A wheel burst is the only caller that passes more than one: the
/// program reads the same reports it always did, in one go rather than one
/// round trip each.
fn forward_mouse_n(
    ws: &mut dyn Workspace,
    id: NodeId,
    local: (u16, u16),
    m: MouseEvent,
    times: u16,
) -> bool {
    if !program_owns_mouse(ws, id, &m.kind) {
        return false;
    }
    // `encode_mouse` subtracts the offsets it is given, so handing it the local
    // position with zero offsets sends exactly the pane-relative coordinates.
    let local_event = MouseEvent { column: local.0, row: local.1, ..m };
    let encoding = mouse_encoding(ws, id);
    let Some(one) = encode_mouse(&local_event, 0, 0, encoding) else { return false };
    let times = usize::from(times.max(1));
    let mut bytes = Vec::with_capacity(one.len() * times);
    for _ in 0..times {
        bytes.extend_from_slice(&one);
    }
    ws.request(Action::InputTo { node: id, bytes });
    true
}

/// Move a selection's end with the pointer, and copy it when the button comes
/// up.
///
/// The text is read from the screen the pane shows, so a pane scrolled back
/// copies its history, and it goes out as OSC 52 at ttree-tile's own terminal,
/// the same way a copy made by a program in a pane is relayed.
fn select_to(ws: &mut dyn Workspace, ui: &mut UiState, local: (u16, u16), m: MouseEvent) {
    let Some(selection) = ui.selection.as_mut() else { return };
    selection.head = local;
    let selection = *selection;
    ui.dirty = true;
    if !matches!(m.kind, MouseEventKind::Up(_)) {
        return;
    }
    if selection.is_click() {
        ui.selection = None;
        return;
    }
    let text = ws
        .tree()
        .leaf(selection.id)
        .and_then(|l| ws.terms().get(&l.pane))
        .and_then(|t| t.lock().ok().map(|t| selection.text(t.shown())))
        .unwrap_or_default();
    if text.is_empty() {
        return;
    }
    ws.terms().copy_to_clipboard(&ttree_core::input::osc52_payload(&text));
    ws.note(format!("copied {} characters", text.chars().count()));
}

fn update_drag(ws: &mut dyn Workspace, ui: &mut UiState, drag: Drag, m: MouseEvent) {
    match drag {
        Drag::Border { container, index, axis } => {
            let children = ws.tree().children(container).to_vec();
            let (Some(first), Some(second)) = (
                children.get(index).and_then(|c| ui.rects.get(*c).copied()),
                children.get(index + 1).and_then(|c| ui.rects.get(*c).copied()),
            ) else {
                return;
            };
            let share = crate::hit::pair_share(first, second, axis, m.column, m.row);
            ws.request(Action::SetSplit { container, index, share });
        }
        Drag::Pane { id, .. } => {
            let over = match crate::hit::hit_test(ws.tree(), &ui.rects, m.column, m.row) {
                Hit::Leaf { id: target, .. } | Hit::Chrome { id: target } if target != id => ui
                    .rects
                    .get(target)
                    .copied()
                    .map(|rect| (target, crate::hit::zone_at(rect, m.column, m.row))),
                _ => None,
            };
            match over {
                Some((target, zone)) => {
                    if let Some(rect) = ui.rects.get(target).copied() {
                        ui.fx.drop_zone(crate::hit::preview_rect(rect, zone), ui.theme.icon);
                    }
                }
                None => ui.fx.clear_drop_zone(),
            }
            ui.drag = Some(Drag::Pane { id, over });
        }
    }
}

fn finish_drag(ws: &mut dyn Workspace, ui: &mut UiState, drag: Drag, m: MouseEvent) {
    update_drag(ws, ui, drag, m);
    let drag = ui.drag.take().unwrap_or(drag);
    ui.fx.clear_drop_zone();
    // The drag is over: real sizes go to tmux and the panes show themselves
    // again.
    for id in ws.tree().leaves() {
        ui.fx.thaw(id);
    }
    ui.freeze.clear();
    if let Drag::Pane { id, over: Some((target, zone)) } = drag {
        match zone.as_split() {
            Some((layout, after)) => {
                ws.request(Action::ReparentBeside { id, target, layout, after })
            }
            None => ws.request(Action::ReparentIntoGroup { id, target, layout: Layout::Tabbed }),
        }
    }
}

/// Redraw the screen.
fn draw<W: Workspace>(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    ws: &W,
    ui: &mut UiState,
) -> Result<()> {
    let status = ws.status();
    let message = ws.message();
    let session = ws.session().to_string();
    let rows = sidebar_rows(ws, ui);
    let selected = sidebar_selected(ws, ui, &rows);
    if let Some(rect) = ui.areas.sidebar {
        let height = crate::render::sidebar_rows_area(rect).height as usize;
        ui.sidebar_offset = sidebar::scroll(selected, height, ui.sidebar_offset, rows.len());
    }
    let tree = ws.tree();
    let terms = ws.terms();
    // Destructured so the effect manager can be borrowed mutably while the
    // rest of the state is read by the render context.
    let UiState {
        mode,
        show_help,
        drag,
        prompt,
        confirm,
        fx,
        theme,
        rects,
        followers,
        sidebar: prefs,
        sidebar_offset,
        prefix_label,
        selection,
        filter,
        filter_typing,
        ..
    } = ui;

    // One frame, shown whole. ratatui writes the changed cells with the cursor
    // wherever the last frame left it, visible, and places it only at the end,
    // in several writes; a terminal that painted in between showed the cursor
    // beside whatever cell changed last, such as a spinner above the prompt.
    // Hidden as well, for a terminal that does not know the mode.
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate, Hide)?;
    // Before the cells that show them.
    let images = terms.images().take();
    if !images.is_empty() {
        use std::io::Write;
        terminal.backend_mut().write_all(&images)?;
    }
    let drawn = terminal
        .draw(|frame| {
            let ctx = RenderCtx {
                tree,
                rects,
                terms,
                theme,
                status: &status,
                mode: *mode,
                drag: *drag,
                message: message.as_deref(),
                show_help: *show_help,
                prompt: prompt.as_ref(),
                followers: *followers,
                session: &session,
                sidebar: SidebarCtx {
                    prefs: &*prefs,
                    rows: &rows,
                    selected,
                    offset: *sidebar_offset,
                    filter: filter.as_deref(),
                    filter_typing: *filter_typing,
                },
                prefix_label,
                confirm: confirm.as_ref().map(|(q, _)| q.as_str()),
                selection: *selection,
            };
            crate::render::render(frame, &ctx, fx);
        })
        .map(|_| ());
    // Closed whether or not the frame was drawn: a terminal left inside an
    // update shows nothing more.
    let closed = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
    drawn?;
    closed?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Authority: owns tmux, serves followers
// ---------------------------------------------------------------------------

/// One connected follower.
struct Conn {
    id: u64,
    tx: mpsc::Sender<Vec<u8>>,
    area: Rect,
    /// Set when this follower's queue overflowed: its screen is stale and needs
    /// a full repaint rather than more deltas.
    desync: Arc<AtomicBool>,
}

#[derive(Default)]
struct Registry {
    conns: Mutex<Vec<Conn>>,
    /// The last follower id handed out. Kept here rather than in an acceptor,
    /// so one started again after a switch never reuses an id whose
    /// disconnection is still on its way to the loop.
    issued: AtomicU64,
}

impl Registry {
    fn next_id(&self) -> u64 {
        self.issued.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn broadcast_output(&self, pane: &str, data: &[u8]) {
        let Ok(conns) = self.conns.lock() else { return };
        if conns.is_empty() {
            return;
        }
        let frame = crate::ipc::encode_output(pane, data);
        for conn in conns.iter() {
            // A follower that cannot keep up is flagged for a repaint instead
            // of being sent a stream with a hole in it, which would corrupt
            // its screen permanently.
            if conn.tx.try_send(frame.clone()).is_err() {
                conn.desync.store(true, Ordering::Relaxed);
            }
        }
    }

    fn broadcast_json<T: serde::Serialize>(&self, msg: &T) {
        let Ok(frame) = crate::ipc::encode_json(msg) else { return };
        let Ok(conns) = self.conns.lock() else { return };
        for conn in conns.iter() {
            let _ = conn.tx.try_send(frame.clone());
        }
    }

    fn send_json_to<T: serde::Serialize>(&self, id: u64, msg: &T) {
        if let Ok(frame) = crate::ipc::encode_json(msg) {
            self.send_to(id, frame);
        }
    }

    fn send_to(&self, id: u64, frame: Vec<u8>) {
        let Ok(conns) = self.conns.lock() else { return };
        if let Some(conn) = conns.iter().find(|c| c.id == id) {
            let _ = conn.tx.try_send(frame);
        }
    }

    fn take_desynced(&self) -> Vec<u64> {
        let Ok(conns) = self.conns.lock() else { return Vec::new() };
        conns.iter().filter(|c| c.desync.swap(false, Ordering::Relaxed)).map(|c| c.id).collect()
    }

    fn count(&self) -> usize {
        self.conns.lock().map(|c| c.len()).unwrap_or(0)
    }

    fn set_area(&self, id: u64, area: Rect) {
        if let Ok(mut conns) = self.conns.lock() {
            if let Some(conn) = conns.iter_mut().find(|c| c.id == id) {
                conn.area = area;
            }
        }
    }

    fn area_of(&self, id: u64) -> Option<Rect> {
        self.conns.lock().ok()?.iter().find(|c| c.id == id).map(|c| c.area)
    }

    fn remove(&self, id: u64) {
        if let Ok(mut conns) = self.conns.lock() {
            conns.retain(|c| c.id != id);
        }
    }
}

/// The output sink for the authority: feed the local screens, then fan the same
/// bytes out to any followers.
struct Relay {
    terms: Arc<Terms>,
    registry: Arc<Registry>,
}

impl OutputSink for Relay {
    fn output(&self, pane: &str, data: &[u8]) {
        self.terms.output(pane, data);
        self.registry.broadcast_output(pane, data);
    }
    fn paused(&self, pane: &str) {
        self.terms.paused(pane);
    }
    fn reset(&self, pane: &str, rows: u16, cols: u16, screen: &[u8]) {
        self.terms.reset(pane, rows, cols, screen);
        if self.registry.count() == 0 {
            return;
        }
        // A follower's copy was built from output alone, so a seeded screen
        // reaches it whole, as the same repaint a joining follower gets.
        let Some(term) = self.terms.get(pane) else { return };
        let repaint = term.lock().ok().map(|t| {
            let (rows, cols) = t.parser.screen().size();
            (t.parser.screen().state_formatted(), rows, cols)
        });
        if let Some((screen, rows, cols)) = repaint {
            self.registry.broadcast_json(&crate::ipc::ToClient::Resync {
                pane: pane.to_string(),
                screen,
                rows,
                cols,
            });
        }
    }
}

async fn run_server(
    opts: &Options,
    socket: TmuxSocket,
    listener: tokio::net::UnixListener,
    sock_path: &mut PathBuf,
    signals: &mut Signals,
) -> Result<Option<u8>> {
    let guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let size = terminal.size()?;
    let mut term_area = Rect::new(0, 0, size.width, size.height);

    let wake = Wake::new();
    let terms = Terms::with_images(crate::graphics::supported());
    terms.set_wake(wake.clone());
    let registry = Arc::new(Registry::default());
    let relay: Arc<dyn OutputSink> =
        Arc::new(Relay { terms: terms.clone(), registry: registry.clone() });

    // Which pane ttree-tile is drawn in, when that is a pane on this server.
    let own_pane = crate::tmux_tile::own_pane(&socket).await;

    let mut engine = Engine::start(
        socket.clone(),
        &opts.session,
        // The saved sidebar width is not known until the layout file is read
        // inside `start`; the first real layout pass below corrects this.
        crate::render::body_area(term_area, &sidebar::Prefs::default()),
        !opts.fresh,
        terms.clone(),
        relay,
    )
    .await?;
    engine.notifications.set_wake(wake.clone());
    engine.own_pane = own_pane.clone();

    // Read only now that the session exists. When ttree is what starts the
    // tmux server (straight after a reboot, say), there is no server to ask
    // before this, and the colors and prefix fell back to tmux's defaults
    // until the next run.
    let theme = Theme::from_socket(&socket).await;
    let prefix =
        Prefix::parse(tmux_socket::run(&socket, &["show-options", "-gv", "prefix"]).await.ok());

    // Put the session's options and window sizes back even if we panic: the
    // session being tiled when it happens, which a switch changes, so it is
    // read from the engine's shared copy then rather than captured now.
    {
        let current = engine.current_session.clone();
        let sock = socket.clone();
        install_panic_hook(Arc::new(move || {
            // Not `lock`: the panic may have come while this thread held it.
            let session = match current.try_lock() {
                Ok(session) => session.clone(),
                Err(std::sync::TryLockError::Poisoned(held)) => held.into_inner().clone(),
                Err(std::sync::TryLockError::WouldBlock) => return,
            };
            session.restore_blocking(&sock);
        }));
    }

    let saved_sidebar = engine.sidebar.clone();
    let mut ws = ServerWs { engine, pending: Vec::new() };
    let mut ui = UiState::new(theme, prefix, !opts.no_animations, saved_sidebar);
    ui.own_pane = own_pane;
    ui.place(term_area);
    for window in &opts.imports {
        ws.pending.push(Action::Import(window.clone()));
    }
    if opts.unpack {
        ws.pending.push(Action::UnpackAll);
    }

    let (requests_tx, mut requests_rx) = mpsc::unbounded_channel::<crate::ipc::ClientRequest>();
    let mut coord = Coordination {
        path: sock_path.clone(),
        acceptor: None,
        registry: registry.clone(),
        requests: requests_tx,
        wake: wake.clone(),
    };
    coord.accept(listener);

    let gate = Arc::new(InputGate::default());
    let mut input = spawn_input_thread(wake.clone(), gate.clone());
    // Which follower most recently sent input. Input focus doubles as size
    // authority: the instance being typed into is the one whose rects tmux is
    // told about.
    let mut authority: Option<u64> = None;
    let mut last_snapshot = Instant::now();
    let mut signal = None;
    let mut draw_failed = None;

    let _ = ws.engine.relayout(ui.areas.body);

    loop {
        if ws.engine.drain_notifications() {
            ui.dirty = true;
            // Whatever tmux announced may have changed the server's windows.
            ui.server_stale = true;
        }
        ws.engine.refresh_windows().await;
        // Panes whose process exited are already gone from the tree; their
        // rects are still in the last layout, which is what the dissolve needs.
        for id in ws.engine.take_closed() {
            if let Some(rect) = ui.rects.get(id).copied() {
                ui.fx.closed(rect);
            }
            ui.dirty = true;
        }
        if matches!(ws.engine.status, Status::Reconnecting { .. }) {
            ws.engine.tick_reconnect().await;
            ui.dirty = true;
        }
        if ws.engine.ended.is_some() {
            break;
        }

        let mut structural = false;
        for action in std::mem::take(&mut ws.pending) {
            structural |= is_structural(&action);
            if let Err(e) = ws.engine.apply(action).await {
                ws.engine.note(e.to_string());
            }
            ui.dirty = true;
        }

        while let Ok(request) = requests_rx.try_recv() {
            ui.dirty = true;
            match request {
                crate::ipc::ClientRequest::Connected { id, area } => {
                    registry.set_area(id, area);
                    structural = true;
                    // A follower's screens start empty, and output only tells it
                    // what happens next. Repaint every pane so it shows the
                    // workspace as it already is, not as it becomes.
                    repaint_for(&registry, &terms, &ws.engine.tree, id);
                    ws.engine.note(format!("another ttree joined ({} watching)", registry.count()));
                }
                crate::ipc::ClientRequest::Resized { id, area } => {
                    registry.set_area(id, area);
                    structural |= authority == Some(id);
                }
                crate::ipc::ClientRequest::Action { id, action } => {
                    // Typing into a follower hands it the size authority.
                    authority = Some(id);
                    structural |= is_structural(&action);
                    if let Err(e) = ws.engine.apply(action).await {
                        ws.engine.note(e.to_string());
                    }
                }
                crate::ipc::ClientRequest::Disconnected { id } => {
                    registry.remove(id);
                    if authority == Some(id) {
                        authority = None;
                        structural = true;
                    }
                }
            }
        }

        // A follower that fell behind gets a full repaint per pane rather than
        // a stream it can no longer interpret.
        for id in registry.take_desynced() {
            repaint_for(&registry, &terms, &ws.engine.tree, id);
        }

        // The size authority's area is what tmux is sized to; this terminal's
        // own area is what gets drawn here. With one instance they are the same
        // rect, and the second layout pass is arithmetic over a small tree.
        // A follower reports its pane area already net of its own sidebar.
        ui.place(term_area);
        ws.engine.set_sidebar(&ui.sidebar);
        let sizing_area = authority.and_then(|id| registry.area_of(id)).unwrap_or(ui.areas.body);
        ws.engine.compute_layout(sizing_area);
        // Mid-drag, of a border or of the sidebar's edge, tmux hears nothing:
        // the panes show frozen frames and get one resize when it ends.
        if ui.drag.is_none() && !ui.dragging_divider {
            let _ = ws.engine.push_sizes();
        }
        ui.rects.clear();
        ws.engine.tree.layout_into(ui.areas.body, &mut ui.rects);
        ui.followers = registry.count();
        if structural {
            ui.server_stale = true;
        }
        refresh_server(&mut ui, &socket, &ws.engine.session.name).await;

        if ws.engine.tree.is_dirty() {
            let _ = ws.engine.tree.take_dirty();
            ui.dirty = true;
            structural = true;
        }
        if registry.count() > 0 && (structural || last_snapshot.elapsed() > Duration::from_secs(2))
        {
            registry.broadcast_json(&snapshot_of(&ws.engine));
            last_snapshot = Instant::now();
        }

        ws.engine.save_layout_if_needed(Duration::from_millis(750));
        ui.fx.expire_frozen(Duration::from_secs(2));

        if let Err(e) = maybe_draw(&mut terminal, &mut ws, &mut ui) {
            // The terminal went away, as it does when its window closes just
            // before the SIGHUP arrives. tmux still has to be put back, so
            // this ends the loop instead of returning past the cleanup.
            draw_failed = Some(e);
            break;
        }
        if ui.quit {
            break;
        }

        // Wait for the next thing to do. With nothing in flight this blocks
        // outright: an idle tiling view costs nothing.
        let deadline = next_deadline(&ui, ws.terms(), ws.message_expires());
        tokio::select! {
            Some(ev) = input.recv() => {
                handle_input(&mut ws, &mut ui, ev, &mut input, &mut term_area);
                if !ui.to_terminal.is_empty() {
                    let _ = write_terminal(&std::mem::take(&mut ui.to_terminal));
                }
                // Local input takes the size authority back.
                authority = None;
                if let Some(target) = ui.attach.take() {
                    let own = ui.own_pane.clone();
                    let shown =
                        show_session(&socket, &target, own.as_deref(), &gate, &mut terminal).await;
                    if let Err(why) = shown {
                        ws.note(why);
                    }
                    // The terminal forgot them while it showed tmux.
                    ws.terms().images().resend();
                    after_handover(&terminal, &mut ui, &mut term_area);
                }
                if let Some(to) = ui.switch.take() {
                    let own = ui.own_pane.clone();
                    match switch_workspace(&mut ws, to, own.as_deref(), &socket, &mut coord).await {
                        Ok(true) => after_switch(&mut ws, &mut ui),
                        Ok(false) => {}
                        Err(why) => ws.note(why),
                    }
                    ui.dirty = true;
                }
            }
            _ = wake.wait() => {}
            _ = sleep_until(deadline) => {}
            // Straight out, without drawing again: after a SIGHUP there is no
            // terminal left to draw on.
            code = signals.next() => {
                signal = Some(code);
                break;
            }
        }
    }

    *sock_path = coord.path.clone();
    // Quitting, a signal and a lost terminal all leave the same way.
    registry.broadcast_json(&crate::ipc::ToClient::Bye);
    ws.engine.settle().await;
    ws.engine.shutdown();
    drop(guard);
    if let Some(e) = draw_failed {
        return Err(e);
    }
    if let Some(why) = &ws.engine.ended {
        // Said after the terminal is restored, so it stays on screen.
        println!("ttree: {why}. The layout is saved; run ttree to start again.");
    }
    Ok(signal)
}

/// Send one follower a full repaint of every pane.
///
/// Used when a follower connects, and when one fell so far behind that
/// continuing its byte stream would leave a hole in it. `state_formatted`
/// renders a whole screen as escape sequences, which is exactly what a fresh
/// parser on the other end needs, along with the input modes the program set:
/// without them a follower sent pastes and clicks as if nobody had asked for
/// bracketed paste or the mouse.
fn repaint_for(registry: &Registry, terms: &Terms, tree: &Tree, id: u64) {
    for leaf in tree.leaves() {
        let Some(pane) = tree.leaf(leaf).map(|l| l.pane.clone()) else { continue };
        if pane.is_empty() {
            continue;
        }
        if let Some(term) = terms.get(&pane) {
            if let Ok(t) = term.lock() {
                let (rows, cols) = t.parser.screen().size();
                registry.send_json_to(
                    id,
                    &crate::ipc::ToClient::Resync {
                        pane: pane.clone(),
                        screen: t.parser.screen().state_formatted(),
                        rows,
                        cols,
                    },
                );
            }
        }
        // The screen has the cells that show an image, not the image.
        // In pieces, since one may be larger than a frame is allowed to be.
        for image in terms.images().replay(&pane) {
            for piece in image.chunks(crate::ipc::MAX_FRAME / 8) {
                registry.send_to(id, crate::ipc::encode_output(&pane, piece));
            }
        }
    }
}

/// Whether an action changes the layout, as opposed to just feeding a pane or
/// scrolling this instance's view of one.
fn is_structural(action: &Action) -> bool {
    !matches!(action, Action::InputTo { .. } | Action::Input(_) | Action::ScrollHistory { .. })
}

fn snapshot_of(engine: &Engine) -> crate::ipc::ToClient {
    let sizes = engine
        .tree
        .leaves()
        .into_iter()
        .filter_map(|id| engine.tree.leaf(id))
        .filter(|leaf| !leaf.pane.is_empty())
        .map(|leaf| {
            let content = content_rect(leaf.rect);
            (leaf.pane.clone(), crate::ipc::PaneSize { rows: content.height, cols: content.width })
        })
        .collect();
    crate::ipc::ToClient::Snapshot {
        session: engine.session.name.clone(),
        tree: Box::new(engine.tree.clone()),
        sizes,
        sidebar: Some(engine.sidebar.clone()),
    }
}

/// The coordination socket this authority takes followers on. It is the
/// workspace's socket, so a switch moves it.
struct Coordination {
    path: PathBuf,
    acceptor: Option<Acceptor>,
    registry: Arc<Registry>,
    requests: mpsc::UnboundedSender<crate::ipc::ClientRequest>,
    wake: Arc<Wake>,
}

impl Coordination {
    fn accept(&mut self, listener: tokio::net::UnixListener) {
        let (registry, requests, wake) =
            (self.registry.clone(), self.requests.clone(), self.wake.clone());
        self.acceptor = Some(spawn_acceptor(listener, registry, requests, wake));
    }

    /// Stop taking followers, keeping the socket bound. One connecting in the
    /// meantime waits in the listener's backlog rather than finding nothing
    /// there and taking the workspace over as a second authority.
    async fn pause(&mut self) -> Option<tokio::net::UnixListener> {
        self.acceptor.take()?.stop().await
    }

    fn resume(&mut self, listener: Option<tokio::net::UnixListener>) {
        if let Some(listener) = listener {
            self.accept(listener);
        }
    }
}

/// A running accept loop, which hands its listener back when stopped.
struct Acceptor {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<tokio::net::UnixListener>,
}

impl Acceptor {
    async fn stop(self) -> Option<tokio::net::UnixListener> {
        let _ = self.stop.send(());
        self.task.await.ok()
    }
}

/// Move the authority to another workspace, with its coordination socket.
///
/// `Ok(false)` when there was nothing to do, `Err` a note for the bar, and in
/// either case the engine and the socket are where they were. Refused while
/// followers watch this workspace, since they would be left following a
/// workspace nobody holds, and when another instance holds the target: its
/// socket is claimed the way starting claims one, and a live one is never
/// taken.
async fn switch_workspace(
    ws: &mut ServerWs,
    to: SwitchTo,
    own_pane: Option<&str>,
    socket: &TmuxSocket,
    coord: &mut Coordination,
) -> std::result::Result<bool, String> {
    let name = match to {
        SwitchTo::Nth(n) => {
            let list = crate::workspaces::list(socket).await;
            match crate::workspaces::nth(&list, n) {
                Some(found) => found.name.clone(),
                None => return Err(format!("no workspace {n}; W lists them")),
            }
        }
        SwitchTo::Named(name) => name.trim().to_string(),
    };
    if name.is_empty() {
        return Ok(false);
    }
    let own_session = match own_pane {
        Some(pane) => crate::tmux_tile::session_of_pane(socket, pane).await,
        None => None,
    };
    // Followers are counted with accepting stopped, so none can join between
    // the count and the switch.
    let listener = coord.pause().await;
    let followers = coord.registry.count();
    let current = ws.engine.session.name.clone();
    let refusal =
        crate::workspaces::switch_refusal(&current, &name, followers, own_session.as_deref());
    if let Some(refusal) = refusal {
        coord.resume(listener);
        return Err(refusal);
    }
    let claimed = match crate::ipc::socket_path(&name, &socket.slug()) {
        None => Err("no config directory for the coordination socket".to_string()),
        Some(path) => match crate::ipc::claim_or_connect(&path).await {
            Ok(crate::ipc::Role::Server(bound)) => Ok((path, bound)),
            Ok(crate::ipc::Role::Client(_)) => Err(crate::workspaces::held_elsewhere(&name)),
            Err(e) => Err(format!("{e:#}")),
        },
    };
    let (path, bound) = match claimed {
        Ok(claimed) => claimed,
        Err(why) => {
            coord.resume(listener);
            return Err(why);
        }
    };
    match ws.engine.switch_to(&name).await {
        Ok(()) => {
            // The old workspace's socket goes with it. A follower that was
            // waiting in its backlog is turned away, as when an authority
            // quits, and says so.
            drop(listener);
            let _ = std::fs::remove_file(&coord.path);
            coord.path = path;
            coord.accept(bound);
            Ok(true)
        }
        Err(e) => {
            drop(bound);
            let _ = std::fs::remove_file(&path);
            coord.resume(listener);
            Err(format!("{e:#}"))
        }
    }
}

/// After a switch the tree is another one: nothing kept about the last one
/// may point into it, since node ids from one tree can name nodes of another.
fn after_switch(ws: &mut ServerWs, ui: &mut UiState) {
    ws.pending.clear();
    ui.rects.clear();
    ui.drag = None;
    ui.mouse_owner = None;
    ui.selection = None;
    ui.freeze.clear();
    ui.switching = None;
    ui.fx.expire_frozen(Duration::ZERO);
    ui.server_stale = true;
    ui.dirty = true;
}

fn spawn_acceptor(
    listener: tokio::net::UnixListener,
    registry: Arc<Registry>,
    requests: mpsc::UnboundedSender<crate::ipc::ClientRequest>,
    wake: Arc<Wake>,
) -> Acceptor {
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = &mut stopped => None,
                accepted = listener.accept() => Some(accepted),
            };
            let Some(Ok((stream, _))) = accepted else { break };
            let id = registry.next_id();
            let (mut read_half, mut write_half) = tokio::io::split(stream);
            // A bounded queue is the backpressure: a follower that stops
            // reading is marked desynced rather than growing our memory.
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(512);
            let desync = Arc::new(AtomicBool::new(false));
            if let Ok(mut conns) = registry.conns.lock() {
                conns.push(Conn { id, tx, area: Rect::new(0, 0, 80, 24), desync: desync.clone() });
            }

            tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    if write_half.write_all(&frame).await.is_err() {
                        break;
                    }
                }
            });

            let requests = requests.clone();
            let registry = registry.clone();
            let wake = wake.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                'outer: loop {
                    let n = match read_half.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    loop {
                        match crate::ipc::decode(&mut buf) {
                            Ok(Some(crate::ipc::Frame::Json(body))) => {
                                match serde_json::from_slice::<crate::ipc::ToServer>(&body) {
                                    Ok(crate::ipc::ToServer::Hello { cols, rows }) => {
                                        let _ =
                                            requests.send(crate::ipc::ClientRequest::Connected {
                                                id,
                                                area: Rect::new(0, 0, cols, rows),
                                            });
                                    }
                                    Ok(crate::ipc::ToServer::Resized { cols, rows }) => {
                                        let _ = requests.send(crate::ipc::ClientRequest::Resized {
                                            id,
                                            area: Rect::new(0, 0, cols, rows),
                                        });
                                    }
                                    Ok(crate::ipc::ToServer::Do(action)) => {
                                        let _ = requests
                                            .send(crate::ipc::ClientRequest::Action { id, action });
                                    }
                                    Ok(crate::ipc::ToServer::Bye) | Err(_) => break 'outer,
                                }
                                wake.notify();
                            }
                            // Followers never send output; ignoring it is
                            // safer than trusting it.
                            Ok(Some(crate::ipc::Frame::Output { .. })) => {}
                            Ok(None) => break,
                            Err(_) => break 'outer,
                        }
                    }
                }
                registry.remove(id);
                let _ = requests.send(crate::ipc::ClientRequest::Disconnected { id });
                wake.notify();
            });
        }
        listener
    });
    Acceptor { stop, task }
}

// ---------------------------------------------------------------------------
// Follower: renders the shared tree at its own size
// ---------------------------------------------------------------------------

async fn run_client(
    opts: &Options,
    socket: TmuxSocket,
    stream: tokio::net::UnixStream,
    signals: &mut Signals,
) -> Result<Option<u8>> {
    let theme = Theme::from_socket(&socket).await;
    let prefix =
        Prefix::parse(tmux_socket::run(&socket, &["show-options", "-gv", "prefix"]).await.ok());

    let guard = TerminalGuard::enter()?;
    install_panic_hook(Arc::new(|| {}));
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let size = terminal.size()?;
    let mut term_area = Rect::new(0, 0, size.width, size.height);

    let mut ui = UiState::new(theme, prefix, !opts.no_animations, sidebar::Prefs::default());
    ui.own_pane = crate::tmux_tile::own_pane(&socket).await;
    ui.place(term_area);

    // The authority sizes panes from the area this follower gives them, which
    // is its terminal less its own sidebar and bar.
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let mut reported = ui.areas.body;
    write_half
        .write_all(&crate::ipc::encode_json(&crate::ipc::ToServer::Hello {
            cols: reported.width,
            rows: reported.height,
        })?)
        .await?;

    let wake = Wake::new();
    let terms = Terms::with_images(crate::graphics::supported());
    terms.set_wake(wake.clone());

    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<crate::ipc::Frame>();
    {
        let wake = wake.clone();
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 16384];
            loop {
                let n = match read_half.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&chunk[..n]);
                while let Ok(Some(frame)) = crate::ipc::decode(&mut buf) {
                    if frames_tx.send(frame).is_err() {
                        return;
                    }
                }
                wake.notify();
            }
            wake.notify();
        });
    }

    let mut ws = ClientWs {
        tree: Tree::new(Layout::SplitH),
        terms: terms.clone(),
        session: opts.session.clone(),
        pending: Vec::new(),
        note: Some(("following another ttree".to_string(), Instant::now())),
        first_prefs: None,
        got_prefs: false,
    };
    let gate = Arc::new(InputGate::default());
    let mut input = spawn_input_thread(wake.clone(), gate.clone());
    let mut farewell = false;
    let mut signal = None;

    loop {
        while let Ok(frame) = frames_rx.try_recv() {
            ui.dirty = true;
            if matches!(frame, crate::ipc::Frame::Json(_)) {
                ui.server_stale = true;
            }
            if !apply_frame(&mut ws, &terms, frame) {
                ui.quit = true;
                farewell = true;
            }
        }
        if let Some(prefs) = ws.first_prefs.take() {
            ui.adopt_sidebar(prefs);
        }

        for action in std::mem::take(&mut ws.pending) {
            // The authority knows which pane it is drawn in, not which one a
            // follower is, so a follower checks its own window itself.
            if let (Action::Import(target), Some(own)) = (&action, ui.own_pane.as_deref()) {
                if crate::tmux_tile::window_holds_pane_on(&socket, target, own).await {
                    let refusal = crate::tmux_tile::OWN_WINDOW_REFUSAL;
                    ws.note(format!("not importing {target}: {refusal}"));
                    ui.dirty = true;
                    continue;
                }
            }
            let frame = crate::ipc::encode_json(&crate::ipc::ToServer::Do(action))?;
            if write_half.write_all(&frame).await.is_err() {
                ui.quit = true;
            }
        }

        ui.place(term_area);
        ui.rects.clear();
        ws.tree.layout_into(ui.areas.body, &mut ui.rects);
        let _ = ws.tree.take_dirty();
        refresh_server(&mut ui, &socket, &ws.session).await;

        maybe_draw(&mut terminal, &mut ws, &mut ui)?;
        if ui.quit {
            break;
        }

        let deadline = next_deadline(&ui, ws.terms(), ws.message_expires());
        tokio::select! {
            Some(ev) = input.recv() => {
                handle_input(&mut ws, &mut ui, ev, &mut input, &mut term_area);
                if !ui.to_terminal.is_empty() {
                    let _ = write_terminal(&std::mem::take(&mut ui.to_terminal));
                }
                // Switching moves the tmux connection and the socket, which
                // are the authority's, and the authority will not switch while
                // this follower watches it.
                if ui.switch.take().is_some() {
                    ws.note(
                        "a follower cannot switch workspaces: quit it, then switch in the \
                         ttree-tile it follows"
                            .into(),
                    );
                }
                // A follower can show another session too: it needs no tmux
                // state of its own, only its terminal.
                if let Some(target) = ui.attach.take() {
                    let own = ui.own_pane.clone();
                    let shown =
                        show_session(&socket, &target, own.as_deref(), &gate, &mut terminal).await;
                    if let Err(why) = shown {
                        ws.note(why);
                    }
                    // The terminal forgot them while it showed tmux.
                    ws.terms().images().resend();
                    after_handover(&terminal, &mut ui, &mut term_area);
                }
            }
            _ = wake.wait() => {}
            _ = sleep_until(deadline) => {}
            // A follower holds no tmux state, but it still owes its terminal
            // a restore and the authority a goodbye.
            code = signals.next() => {
                signal = Some(code);
                break;
            }
        }
        // A terminal resize, a sidebar toggle and a divider drag all change the
        // area this follower gives its panes; any of them is worth telling.
        ui.place(term_area);
        if ui.areas.body.width != reported.width || ui.areas.body.height != reported.height {
            reported = ui.areas.body;
            let _ = write_half
                .write_all(&crate::ipc::encode_json(&crate::ipc::ToServer::Resized {
                    cols: reported.width,
                    rows: reported.height,
                })?)
                .await;
        }
    }

    let _ = write_half.write_all(&crate::ipc::encode_json(&crate::ipc::ToServer::Bye)?).await;
    drop(guard);
    if farewell {
        // The authority holds the only tmux connection, so a follower cannot
        // keep drawing once it goes. Say so on the way out, rather than just
        // vanishing, and point at the fix.
        println!(
            "The ttree-tile holding this workspace exited. Run ttree-tile again to take it over; \
             the panes are still running in tmux."
        );
    }
    Ok(signal)
}

/// Apply one frame from the authority. `false` means it said goodbye.
fn apply_frame(ws: &mut ClientWs, terms: &Arc<Terms>, frame: crate::ipc::Frame) -> bool {
    match frame {
        crate::ipc::Frame::Output { pane, data } => terms.output(&pane, &data),
        crate::ipc::Frame::Json(body) => {
            match serde_json::from_slice::<crate::ipc::ToClient>(&body) {
                Ok(crate::ipc::ToClient::Snapshot { tree, session, sizes, sidebar }) => {
                    ws.tree = *tree;
                    ws.session = session;
                    if !ws.got_prefs {
                        ws.got_prefs = true;
                        ws.first_prefs = sidebar;
                    }
                    // Parsers stay at the size the authority actually gave the
                    // pane: re-wrapping its bytes to this terminal's rect would
                    // scramble them.
                    for (pane, size) in sizes {
                        terms.ensure(&pane, size.rows, size.cols);
                        terms.resize(&pane, size.rows, size.cols);
                    }
                }
                Ok(crate::ipc::ToClient::Resync { pane, screen, rows, cols }) => {
                    terms.ensure(&pane, rows, cols);
                    terms.resize(&pane, rows, cols);
                    // A whole screen replaces the old one rather than being
                    // drawn over it, so no mode or held update survives from
                    // before.
                    terms.reset(&pane, rows, cols, &screen);
                }
                Ok(crate::ipc::ToClient::PaneGone { pane }) => terms.remove(&pane),
                Ok(crate::ipc::ToClient::Message(text)) => ws.note = Some((text, Instant::now())),
                Ok(crate::ipc::ToClient::Bye) => return false,
                Err(_) => {}
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Frame pacing
// ---------------------------------------------------------------------------

/// The frame cap. Output can arrive tens of thousands of times a second; the
/// screen only has to change sixty.
const FRAME: Duration = Duration::from_millis(16);

/// Whether two events are the same wheel notch: the same direction, at the
/// same place, with the same modifiers, so merging them changes nothing but
/// how many times the work is done.
fn same_notch(a: &Event, b: &Event) -> bool {
    let (Event::Mouse(a), Event::Mouse(b)) = (a, b) else { return false };
    is_notch(a)
        && a.kind == b.kind
        && a.column == b.column
        && a.row == b.row
        && a.modifiers == b.modifiers
}

fn is_notch(m: &MouseEvent) -> bool {
    matches!(
        m.kind,
        MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight
    )
}

/// Handle an event, and with it any run of identical wheel notches already
/// queued behind it.
///
/// Touch scrolling arrives faster than the loop can draw, so by the time one
/// notch is handled the next few are already waiting. Taking the run in one
/// go is what keeps a flick on a phone from turning into a queue of tmux round
/// trips that outlives the gesture. The event that ends a run is not put back
/// (nothing can be), it is handled next, in order.
fn handle_input(
    ws: &mut dyn Workspace,
    ui: &mut UiState,
    first: Event,
    input: &mut mpsc::UnboundedReceiver<Event>,
    term_area: &mut Rect,
) {
    let mut pending = Some(first);
    while let Some(event) = pending.take() {
        let mut notches: u16 = 1;
        if matches!(&event, Event::Mouse(m) if is_notch(m)) {
            while let Ok(next) = input.try_recv() {
                if same_notch(&event, &next) {
                    notches = notches.saturating_add(1);
                } else {
                    pending = Some(next);
                    break;
                }
            }
        }
        match event {
            Event::Mouse(m) => on_mouse_n(ws, ui, m, notches),
            other => handle_event(ws, ui, other, term_area),
        }
    }
}

fn handle_event(ws: &mut dyn Workspace, ui: &mut UiState, event: Event, term_area: &mut Rect) {
    match event {
        Event::Key(key) => on_key(ws, ui, key),
        Event::Mouse(m) => on_mouse(ws, ui, m),
        Event::Resize(cols, rows) => {
            *term_area = Rect::new(0, 0, cols, rows);
            ui.dirty = true;
        }
        Event::Paste(text) => {
            if let Some(body) = text.strip_prefix(crate::paste::MARK) {
                on_paste_packet(ws, ui, body);
                return;
            }
            paste_text(ws, ui, text);
        }
        Event::FocusGained | Event::FocusLost => {}
    }
}

/// One OSC 5522 packet from the terminal: part of a paste offer or of the
/// data asked for. Text then goes where a bracketed paste goes, and so does
/// an image's path once it is saved on this machine.
fn on_paste_packet(ws: &mut dyn Workspace, ui: &mut UiState, body: &str) {
    use crate::paste::Step;
    let Some(packet) = crate::paste::Packet::parse(body) else { return };
    match ui.paste.on_packet(&packet) {
        Step::Wait => {}
        Step::Send(request) => ui.to_terminal.push_str(&request),
        Step::Text(text) => paste_text(ws, ui, text),
        Step::Failed(why) => ws.note(format!("paste: {why}")),
        Step::Image(png) => {
            // Saved here and pasted as its path, which Claude Code attaches
            // as an image (see `paste.rs` for why not the clipboard).
            match crate::paste::save_image(&crate::paste::image_dir(), &png) {
                Err(why) => ws.note(format!("image paste: {why}")),
                Ok(path) => {
                    let path = path.display().to_string();
                    let typing =
                        matches!(ui.mode, Mode::Interactive | Mode::Prefix) || ui.prompt.is_some();
                    if !typing {
                        ws.note(format!(
                            "image saved as {path}: Enter, then paste again to send it"
                        ));
                    }
                    paste_text(ws, ui, path);
                }
            }
        }
    }
}

/// Pasted text, wherever typing goes now.
fn paste_text(ws: &mut dyn Workspace, ui: &mut UiState, text: String) {
    ui.dirty = true;
    if let Some(prompt) = &mut ui.prompt {
        // Prompts are single-line: a pasted line break would end up
        // inside a window name, as ttree strips it from its own fields.
        prompt.input.extend(text.chars().filter(|c| *c != '\n' && *c != '\r'));
    } else if ui.filter_typing {
        // Into the filter the same way, one line of it.
        if let Some(query) = &mut ui.filter {
            query.extend(text.chars().filter(|c| !c.is_control()));
        }
        follow_filter(ws, ui);
    } else if matches!(ui.mode, Mode::Interactive | Mode::Prefix) {
        // A paste is typing, so it follows the same rule keys do: it
        // reaches a pane only in interactive mode.
        if let Some(node) = ws.tree().focused_leaf() {
            let bracketed = ws
                .tree()
                .leaf(node)
                .and_then(|l| ws.terms().get(&l.pane))
                .and_then(|t| t.lock().ok().map(|t| t.parser.screen().bracketed_paste()))
                .unwrap_or(false);
            ws.request(Action::InputTo { node, bytes: encode_paste(&text, bracketed) });
        }
    }
}

/// Draw, but no more often than the frame cap, and only when something changed.
fn maybe_draw<W: Workspace>(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    ws: &mut W,
    ui: &mut UiState,
) -> Result<bool> {
    let note = ws.message();
    if note != ui.shown_note {
        ui.shown_note = note;
        ui.dirty = true;
    }
    let writes = ws.terms().write_count();
    if writes != ui.last_writes {
        ui.last_writes = writes;
        ui.dirty = true;
    }
    if ui.fx.is_running() {
        ui.dirty = true;
    }
    if ws.terms().release_expired() {
        ui.dirty = true;
    }
    if !ui.dirty {
        return Ok(false);
    }
    if ui.last_draw.elapsed() < FRAME {
        // Too soon. The deadline below brings us back, and the intervening
        // output coalesces into that one frame.
        return Ok(false);
    }
    // Snapshot anything a drag is about to start moving, from the frame that
    // is still on screen.
    if !ui.freeze.is_empty() {
        let pending = std::mem::take(&mut ui.freeze);
        let buffer = terminal.current_buffer_mut().clone();
        for id in pending {
            let Some(rect) = ui.rects.get(id).copied() else { continue };
            let generation =
                ws.tree().leaf(id).map(|l| ws.terms().generation(&l.pane)).unwrap_or(0);
            ui.fx.freeze(id, content_rect(rect), &buffer, generation);
        }
    }
    land_switch(ws, ui);
    draw(terminal, ws, ui)?;
    ui.last_draw = Instant::now();
    ui.dirty = false;
    Ok(true)
}

/// How long a clicked switch may take to reach the layout before its effect is
/// dropped. A follower waits on the authority, so this is not instant.
const SWITCH_WAIT: Duration = Duration::from_millis(500);

fn is_shown(rects: &SecondaryMap<NodeId, Rect>, id: NodeId) -> bool {
    rects.get(id).is_some_and(|r| r.width > 0 && r.height > 0)
}

/// Start a clicked switch's effect once the layout shows its child.
fn land_switch<W: Workspace>(ws: &W, ui: &mut UiState) {
    let Some((group, child, since)) = ui.switching else { return };
    if since.elapsed() > SWITCH_WAIT {
        ui.switching = None;
    } else if is_shown(&ui.rects, child) {
        let rect = ui.rects[child];
        // A pane's own frame is chrome too; a nested container has none.
        let area = if ws.tree().is_leaf(child) { content_rect(rect) } else { rect };
        ui.fx.switched(group, area);
        ui.switching = None;
    }
}

/// When the loop should wake on its own: only while something is in flight.
fn next_deadline(ui: &UiState, terms: &Terms, note_expires: Option<Instant>) -> Option<Instant> {
    let own = if ui.fx.is_running() || ui.dirty {
        Some(ui.last_draw + FRAME)
    } else if ui.sessions_view() {
        // The sessions view is the one thing that polls, and only while shown.
        Some(ui.server_fetched.map(|at| at + SERVER_REFRESH).unwrap_or_else(Instant::now))
    } else {
        None
    };
    // A synchronized update left open is drawn when it times out, even if the
    // pane says nothing more, and a note in the bar is cleared when it ages
    // out rather than whenever something else happens to redraw.
    [own, terms.sync_deadline(), note_expires].into_iter().flatten().min()
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        // Nothing scheduled: never wake on our own account.
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hit::Zone;
    use crate::tree::{Layout, Leaf};
    use crossterm::event::KeyCode;

    /// A workspace with no tmux behind it: enough to drive the input handling
    /// and see what it asks for.
    struct TestWs {
        tree: Tree,
        terms: Arc<Terms>,
        asked: Vec<Action>,
        notes: Vec<String>,
    }

    impl Workspace for TestWs {
        fn tree(&self) -> &Tree {
            &self.tree
        }
        fn terms(&self) -> &Arc<Terms> {
            &self.terms
        }
        fn request(&mut self, action: Action) {
            self.asked.push(action);
        }
        fn session(&self) -> &str {
            "test"
        }
        fn status(&self) -> Status {
            Status::Live
        }
        fn message(&self) -> Option<String> {
            None
        }
        fn note(&mut self, text: String) {
            self.notes.push(text);
        }
        fn scroll_history(&mut self, node: NodeId, lines: i32) {
            self.asked.push(Action::ScrollHistory { node, lines });
        }
    }

    /// Two panes side by side in a 100x30 terminal with the sidebar hidden, so
    /// the pane coordinates below are the plain terminal ones.
    fn two_panes() -> (TestWs, UiState, NodeId, NodeId) {
        with_sidebar(sidebar::Prefs { visible: false, ..sidebar::Prefs::default() })
    }

    /// The same two panes, with a UI state whose areas and rects match what
    /// would be on screen for these sidebar settings.
    fn with_sidebar(prefs: sidebar::Prefs) -> (TestWs, UiState, NodeId, NodeId) {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("left"));
        let b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("right")).unwrap();
        let terms = Terms::new();
        terms.ensure("%1", 27, 48);
        terms.ensure("%2", 27, 48);
        let mut ui = UiState::new(Theme::default(), Prefix::default(), false, prefs);
        ui.place(Rect::new(0, 0, 100, 30));
        tree.layout_into(ui.areas.body, &mut ui.rects);
        (TestWs { tree, terms, asked: Vec::new(), notes: Vec::new() }, ui, a, b)
    }

    /// Two panes in a terminal wide enough that a pane-local column can run
    /// past what the original mouse-report form can name.
    fn two_panes_wide(width: u16) -> (TestWs, UiState, NodeId, NodeId) {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("left"));
        let b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("right")).unwrap();
        let terms = Terms::new();
        terms.ensure("%1", 27, width / 2);
        terms.ensure("%2", 27, width / 2);
        let prefs = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let mut ui = UiState::new(Theme::default(), Prefix::default(), false, prefs);
        ui.place(Rect::new(0, 0, width, 30));
        tree.layout_into(ui.areas.body, &mut ui.rects);
        (TestWs { tree, terms, asked: Vec::new(), notes: Vec::new() }, ui, a, b)
    }

    fn press(ws: &mut TestWs, ui: &mut UiState, code: KeyCode) {
        on_key(ws, ui, KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn ctrl(ws: &mut TestWs, ui: &mut UiState, c: char) {
        on_key(ws, ui, KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
    }

    /// Tell a pane's parser that the program in it turned mouse reporting on,
    /// which is what tmux forwards when an application asks.
    /// A program turning the mouse on the way one written this decade does:
    /// tracking plus SGR, so its reports can name any column.
    fn wants_mouse(ws: &TestWs, pane: &str) {
        OutputSink::output(&*ws.terms, pane, b"\x1b[?1000h\x1b[?1006h");
    }

    #[test]
    fn a_click_focuses_the_pane_it_landed_in() {
        let (mut ws, mut ui, a, b) = two_panes();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 70, 10));
        assert_eq!(ws.asked, vec![Action::FocusNode(b)]);
        ws.asked.clear();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 10, 10));
        assert_eq!(ws.asked, vec![Action::FocusNode(a)]);
    }

    #[test]
    fn a_click_reaches_a_program_that_asked_for_the_mouse_in_its_own_coordinates() {
        let (mut ws, mut ui, _a, b) = two_panes();
        // Nothing asked for the mouse yet: the click only focuses.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 70, 10));
        assert_eq!(ws.asked, vec![Action::FocusNode(b)]);

        // Now the program in the right pane turns mouse reporting on.
        wants_mouse(&ws, "%2");
        ws.asked.clear();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 70, 10));

        // The pane's content starts at column 51, row 1, so the program is told
        // about column 20, row 10 (SGR is 1-based).
        let expected = b"\x1b[<0;20;10M".to_vec();
        assert_eq!(
            ws.asked,
            vec![Action::FocusNode(b), Action::InputTo { node: b, bytes: expected }],
            "the click should arrive in pane-local coordinates"
        );
    }

    #[test]
    fn a_program_without_sgr_is_sent_the_form_it_can_read() {
        let (mut ws, mut ui, _a, b) = two_panes();
        // Tracking on, SGR never asked for. Sending `\e[<0;20;10M` to this
        // pane is what put mouse reports in the program's prompt as text.
        OutputSink::output(&*ws.terms, "%2", b"\x1b[?1000h");
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 70, 10));
        // `\e[M`, then button, column and row as single characters: 32, 32+20,
        // 32+10.
        let expected = b"\x1b[M\x20\x34\x2a".to_vec();
        assert_eq!(
            ws.asked,
            vec![Action::FocusNode(b), Action::InputTo { node: b, bytes: expected }]
        );
    }

    #[test]
    fn a_drag_and_release_outside_the_pane_still_reach_the_pane_that_got_the_press() {
        // A selection dragged past a pane's edge never ended: the release
        // landed on another pane, the bar or the sidebar and was dropped, so
        // the program in the pane kept selecting.
        let (mut ws, mut ui, _a, b) = two_panes();
        OutputSink::output(&*ws.terms, "%2", b"\x1b[?1002h\x1b[?1006h");
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 70, 10));
        ws.asked.clear();
        // Into the left pane, then released over the bar. The right pane's
        // content is columns 51..99 and rows 1..28, so both clamp to its edge.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 20, 10));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 20, 29));
        assert_eq!(
            ws.asked,
            vec![
                Action::InputTo { node: b, bytes: b"\x1b[<32;1;10M".to_vec() },
                Action::InputTo { node: b, bytes: b"\x1b[<0;1;27m".to_vec() },
            ]
        );

        // Released over the sidebar, it is still the pane's, not a row click.
        let (mut ws, mut ui, _a, b) = with_sidebar(shown(View::Workspace));
        OutputSink::output(&*ws.terms, "%2", b"\x1b[?1002h\x1b[?1006h");
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 80, 10));
        ws.asked.clear();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 5, 2));
        assert_eq!(ws.asked, vec![Action::InputTo { node: b, bytes: b"\x1b[<0;1;2m".to_vec() }]);
    }

    #[test]
    fn a_wheel_scroll_reaches_the_program_too() {
        let (mut ws, mut ui, a, _b) = two_panes();
        wants_mouse(&ws, "%1");
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 10, 5));
        assert_eq!(ws.asked.len(), 1);
        match &ws.asked[0] {
            Action::InputTo { node, bytes } => {
                assert_eq!(*node, a);
                assert_eq!(bytes, b"\x1b[<64;10;5M");
            }
            other => panic!("expected the scroll to be forwarded, got {other:?}"),
        }
    }

    #[test]
    fn a_wheel_over_any_header_scrolls_the_focused_pane() {
        let (mut ws, mut ui, a, b) = two_panes();
        wants_mouse(&ws, "%1");
        wants_mouse(&ws, "%2");
        assert_eq!(ws.tree.focused_leaf(), Some(b));
        let wheel_went_to = |ws: &TestWs| match ws.asked.as_slice() {
            [Action::InputTo { node, bytes }] if bytes.starts_with(b"\x1b[<64;") => Some(*node),
            _ => None,
        };

        // The unfocused pane's own title row.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 10, 0));
        assert_eq!(wheel_went_to(&ws), Some(b), "got {:?}", ws.asked);
        ws.asked.clear();

        // A tab strip, whose tabs start two columns in from the stroke they
        // hang on: ` left` is 2..7, the join 7..12 and ` right` 12..18.
        ws.tree.retype(a, Layout::Tabbed);
        ui.rects.clear();
        ws.tree.layout_into(ui.areas.body, &mut ui.rects);
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 14, 0));
        assert_eq!(wheel_went_to(&ws), Some(b), "got {:?}", ws.asked);
    }

    #[test]
    fn a_press_a_program_cannot_be_told_about_does_not_become_a_selection() {
        // The original report form cannot name a column past 223, so
        // `encode_mouse` sends nothing there. Reading that as "the program did
        // not ask for the mouse" started a ttree-tile text selection inside a
        // pane that was tracking the mouse, so the same pane behaved one way
        // on its left and another on its right.
        let (mut ws, mut ui, a, _b) = two_panes_wide(600);
        OutputSink::output(&*ws.terms, "%1", b"\x1b[?1000h");
        // Column 240 of the left pane is local column 239, past the 223 that
        // form can name.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 240, 10));
        assert!(ui.selection.is_none(), "the pane's own press started a selection");
        // Nothing wrong is sent either: a report that cannot be named is not
        // sent at all, rather than sent with the wrong column.
        assert_eq!(ws.asked, vec![Action::FocusNode(a)]);

        // Inside what it can name, the same press still reaches the program.
        ws.asked.clear();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 40, 10));
        assert!(ui.selection.is_none());
        assert!(
            matches!(ws.asked.as_slice(), [Action::FocusNode(_), Action::InputTo { .. }]),
            "{:?}",
            ws.asked
        );
    }

    #[test]
    fn a_run_of_notches_reaches_the_program_as_one_write() {
        // A touch scroll sends notches faster than they can be handled one at
        // a time: each was its own report and its own `send-keys`, and the
        // tail of a flick arrived long after the finger had stopped.
        let (mut ws, mut ui, _a, b) = two_panes();
        wants_mouse(&ws, "%2");
        on_mouse_n(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 70, 10), 3);

        // Three reports, byte for byte what three separate notches sent, in
        // one write: the program reads the same stream, and cannot be handed
        // half a report while the next one is on its way.
        let one = b"\x1b[<64;20;10M";
        let mut expected = Vec::new();
        for _ in 0..3 {
            expected.extend_from_slice(one);
        }
        assert_eq!(ws.asked, vec![Action::InputTo { node: b, bytes: expected }]);
    }

    #[test]
    fn a_run_of_notches_over_a_plain_pane_is_one_step_of_its_history() {
        // One capture is out at a time and a step meanwhile is dropped, so a
        // burst of notches used to scroll about as far as a single one.
        let (mut ws, mut ui, a, _b) = two_panes();
        on_mouse_n(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 10, 5), 4);
        assert_eq!(
            ws.asked,
            vec![Action::ScrollHistory { node: a, lines: 4 * crate::history::STEP }]
        );
        assert!(ui.dirty, "the view has to be drawn again");
    }

    #[test]
    fn a_burst_is_taken_whole_and_what_follows_it_still_lands() {
        let (mut ws, mut ui, _a, b) = two_panes();
        wants_mouse(&ws, "%2");
        let (tx, mut rx) = mpsc::unbounded_channel();
        for _ in 0..4 {
            tx.send(Event::Mouse(mouse(MouseEventKind::ScrollUp, 70, 10))).unwrap();
        }
        // The event that ends the run: it cannot be put back, so it has to be
        // handled here, in order, rather than dropped.
        tx.send(Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE))).unwrap();
        let first = rx.try_recv().expect("the first notch");

        let mut area = Rect::new(0, 0, 100, 30);
        handle_input(&mut ws, &mut ui, first, &mut rx, &mut area);

        match ws.asked.as_slice() {
            [Action::InputTo { node, bytes }] => {
                assert_eq!(*node, b);
                assert_eq!(bytes.len(), b"\x1b[<64;20;10M".len() * 4, "four notches, one write");
            }
            other => panic!("expected one write for the burst, got {other:?}"),
        }
        assert!(ui.quit, "the key after the burst was dropped");
    }

    #[test]
    fn only_the_same_notch_merges() {
        let up = |col, row| Event::Mouse(mouse(MouseEventKind::ScrollUp, col, row));
        assert!(same_notch(&up(10, 5), &up(10, 5)));
        // A different pane, the other direction, or anything that is not a
        // wheel: each is its own event, with its own place to land.
        assert!(!same_notch(&up(10, 5), &up(70, 5)));
        assert!(!same_notch(&up(10, 5), &up(10, 6)));
        assert!(!same_notch(&up(10, 5), &Event::Mouse(mouse(MouseEventKind::ScrollDown, 10, 5))));
        assert!(!same_notch(
            &up(10, 5),
            &Event::Mouse(mouse(MouseEventKind::Down(MouseButton::Left), 10, 5))
        ));
        assert!(!same_notch(
            &up(10, 5),
            &Event::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE))
        ));
    }

    #[test]
    fn a_wheel_over_a_pane_that_did_not_ask_for_the_mouse_scrolls_its_history() {
        // Over a shell or a build log the wheel used to do nothing at all.
        let (mut ws, mut ui, a, b) = two_panes();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 10, 5));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollDown, 10, 5));
        assert_eq!(
            ws.asked,
            vec![
                Action::ScrollHistory { node: a, lines: crate::history::STEP },
                Action::ScrollHistory { node: a, lines: -crate::history::STEP },
            ]
        );
        assert!(ui.dirty, "the view has to be drawn again");

        // Over a header it is the focused pane's history, as a forwarded
        // wheel would have been.
        ws.asked.clear();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 10, 0));
        assert_eq!(ws.asked, vec![Action::ScrollHistory { node: b, lines: crate::history::STEP }]);

        // Once the program asks for the mouse, the wheel is its own again.
        wants_mouse(&ws, "%1");
        ws.asked.clear();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 10, 5));
        assert!(matches!(ws.asked.as_slice(), [Action::InputTo { node, .. }] if *node == a));
    }

    #[test]
    fn entering_a_scrolled_back_pane_goes_back_to_its_live_screen() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        ws.terms.aim_history("%2", 3, 100, 27, 48);
        ws.terms.fill_history("%2", 3, 27, 48, Some(b"old"));
        assert_eq!(ws.terms.history_offset("%2"), Some(3));
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.mode, Mode::Interactive);
        assert_eq!(ws.terms.history_offset("%2"), None, "typing is about the live screen");
    }

    /// Swap the workspace's screens for ones whose clipboard writes are
    /// collected instead of written at the terminal running the tests.
    fn collect_clipboard(ws: &mut TestWs) -> Arc<Mutex<Vec<Vec<u8>>>> {
        let copied = Arc::new(Mutex::new(Vec::new()));
        let sink = copied.clone();
        ws.terms = Terms::with_clipboard(Box::new(move |payload: &[u8]| {
            sink.lock().unwrap().push(payload.to_vec());
        }));
        ws.terms.ensure("%1", 27, 48);
        ws.terms.ensure("%2", 27, 48);
        copied
    }

    #[test]
    fn a_drag_inside_a_pane_that_did_not_ask_for_the_mouse_selects_and_copies_on_release() {
        use crate::copy::Selection;
        use ttree_core::input::osc52_payload;
        let (mut ws, mut ui, a, _b) = two_panes();
        let copied = collect_clipboard(&mut ws);
        OutputSink::output(&*ws.terms, "%1", b"hello world\r\nsecond line");

        // The left pane's content starts at column 1, row 1.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
        assert_eq!(ui.selection, Some(Selection { id: a, anchor: (0, 0), head: (0, 0) }));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 5, 1));
        assert_eq!(ui.selection.map(|s| s.head), Some((4, 0)));
        assert!(copied.lock().unwrap().is_empty(), "nothing is copied before the button is up");
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 5, 2));
        assert_eq!(*copied.lock().unwrap(), vec![osc52_payload("hello world\nsecon")]);
        assert_eq!(ws.asked, vec![Action::FocusNode(a)], "the program and tmux heard nothing");
        assert!(ws.notes.last().is_some_and(|n| n.contains("copied")), "{:?}", ws.notes);
        // What was copied stays highlighted until the next key.
        assert!(ui.selection.is_some());
        press(&mut ws, &mut ui, KeyCode::Char('j'));
        assert_eq!(ui.selection, None);

        // Or the next click, and a click alone selects and copies nothing.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 3, 1));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 3, 1));
        assert!(ui.selection.is_some());
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 70, 10));
        // The press may start a selection of its own there, but nothing of the
        // old one is left.
        assert!(
            !ui.selection.is_some_and(|s| s.id == a || !s.is_click()),
            "a click elsewhere clears it: {:?}",
            ui.selection
        );
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 70, 10));
        assert_eq!(ui.selection, None);
        assert_eq!(copied.lock().unwrap().len(), 2, "the click copied something");

        // A drag past the pane's edge still selects in the pane it began in.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 7, 1));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 80, 1));
        assert_eq!(ui.selection.map(|s| (s.id, s.head)), Some((a, (47, 0))));
    }

    #[test]
    fn a_drag_in_a_program_that_asked_for_the_mouse_is_its_own_not_a_selection() {
        let (mut ws, mut ui, _a, b) = two_panes();
        let copied = collect_clipboard(&mut ws);
        OutputSink::output(&*ws.terms, "%2", b"text\x1b[?1002h\x1b[?1006h");
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 52, 1));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 55, 1));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 55, 1));
        assert_eq!(ui.selection, None);
        assert!(copied.lock().unwrap().is_empty());
        let sent =
            ws.asked.iter().filter(|a| matches!(a, Action::InputTo { node, .. } if *node == b));
        assert_eq!(
            sent.count(),
            3,
            "press, drag and release all reach the program: {:?}",
            ws.asked
        );
    }

    #[test]
    fn a_drag_on_the_boundary_resizes_instead_of_reaching_a_pane() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        wants_mouse(&ws, "%1");
        wants_mouse(&ws, "%2");
        let root = ws.tree.root;

        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 50, 12));
        assert!(
            matches!(ui.drag, Some(Drag::Border { container, index: 0, .. }) if container == root)
        );
        assert!(ws.asked.is_empty(), "grabbing a border must not touch a pane");
        // The panes either side are queued to be frozen, so the drag animates
        // captured cells instead of resizing live PTYs.
        assert_eq!(ui.freeze.len(), 2);

        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 30, 12));
        match ws.asked.last() {
            Some(Action::SetSplit { container, index, share }) => {
                assert_eq!(*container, root);
                assert_eq!(*index, 0);
                assert!((*share - 0.3).abs() < 0.05, "share was {share}");
            }
            other => panic!("expected a split change, got {other:?}"),
        }

        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 30, 12));
        assert!(ui.drag.is_none(), "the drag should be over");
        assert!(ui.freeze.is_empty());
    }

    #[test]
    fn dragging_a_pane_by_its_chrome_re_parents_it() {
        let (mut ws, mut ui, a, b) = two_panes();
        // The right pane's top border is chrome, so it is the drag handle.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 75, 0));
        assert_eq!(ws.asked, vec![Action::FocusNode(b)]);
        assert!(matches!(ui.drag, Some(Drag::Pane { id, over: None }) if id == b));
        ws.asked.clear();

        // Over the middle of the left pane: join its group.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 25, 15));
        assert!(
            matches!(ui.drag, Some(Drag::Pane { over: Some((target, Zone::Center)), .. }) if target == a)
        );
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 25, 15));
        assert_eq!(
            ws.asked,
            vec![Action::ReparentIntoGroup { id: b, target: a, layout: Layout::Tabbed }]
        );
        assert!(ui.drag.is_none());
    }

    #[test]
    fn dropping_on_an_edge_splits_that_way_instead() {
        let (mut ws, mut ui, a, b) = two_panes();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 75, 0));
        ws.asked.clear();
        // The bottom third of the left pane.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 25, 27));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 25, 27));
        assert_eq!(
            ws.asked,
            vec![Action::ReparentBeside { id: b, target: a, layout: Layout::SplitV, after: true }]
        );
    }

    #[test]
    fn alt_drag_inside_a_pane_moves_it_but_a_plain_drag_does_not() {
        let (mut ws, mut ui, _a, b) = two_panes();
        wants_mouse(&ws, "%2");
        // Plain press inside the pane: a selection for the program, not a move.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 70, 10));
        assert!(ui.drag.is_none(), "a plain drag inside a pane belongs to the program");

        // With Alt held, the same press starts a re-parent, as in i3.
        let mut m = mouse(MouseEventKind::Down(MouseButton::Left), 70, 10);
        m.modifiers = KeyModifiers::ALT;
        on_mouse(&mut ws, &mut ui, m);
        assert!(matches!(ui.drag, Some(Drag::Pane { id, .. }) if id == b));
    }

    #[test]
    fn clicking_a_tab_selects_it() {
        let (mut ws, mut ui, a, b) = two_panes();
        ws.tree.retype(a, Layout::Tabbed);
        ui.rects.clear();
        ws.tree.layout_into(ui.areas.body, &mut ui.rects);
        // Tabs are packed from the left, two columns in from the stroke the
        // strip hangs on: ` left` is columns 2..7, then the join, then
        // ` right` from 12.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 14, 0));
        assert_eq!(ws.asked, vec![Action::FocusNode(b)]);
    }

    #[test]
    fn a_clicked_switch_animates_the_revealed_pane_once_it_is_laid_out() {
        let (mut ws, mut ui, a, b) = two_panes();
        ui.fx = Animations::new();
        ws.tree.retype(a, Layout::Tabbed);
        ui.rects.clear();
        ws.tree.layout_into(ui.areas.body, &mut ui.rects);
        // ` left` is columns 2..7 and ` right` 12..18, packed from the left
        // two columns in from the stroke the strip hangs on.
        let (hidden, column) = if is_shown(&ui.rects, a) { (b, 14) } else { (a, 3) };
        let visible = if hidden == a { b } else { a };

        // The title already showing: nothing to animate.
        let other_column = if column == 14 { 3 } else { 14 };
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), other_column, 0));
        assert_eq!(ws.asked, vec![Action::FocusNode(visible)]);
        assert!(ui.switching.is_none());

        // The hidden one waits for a layout that shows it, and only then runs.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), column, 0));
        assert!(matches!(ui.switching, Some((_, child, _)) if child == hidden));
        land_switch(&ws, &mut ui);
        assert!(!ui.fx.is_running(), "the old layout must not be animated");
        assert!(ui.switching.is_some());

        ws.tree.focus(hidden);
        ui.rects.clear();
        ws.tree.layout_into(ui.areas.body, &mut ui.rects);
        land_switch(&ws, &mut ui);
        assert!(ui.switching.is_none());
        assert!(ui.fx.is_running());
    }

    #[test]
    fn a_switch_that_never_lands_is_dropped() {
        let (mut ws, mut ui, a, b) = two_panes();
        ws.tree.retype(a, Layout::Tabbed);
        ui.switching = Some((ws.tree.root, b, Instant::now() - SWITCH_WAIT * 2));
        land_switch(&ws, &mut ui);
        assert!(ui.switching.is_none());
    }

    #[test]
    fn page_keys_go_to_the_focused_pane_without_entering_it() {
        let (mut ws, mut ui, _a, b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::PageUp);
        press(&mut ws, &mut ui, KeyCode::PageDown);
        assert_eq!(ui.mode, Mode::Normal, "paging must not switch modes");
        assert_eq!(
            ws.asked,
            vec![
                Action::InputTo { node: b, bytes: b"\x1b[5~".to_vec() },
                Action::InputTo { node: b, bytes: b"\x1b[6~".to_vec() },
            ]
        );
    }

    #[test]
    fn shift_enter_inside_a_pane_is_a_newline_not_a_submit() {
        let (mut ws, mut ui, _a, b) = two_panes();
        ui.mode = Mode::Interactive;
        on_key(&mut ws, &mut ui, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        on_key(&mut ws, &mut ui, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            ws.asked,
            vec![
                Action::InputTo { node: b, bytes: b"\n".to_vec() },
                Action::InputTo { node: b, bytes: b"\r".to_vec() },
            ]
        );
    }

    fn shift(ws: &mut TestWs, ui: &mut UiState, c: char) {
        on_key(ws, ui, KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT));
    }

    #[test]
    fn capital_s_asks_for_a_name_and_saves_under_it() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        shift(&mut ws, &mut ui, 'S');
        assert!(ws.asked.is_empty(), "nothing is saved before it has a name");
        let prompt = ui.prompt.as_ref().expect("a name prompt");
        assert_eq!(prompt.input, Workspace::session(&ws), "it starts from the session's name");
        for _ in 0..prompt.input.len() {
            press(&mut ws, &mut ui, KeyCode::Backspace);
        }
        for c in "deep work".chars() {
            press(&mut ws, &mut ui, KeyCode::Char(c));
        }
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::SaveSnapshot("deep work".into())]);
    }

    /// A snapshots directory of its own, with two saved snapshots.
    fn with_snapshots(ui: &mut UiState, tree: &crate::tree::Tree) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ttree-app-snaps-{}", crate::restore::new_key()));
        let prefs = sidebar::Prefs::default();
        for name in ["older", "newer"] {
            let snap = crate::persist::to_snapshot(tree, name, "s", prefs.clone());
            crate::persist::save(&crate::persist::snapshot_file(&dir, name), &snap).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
        ui.snapshot_dir = Some(dir.clone());
        dir
    }

    #[test]
    fn capital_r_lists_snapshots_to_pick_one_and_restoring_asks() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        let dir = with_snapshots(&mut ui, &ws.tree);
        shift(&mut ws, &mut ui, 'R');
        assert_eq!(ui.sidebar.view, View::Snapshots);
        let rows = sidebar_rows(&ws, &ui);
        let names: Vec<&str> = rows.iter().map(|r| r.label.split("  ").next().unwrap()).collect();
        assert_eq!(names, vec!["newer", "older"], "newest first");
        assert_eq!(sidebar_selected(&ws, &ui, &rows), Some(0));

        // j moves; Enter asks; only y restores, and nothing else happened on the way.
        press(&mut ws, &mut ui, KeyCode::Char('j'));
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert!(ws.asked.is_empty(), "restoring starts programs, so it has to ask first");
        let question = ui.confirm.as_ref().map(|(q, _)| q.clone()).unwrap_or_default();
        assert!(question.contains("older"), "{question}");
        press(&mut ws, &mut ui, KeyCode::Char('y'));
        assert_eq!(ws.asked, vec![Action::RestoreSnapshot("older".into())]);

        // Esc goes back to the workspace.
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert_eq!(ui.sidebar.view, View::Workspace);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn x_in_the_snapshots_view_deletes_a_snapshot_not_a_pane() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        let dir = with_snapshots(&mut ui, &ws.tree);
        shift(&mut ws, &mut ui, 'R');
        press(&mut ws, &mut ui, KeyCode::Char('x'));
        let question = ui.confirm.as_ref().map(|(q, _)| q.clone()).unwrap_or_default();
        assert!(question.contains("newer") && question.contains("snapshot"), "{question}");
        press(&mut ws, &mut ui, KeyCode::Char('y'));
        assert_eq!(ws.asked, vec![Action::DeleteSnapshot("newer".into())]);
        // Gone from the list at once, with the cursor on what is left.
        let rows = sidebar_rows(&ws, &ui);
        assert_eq!(rows.len(), 1);
        assert_eq!(sidebar_selected(&ws, &ui, &rows), Some(0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn it_starts_in_normal_mode_where_keys_are_commands() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        assert_eq!(ui.mode, Mode::Normal);
        press(&mut ws, &mut ui, KeyCode::Char('h'));
        assert_eq!(ws.asked, vec![Action::FocusDir(crate::tree::Direction::Left)]);
        ws.asked.clear();
        // Nothing unbound is typed into a pane from normal mode.
        press(&mut ws, &mut ui, KeyCode::Char('z'));
        ctrl(&mut ws, &mut ui, 'z');
        assert!(ws.asked.is_empty(), "normal mode typed into a pane: {:?}", ws.asked);
    }

    #[test]
    fn enter_types_into_the_pane_and_prefix_d_comes_back() {
        let (mut ws, mut ui, _a, b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.mode, Mode::Interactive);
        assert!(ws.asked.is_empty(), "entering a pane is not itself a keystroke");

        // Now keys go to the pane, control keys included.
        press(&mut ws, &mut ui, KeyCode::Char('x'));
        ctrl(&mut ws, &mut ui, 'c');
        assert_eq!(
            ws.asked,
            vec![
                Action::InputTo { node: b, bytes: b"x".to_vec() },
                Action::InputTo { node: b, bytes: vec![0x03] }
            ]
        );
        ws.asked.clear();

        // The default prefix is C-b; `prefix d` goes back, like ttree's preview.
        ctrl(&mut ws, &mut ui, 'b');
        assert_eq!(ui.mode, Mode::Prefix);
        press(&mut ws, &mut ui, KeyCode::Char('d'));
        assert_eq!(ui.mode, Mode::Normal);
        assert!(ws.asked.is_empty());
    }

    #[test]
    fn the_prefix_runs_one_command_and_stays_in_the_pane() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        ui.mode = Mode::Interactive;
        ctrl(&mut ws, &mut ui, 'b');
        press(&mut ws, &mut ui, KeyCode::Char('h'));
        assert_eq!(ws.asked, vec![Action::FocusDir(crate::tree::Direction::Left)]);
        assert_eq!(ui.mode, Mode::Interactive, "one command, then back to typing");
    }

    #[test]
    fn the_prefix_is_only_reserved_inside_a_pane() {
        // In normal mode C-b is nothing in particular, so it must not start a
        // prefix sequence that swallows the next key.
        let (mut ws, mut ui, _a, _b) = two_panes();
        ctrl(&mut ws, &mut ui, 'b');
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn a_doubled_prefix_sends_one_through_to_the_pane() {
        let (mut ws, mut ui, _a, b) = two_panes();
        ui.mode = Mode::Interactive;
        ctrl(&mut ws, &mut ui, 'b');
        ctrl(&mut ws, &mut ui, 'b');
        assert_eq!(ui.mode, Mode::Interactive);
        assert_eq!(
            ws.asked,
            vec![Action::InputTo { node: b, bytes: vec![0x02] }],
            "a nested tmux needs its prefix to get through"
        );
    }

    #[test]
    fn alt_chords_inside_a_pane_are_typed_not_run() {
        let (mut ws, mut ui, _a, b) = two_panes();
        ui.mode = Mode::Interactive;
        // Alt+b is backward-word in the shell; Alt+q used to quit ttree-tile.
        on_key(&mut ws, &mut ui, KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
        on_key(&mut ws, &mut ui, KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        assert!(!ui.quit);
        assert_eq!(
            ws.asked,
            vec![
                Action::InputTo { node: b, bytes: b"\x1bb".to_vec() },
                Action::InputTo { node: b, bytes: b"\x1bq".to_vec() },
            ]
        );
        assert_eq!(ui.mode, Mode::Interactive);
    }

    #[test]
    fn the_prefix_before_a_key_with_no_command_reaches_the_pane_with_it() {
        let (mut ws, mut ui, _a, b) = two_panes();
        ui.mode = Mode::Interactive;
        // A key the prefix has no command for goes through as prefix then key,
        // as ttree's preview sends it, so a nested tmux still gets `prefix c`.
        ctrl(&mut ws, &mut ui, 'b');
        press(&mut ws, &mut ui, KeyCode::Char('z'));
        ctrl(&mut ws, &mut ui, 'b');
        ctrl(&mut ws, &mut ui, 'a');
        assert_eq!(
            ws.asked,
            vec![
                Action::InputTo { node: b, bytes: vec![0x02, b'z'] },
                Action::InputTo { node: b, bytes: vec![0x02, 0x01] },
            ]
        );
        assert_eq!(ui.mode, Mode::Interactive);
    }

    #[test]
    fn prompts_take_plain_characters_and_single_line_pastes() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        let mut area = Rect::new(0, 0, 100, 30);
        press(&mut ws, &mut ui, KeyCode::Char('i'));
        press(&mut ws, &mut ui, KeyCode::Char('@'));
        // A chord is not a letter: C-w and M-b must not type `w` and `b`.
        ctrl(&mut ws, &mut ui, 'w');
        on_key(&mut ws, &mut ui, KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
        // A pasted line break would end up inside a window name.
        handle_event(&mut ws, &mut ui, Event::Paste("1\r\n2\n".into()), &mut area);
        assert_eq!(ui.prompt.as_ref().unwrap().input, "@12");
        // Shifted characters are still just characters.
        on_key(&mut ws, &mut ui, KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT));
        assert_eq!(ui.prompt.as_ref().unwrap().input, "@12X");
        assert!(ws.asked.is_empty());
    }

    #[test]
    fn closing_asks_first_and_only_yes_closes() {
        let (mut ws, mut ui, _a, b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char('x'));
        assert!(ui.confirm.is_some(), "closing kills a process, so it asks");
        assert!(ws.asked.is_empty());
        // Anything but yes cancels.
        press(&mut ws, &mut ui, KeyCode::Char('n'));
        assert!(ui.confirm.is_none());
        assert!(ws.asked.is_empty());

        press(&mut ws, &mut ui, KeyCode::Char('x'));
        press(&mut ws, &mut ui, KeyCode::Char('y'));
        assert_eq!(ws.asked, vec![Action::CloseNode(b)]);
    }

    #[test]
    fn q_quits_from_normal_mode_but_is_typed_inside_a_pane() {
        let (mut ws, mut ui, _a, b) = two_panes();
        ui.mode = Mode::Interactive;
        press(&mut ws, &mut ui, KeyCode::Char('q'));
        assert!(!ui.quit);
        assert_eq!(ws.asked, vec![Action::InputTo { node: b, bytes: b"q".to_vec() }]);
        ui.mode = Mode::Normal;
        press(&mut ws, &mut ui, KeyCode::Char('q'));
        assert!(ui.quit);
    }

    #[test]
    fn the_import_prompt_collects_a_window_and_asks_for_it() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char('i'));
        assert!(ui.prompt.is_some());
        for c in "@7".chars() {
            press(&mut ws, &mut ui, KeyCode::Char(c));
        }
        assert!(ws.asked.is_empty(), "nothing should happen until it is confirmed");
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Import("@7".into())]);
        assert!(ui.prompt.is_none());

        // Escape abandons it.
        press(&mut ws, &mut ui, KeyCode::Char('i'));
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert!(ui.prompt.is_none());
    }

    #[test]
    fn comma_renames_the_focused_pane_starting_from_its_name() {
        let (mut ws, mut ui, _a, b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char(','));
        let prompt = ui.prompt.as_ref().expect("a rename prompt");
        assert_eq!(prompt.input, "right", "it starts from the current name");
        assert!(ws.asked.is_empty());
        for _ in 0.."right".len() {
            press(&mut ws, &mut ui, KeyCode::Backspace);
        }
        for c in "build logs".chars() {
            press(&mut ws, &mut ui, KeyCode::Char(c));
        }
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Rename { node: b, name: "build logs".into() }]);
        assert!(ui.prompt.is_none());

        // Emptied and confirmed: naming goes back to tmux.
        ws.asked.clear();
        press(&mut ws, &mut ui, KeyCode::Char(','));
        for _ in 0.."right".len() {
            press(&mut ws, &mut ui, KeyCode::Backspace);
        }
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Rename { node: b, name: String::new() }]);

        // Escape changes nothing.
        ws.asked.clear();
        press(&mut ws, &mut ui, KeyCode::Char(','));
        press(&mut ws, &mut ui, KeyCode::Char('x'));
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert!(ws.asked.is_empty());
        assert!(ui.prompt.is_none());
    }

    #[test]
    fn the_import_prompt_still_imports_after_a_rename_prompt() {
        // The prompt's purpose is set each time one opens, so the last rename
        // cannot leak into the next import.
        let (mut ws, mut ui, _a, _b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char(','));
        press(&mut ws, &mut ui, KeyCode::Esc);
        press(&mut ws, &mut ui, KeyCode::Char('i'));
        for c in "@9".chars() {
            press(&mut ws, &mut ui, KeyCode::Char(c));
        }
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Import("@9".into())]);
    }

    #[test]
    fn clicking_the_mode_label_switches_modes() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        // The bar is the last row of the 100x30 terminal; the label starts at
        // its left edge.
        let click = |ws: &mut TestWs, ui: &mut UiState| {
            on_mouse(ws, ui, mouse(MouseEventKind::Down(MouseButton::Left), 3, 29))
        };
        click(&mut ws, &mut ui);
        assert_eq!(ui.mode, Mode::Interactive, "normal to interactive, as Enter");
        click(&mut ws, &mut ui);
        assert_eq!(ui.mode, Mode::Normal, "and back, as prefix d");
        assert!(ws.asked.is_empty(), "switching modes sends nothing to a pane");

        // Out of resize mode, back to where resizing started.
        ui.mode = Mode::Interactive;
        ui.resize_from = Mode::Interactive;
        ui.mode = Mode::Resize;
        click(&mut ws, &mut ui);
        assert_eq!(ui.mode, Mode::Interactive);

        // The rest of the bar is not the label.
        ui.mode = Mode::Normal;
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 40, 29));
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn an_empty_workspace_has_no_pane_to_switch_into() {
        let (mut ws, mut ui, a, b) = two_panes();
        ws.tree.close(a);
        ws.tree.close(b);
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 3, 29));
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn resize_mode_returns_to_the_mode_it_came_from() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char('r'));
        assert_eq!(ui.mode, Mode::Resize);
        press(&mut ws, &mut ui, KeyCode::Char('l'));
        assert!(matches!(ws.asked.last(), Some(Action::Resize { .. })));
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert_eq!(ui.mode, Mode::Normal);

        // Entered from inside a pane with the prefix, it goes back to the pane.
        ui.mode = Mode::Interactive;
        ctrl(&mut ws, &mut ui, 'b');
        press(&mut ws, &mut ui, KeyCode::Char('r'));
        assert_eq!(ui.mode, Mode::Resize);
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert_eq!(ui.mode, Mode::Interactive);
        ws.asked.clear();
        press(&mut ws, &mut ui, KeyCode::Char('z'));
        assert!(matches!(ws.asked.last(), Some(Action::InputTo { .. })));
    }

    #[test]
    fn toggling_the_split_flips_the_focused_container() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char('e'));
        assert_eq!(ws.asked, vec![Action::Retype(Layout::SplitV)]);
    }

    #[test]
    fn help_opens_and_the_next_key_closes_it_without_doing_anything_else() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char('?'));
        assert!(ui.show_help);
        press(&mut ws, &mut ui, KeyCode::Char('h'));
        assert!(!ui.show_help);
        assert!(ws.asked.is_empty(), "the key that closed help must not also act");
    }

    #[test]
    fn a_paste_event_is_asked_for_and_its_text_typed_like_any_paste() {
        // Ghostty or kitty with paste events on: the paste is an offer, ttree
        // asks for the text with the offer's password, and the text then goes
        // where a bracketed paste would.
        let (mut ws, mut ui, _a, b) = two_panes();
        let mut area = Rect::new(0, 0, 100, 30);
        ui.mode = Mode::Interactive;
        let mark = crate::paste::MARK;
        let list = ttree_core::base64::encode(b"text/plain\n");
        for body in [
            "type=read:status=OK:pw=c2VjcmV0MTIz".to_string(),
            format!("type=read:status=DATA:mime=Lg==:pw=c2VjcmV0MTIz;{list}"),
            "type=read:status=DONE:pw=c2VjcmV0MTIz".to_string(),
        ] {
            handle_event(&mut ws, &mut ui, Event::Paste(format!("{mark}{body}")), &mut area);
        }
        assert!(ws.asked.is_empty(), "nothing is typed before the text arrives");
        assert_eq!(
            ui.to_terminal,
            "\x1b]5522;type=read:pw=c2VjcmV0MTIz:name=UGFzdGUgZXZlbnQ=;dGV4dC9wbGFpbg==\x1b\\"
        );
        for body in [
            "type=read:status=OK",
            "type=read:status=DATA:mime=dGV4dC9wbGFpbg==;dHdvIHdvcmRz",
            "type=read:status=DONE",
        ] {
            handle_event(&mut ws, &mut ui, Event::Paste(format!("{mark}{body}")), &mut area);
        }
        assert_eq!(ws.asked, vec![Action::InputTo { node: b, bytes: b"two words".to_vec() }]);
    }

    #[test]
    fn a_paste_reaches_a_pane_only_in_interactive_mode() {
        let (mut ws, mut ui, _a, b) = two_panes();
        let mut area = Rect::new(0, 0, 100, 30);
        handle_event(&mut ws, &mut ui, Event::Paste("two words".into()), &mut area);
        assert!(ws.asked.is_empty(), "a paste in normal mode must not type into a pane");
        ui.mode = Mode::Interactive;
        handle_event(&mut ws, &mut ui, Event::Paste("two words".into()), &mut area);
        assert_eq!(ws.asked, vec![Action::InputTo { node: b, bytes: b"two words".to_vec() }]);
        // Into an open prompt, a paste fills the prompt.
        ws.asked.clear();
        ui.mode = Mode::Normal;
        press(&mut ws, &mut ui, KeyCode::Char('i'));
        handle_event(&mut ws, &mut ui, Event::Paste("@12".into()), &mut area);
        assert_eq!(ui.prompt.as_ref().unwrap().input, "@12");
        assert!(ws.asked.is_empty());
    }

    #[test]
    fn a_paste_is_bracketed_only_for_a_program_that_enabled_it() {
        // Pasting into nvim without the markers autoindented every line into a
        // staircase.
        let (mut ws, mut ui, a, b) = two_panes();
        let mut area = Rect::new(0, 0, 100, 30);
        ui.mode = Mode::Interactive;
        OutputSink::output(&*ws.terms, "%2", b"\x1b[?2004h");
        handle_event(&mut ws, &mut ui, Event::Paste("if x:\r\n    y".into()), &mut area);
        assert_eq!(
            ws.asked,
            vec![Action::InputTo { node: b, bytes: b"\x1b[200~if x:\r\n    y\x1b[201~".to_vec() }]
        );

        // The other pane never asked, so line breaks arrive as newlines.
        ws.asked.clear();
        ws.tree.focus(a);
        handle_event(&mut ws, &mut ui, Event::Paste("one\r\ntwo\r".into()), &mut area);
        assert_eq!(ws.asked, vec![Action::InputTo { node: a, bytes: b"one\ntwo\n".to_vec() }]);
    }

    #[test]
    fn a_resize_event_updates_the_area_the_tree_is_laid_out_in() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        let mut area = Rect::new(0, 0, 100, 30);
        handle_event(&mut ws, &mut ui, Event::Resize(60, 20), &mut area);
        assert_eq!(area, Rect::new(0, 0, 60, 20));
        ui.place(area);
        assert_eq!(ui.areas.body, Rect::new(0, 0, 60, 19));
    }

    // ---- the sidebar ----

    fn shown(view: View) -> sidebar::Prefs {
        sidebar::Prefs { visible: true, width: 30, view, ..sidebar::Prefs::default() }
    }

    #[test]
    fn the_sidebar_takes_the_left_columns_and_the_panes_the_rest() {
        let (_ws, ui, a, b) = with_sidebar(shown(View::Workspace));
        assert_eq!(ui.areas.sidebar, Some(Rect::new(0, 0, 30, 29)));
        assert_eq!(ui.areas.body, Rect::new(30, 0, 70, 29));
        // The panes are laid out in what is left, starting after the divider.
        assert_eq!(ui.rects[a].x, 30);
        assert_eq!(ui.rects[a].width + ui.rects[b].width, 70);
    }

    #[test]
    fn t_hides_and_shows_it_and_tab_swaps_its_view() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        press(&mut ws, &mut ui, KeyCode::Char('t'));
        assert!(!ui.sidebar.visible);
        press(&mut ws, &mut ui, KeyCode::Char('t'));
        assert!(ui.sidebar.visible);
        press(&mut ws, &mut ui, KeyCode::Tab);
        assert_eq!(ui.sidebar.view, View::Sessions);
        assert!(ui.server_stale, "switching to sessions fetches a fresh server tree");
        press(&mut ws, &mut ui, KeyCode::Tab);
        assert_eq!(ui.sidebar.view, View::Workspace);
        // Tab on a hidden sidebar brings it back as well as swapping.
        ui.sidebar.visible = false;
        press(&mut ws, &mut ui, KeyCode::Tab);
        assert!(ui.sidebar.visible);
    }

    #[test]
    fn less_and_greater_than_narrow_and_widen_the_sidebar() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        let start = ui.sidebar.width;
        press(&mut ws, &mut ui, KeyCode::Char('>'));
        press(&mut ws, &mut ui, KeyCode::Char('>'));
        assert_eq!(ui.sidebar.width, start + 2 * sidebar::STEP);
        press(&mut ws, &mut ui, KeyCode::Char('<'));
        assert_eq!(ui.sidebar.width, start + sidebar::STEP);
        assert!(ws.asked.is_empty(), "the sidebar is local view state, not a workspace change");

        // The panes' area follows once the view is placed again.
        ui.place(Rect::new(0, 0, 100, 30));
        assert_eq!(ui.areas.body.x, start + sidebar::STEP);

        // Hidden, either key brings it back rather than resizing blind.
        press(&mut ws, &mut ui, KeyCode::Char('t'));
        assert!(!ui.sidebar.visible);
        press(&mut ws, &mut ui, KeyCode::Char('<'));
        assert!(ui.sidebar.visible);
        assert_eq!(ui.sidebar.width, start + sidebar::STEP);
    }

    #[test]
    fn sidebar_width_keys_are_typing_inside_a_pane() {
        let (mut ws, mut ui, _a, b) = with_sidebar(shown(View::Workspace));
        ui.mode = Mode::Interactive;
        let start = ui.sidebar.width;
        press(&mut ws, &mut ui, KeyCode::Char('>'));
        assert_eq!(ui.sidebar.width, start);
        assert_eq!(ws.asked, vec![Action::InputTo { node: b, bytes: b">".to_vec() }]);
    }

    #[test]
    fn clicking_a_workspace_row_focuses_that_pane() {
        let (mut ws, mut ui, a, _b) = with_sidebar(shown(View::Workspace));
        // Row 0 is the title; the root container is on screen row 1 and the
        // first pane on row 2.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 5, 2));
        assert_eq!(ws.asked, vec![Action::FocusNode(a)]);
    }

    #[test]
    fn the_edge_can_be_grabbed_from_either_side_of_the_divider() {
        // The divider is column 29 and the first pane's frame is column 30. A
        // press on either, or on the column just inside the sidebar, resizes
        // the sidebar instead of starting to drag the pane by its frame.
        for column in [28u16, 29, 30] {
            let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
            on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), column, 10));
            assert!(ui.dragging_divider, "column {column} should grab the edge");
            assert!(ui.drag.is_none(), "column {column} started a pane drag instead");
            assert!(ws.asked.is_empty(), "column {column} touched a pane: {:?}", ws.asked);
        }
        // Further into the pane, its frame is still its own drag handle.
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 40, 0));
        assert!(!ui.dragging_divider);
        assert!(matches!(ui.drag, Some(Drag::Pane { .. })));
    }

    #[test]
    fn the_edge_moves_by_exactly_as_far_as_the_pointer_did() {
        // Grabbed a column right of the divider and dragged ten columns: the
        // sidebar grows by ten, not eleven.
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 30, 10));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 40, 10));
        assert_eq!(ui.sidebar.width, 40);
        // And from a column left of it.
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 28, 10));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 38, 10));
        assert_eq!(ui.sidebar.width, 40);
    }

    #[test]
    fn dragging_the_sidebar_edge_freezes_the_panes_until_release() {
        let (mut ws, mut ui, a, b) = with_sidebar(shown(View::Workspace));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 29, 10));
        let mut frozen = ui.freeze.clone();
        frozen.sort();
        let mut both = vec![a, b];
        both.sort();
        assert_eq!(frozen, both, "every pane changes width, so every pane freezes");
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 20, 10));
        assert!(ui.dragging_divider);
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 20, 10));
        assert!(!ui.dragging_divider);
        assert!(ui.freeze.is_empty());
    }

    #[test]
    fn dragging_the_divider_resizes_the_sidebar_and_touches_no_pane() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 29, 10));
        assert!(ui.dragging_divider);
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 40, 10));
        assert_eq!(ui.sidebar.width, 41);
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Up(MouseButton::Left), 40, 10));
        assert!(!ui.dragging_divider);
        assert!(ws.asked.is_empty());
        // Never narrower than readable.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 29, 10));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Drag(MouseButton::Left), 1, 10));
        assert_eq!(ui.sidebar.width, sidebar::MIN_WIDTH);
    }

    fn with_server(ui: &mut UiState) {
        ui.server = sidebar::parse_server(
            &[
                "S$0\u{1f}test",
                "S$1\u{1f}kairos",
                "W@1\u{1f}$0\u{1f}left",
                "W@2\u{1f}$0\u{1f}right",
                "W@7\u{1f}$1\u{1f}build",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn in_the_sessions_view_the_movement_keys_browse_instead_of_focusing() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        press(&mut ws, &mut ui, KeyCode::Char('j'));
        assert_eq!(ui.browse.as_deref(), Some("$0"));
        press(&mut ws, &mut ui, KeyCode::Char('j'));
        assert_eq!(ui.browse.as_deref(), Some("@1"));
        assert!(ws.asked.is_empty(), "browsing must not move pane focus");
        // Quit, help and the view swap still work while browsing.
        press(&mut ws, &mut ui, KeyCode::Tab);
        assert_eq!(ui.sidebar.view, View::Workspace);
    }

    #[test]
    fn enter_on_a_window_elsewhere_imports_it() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        ui.browse = Some("@7".into());
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Import("@7".into())]);
        assert_eq!(ui.mode, Mode::Normal, "importing is not typing");
    }

    #[test]
    fn enter_on_an_already_tiled_window_goes_to_it_instead() {
        let (mut ws, mut ui, _a, b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        ui.browse = Some("@2".into());
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::FocusNode(b)]);
        assert_eq!(ui.sidebar.view, View::Workspace);
    }

    #[test]
    fn enter_on_the_window_ttree_tile_runs_in_is_refused_with_a_note() {
        // Importing it would move ttree-tile's own window into its workspace,
        // where it tiles itself drawing itself, as ttree refuses to mirror the
        // session it runs in.
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        ui.server = sidebar::parse_server("S$1\u{1f}kairos\nW@7\u{1f}$1\u{1f}build\u{1f}%30 %31 ");
        ui.own_pane = Some("%31".into());
        ui.browse = Some("@7".into());
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert!(ws.asked.is_empty(), "asked for {:?}", ws.asked);
        assert_eq!(ws.notes.len(), 1, "the refusal says why");

        // Any other window still imports.
        ui.own_pane = Some("%99".into());
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Import("@7".into())]);
    }

    #[test]
    fn sessions_fold_and_left_from_a_window_climbs_to_its_session() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        ui.browse = Some("@7".into());
        press(&mut ws, &mut ui, KeyCode::Char('h'));
        assert_eq!(ui.browse.as_deref(), Some("$1"));
        press(&mut ws, &mut ui, KeyCode::Char('h'));
        assert!(ui.sidebar.collapsed.contains("$1"));
        let rows = sidebar_rows(&ws, &ui);
        assert!(!rows.iter().any(|r| r.id() == "@7"), "a folded session hides its windows");
        press(&mut ws, &mut ui, KeyCode::Char('l'));
        assert!(!ui.sidebar.collapsed.contains("$1"));
        // Escape goes back to the workspace view.
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert_eq!(ui.sidebar.view, View::Workspace);
    }

    // ---- the sidebar filter ----

    fn type_text(ws: &mut TestWs, ui: &mut UiState, text: &str) {
        for c in text.chars() {
            press(ws, ui, KeyCode::Char(c));
        }
    }

    fn row_ids(ws: &TestWs, ui: &UiState) -> Vec<String> {
        sidebar_rows(ws, ui).iter().map(|r| r.id()).collect()
    }

    #[test]
    fn slash_narrows_the_sessions_view_live_and_enter_still_imports() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        press(&mut ws, &mut ui, KeyCode::Char('/'));
        assert_eq!(ui.filter.as_deref(), Some(""));
        assert_eq!(row_ids(&ws, &ui).len(), 5, "a filter just opened hides nothing");

        type_text(&mut ws, &mut ui, "buil");
        assert_eq!(row_ids(&ws, &ui), vec!["$1", "@7"], "the window keeps its session");
        assert_eq!(ui.browse.as_deref(), Some("@7"), "the cursor lands on the match");

        // Letters are the query now, not commands.
        type_text(&mut ws, &mut ui, "xq");
        assert!(!ui.quit && ui.confirm.is_none(), "x and q were typed, not run");
        press(&mut ws, &mut ui, KeyCode::Backspace);
        press(&mut ws, &mut ui, KeyCode::Backspace);
        assert_eq!(ui.filter.as_deref(), Some("buil"));
        // A paste is typing too.
        let mut area = Rect::new(0, 0, 100, 30);
        handle_event(&mut ws, &mut ui, Event::Paste("d".into()), &mut area);
        assert_eq!(ui.filter.as_deref(), Some("build"));
        assert!(ws.asked.is_empty());

        // Enter acts on the selection as it always does here, and the filter
        // stays on, so j/k browse what it narrowed to.
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Import("@7".into())]);
        assert_eq!(ui.filter.as_deref(), Some("build"));
        press(&mut ws, &mut ui, KeyCode::Char('k'));
        assert_eq!(ui.browse.as_deref(), Some("$1"));

        // Esc clears the filter first, and only a second one leaves the view.
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert!(ui.filter.is_none());
        assert_eq!(ui.sidebar.view, View::Sessions);
        assert_eq!(row_ids(&ws, &ui).len(), 5);
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert_eq!(ui.sidebar.view, View::Workspace);
    }

    #[test]
    fn a_workspace_filter_selects_the_pane_it_finds_and_esc_clears_it() {
        let (mut ws, mut ui, a, b) = with_sidebar(shown(View::Workspace));
        assert_eq!(ws.tree.focused, b);
        press(&mut ws, &mut ui, KeyCode::Char('/'));
        for c in "lef".chars() {
            press(&mut ws, &mut ui, KeyCode::Char(c));
            settle(&mut ws, &mut ui);
        }
        assert_eq!(ws.tree.focused, a, "the selection follows the match");
        let rows = sidebar_rows(&ws, &ui);
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["splith (2)", "left"]);
        assert_eq!(sidebar_selected(&ws, &ui, &rows), Some(1));

        // Esc while typing clears it and leaves, with nothing else done.
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert!(ui.filter.is_none() && !ui.filter_typing);
        assert_eq!(row_ids(&ws, &ui).len(), 3);
        assert_eq!(ui.mode, Mode::Normal);

        // Enter goes into the pane it found, as Enter always does here.
        press(&mut ws, &mut ui, KeyCode::Char('/'));
        type_text(&mut ws, &mut ui, "righ");
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, b);
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.mode, Mode::Interactive);
        assert!(!ui.filter_typing);
    }

    #[test]
    fn slash_opens_a_hidden_sidebar_and_filters_snapshots_too() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char('/'));
        assert!(ui.sidebar.visible, "a filter over nothing on screen would be no use");
        press(&mut ws, &mut ui, KeyCode::Esc);
        // The loop places the view again before the next key; so does this.
        ui.place(Rect::new(0, 0, 100, 30));

        let dir = with_snapshots(&mut ui, &ws.tree);
        shift(&mut ws, &mut ui, 'R');
        assert_eq!(ui.browse.as_deref(), Some("snapshot:newer"));
        press(&mut ws, &mut ui, KeyCode::Char('/'));
        type_text(&mut ws, &mut ui, "old");
        assert_eq!(row_ids(&ws, &ui), vec!["snapshot:older"]);
        assert_eq!(ui.browse.as_deref(), Some("snapshot:older"));
        press(&mut ws, &mut ui, KeyCode::Enter);
        let question = ui.confirm.as_ref().map(|(q, _)| q.clone()).unwrap_or_default();
        assert!(question.contains("older"), "{question}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_wheel_over_the_workspace_view_moves_the_selection() {
        let (mut ws, mut ui, a, b) = with_sidebar(shown(View::Workspace));
        // A program that wants the mouse must not get a wheel meant for the tree.
        wants_mouse(&ws, "%1");
        wants_mouse(&ws, "%2");
        assert_eq!(ws.tree.focused, b);
        // Rows: the root on screen row 1, `left` on 2, `right` on 3.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollUp, 5, 3));
        assert_eq!(ws.asked, vec![Action::FocusNode(a)], "up one row, as ttree's sidebar moves");
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, a);

        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollDown, 5, 3));
        assert_eq!(ws.asked, vec![Action::FocusNode(b)]);
        settle(&mut ws, &mut ui);

        // Already on the last row: nothing to ask for.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollDown, 5, 3));
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);
        assert_eq!(ws.tree.focused, b);
    }

    // ---- managing sessions from the sessions view ----

    fn sessions_view_on(browse: &str) -> (TestWs, UiState) {
        let (ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        ui.server_stale = false;
        ui.browse = Some(browse.into());
        (ws, ui)
    }

    #[test]
    fn n_asks_for_a_name_and_creates_a_detached_session() {
        let (mut ws, mut ui) = sessions_view_on("$1");
        press(&mut ws, &mut ui, KeyCode::Char('n'));
        assert_eq!(ui.prompt.as_ref().map(|p| p.input.as_str()), Some(""), "a name prompt");
        type_text(&mut ws, &mut ui, "scratch pad");
        assert!(ws.asked.is_empty());
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::NewSession("scratch pad".into())]);
        assert!(ui.server_stale, "the new session shows up without waiting for a refresh");

        // No name, no session.
        ws.asked.clear();
        press(&mut ws, &mut ui, KeyCode::Char('n'));
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);

        // In the workspace view n is still nothing.
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        press(&mut ws, &mut ui, KeyCode::Char('n'));
        assert!(ui.prompt.is_none());
    }

    #[test]
    fn r_renames_the_session_or_window_under_the_cursor_from_its_name() {
        let (mut ws, mut ui) = sessions_view_on("$1");
        press(&mut ws, &mut ui, KeyCode::Char('r'));
        assert_eq!(ui.mode, Mode::Normal, "r here renames; it is not resize mode");
        assert_eq!(ui.prompt.as_ref().map(|p| p.input.as_str()), Some("kairos"));
        for _ in 0.."kairos".len() {
            press(&mut ws, &mut ui, KeyCode::Backspace);
        }
        type_text(&mut ws, &mut ui, "agents");
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::RenameTarget { id: "$1".into(), name: "agents".into() }]);

        // A window starts from its own name, not the row's label with its id.
        ws.asked.clear();
        ui.browse = Some("@7".into());
        press(&mut ws, &mut ui, KeyCode::Char('r'));
        assert_eq!(ui.prompt.as_ref().map(|p| p.input.as_str()), Some("build"));
        press(&mut ws, &mut ui, KeyCode::Char('s'));
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::RenameTarget { id: "@7".into(), name: "builds".into() }]);
    }

    #[test]
    fn x_kills_a_session_or_window_after_naming_what_will_die() {
        let (mut ws, mut ui) = sessions_view_on("$1");
        press(&mut ws, &mut ui, KeyCode::Char('x'));
        let question = ui.confirm.as_ref().map(|(q, _)| q.clone()).unwrap_or_default();
        assert!(question.contains("kairos") && question.contains("1 window"), "{question}");
        assert!(ws.asked.is_empty(), "nothing dies before a yes");
        press(&mut ws, &mut ui, KeyCode::Char('n'));
        assert!(ws.asked.is_empty() && ui.confirm.is_none());

        press(&mut ws, &mut ui, KeyCode::Char('x'));
        press(&mut ws, &mut ui, KeyCode::Char('y'));
        assert_eq!(ws.asked, vec![Action::KillTarget("$1".into())]);
        assert!(ui.server_stale);

        ws.asked.clear();
        ui.browse = Some("@7".into());
        press(&mut ws, &mut ui, KeyCode::Char('x'));
        let question = ui.confirm.as_ref().map(|(q, _)| q.clone()).unwrap_or_default();
        assert!(question.contains("build") && question.contains("kairos"), "{question}");
        press(&mut ws, &mut ui, KeyCode::Char('y'));
        assert_eq!(ws.asked, vec![Action::KillTarget("@7".into())]);
    }

    #[test]
    fn the_workspace_session_is_neither_killed_nor_attached_from_here() {
        // The fake workspace's session is `test`, which is `$0` on this server.
        let (mut ws, mut ui) = sessions_view_on("$0");
        press(&mut ws, &mut ui, KeyCode::Char('x'));
        assert!(ui.confirm.is_none(), "refused outright, not asked about");
        shift(&mut ws, &mut ui, 'A');
        assert!(ui.attach.is_none());
        // A window of it attaches its session, so that is refused as well.
        ui.browse = Some("@1".into());
        shift(&mut ws, &mut ui, 'A');
        assert!(ui.attach.is_none());
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);
        assert_eq!(ws.notes.len(), 3, "each refusal says why: {:?}", ws.notes);
        assert!(ws.notes.iter().all(|n| n.contains("workspace")), "{:?}", ws.notes);
    }

    #[test]
    fn capital_a_hands_another_session_to_the_loop_to_attach() {
        // On a window, attaching means the session it is in.
        let (mut ws, mut ui) = sessions_view_on("@7");
        shift(&mut ws, &mut ui, 'A');
        assert_eq!(ui.attach.as_deref(), Some("$1"));
        assert!(ws.asked.is_empty(), "attaching is this terminal's business, not the workspace's");
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn pausing_input_waits_until_the_reader_has_stopped_reading() {
        use std::sync::atomic::AtomicU64;
        let gate = Arc::new(InputGate::default());
        let reads = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let (gate, reads, stop) = (gate.clone(), reads.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if gate.hold() {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    // Stands in for a poll that found a key and the read after.
                    std::thread::sleep(Duration::from_millis(20));
                    reads.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(gate.pause(Duration::from_secs(2)), "the reader never parked");
        let seen = reads.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            seen,
            "it kept reading while tmux had the terminal"
        );

        gate.resume();
        let deadline = Instant::now() + Duration::from_secs(2);
        while reads.load(Ordering::SeqCst) == seen && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(reads.load(Ordering::SeqCst) > seen, "reading never resumed");
        stop.store(true, Ordering::SeqCst);
        reader.join().unwrap();
    }

    #[tokio::test]
    async fn the_terminal_is_handed_over_in_order_and_always_taken_back() {
        for tmux_result in [Ok(()), Err("no such session")] {
            let gate = InputGate::default();
            // No reader thread in this test: count it as already parked.
            gate.parked.store(true, Ordering::SeqCst);
            let steps = std::cell::RefCell::new(Vec::new());
            let out = hand_over(
                &gate,
                || {
                    // Nothing may still be reading the keys tmux is about to get.
                    assert!(gate.is_paused(), "released before input paused");
                    steps.borrow_mut().push("release");
                },
                || {
                    steps.borrow_mut().push("tmux");
                    async move { tmux_result }
                },
                || steps.borrow_mut().push("reclaim"),
            )
            .await;
            assert_eq!(out, tmux_result);
            assert_eq!(*steps.borrow(), vec!["release", "tmux", "reclaim"], "{tmux_result:?}");
            assert!(!gate.is_paused(), "input resumes either way");
        }
    }

    #[test]
    fn inside_tmux_on_the_same_server_attaching_switches_the_client_instead() {
        // ttree switches its client when it runs inside tmux; a nested attach
        // there would draw tmux inside tmux inside ttree-tile.
        assert_eq!(attach_plan(Some("%3")), AttachPlan::SwitchClient);
        assert_eq!(attach_plan(None), AttachPlan::Attach);
        assert_eq!(attach_args(AttachPlan::Attach, "$4"), ["attach-session", "-t", "$4"]);
        assert_eq!(attach_args(AttachPlan::SwitchClient, "$4"), ["switch-client", "-t", "$4"]);
    }

    // ---- the sidebar's remembered state ----

    #[test]
    fn folds_and_the_sessions_cursor_are_kept_in_the_saved_prefs() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        ui.browse = Some("@7".into());
        press(&mut ws, &mut ui, KeyCode::Char('h'));
        press(&mut ws, &mut ui, KeyCode::Char('h'));
        assert!(ui.sidebar.collapsed.contains("$1"), "folding is saved with the layout");
        assert_eq!(ui.sidebar.browse.as_deref(), Some("$1"));
        press(&mut ws, &mut ui, KeyCode::Char('k'));
        assert_eq!(ui.sidebar.browse.as_deref(), Some("@2"));

        // The mouse folds and moves it the same way. Row 1 is the first session.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 5, 1));
        assert!(ui.sidebar.collapsed.contains("$0"));
        assert_eq!(ui.sidebar.browse.as_deref(), Some("$0"));
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::ScrollDown, 5, 2));
        assert_eq!(ui.sidebar.browse.as_deref(), Some("$1"));
        assert!(ws.asked.is_empty(), "the sidebar's own state is not a workspace change");
    }

    #[test]
    fn a_restart_opens_the_sessions_view_with_its_folds_and_cursor() {
        let prefs = sidebar::Prefs {
            collapsed: ["$0".to_string()].into(),
            browse: Some("@7".into()),
            ..shown(View::Sessions)
        };
        let (ws, mut ui, _a, _b) = with_sidebar(prefs);
        with_server(&mut ui);
        assert_eq!(row_ids(&ws, &ui), vec!["$0", "$1", "@7"]);
        let rows = sidebar_rows(&ws, &ui);
        assert_eq!(sidebar_selected(&ws, &ui, &rows), Some(2));
    }

    #[test]
    fn the_sessions_cursor_outlives_other_views_and_the_snapshots_one_is_not_kept() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        press(&mut ws, &mut ui, KeyCode::Char('j'));
        press(&mut ws, &mut ui, KeyCode::Char('j'));
        assert_eq!(ui.sidebar.browse.as_deref(), Some("@1"));

        let dir = with_snapshots(&mut ui, &ws.tree);
        shift(&mut ws, &mut ui, 'R');
        press(&mut ws, &mut ui, KeyCode::Char('j'));
        assert_eq!(ui.browse.as_deref(), Some("snapshot:older"));
        assert_eq!(ui.sidebar.browse.as_deref(), Some("@1"), "a snapshot is not a sessions cursor");

        press(&mut ws, &mut ui, KeyCode::Esc);
        press(&mut ws, &mut ui, KeyCode::Tab);
        assert_eq!(ui.sidebar.view, View::Sessions);
        assert_eq!(ui.browse.as_deref(), Some("@1"), "back where it was");
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- a follower's sidebar ----

    fn snapshot_frame(prefs: sidebar::Prefs) -> crate::ipc::Frame {
        let msg = crate::ipc::ToClient::Snapshot {
            session: "tile".into(),
            tree: Box::new(Tree::new(Layout::SplitH)),
            sizes: Vec::new(),
            sidebar: Some(prefs),
        };
        let mut buf = crate::ipc::encode_json(&msg).unwrap();
        crate::ipc::decode(&mut buf).unwrap().unwrap()
    }

    fn authority_prefs() -> sidebar::Prefs {
        sidebar::Prefs {
            width: 40,
            view: View::Sessions,
            collapsed: ["$1".to_string()].into(),
            browse: Some("@2".into()),
            ..sidebar::Prefs::default()
        }
    }

    #[test]
    fn a_follower_takes_the_sidebar_from_its_first_snapshot_only() {
        let terms = Terms::new();
        let mut ws = ClientWs {
            tree: Tree::new(Layout::SplitH),
            terms: terms.clone(),
            session: "tile".into(),
            pending: Vec::new(),
            note: None,
            first_prefs: None,
            got_prefs: false,
        };
        assert!(apply_frame(&mut ws, &terms, snapshot_frame(authority_prefs())));
        assert_eq!(ws.first_prefs.take(), Some(authority_prefs()));

        // The authority keeps sending its own, which must not undo what this
        // follower has changed since.
        let later = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        assert!(apply_frame(&mut ws, &terms, snapshot_frame(later)));
        assert_eq!(ws.first_prefs, None);
    }

    #[test]
    fn a_follower_opens_like_the_authority_and_then_its_sidebar_is_its_own() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        with_server(&mut ui);
        ui.server_stale = false;
        ui.adopt_sidebar(authority_prefs());
        assert_eq!(ui.sidebar, authority_prefs());
        assert_eq!(ui.browse.as_deref(), Some("@2"), "on the authority's row");
        assert!(ui.server_stale, "the sessions view it opened on needs the server's sessions");
        ui.place(Rect::new(0, 0, 100, 30));
        assert_eq!(row_ids(&ws, &ui), vec!["$0", "@1", "@2", "$1"]);

        // Changed here, it stays changed here: nothing of it is asked of the
        // authority.
        press(&mut ws, &mut ui, KeyCode::Tab);
        press(&mut ws, &mut ui, KeyCode::Char('>'));
        assert_eq!(ui.sidebar.view, View::Workspace);
        assert_eq!(ui.sidebar.width, 42);
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);
    }

    #[test]
    fn the_sessions_view_marks_what_is_already_tiled() {
        let (ws, mut ui, _a, _b) = with_sidebar(shown(View::Sessions));
        with_server(&mut ui);
        let rows = sidebar_rows(&ws, &ui);
        let tiled: Vec<String> = rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Window { tiled: true, .. }))
            .map(|r| r.id())
            .collect();
        assert_eq!(tiled, vec!["@1", "@2"]);
    }

    // ---- a selected container ----

    /// Apply what the input handling asked for to the test tree, the way the
    /// engine does for every action that needs no tmux.
    fn settle(ws: &mut TestWs, ui: &mut UiState) {
        for action in std::mem::take(&mut ws.asked) {
            crate::engine::arrange(&mut ws.tree, &action);
        }
        ui.rects.clear();
        ws.tree.layout_into(ui.areas.body, &mut ui.rects);
    }

    /// `left | tabbed[right, third]`, focus on third, with the group selected.
    fn group_selected() -> (TestWs, UiState, NodeId, NodeId, NodeId, NodeId) {
        let (mut ws, mut ui, a, b) = two_panes();
        let c =
            ws.tree.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("third")).unwrap();
        ws.tree.retype(c, Layout::Tabbed);
        let group = ws.tree.parent(c).unwrap();
        press(&mut ws, &mut ui, KeyCode::Char('a'));
        assert_eq!(ws.asked, vec![Action::FocusParent]);
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, group);
        (ws, ui, a, b, c, group)
    }

    #[test]
    fn a_climbs_to_the_group_and_the_root_and_d_comes_back_down() {
        let (mut ws, mut ui, _a, _b, c, group) = group_selected();
        press(&mut ws, &mut ui, KeyCode::Char('a'));
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, ws.tree.root);
        press(&mut ws, &mut ui, KeyCode::Char('a'));
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, ws.tree.root, "the root is the top");
        press(&mut ws, &mut ui, KeyCode::Char('d'));
        assert_eq!(ws.asked, vec![Action::FocusChild]);
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, group);
        press(&mut ws, &mut ui, KeyCode::Char('d'));
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, c);
        // And the sidebar row follows the selection.
        let rows = sidebar::workspace_rows(&ws.tree);
        press(&mut ws, &mut ui, KeyCode::Char('a'));
        settle(&mut ws, &mut ui);
        let row = sidebar_selected(&ws, &ui, &rows).unwrap();
        assert_eq!(rows[row].kind, RowKind::Container(group));
    }

    #[test]
    fn a_selected_group_moves_resizes_and_retypes_as_a_whole() {
        let (mut ws, mut ui, a, _b, c, group) = group_selected();
        on_key(&mut ws, &mut ui, KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT));
        assert_eq!(ws.asked, vec![Action::MoveDir(crate::tree::Direction::Left)]);
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.children(ws.tree.root), &[group, a]);
        assert_eq!(ws.tree.focused, group, "still selected, so it can keep moving");

        press(&mut ws, &mut ui, KeyCode::Char('r'));
        press(&mut ws, &mut ui, KeyCode::Char('l'));
        press(&mut ws, &mut ui, KeyCode::Esc);
        settle(&mut ws, &mut ui);
        let w = &ws.tree.container(ws.tree.root).unwrap().weights;
        assert!(w[0] > 0.5, "the group's own border moved right: {w:?}");

        press(&mut ws, &mut ui, KeyCode::Char('s'));
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.container(group).unwrap().layout, Layout::Stacked);
        assert_eq!(ws.tree.container(ws.tree.root).unwrap().layout, Layout::SplitH);

        // `e` flips the selected container itself, here the root.
        press(&mut ws, &mut ui, KeyCode::Char('a'));
        settle(&mut ws, &mut ui);
        press(&mut ws, &mut ui, KeyCode::Char('e'));
        assert_eq!(ws.asked, vec![Action::Retype(Layout::SplitV)]);
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.container(ws.tree.root).unwrap().layout, Layout::SplitV);
        assert_eq!(ws.tree.container(group).unwrap().layout, Layout::Stacked);
        assert_eq!(ws.tree.focused_leaf(), Some(c));
    }

    #[test]
    fn a_split_goes_beside_the_selected_group() {
        let (mut ws, mut ui, _a, _b, _c, group) = group_selected();
        ui.fx = Animations::new();
        press(&mut ws, &mut ui, KeyCode::Char('%'));
        assert_eq!(ws.asked, vec![Action::Split { layout: Layout::SplitH, command: None }]);
        // The engine splits the selection; this is the tree half of that.
        let target = ws.tree.focused;
        assert_eq!(target, group);
        let d = ws.tree.split(target, Layout::SplitH, Leaf::new("@4", "%4")).unwrap();
        assert_eq!(ws.tree.parent(d), Some(ws.tree.root));
        assert_eq!(ws.tree.children(group).len(), 2);
    }

    #[test]
    fn closing_a_selected_group_asks_about_every_pane_in_it() {
        let (mut ws, mut ui, _a, _b, _c, group) = group_selected();
        press(&mut ws, &mut ui, KeyCode::Char('x'));
        let (question, action) = ui.confirm.clone().expect("closing asks first");
        assert_eq!(question, "Close tabbed and its 2 panes? What runs in them stops.");
        assert_eq!(action, Action::CloseNode(group));
        assert!(ws.asked.is_empty());
        press(&mut ws, &mut ui, KeyCode::Char('y'));
        assert_eq!(ws.asked, vec![Action::CloseNode(group)]);
    }

    #[test]
    fn enter_from_a_selected_group_types_into_its_pane_and_selects_it() {
        let (mut ws, mut ui, _a, _b, c, _group) = group_selected();
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.mode, Mode::Interactive);
        assert_eq!(ws.asked, vec![Action::FocusNode(c)]);
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, c);
        press(&mut ws, &mut ui, KeyCode::Char('z'));
        assert_eq!(ws.asked, vec![Action::InputTo { node: c, bytes: b"z".to_vec() }]);
    }

    #[test]
    fn focus_keys_and_clicks_leave_a_selected_group_for_a_pane() {
        let (mut ws, mut ui, a, b, _c, _group) = group_selected();
        press(&mut ws, &mut ui, KeyCode::Char('h'));
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, a);

        let (mut ws, mut ui, _a, _b, _c, group) = group_selected();
        // The group is the right half and its first tab `right` runs from
        // that half's own edge, columns 50..57, clear of the split's border
        // grab zone at the edge itself.
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 53, 0));
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.focused, b);
        assert_ne!(ws.tree.focused, group);
    }

    #[test]
    fn unpack_explains_itself_on_a_selected_group() {
        let (mut ws, mut ui, _a, _b, _c, _group) = group_selected();
        press(&mut ws, &mut ui, KeyCode::Char('u'));
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);
        assert_eq!(ws.notes.len(), 1, "{:?}", ws.notes);
        assert!(ws.notes.iter().all(|n| n.contains("d goes back down")), "{:?}", ws.notes);
    }

    #[test]
    fn the_command_prompt_runs_one_tmux_command() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char(':'));
        let prompt = ui.prompt.as_ref().expect("a command prompt");
        assert_eq!(prompt.input, "", "it starts empty, as tmux's does");
        for c in "new-window".chars() {
            press(&mut ws, &mut ui, KeyCode::Char(c));
        }
        assert!(ws.asked.is_empty(), "nothing runs until it is confirmed");
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::RunCommand("new-window".into())]);
        assert!(ui.prompt.is_none());

        // Confirmed empty, or abandoned, runs nothing.
        ws.asked.clear();
        press(&mut ws, &mut ui, KeyCode::Char(':'));
        press(&mut ws, &mut ui, KeyCode::Enter);
        press(&mut ws, &mut ui, KeyCode::Char(':'));
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);
        assert!(ui.prompt.is_none());
    }

    /// Type a line at the command prompt and submit it.
    fn run_command(ws: &mut TestWs, ui: &mut UiState, line: &str) {
        press(ws, ui, KeyCode::Char(':'));
        for c in line.chars() {
            press(ws, ui, KeyCode::Char(c));
        }
        press(ws, ui, KeyCode::Enter);
    }

    #[test]
    fn a_command_that_would_end_the_workspace_asks_first() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        run_command(&mut ws, &mut ui, "kill-session");
        let (question, action) = ui.confirm.clone().expect("kill-session asks first");
        // The question says what goes, since "are you sure?" is not information.
        assert!(question.contains("this workspace (test)"), "{question}");
        assert!(question.contains("2 panes"), "{question}");
        assert_eq!(action, Action::RunCommand("kill-session".into()));
        assert!(ws.asked.is_empty(), "nothing runs until it is answered");
    }

    #[test]
    fn yes_runs_the_command_the_question_was_about() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        run_command(&mut ws, &mut ui, "kill-session");
        press(&mut ws, &mut ui, KeyCode::Char('y'));
        // Asked, not refused: the command tmux would have run is the one that runs.
        assert_eq!(ws.asked, vec![Action::RunCommand("kill-session".into())]);
        assert!(ui.confirm.is_none());
    }

    #[test]
    fn anything_but_yes_drops_the_guarded_command() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        run_command(&mut ws, &mut ui, "kill-server");
        press(&mut ws, &mut ui, KeyCode::Char('n'));
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);
        assert!(ui.confirm.is_none(), "the question is answered either way");
    }

    #[test]
    fn a_harmless_command_is_not_asked_about() {
        let (mut ws, mut ui, _a, _b) = two_panes();
        run_command(&mut ws, &mut ui, "new-window");
        assert!(ui.confirm.is_none(), "nothing to lose, nothing to ask");
        assert_eq!(ws.asked, vec![Action::RunCommand("new-window".into())]);
    }

    #[test]
    fn comma_names_a_selected_container_from_the_name_it_has() {
        let (mut ws, mut ui, _a, _b, _c, group) = group_selected();
        press(&mut ws, &mut ui, KeyCode::Char(','));
        let prompt = ui.prompt.as_ref().expect("a prompt for the container");
        assert_eq!(prompt.input, "", "it has no name of its own yet");
        // The hint says what leaving it empty goes back to.
        assert!(prompt.hint.contains("tabbed (2)"), "{}", prompt.hint);
        for c in "agents".chars() {
            press(&mut ws, &mut ui, KeyCode::Char(c));
        }
        assert!(ws.asked.is_empty(), "nothing happens until it is confirmed");
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Rename { node: group, name: "agents".into() }]);
        assert!(ui.prompt.is_none());

        // Named, it opens on that name, so a small fix is a small edit, and
        // emptying it is how the layout's own label comes back.
        ws.asked.clear();
        ws.tree.set_name(group, "agents");
        press(&mut ws, &mut ui, KeyCode::Char(','));
        assert_eq!(ui.prompt.as_ref().expect("a prompt").input, "agents");
        for _ in 0.."agents".len() {
            press(&mut ws, &mut ui, KeyCode::Backspace);
        }
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::Rename { node: group, name: String::new() }]);
    }

    #[test]
    fn naming_a_container_lands_in_the_tree_without_tmux() {
        // Naming a container is a tree change, so it goes through `arrange`
        // like every other one, and a test that never touches tmux can watch
        // it happen. While it lived in `Engine::apply` instead, the same
        // action mutated the tree from two places depending on its target, and
        // nothing at this level could see the container half at all.
        let (mut ws, mut ui, _a, _b, _c, group) = group_selected();
        press(&mut ws, &mut ui, KeyCode::Char(','));
        for ch in "agents".chars() {
            press(&mut ws, &mut ui, KeyCode::Char(ch));
        }
        press(&mut ws, &mut ui, KeyCode::Enter);
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.container(group).map(|c| c.label()), Some("agents (2)".to_string()));

        // Emptied, it goes back to naming itself after its layout.
        press(&mut ws, &mut ui, KeyCode::Char(','));
        for _ in 0.."agents".len() {
            press(&mut ws, &mut ui, KeyCode::Backspace);
        }
        press(&mut ws, &mut ui, KeyCode::Enter);
        settle(&mut ws, &mut ui);
        assert_eq!(ws.tree.container(group).map(|c| c.label()), Some("tabbed (2)".to_string()));
    }

    #[test]
    fn clicking_the_mode_label_on_a_selected_group_enters_its_pane() {
        let (mut ws, mut ui, _a, _b, c, _group) = group_selected();
        on_mouse(&mut ws, &mut ui, mouse(MouseEventKind::Down(MouseButton::Left), 3, 29));
        assert_eq!(ui.mode, Mode::Interactive);
        assert_eq!(ws.asked, vec![Action::FocusNode(c)]);
    }

    // ---- workspaces ----

    /// What the loop reads from tmux for the workspaces view: `test` is the
    /// fake workspace's own session.
    fn workspaces() -> Vec<crate::workspaces::Workspace> {
        crate::workspaces::parse(
            &[
                "$0\u{1f}test\u{1f}2\u{1f}1",
                "$3\u{1f}alpha\u{1f}1\u{1f}1",
                "$5\u{1f}zeta\u{1f}4\u{1f}1",
            ]
            .join("\n"),
        )
    }

    #[test]
    fn capital_w_lists_the_workspaces_on_the_current_one_and_enter_switches() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        ui.server_stale = false;
        shift(&mut ws, &mut ui, 'W');
        assert_eq!(ui.sidebar.view, View::Workspaces);
        assert!(ui.server_stale, "the list is read from tmux when the view opens");
        ui.set_workspaces(workspaces(), "test");
        let rows = sidebar_rows(&ws, &ui);
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["1 alpha  1 window", "2 test ●  2 windows", "3 zeta  4 windows"]);
        assert_eq!(sidebar_selected(&ws, &ui, &rows), Some(1), "it opens on the one in use");

        // The one in use is where it already is.
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.switch, None);
        assert!(ws.notes.last().is_some_and(|n| n.contains("already")), "{:?}", ws.notes);

        press(&mut ws, &mut ui, KeyCode::Char('j'));
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.switch, Some(SwitchTo::Named("zeta".into())));
        assert!(ws.asked.is_empty(), "switching is the loop's job, as attaching is");

        // The filter narrows it like any other view, and Enter acts on the match.
        ui.switch = None;
        press(&mut ws, &mut ui, KeyCode::Char('/'));
        type_text(&mut ws, &mut ui, "alp");
        assert_eq!(row_ids(&ws, &ui), vec!["workspace:alpha"]);
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.switch, Some(SwitchTo::Named("alpha".into())));

        // A fresh list keeps the cursor where it was.
        ui.set_workspaces(workspaces(), "test");
        assert_eq!(ui.browse.as_deref(), Some("workspace:alpha"));

        press(&mut ws, &mut ui, KeyCode::Esc);
        press(&mut ws, &mut ui, KeyCode::Esc);
        assert_eq!(ui.sidebar.view, View::Workspace);
    }

    #[test]
    fn n_in_the_workspaces_view_names_a_new_workspace_and_switches_to_it() {
        let (mut ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        shift(&mut ws, &mut ui, 'W');
        ui.set_workspaces(workspaces(), "test");
        press(&mut ws, &mut ui, KeyCode::Char('n'));
        assert_eq!(ui.prompt.as_ref().map(|p| p.input.as_str()), Some(""), "a name prompt");
        type_text(&mut ws, &mut ui, "deep work");
        assert_eq!(ui.switch, None, "nothing happens before Enter");
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.switch, Some(SwitchTo::Named("deep work".into())));
        assert!(ui.prompt.is_none());

        // No name is a change of mind.
        ui.switch = None;
        press(&mut ws, &mut ui, KeyCode::Char('n'));
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ui.switch, None);
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);
    }

    #[test]
    fn number_keys_switch_to_that_workspace_from_normal_mode_and_after_the_prefix() {
        let (mut ws, mut ui, _a, b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char('2'));
        assert_eq!(ui.switch, Some(SwitchTo::Nth(2)));
        assert!(ws.asked.is_empty());

        // Browsing sessions does not take them.
        let (mut ws2, mut ui2) = sessions_view_on("$1");
        press(&mut ws2, &mut ui2, KeyCode::Char('9'));
        assert_eq!(ui2.switch, Some(SwitchTo::Nth(9)));

        // Inside a pane a digit is typing, and after the prefix it switches.
        ui.switch = None;
        ui.mode = Mode::Interactive;
        press(&mut ws, &mut ui, KeyCode::Char('2'));
        assert_eq!(ui.switch, None);
        assert_eq!(ws.asked, vec![Action::InputTo { node: b, bytes: b"2".to_vec() }]);
        ctrl(&mut ws, &mut ui, 'b');
        press(&mut ws, &mut ui, KeyCode::Char('1'));
        assert_eq!(ui.switch, Some(SwitchTo::Nth(1)));
        assert_eq!(ui.mode, Mode::Interactive, "one command, then back to the pane");
    }

    #[test]
    fn m_asks_where_to_send_the_selection_and_sends_it() {
        let (mut ws, mut ui, _a, b) = two_panes();
        press(&mut ws, &mut ui, KeyCode::Char('m'));
        let prompt = ui.prompt.as_ref().expect("a destination prompt");
        assert_eq!(prompt.input, "");
        assert!(ws.asked.is_empty());
        type_text(&mut ws, &mut ui, "zeta");
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::SendToWorkspace { node: b, target: "zeta".into() }]);

        // Escape, or no answer, sends nothing.
        ws.asked.clear();
        press(&mut ws, &mut ui, KeyCode::Char('m'));
        press(&mut ws, &mut ui, KeyCode::Esc);
        press(&mut ws, &mut ui, KeyCode::Char('m'));
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert!(ws.asked.is_empty(), "{:?}", ws.asked);

        // A selected container sends every pane in it, by number as well.
        let (mut ws, mut ui, _a, _b, _c, group) = group_selected();
        press(&mut ws, &mut ui, KeyCode::Char('m'));
        type_text(&mut ws, &mut ui, "3");
        press(&mut ws, &mut ui, KeyCode::Enter);
        assert_eq!(ws.asked, vec![Action::SendToWorkspace { node: group, target: "3".into() }]);
    }

    #[test]
    fn an_expiring_note_is_the_only_wake_an_idle_loop_schedules() {
        let (ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        ui.dirty = false;
        assert!(next_deadline(&ui, &ws.terms, None).is_none());
        let expires = Instant::now() + Duration::from_secs(3);
        assert_eq!(next_deadline(&ui, &ws.terms, Some(expires)), Some(expires));
    }

    #[test]
    fn only_the_sessions_view_ever_polls() {
        // The idle workspace view must not schedule any wake-up of its own,
        // which is the performance rule; browsing sessions refreshes slowly.
        let (ws, mut ui, _a, _b) = with_sidebar(shown(View::Workspace));
        ui.dirty = false;
        assert!(next_deadline(&ui, &ws.terms, None).is_none());
        assert!(!ui.wants_server());
        ui.sidebar.view = View::Sessions;
        assert!(ui.wants_server());
        ui.server_stale = false;
        ui.server_fetched = Some(Instant::now());
        assert!(!ui.wants_server(), "a fresh copy is trusted for a while");
        assert!(next_deadline(&ui, &ws.terms, None).is_some());

        // The workspaces list is read when asked for, never on a timer.
        ui.sidebar.view = View::Workspaces;
        ui.server_fetched = Some(Instant::now() - SERVER_REFRESH * 2);
        assert!(!ui.wants_server());
        assert!(next_deadline(&ui, &ws.terms, None).is_none());
        ui.server_stale = true;
        assert!(ui.wants_server());
    }
}
