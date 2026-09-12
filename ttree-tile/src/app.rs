//! The application: terminal setup, the event loop, and the input handling
//! both roles share.

use anyhow::{Context, Result};
use clap::Parser;
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
        MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, layout::Rect, Terminal};
use slotmap::SecondaryMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::engine::{Action, Engine, Status};
use crate::fx::Animations;
use crate::hit::{Drag, Hit};
use crate::keymap::{Command, Mode};
use crate::render::{Prompt, RenderCtx};
use crate::terms::{Terms, Wake};
use crate::tree::{content_rect, Layout, NodeId, Tree};
use ttree_core::control_mode::OutputSink;
use ttree_core::input::{encode_key, encode_mouse, should_forward_mouse, Prefix};
use ttree_core::theme::Theme;
use ttree_core::tmux_socket::{self, TmuxSocket};

#[derive(Parser, Debug)]
#[command(
    name = "ttree-tile",
    about = "Tile live tmux windows i3-style: nested splits, tabs and stacks over one tmux session.",
    version
)]
pub struct Cli {
    /// The tmux session holding the tiled windows. Created if it does not exist.
    #[arg(long, default_value = "ttree-tile")]
    session: String,

    /// tmux socket name, like `tmux -L`. Defaults to the server your other
    /// sessions are already on, which is what makes importing them possible.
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
}

/// Parse the command line and run, as either the authority or a follower.
pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    let socket = TmuxSocket::from_flags(cli.socket_name.clone(), cli.socket_path.clone());

    if which_tmux().is_none() {
        anyhow::bail!("tmux is not on PATH; ttree-tile needs it as the terminal engine");
    }

    let sock_path = crate::ipc::socket_path(&cli.session, &socket.slug())
        .context("resolving ttree's config directory for the coordination socket")?;

    match crate::ipc::claim_or_connect(&sock_path).await? {
        crate::ipc::Role::Server(listener) => {
            let result = run_server(&cli, socket, listener).await;
            // The socket file is ours: leave nothing for the next run to reclaim.
            let _ = std::fs::remove_file(&sock_path);
            result
        }
        crate::ipc::Role::Client(stream) => run_client(&cli, socket, stream).await,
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
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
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
/// `event::read` blocks, and the loop has to wait on tmux output and socket
/// traffic at the same time, so input arrives as messages like everything else.
fn spawn_input_thread(wake: Arc<Wake>) -> mpsc::UnboundedReceiver<Event> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("ttree-tile-input".into())
        .spawn(move || {
            while let Ok(ev) = event::read() {
                if tx.send(ev).is_err() {
                    break;
                }
                wake.notify();
            }
        })
        .expect("spawning the input thread");
    rx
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
}

struct ClientWs {
    tree: Tree,
    terms: Arc<Terms>,
    session: String,
    pending: Vec<Action>,
    note: Option<(String, Instant)>,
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
}

// ---------------------------------------------------------------------------
// UI state and input handling, shared by both roles
// ---------------------------------------------------------------------------

struct UiState {
    mode: Mode,
    show_help: bool,
    drag: Option<Drag>,
    prompt: Option<Prompt>,
    fx: Animations,
    prefix: Prefix,
    theme: Theme,
    /// Rects for *this* terminal's size: what is drawn here and what the mouse
    /// hits here, which for a follower is not what tmux was told.
    rects: SecondaryMap<NodeId, Rect>,
    followers: usize,
    quit: bool,
    /// Panes to snapshot from the last drawn frame before the next draw.
    ///
    /// A border drag deliberately does not resize the live PTYs on every
    /// frame, so the panes either side of the boundary are captured once and
    /// their frozen cells are what moves until the drag ends.
    freeze: Vec<NodeId>,
    /// Something happened that the screen does not show yet.
    dirty: bool,
    last_writes: u64,
    last_draw: Instant,
}

impl UiState {
    fn new(theme: Theme, prefix: Prefix, animate: bool) -> Self {
        UiState {
            mode: Mode::Normal,
            show_help: false,
            drag: None,
            prompt: None,
            fx: if animate { Animations::new() } else { Animations::disabled() },
            prefix,
            theme,
            rects: SecondaryMap::new(),
            freeze: Vec::new(),
            followers: 0,
            quit: false,
            dirty: true,
            last_writes: 0,
            last_draw: Instant::now() - FRAME,
        }
    }
}

fn on_key(ws: &mut dyn Workspace, ui: &mut UiState, key: KeyEvent) {
    // Releases would double every keystroke on terminals that report them.
    if key.kind == KeyEventKind::Release {
        return;
    }
    ui.dirty = true;

    // A prompt owns the keyboard while it is open.
    if let Some(prompt) = &mut ui.prompt {
        match key.code {
            KeyCode::Esc => ui.prompt = None,
            KeyCode::Enter => {
                let value = prompt.input.trim().to_string();
                ui.prompt = None;
                if !value.is_empty() {
                    ws.request(Action::Import(value));
                }
            }
            KeyCode::Backspace => {
                prompt.input.pop();
            }
            KeyCode::Char(c) => prompt.input.push(c),
            _ => {}
        }
        return;
    }

    // Help is dismissed by anything, so it can never trap anyone.
    if ui.show_help {
        ui.show_help = false;
        return;
    }

    if ui.mode == Mode::Normal && ui.prefix.matches(&key) {
        ui.mode = Mode::Prefix;
        return;
    }

    let command = crate::keymap::resolve(ui.mode, &key);
    if ui.mode == Mode::Prefix {
        ui.mode = Mode::Normal;
    }

    match command {
        Command::Do(action) => {
            // A pane appearing or going away gets an animation, which needs
            // the rect it is happening at, before the tree changes.
            match &action {
                Action::Split { .. } => {
                    if let Some(rect) = focused_rect(ws, ui) {
                        ui.fx.opened(ws.tree().focused_leaf().unwrap_or(ws.tree().root), rect);
                    }
                }
                Action::Close | Action::CloseNode(_) => {
                    if let Some(rect) = focused_rect(ws, ui) {
                        ui.fx.closed(rect);
                    }
                }
                _ => {}
            }
            ws.request(action);
        }
        Command::Forward => {
            let mut bytes = Vec::new();
            encode_key(&key, &mut bytes);
            if !bytes.is_empty() {
                if let Some(node) = ws.tree().focused_leaf() {
                    ws.request(Action::InputTo { node, bytes });
                }
            }
        }
        Command::ToggleSplit => {
            let current = ws
                .tree()
                .focused_leaf()
                .and_then(|leaf| ws.tree().parent(leaf))
                .and_then(|parent| ws.tree().container(parent))
                .map(|c| c.layout)
                .unwrap_or(Layout::SplitH);
            ws.request(Action::Retype(crate::keymap::toggle_split(current)));
        }
        Command::EnterResize => ui.mode = Mode::Resize,
        Command::LeaveMode => ui.mode = Mode::Normal,
        Command::ToggleHelp => ui.show_help = !ui.show_help,
        Command::PromptImport => {
            ui.prompt = Some(Prompt {
                title: "Import a tmux window".into(),
                input: String::new(),
                hint: "window id (@4) or name, from anywhere on this tmux server".into(),
            })
        }
        Command::Quit => ui.quit = true,
        Command::Ignore => {}
    }
}

fn focused_rect(ws: &dyn Workspace, ui: &UiState) -> Option<Rect> {
    ws.tree().focused_leaf().and_then(|id| ui.rects.get(id).copied())
}

fn on_mouse(ws: &mut dyn Workspace, ui: &mut UiState, m: MouseEvent) {
    if ui.prompt.is_some() || ui.show_help {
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
                        let vertical = ws
                            .tree()
                            .container(container)
                            .map(|c| c.layout == Layout::Stacked)
                            .unwrap_or(false);
                        let forward = ws
                            .tree()
                            .index_in_parent(ws.tree().focused_leaf().unwrap_or(child))
                            .map(|from| index >= from)
                            .unwrap_or(true);
                        if let Some(rect) = ui.rects.get(container).copied() {
                            ui.fx.switched(container, rect, forward, vertical);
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
                        forward_mouse(ws, id, local, m);
                    }
                }
                Hit::None => {}
            }
        }
        MouseEventKind::ScrollUp
        | MouseEventKind::ScrollDown
        | MouseEventKind::ScrollLeft
        | MouseEventKind::ScrollRight
        | MouseEventKind::Down(_)
        | MouseEventKind::Up(_)
        | MouseEventKind::Drag(_) => {
            if let Hit::Leaf { id, local } = hit {
                forward_mouse(ws, id, local, m);
            }
        }
        MouseEventKind::Moved => {}
    }
}

/// Hand a mouse event to the program in a pane, in that pane's own
/// coordinates, but only if it asked for mouse events at all.
fn forward_mouse(ws: &mut dyn Workspace, id: NodeId, local: (u16, u16), m: MouseEvent) {
    let Some(pane) = ws.tree().leaf(id).map(|l| l.pane.clone()) else { return };
    if pane.is_empty() {
        return;
    }
    let mode = ws
        .terms()
        .get(&pane)
        .and_then(|t| t.lock().ok().map(|t| t.parser.screen().mouse_protocol_mode()))
        .unwrap_or(vt100::MouseProtocolMode::None);
    if !should_forward_mouse(&m.kind, mode) {
        return;
    }
    // `encode_mouse` subtracts the offsets it is given, so handing it the local
    // position with zero offsets sends exactly the pane-relative coordinates.
    let local_event = MouseEvent { column: local.0, row: local.1, ..m };
    if let Some(bytes) = encode_mouse(&local_event, 0, 0) {
        ws.request(Action::InputTo { node: id, bytes });
    }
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
fn draw<W: Workspace + ?Sized>(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    ws: &W,
    ui: &mut UiState,
) -> Result<()> {
    let status = ws.status();
    let message = ws.message();
    let session = ws.session().to_string();
    let tree = ws.tree();
    let terms = ws.terms();
    // Destructured so the effect manager can be borrowed mutably while the
    // rest of the state is read by the render context.
    let UiState { mode, show_help, drag, prompt, fx, theme, rects, followers, .. } = ui;

    terminal.draw(|frame| {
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
        };
        crate::render::render(frame, &ctx, fx);
    })?;
    Ok(())
}

/// The area the tree gets: everything except the one-row command bar.
fn body(size: Rect) -> Rect {
    crate::render::body_area(size)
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
}

impl Registry {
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
        let Ok(frame) = crate::ipc::encode_json(msg) else { return };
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
}

async fn run_server(
    cli: &Cli,
    socket: TmuxSocket,
    listener: tokio::net::UnixListener,
) -> Result<()> {
    let theme = Theme::from_socket(&socket).await;
    let prefix =
        Prefix::parse(tmux_socket::run(&socket, &["show-options", "-gv", "prefix"]).await.ok());

    let guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let size = terminal.size()?;
    let mut term_area = Rect::new(0, 0, size.width, size.height);

    let wake = Wake::new();
    let terms = Terms::new();
    terms.set_wake(wake.clone());
    let registry = Arc::new(Registry::default());
    let relay: Arc<dyn OutputSink> =
        Arc::new(Relay { terms: terms.clone(), registry: registry.clone() });

    let engine = Engine::start(
        socket.clone(),
        &cli.session,
        body(term_area),
        !cli.fresh,
        terms.clone(),
        relay,
    )
    .await?;
    engine.notifications.set_wake(wake.clone());

    // Put the session's window-size option back even if we panic.
    {
        let session_id = engine.session.id.clone();
        let previous = engine.session.previous_window_size.clone();
        let sock = socket.clone();
        install_panic_hook(Arc::new(move || {
            let mut cmd = sock.std_command();
            match &previous {
                Some(v) => cmd.args(["set-option", "-t", &session_id, "window-size", v]),
                None => cmd.args(["set-option", "-u", "-t", &session_id, "window-size"]),
            };
            let _ = cmd
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }));
    }

    let mut ws = ServerWs { engine, pending: Vec::new() };
    let mut ui = UiState::new(theme, prefix, !cli.no_animations);
    for window in &cli.imports {
        ws.pending.push(Action::Import(window.clone()));
    }

    let (requests_tx, mut requests_rx) = mpsc::unbounded_channel::<crate::ipc::ClientRequest>();
    spawn_acceptor(listener, registry.clone(), requests_tx, wake.clone());

    let mut input = spawn_input_thread(wake.clone());
    // Which follower most recently sent input. Input focus doubles as size
    // authority: the instance being typed into is the one whose rects tmux is
    // told about.
    let mut authority: Option<u64> = None;
    let mut last_snapshot = Instant::now();

    ws.engine.relayout(body(term_area));

    loop {
        if ws.engine.drain_notifications() {
            ui.dirty = true;
        }
        ws.engine.refresh_windows().await;
        if matches!(ws.engine.status, Status::Reconnecting { .. }) {
            ws.engine.tick_reconnect().await;
            ui.dirty = true;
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
                    ws.engine
                        .note(format!("another ttree-tile joined ({} watching)", registry.count()));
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
            for leaf in ws.engine.tree.leaves() {
                let Some(pane) = ws.engine.tree.leaf(leaf).map(|l| l.pane.clone()) else {
                    continue;
                };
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
                                screen: t.parser.screen().contents_formatted(),
                                rows,
                                cols,
                            },
                        );
                    }
                }
            }
        }

        // The size authority's area is what tmux is sized to; this terminal's
        // own area is what gets drawn here. With one instance they are the same
        // rect, and the second layout pass is arithmetic over a small tree.
        let sizing_area = authority
            .and_then(|id| registry.area_of(id))
            .map(body)
            .unwrap_or_else(|| body(term_area));
        ws.engine.compute_layout(sizing_area);
        if ui.drag.is_none() {
            ws.engine.push_sizes();
        }
        ui.rects.clear();
        ws.engine.tree.layout_into(body(term_area), &mut ui.rects);
        ui.followers = registry.count();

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

        maybe_draw(&mut terminal, &mut ws, &mut ui)?;
        if ui.quit {
            break;
        }

        // Wait for the next thing to do. With nothing in flight this blocks
        // outright: an idle tiling view costs nothing.
        let deadline = next_deadline(&ui);
        tokio::select! {
            Some(ev) = input.recv() => {
                handle_event(&mut ws, &mut ui, ev, &mut term_area);
                // Local input takes the size authority back.
                authority = None;
            }
            _ = wake.wait() => {}
            _ = sleep_until(deadline) => {}
        }
    }

    registry.broadcast_json(&crate::ipc::ToClient::Bye);
    ws.engine.shutdown();
    drop(guard);
    Ok(())
}

/// Whether an action changes the layout, as opposed to just feeding a pane.
fn is_structural(action: &Action) -> bool {
    !matches!(action, Action::InputTo { .. } | Action::Input(_))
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
    }
}

fn spawn_acceptor(
    listener: tokio::net::UnixListener,
    registry: Arc<Registry>,
    requests: mpsc::UnboundedSender<crate::ipc::ClientRequest>,
    wake: Arc<Wake>,
) {
    tokio::spawn(async move {
        let mut next_id = 1u64;
        while let Ok((stream, _)) = listener.accept().await {
            let id = next_id;
            next_id += 1;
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
    });
}

// ---------------------------------------------------------------------------
// Follower: renders the shared tree at its own size
// ---------------------------------------------------------------------------

async fn run_client(cli: &Cli, socket: TmuxSocket, stream: tokio::net::UnixStream) -> Result<()> {
    let theme = Theme::from_socket(&socket).await;
    let prefix =
        Prefix::parse(tmux_socket::run(&socket, &["show-options", "-gv", "prefix"]).await.ok());

    let guard = TerminalGuard::enter()?;
    install_panic_hook(Arc::new(|| {}));
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let size = terminal.size()?;
    let mut term_area = Rect::new(0, 0, size.width, size.height);

    let (mut read_half, mut write_half) = tokio::io::split(stream);
    write_half
        .write_all(&crate::ipc::encode_json(&crate::ipc::ToServer::Hello {
            cols: term_area.width,
            rows: term_area.height,
        })?)
        .await?;

    let wake = Wake::new();
    let terms = Terms::new();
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
        session: cli.session.clone(),
        pending: Vec::new(),
        note: Some(("following another ttree-tile".to_string(), Instant::now())),
    };
    let mut ui = UiState::new(theme, prefix, !cli.no_animations);
    let mut input = spawn_input_thread(wake.clone());

    loop {
        while let Ok(frame) = frames_rx.try_recv() {
            ui.dirty = true;
            if !apply_frame(&mut ws, &terms, frame) {
                ui.quit = true;
            }
        }

        for action in std::mem::take(&mut ws.pending) {
            let frame = crate::ipc::encode_json(&crate::ipc::ToServer::Do(action))?;
            if write_half.write_all(&frame).await.is_err() {
                ui.quit = true;
            }
        }

        ui.rects.clear();
        ws.tree.layout_into(body(term_area), &mut ui.rects);
        let _ = ws.tree.take_dirty();

        maybe_draw(&mut terminal, &mut ws, &mut ui)?;
        if ui.quit {
            break;
        }

        let deadline = next_deadline(&ui);
        let mut resized = None;
        tokio::select! {
            Some(ev) = input.recv() => {
                if let Event::Resize(cols, rows) = ev {
                    resized = Some((cols, rows));
                }
                handle_event(&mut ws, &mut ui, ev, &mut term_area);
            }
            _ = wake.wait() => {}
            _ = sleep_until(deadline) => {}
        }
        if let Some((cols, rows)) = resized {
            let _ = write_half
                .write_all(&crate::ipc::encode_json(&crate::ipc::ToServer::Resized { cols, rows })?)
                .await;
        }
    }

    let _ = write_half.write_all(&crate::ipc::encode_json(&crate::ipc::ToServer::Bye)?).await;
    drop(guard);
    Ok(())
}

/// Apply one frame from the authority. `false` means it said goodbye.
fn apply_frame(ws: &mut ClientWs, terms: &Arc<Terms>, frame: crate::ipc::Frame) -> bool {
    match frame {
        crate::ipc::Frame::Output { pane, data } => terms.output(&pane, &data),
        crate::ipc::Frame::Json(body) => {
            match serde_json::from_slice::<crate::ipc::ToClient>(&body) {
                Ok(crate::ipc::ToClient::Snapshot { tree, session, sizes }) => {
                    ws.tree = *tree;
                    ws.session = session;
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
                    terms.output(&pane, &screen);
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

fn handle_event(ws: &mut dyn Workspace, ui: &mut UiState, event: Event, term_area: &mut Rect) {
    match event {
        Event::Key(key) => on_key(ws, ui, key),
        Event::Mouse(m) => on_mouse(ws, ui, m),
        Event::Resize(cols, rows) => {
            *term_area = Rect::new(0, 0, cols, rows);
            ui.dirty = true;
        }
        Event::Paste(text) => {
            if let Some(node) = ws.tree().focused_leaf() {
                ws.request(Action::InputTo { node, bytes: text.into_bytes() });
            }
        }
        Event::FocusGained | Event::FocusLost => {}
    }
}

/// Draw, but no more often than the frame cap, and only when something changed.
fn maybe_draw<W: Workspace + ?Sized>(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    ws: &mut W,
    ui: &mut UiState,
) -> Result<bool> {
    let writes = ws.terms().write_count();
    if writes != ui.last_writes {
        ui.last_writes = writes;
        ui.dirty = true;
    }
    if ui.fx.is_running() {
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
    draw(terminal, ws, ui)?;
    ui.last_draw = Instant::now();
    ui.dirty = false;
    Ok(true)
}

/// When the loop should wake on its own: only while something is in flight.
fn next_deadline(ui: &UiState) -> Option<Instant> {
    if ui.fx.is_running() || ui.dirty {
        Some(ui.last_draw + FRAME)
    } else {
        None
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        // Nothing scheduled: never wake on our own account.
        None => std::future::pending().await,
    }
}
