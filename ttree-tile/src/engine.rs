//! The tiling server: the one process that talks to tmux.
//!
//! Everything that mutates the workspace goes through [`Engine::apply`],
//! whether it came from this instance's keyboard, from its mouse, or over the
//! socket from a second instance. That single entry point is what makes "one
//! authority, any number of clients" true rather than aspirational: there is
//! exactly one place where a `resize-window` or a `send-keys` can originate.
//!
//! The performance rules from the spec live here as code, not as intentions:
//! [`Engine::relayout`] recomputes every rect from the weights, and then issues
//! tmux calls *only* for the leaves whose rect actually changed.

use anyhow::Result;
use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};
use slotmap::SecondaryMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ttree_core::control_mode::{ControlClient, Notification};
use ttree_core::tmux_socket::{self, TmuxSocket};

use crate::persist;
use crate::sidebar;
use crate::terms::{Terms, Wake};
use crate::tmux_tile::{self, Session, WindowInfo};
use crate::tree::{content_rect, Direction, Layout, Leaf, NodeId, Tree};

/// Every way the workspace can change.
///
/// Serializable because a second instance sends these over the socket rather
/// than mutating anything itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Action {
    /// Focus a specific node (a mouse click, or a client's request).
    FocusNode(NodeId),
    FocusDir(Direction),
    /// Select the parent container of the selection (`a`).
    FocusParent,
    /// Select one level back down from a selected container (`d`).
    FocusChild,
    MoveDir(Direction),
    /// Split the focused leaf and run `command` (or the shell) in the new one.
    Split {
        layout: Layout,
        command: Option<String>,
    },
    Retype(Layout),
    Close,
    CloseNode(NodeId),
    /// Move the focused pane's border `step` of its split in `dir`, the way
    /// tmux's `resize-pane` does.
    Resize {
        dir: Direction,
        step: f32,
    },
    /// Put the border between two children of a container at an absolute
    /// share. The border-drag path.
    SetSplit {
        container: NodeId,
        index: usize,
        share: f32,
    },
    ReparentBeside {
        id: NodeId,
        target: NodeId,
        layout: Layout,
        after: bool,
    },
    ReparentIntoGroup {
        id: NodeId,
        target: NodeId,
        layout: Layout,
    },
    /// Pull an existing window from elsewhere on the same tmux server in.
    Import(String),
    /// Record the arrangement plus every pane's directory and program, under
    /// this name (the session's name when empty).
    SaveSnapshot(String),
    /// Bring back the named snapshot: live windows return to their saved
    /// places and panes that are gone are respawned, through restore rules.
    RestoreSnapshot(String),
    /// Remove a saved snapshot.
    DeleteSnapshot(String),
    /// Create a detached tmux session with this name, from the sessions view.
    NewSession(String),
    /// Run one tmux command on this server, as tmux's own `:` prompt does.
    /// What it printed, or the error it answered with, goes in the bar.
    RunCommand(String),
    /// Rename a tmux session or window, by id, from the sessions view.
    RenameTarget {
        id: String,
        name: String,
    },
    /// Kill a tmux session or window, by id, from the sessions view. The
    /// workspace's own session is refused.
    KillTarget(String),
    /// Name a pane by renaming its tmux window. An empty name hands naming
    /// back to tmux, which then follows the running command again.
    Rename {
        node: NodeId,
        name: String,
    },
    /// Turn the focused leaf's tmux panes into tiles of their own, keeping the
    /// split structure tmux had.
    Unpack,
    /// The same for every leaf in the workspace: converting a session that was
    /// laid out with plain tmux panes into a tiled one.
    UnpackAll,
    /// Bytes for the focused leaf's pane.
    Input(Vec<u8>),
    /// Bytes for a specific leaf, so a click-to-focus and the keystroke that
    /// follows it cannot race.
    InputTo {
        node: NodeId,
        bytes: Vec<u8>,
    },
    /// Scroll a leaf's pane through its tmux history, `lines` back (negative
    /// towards the live screen). Only the authority's own wheel asks for this;
    /// see [`crate::history`].
    ScrollHistory {
        node: NodeId,
        lines: i32,
    },
    /// Send a pane, or every pane in a selected container, to another
    /// workspace, named or by its number in the workspaces list. Its tmux
    /// windows move there with their processes and leave this layout.
    SendToWorkspace {
        node: NodeId,
        target: String,
    },
}

/// tmux notifications, queued for the render loop.
///
/// The control client delivers them on its own task; parking them here and
/// waking the loop through the same [`Wake`] pane output uses means the loop
/// waits on exactly one thing, and a pane dying while the screen is idle still
/// shows up immediately.
#[derive(Default)]
pub struct Notifications {
    queue: Mutex<Queue>,
    wake: Mutex<Option<Arc<Wake>>>,
    /// The last connection number handed out.
    issued: AtomicU64,
}

/// Queued notifications, and the one connection they are taken from.
#[derive(Default)]
struct Queue {
    /// A switch attaches to the new session before letting go of the old
    /// connection, and the old one's `%exit` must not read as the new one
    /// dropping, so only this connection's notifications are queued.
    connection: u64,
    notes: VecDeque<Notification>,
}

impl Notifications {
    pub fn set_wake(&self, wake: Arc<Wake>) {
        if let Ok(mut slot) = self.wake.lock() {
            *slot = Some(wake);
        }
    }

    /// A number for a new connection, whose notifications are dropped until
    /// [`Notifications::make_current`] is called with it.
    fn issue(&self) -> u64 {
        self.issued.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Take notifications from this connection only, from now on, dropping
    /// whatever another one queued. Under the queue's lock, so no push can
    /// check the old connection and land after the switch.
    fn make_current(&self, connection: u64) {
        if let Ok(mut q) = self.queue.lock() {
            q.connection = connection;
            q.notes.clear();
        }
    }

    fn push(&self, connection: u64, note: Notification) {
        match self.queue.lock() {
            Ok(mut q) if q.connection == connection => q.notes.push_back(note),
            _ => return,
        }
        if let Ok(wake) = self.wake.lock() {
            if let Some(wake) = wake.as_ref() {
                wake.notify();
            }
        }
    }

    fn drain(&self) -> Vec<Notification> {
        self.queue.lock().map(|mut q| q.notes.drain(..).collect()).unwrap_or_default()
    }
}

/// What arriving in a workspace found, for the note that says so.
struct Arrival {
    /// The sidebar saved with the layout, if there was a layout.
    sidebar: Option<sidebar::Prefs>,
    restored: bool,
    /// Saved panes whose windows are gone.
    gone: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Live,
    /// The control connection is gone. The view shows a banner and the engine
    /// retries with backoff.
    Reconnecting {
        attempts: u32,
        reason: Option<String>,
    },
}

pub struct Engine {
    pub tree: Tree,
    pub terms: Arc<Terms>,
    pub session: Session,
    /// The session to put back if ttree-tile crashes, shared with the panic
    /// hook. Kept in step with `session`, so a crash after a switch restores
    /// the session being tiled, not the one ttree-tile started on.
    pub current_session: Arc<Mutex<Session>>,
    pub socket: TmuxSocket,
    /// Where pane output goes. Held so a reconnect re-attaches the same sink:
    /// for a lone instance this is just the terminal table, and for one with
    /// followers it is the relay that also fans output out over the socket.
    sink: Arc<dyn ttree_core::control_mode::OutputSink>,
    ctl: Option<ControlClient>,
    pub notifications: Arc<Notifications>,
    /// The last computed layout, kept allocated across frames.
    pub rects: SecondaryMap<NodeId, Rect>,
    pub area: Rect,
    pub status: Status,
    pub layout_file: Option<PathBuf>,
    /// The left pane's shown/width/view state, saved with the layout.
    pub sidebar: sidebar::Prefs,
    /// A structural change happened that the layout file does not have yet.
    layout_unsaved: Option<Instant>,
    /// When the next reconnect attempt is due.
    retry_at: Option<Instant>,
    /// A short-lived line for the status bar.
    pub message: Option<(String, Instant)>,
    /// Set when tmux told us a window's pane set changed, so the next tick
    /// re-reads the window list instead of guessing.
    windows_stale: bool,
    /// Panes that closed on their own, waiting for the view to animate them.
    closed: Vec<NodeId>,
    /// Set when the workspace itself is gone, with why. The view exits.
    pub ended: Option<String>,
    /// What respawned panes' programs come back as; see [`crate::restore`].
    rules: Vec<crate::restore::Rule>,
    /// The window of the shell that exists only because the workspace had to
    /// hold something: tmux's first window of a session created just now, or
    /// the shell an empty workspace starts with. Restoring a snapshot replaces
    /// it if nothing has been run in it.
    starter: Option<String>,
    /// Where named snapshots are kept.
    snapshot_dir: Option<std::path::PathBuf>,
    /// The `automatic-rename-format` each window gets: the user's, behind one
    /// that names a window after the Claude Code session in it.
    name_format: String,
    /// The tmux pane ttree-tile itself is running in, when that pane is on
    /// this server. Its window is never imported.
    pub own_pane: Option<String>,
}

impl Engine {
    /// Bring up the session, the control connection, and the tree.
    pub async fn start(
        socket: TmuxSocket,
        session_name: &str,
        area: Rect,
        restore: bool,
        terms: Arc<Terms>,
        sink: Arc<dyn ttree_core::control_mode::OutputSink>,
    ) -> Result<Engine> {
        let content = content_rect(area);
        let session = Session::ensure(&socket, session_name, content.width, content.height).await?;
        let (ctl, notes) = ControlClient::attach(&socket, &session.id, sink.clone()).await?;
        let notifications = Arc::new(Notifications::default());
        let connection = notifications.issue();
        notifications.make_current(connection);
        forward_notifications(notes, notifications.clone(), connection);

        let live = tmux_tile::list_windows(&ctl, &session.id).await.unwrap_or_default();
        let (rules, rules_error) = match crate::restore::config_path() {
            Some(path) => match crate::restore::load(&path) {
                Ok(rules) => (rules, None),
                Err(e) => (Vec::new(), Some(e)),
            },
            None => (Vec::new(), None),
        };

        let mut engine = Engine {
            tree: Tree::new(Layout::SplitH),
            terms,
            current_session: Arc::new(Mutex::new(session.clone())),
            session,
            socket,
            sink,
            ctl: Some(ctl),
            notifications,
            rects: SecondaryMap::new(),
            area,
            status: Status::Live,
            layout_file: None,
            sidebar: sidebar::Prefs::default(),
            layout_unsaved: None,
            retry_at: None,
            message: None,
            windows_stale: false,
            closed: Vec::new(),
            ended: None,
            rules,
            starter: None,
            snapshot_dir: persist::snapshot_dir(),
            name_format: tmux_tile::name_format(tmux_tile::AUTOMATIC_NAME),
            own_pane: None,
        };
        if let Some(e) = rules_error {
            engine.note(format!("restore rules ignored: {e}"));
        }
        let arrival = engine.load_workspace(&live, restore).await?;
        if let Some(prefs) = arrival.sidebar.clone() {
            engine.sidebar = prefs;
        }
        engine.note_arrival(&arrival, false);
        Ok(engine)
    }

    /// Build the tree for the session the engine has just attached to: its
    /// layout file, reconciled against the windows it really has.
    ///
    /// Starting and switching both come through here, so a workspace switched
    /// to comes back exactly as one started on does: what still runs is
    /// reattached and seeded from tmux, saved panes whose windows are gone are
    /// dropped, windows the layout never saw are appended, and an empty
    /// workspace gets one shell.
    async fn load_workspace(&mut self, live: &[WindowInfo], restore: bool) -> Result<Arrival> {
        self.layout_file = persist::layout_path(&self.session.name, &self.socket.slug());
        if let Some(ctl) = &self.ctl {
            let theirs = ctl.command("show-options -gwv automatic-rename-format").await;
            if let Some(format) =
                theirs.ok().filter(|r| !r.error).map(|r| r.first_line()).filter(|f| !f.is_empty())
            {
                self.name_format = tmux_tile::name_format(&format);
            }
        }
        // For panes opened from here on, by ttree-tile or by anybody in the
        // session; `Session::ensure` gave it to a new session's first.
        if crate::graphics::supported() {
            if let Some(ctl) = &self.ctl {
                let _ = ctl.send(format!(
                    "set-environment -t {} {} 1",
                    tmux_tile::quote(&self.session.id),
                    crate::graphics::CLAUDE_IMAGES_ENV
                ));
            }
        }
        let saved = if restore {
            self.layout_file.as_deref().and_then(|p| persist::load(p).ok().flatten())
        } else {
            None
        };
        // tmux cannot create a session without a window, so a session made just
        // now holds a shell nobody asked for yet.
        self.starter =
            if self.session.created { live.first().map(|w| w.window.clone()) } else { None };
        let mut tree = match &saved {
            Some(s) => persist::from_saved(s),
            None => Tree::new(Layout::SplitH),
        };
        let plan = persist::reconcile(&mut tree, live);
        self.tree = tree;
        // Node ids only mean something in the tree they came from.
        self.rects = SecondaryMap::new();
        self.closed.clear();

        // Reattach to what is still running. A pane whose window is gone is not
        // brought back by itself: starting programs happens only when the user
        // restores a snapshot.
        let mut tagged = false;
        for info in live {
            if let Some(id) = self.tree.leaf_by_window(&info.window) {
                self.adopt(id, info);
                tagged |= self.ensure_key(id, info);
            }
        }
        if tagged {
            self.settle().await;
        }
        let gone = plan.respawn.len();
        for id in plan.respawn {
            self.tree.close(id);
        }
        // An empty workspace (no saved layout, nothing running) starts with one
        // shell, because a tiling manager with nothing in it cannot be used.
        if self.tree.leaves().is_empty() {
            self.spawn_first_leaf().await?;
        }
        // Start on a pane, never on a container: a fresh tree's focus is its
        // root, which would otherwise be a selected workspace.
        if !self.tree.is_leaf(self.tree.focused) {
            if let Some(first) = self.tree.focused_leaf().or(self.tree.leaves().first().copied()) {
                self.tree.focus(first);
            }
        }
        let restored = saved.is_some();
        Ok(Arrival { sidebar: saved.map(|s| s.sidebar), restored, gone })
    }

    /// Say what arriving in a workspace found.
    fn note_arrival(&mut self, arrival: &Arrival, switched: bool) {
        let name = self.session.name.clone();
        if arrival.gone > 0 {
            let snapshot = self
                .snapshot_dir
                .as_deref()
                .is_some_and(|d| !persist::list_snapshots(d).is_empty());
            let hint = if snapshot { "; press R to pick a snapshot to restore" } else { "" };
            self.note(format!("{} panes from last time are gone{hint}", arrival.gone));
        } else if self.session.created && switched {
            self.note(format!("created workspace {name}"));
        } else if self.session.created {
            self.note(format!("created tmux session {name}"));
        } else if switched {
            self.note(format!("switched to {name}"));
        } else if arrival.restored {
            self.note(format!("reattached {} panes", self.tree.leaves().len()));
        }
    }

    /// Make `session` the one being tiled, and the one a crash puts back.
    fn set_session(&mut self, session: Session) {
        self.share_session(&session);
        self.session = session;
    }

    /// Tell the panic hook which session to put back.
    fn share_session(&self, session: &Session) {
        let mut shared = self.current_session.lock().unwrap_or_else(|e| e.into_inner());
        *shared = session.clone();
    }

    /// Move from the session being tiled to `name`, creating it if it does not
    /// exist.
    ///
    /// The session left is handed back the way exiting hands it back (layout
    /// saved, window sizes re-fitted, then its options restored) before the
    /// next one is set up, so only one session is ever in ttree-tile's hands.
    /// The old control connection stays attached until the new one has
    /// answered a command, so when the new one fails the old session is simply
    /// set up again and nothing it was showing stopped streaming. `Err` means
    /// the engine is still on the workspace it was on.
    ///
    /// The coordination socket and followers are the caller's: see
    /// `switch_workspace` in the app.
    pub async fn switch_to(&mut self, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            anyhow::bail!("a workspace needs a name");
        }
        if name == self.session.name {
            return Ok(());
        }
        self.save_layout_now();
        self.settle().await;
        self.session.restore_blocking(&self.socket);

        let content = content_rect(self.area);
        let target = match Session::ensure(&self.socket, name, content.width, content.height).await
        {
            Ok(target) => target,
            Err(e) => {
                self.stay().await;
                return Err(anyhow::anyhow!("could not open workspace {name}: {e:#}"));
            }
        };
        // From here a crash leaves the target in ttree-tile's hands, not the
        // session handed back just now.
        self.share_session(&target);

        let connection = self.notifications.issue();
        let attached = async {
            let (ctl, notes) =
                ControlClient::attach(&self.socket, &target.id, self.sink.clone()).await?;
            forward_notifications(notes, self.notifications.clone(), connection);
            // tmux acknowledging the attach does not mean the connection
            // lasts: something can end the session the moment a client
            // arrives. A reply over the new connection is what shows it works,
            // and the window list is needed anyway.
            let live = tmux_tile::list_windows(&ctl, &target.id).await?;
            anyhow::Ok((ctl, live))
        }
        .await;
        let (ctl, live) = match attached {
            Ok(attached) => attached,
            Err(e) => {
                target.restore_blocking(&self.socket);
                self.stay().await;
                return Err(anyhow::anyhow!("could not open workspace {name}: {e:#}"));
            }
        };

        self.notifications.make_current(connection);
        // Dropping the old connection ends it, and its panes' screens go too:
        // nothing arrives for them any more.
        self.ctl = Some(ctl);
        for id in self.tree.leaves() {
            let pane = self.tree.leaf(id).map(|l| l.pane.clone()).unwrap_or_default();
            if !pane.is_empty() {
                self.terms.remove(&pane);
            }
        }
        self.set_session(target);
        self.status = Status::Live;
        self.retry_at = None;
        self.windows_stale = false;
        self.layout_unsaved = None;
        let arrival = self.load_workspace(&live, true).await?;
        self.note_arrival(&arrival, true);
        Ok(())
    }

    /// Carry on in the session a failed switch handed back: set it up again
    /// and push every pane's size, since handing it back let tmux re-fit its
    /// windows.
    async fn stay(&mut self) {
        let session = self.session.clone();
        self.share_session(&session);
        if let Err(e) = session.reclaim(&self.socket).await {
            self.note(format!("could not set {} up again: {e:#}", session.name));
        }
        for id in self.tree.leaves() {
            if let Some(leaf) = self.tree.leaf_mut(id) {
                leaf.rect = Rect::default();
            }
        }
    }

    /// Send a pane, or every pane in a selected container, to another
    /// workspace.
    ///
    /// `move-window` keeps each pane's id, process and scrollback, and the
    /// window keeps its key, so the workspace it lands in adopts it as a new
    /// window the next time it is shown, as it adopts any window its layout
    /// has not seen. Sending every pane is refused: the session would end with
    /// its last window, and this workspace with it.
    async fn send_to_workspace(&mut self, node: NodeId, target: &str) -> Result<()> {
        let list = crate::workspaces::list(&self.socket).await;
        let dest = match crate::workspaces::resolve_target(target, &list) {
            Ok(dest) => dest.clone(),
            Err(why) => {
                self.note(why);
                return Ok(());
            }
        };
        if dest.id == self.session.id {
            self.note(format!("already in {}", dest.name));
            return Ok(());
        }
        let moving: Vec<NodeId> = self
            .tree
            .subtree(node)
            .into_iter()
            .filter(|id| self.tree.leaf(*id).is_some_and(|l| !l.window.is_empty()))
            .collect();
        if moving.is_empty() {
            return Ok(());
        }
        if moving.len() >= self.tree.leaves().len() {
            self.note(format!(
                "not sending every pane to {}: this workspace would end with nothing in it",
                dest.name
            ));
            return Ok(());
        }

        let mut sent = 0;
        let mut failure = None;
        for id in moving {
            let Some((window, pane)) =
                self.tree.leaf(id).map(|l| (l.window.clone(), l.pane.clone()))
            else {
                continue;
            };
            let ctl = self.ctl.as_ref().ok_or_else(|| anyhow::anyhow!("not connected to tmux"))?;
            // Re-fitted before it goes: in a workspace nobody is showing,
            // nothing would ever size it again.
            let _ = ctl.send(tmux_tile::refit_window_cmd(&window));
            let failed = match ctl.command(tmux_tile::send_window_cmd(&window, &dest.id)).await {
                Ok(reply) if reply.error => Some(reply.text()),
                Ok(_) => None,
                Err(e) => Some(e.to_string()),
            };
            if let Some(why) = failed {
                failure = Some(format!("could not send {window} to {}: {why}", dest.name));
                break;
            }
            // Out of the tree only: closing it the usual way kills its window,
            // which is the one thing that must not happen to it.
            self.tree.close(id);
            self.terms.remove(&pane);
            sent += 1;
        }
        if sent > 0 {
            self.layout_unsaved = Some(Instant::now());
        }
        if let Some(why) = failure {
            self.windows_stale = true;
            anyhow::bail!(why);
        }
        let panes = if sent == 1 { "1 pane".to_string() } else { format!("{sent} panes") };
        self.note(format!("sent {panes} to {}", dest.name));
        Ok(())
    }

    fn adopt(&mut self, id: NodeId, info: &tmux_tile::WindowInfo) {
        let content = self
            .tree
            .leaf(id)
            .map(|l| content_rect(l.rect))
            .unwrap_or_else(|| content_rect(self.area));
        if let Some(leaf) = self.tree.leaf_mut(id) {
            leaf.window = info.window.clone();
            leaf.pane = info.pane.clone();
            leaf.panes = info.panes;
            if leaf.title.is_empty() {
                leaf.title = info.name.clone();
            }
        }
        // Prefer the size tmux says the window has: this leaf may not have
        // been laid out yet, and a parser at the wrong width would wrap
        // whatever arrives before the first layout pass.
        let rows = if info.height > 0 { info.height } else { content.height.max(1) };
        let cols = if info.width > 0 { info.width } else { content.width.max(1) };
        self.open_screen(&info.pane, rows, cols);
        self.terms.resize(&info.pane, rows, cols);
        self.set_window_options(&info.window);
    }

    /// Have tmux name a window after the Claude Code session in it, and let
    /// its programs send images when the terminal can draw them.
    fn set_window_options(&self, window: &str) {
        if let Some(ctl) = self.ctl.as_ref().filter(|_| !window.is_empty()) {
            for command in tmux_tile::name_after_program_cmds(window, &self.name_format) {
                let _ = ctl.send(command);
            }
            if crate::graphics::supported() {
                let _ = ctl.send(tmux_tile::allow_images_cmd(window));
            }
        }
    }

    /// Give a pane a screen if it has none, filled from what tmux shows.
    ///
    /// Every screen is created here, so every one starts from tmux's picture
    /// of the pane instead of blank: an adopted, imported, unpacked or
    /// restored pane used to stay empty until its program happened to write
    /// again, which for an idle prompt or an editor meant never.
    fn open_screen(&self, pane: &str, rows: u16, cols: u16) {
        if self.terms.get(pane).is_none() {
            self.terms.ensure(pane, rows, cols);
            self.seed(pane);
        }
    }

    /// Read a pane's screen from tmux, once, over the control connection: no
    /// PTY, no process, nothing polled.
    ///
    /// The capture races the pane's `%output`, and the ordering here is the one
    /// that neither loses nor repeats anything. tmux parses a pane's bytes into
    /// its grid and queues them for this client in the same step, and replies
    /// travel in the same ordered stream, so output before the reply is in the
    /// capture and output after it is not. The screen is therefore replaced on
    /// the reader task at the reply itself ([`ControlClient::command_then`]).
    /// Replacing it later, when the loop gets to it, would paint over whatever
    /// arrived in between; holding output from the moment the command is sent
    /// would replay bytes the capture already has, and a replayed line feed
    /// scrolls the screen.
    fn seed(&self, pane: &str) {
        let Some(ctl) = self.ctl.as_ref().filter(|_| !pane.is_empty()) else { return };
        let sink = self.sink.clone();
        let target = pane.to_string();
        let _ = ctl.command_then(&tmux_tile::seed_cmds(pane), move |replies| {
            if let Some(seed) = tmux_tile::parse_seed(&replies) {
                sink.reset(&target, seed.rows, seed.cols, &seed.bytes);
            }
        });
    }

    async fn spawn_first_leaf(&mut self) -> Result<()> {
        let key = crate::restore::new_key();
        let (window, pane) = self.new_window(&[], None, &key).await?;
        self.tag_window(&window, &key);
        self.settle().await;
        self.starter = Some(window.clone());
        let root = self.tree.root;
        let mut leaf = Leaf::new(window, pane.clone());
        leaf.key = key;
        let id = self.tree.push_leaf(root, leaf);
        let content = content_rect(self.area);
        self.open_screen(&pane, content.height.max(1), content.width.max(1));
        self.tree.focus(id);
        self.layout_unsaved = Some(Instant::now());
        Ok(())
    }

    async fn new_window(
        &self,
        command: &[String],
        cwd: Option<&str>,
        key: &str,
    ) -> Result<(String, String)> {
        let ctl = self.ctl.as_ref().ok_or_else(|| anyhow::anyhow!("not connected to tmux"))?;
        tmux_tile::new_window(ctl, &self.session.id, command, cwd, Some(key)).await
    }

    /// Give a leaf from a saved layout, whose window no longer exists, a new
    /// window. This is how a restored layout comes back after tmux itself went
    /// away.
    ///
    /// A command ttree-tile itself started the pane with runs again. Otherwise
    /// a restore rule may bring back the program that was running, and with no
    /// rule the pane is a shell again. Either way it starts in the directory it
    /// was left in, under the same `TTREE_TILE_PANE` id.
    pub async fn respawn(&mut self, id: NodeId) -> Result<()> {
        let Some(leaf) = self.tree.leaf_mut(id) else { return Ok(()) };
        if leaf.key.is_empty() {
            leaf.key = crate::restore::new_key();
        }
        let (explicit, argv, cwd, key) =
            (leaf.command.clone(), leaf.argv.clone(), leaf.cwd.clone(), leaf.key.clone());
        let command = match explicit {
            Some(command) => vec![command],
            None => argv
                .as_deref()
                .and_then(|argv| crate::restore::command_for(&self.rules, argv))
                .unwrap_or_default(),
        };
        let cwd = cwd.filter(|dir| std::path::Path::new(dir).is_dir());
        let (window, pane) = self.new_window(&command, cwd.as_deref(), &key).await?;
        self.tag_window(&window, &key);
        self.settle().await;
        let content = self.tree.leaf(id).map(|l| content_rect(l.rect)).unwrap_or_default();
        if let Some(leaf) = self.tree.leaf_mut(id) {
            leaf.window = window;
            leaf.pane = pane.clone();
            leaf.rect = Rect::default(); // force a resize on the next pass
        }
        self.open_screen(&pane, content.height.max(1), content.width.max(1));
        self.layout_unsaved = Some(Instant::now());
        Ok(())
    }

    /// The single mutation entry point.
    pub async fn apply(&mut self, action: Action) -> Result<()> {
        if let Some(changed) = arrange(&mut self.tree, &action) {
            if changed {
                self.layout_unsaved = Some(Instant::now());
            }
            return Ok(());
        }
        match action {
            Action::FocusNode(_)
            | Action::FocusDir(_)
            | Action::FocusParent
            | Action::FocusChild
            | Action::MoveDir(_)
            | Action::Retype(_)
            | Action::Resize { .. }
            | Action::SetSplit { .. }
            | Action::ReparentBeside { .. }
            | Action::ReparentIntoGroup { .. } => {}
            Action::Split { layout, command } => {
                // Beside the selection, so a selected container gets the new
                // pane next to the whole of it. An empty workspace's selection
                // is its root, which just takes the pane.
                let target = self.tree.focused;
                let key = crate::restore::new_key();
                let spawn: Vec<String> = command.iter().cloned().collect();
                let (window, pane) = self.new_window(&spawn, None, &key).await?;
                self.tag_window(&window, &key);
                self.settle().await;
                let mut leaf = Leaf::new(window, pane.clone());
                leaf.command = command;
                leaf.key = key;
                let content = content_rect(self.area);
                self.open_screen(&pane, content.height.max(1), content.width.max(1));
                if layout.is_group() {
                    self.tree.add_to_group(target, layout, leaf);
                } else {
                    self.tree.split(target, layout, leaf);
                }
                self.layout_unsaved = Some(Instant::now());
            }
            // The whole selection, a container with every pane in it included.
            Action::Close => self.close_node(self.tree.focused),
            Action::CloseNode(id) => self.close_node(id),
            Action::SaveSnapshot(name) => self.save_snapshot(&name).await,
            Action::RestoreSnapshot(name) => self.restore_snapshot(&name).await?,
            Action::DeleteSnapshot(name) => {
                if let Some(dir) = self.snapshot_dir.clone() {
                    match persist::delete_snapshot(&dir, &name) {
                        Ok(()) => self.note(format!("deleted snapshot {name}")),
                        Err(e) => self.note(format!("could not delete snapshot {name}: {e}")),
                    }
                }
            }
            Action::NewSession(name) => {
                // An empty prompt is a change of mind, not a session.
                let name = name.trim();
                if name.is_empty() {
                    return Ok(());
                }
                // Through ttree-core's guarded calls, on this workspace's own
                // server, as ttree's `n` makes one: detached, so nothing moves.
                let id = ttree_core::actions::Actions::new_session_on(&self.socket, name).await?;
                self.note(format!("created session {name} ({id})"));
            }
            Action::RenameTarget { id, name } => {
                let name = name.trim();
                if name.is_empty() {
                    return Ok(());
                }
                // The sigil is what tells tmux the kind, and the guarded calls
                // refuse anything that is not a real id of that kind.
                match id.chars().next() {
                    Some('$') => {
                        ttree_core::actions::Actions::rename_session_on(&self.socket, &id, name)
                            .await?
                    }
                    Some('@') => {
                        ttree_core::actions::Actions::rename_window_on(&self.socket, &id, name)
                            .await?
                    }
                    _ => anyhow::bail!("not renaming {id:?}: not a session or window id"),
                }
            }
            Action::KillTarget(id) => {
                // The workspace's session holds every pane on screen: killing
                // it would end ttree-tile under the person using it.
                if id == self.session.id {
                    anyhow::bail!(
                        "not killing {}: it is this workspace's own session",
                        self.session.name
                    );
                }
                match id.chars().next() {
                    Some('$') => {
                        ttree_core::actions::Actions::kill_session_on(&self.socket, &id).await?
                    }
                    Some('@') => {
                        ttree_core::actions::Actions::kill_window_on(&self.socket, &id).await?
                    }
                    _ => anyhow::bail!("not killing {id:?}: not a session or window id"),
                }
            }
            Action::Import(target) => {
                let ctl = self.ctl.as_ref().ok_or_else(|| anyhow::anyhow!("not connected"))?;
                // A name becomes one window id first: tmux would look a bare
                // name up only in this workspace, and the window that arrives
                // is found again by id.
                let window = tmux_tile::resolve_window(ctl, &self.session.id, &target).await?;
                // Never the window ttree-tile is drawn in: it would be tiled
                // into its own workspace, drawing itself, with two clients
                // fighting over its size. ttree refuses to mirror the session
                // it runs in for the same reason.
                if let Some(own) = self.own_pane.as_deref() {
                    if tmux_tile::window_holds_pane(ctl, &window, own).await {
                        anyhow::bail!("not importing {window}: {}", tmux_tile::OWN_WINDOW_REFUSAL);
                    }
                }
                let info = tmux_tile::import_window(ctl, &self.session.id, &window).await?;
                let mut leaf = Leaf::new(info.window.clone(), info.pane.clone());
                leaf.title = info.name.clone();
                leaf.panes = info.panes;
                let content = content_rect(self.area);
                self.open_screen(&info.pane, content.height.max(1), content.width.max(1));
                // Beside the selection, as a split puts it; an empty workspace
                // is its root, which takes the pane.
                self.tree.split(self.tree.focused, Layout::SplitH, leaf);
                self.layout_unsaved = Some(Instant::now());
            }
            Action::RunCommand(command) => {
                let command = command.trim().to_string();
                if command.is_empty() {
                    return Ok(());
                }
                // tmux's own prompt runs one command; control mode would read
                // a second line as a second command, which `check_command`
                // refuses rather than running half of what was typed.
                let replied = {
                    let ctl = self
                        .ctl
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("not connected to tmux"))?;
                    ctl.command(command.clone()).await
                };
                match replied {
                    // The bar is one row, so what it printed is its first
                    // line; a command that printed nothing says it ran.
                    Ok(reply) => {
                        let first = reply.first_line();
                        let note = match (reply.error, first.is_empty()) {
                            (true, true) => format!("{command}: failed"),
                            (true, false) => first,
                            (false, true) => format!("ran {command}"),
                            (false, false) => first,
                        };
                        self.note(note);
                    }
                    Err(e) => self.note(format!("{e}")),
                }
                // It may have added, killed or moved windows, so what is on
                // screen is no longer known to match the session.
                self.windows_stale = true;
            }
            Action::Rename { node, name } => {
                // A container never reaches here: `arrange` named it and
                // returned. What is left is a pane, whose name is its tmux
                // window's, so that nothing in ttree-tile has to hold a label
                // tmux would overwrite the next time it auto-renamed.
                let Some(window) =
                    self.tree.leaf(node).map(|l| l.window.clone()).filter(|w| !w.is_empty())
                else {
                    return Ok(());
                };
                let ctl =
                    self.ctl.as_ref().ok_or_else(|| anyhow::anyhow!("not connected to tmux"))?;
                let name = name.trim().to_string();
                if name.is_empty() {
                    ctl.send(format!(
                        "set-option -w -t {} automatic-rename on",
                        tmux_tile::quote(&window)
                    ))?;
                    self.note("the pane is named automatically again".into());
                } else {
                    // The window, not a ttree-tile label: a label would be
                    // overwritten the next time tmux auto-renamed the window,
                    // and renaming turns that off for it, so the name sticks
                    // and every other tmux client sees it too. `--` so a name
                    // starting with `-` is not read as a flag.
                    ctl.send(format!(
                        "rename-window -t {} -- {}",
                        tmux_tile::quote(&window),
                        tmux_tile::quote(&name)
                    ))?;
                    // Shown now rather than when tmux's notification comes back.
                    if let Some(leaf) = self.tree.leaf_mut(node) {
                        leaf.title = name;
                    }
                    self.tree.mark_dirty(node);
                }
                self.layout_unsaved = Some(Instant::now());
            }
            Action::Unpack => {
                // A tmux window belongs to a pane; a selected container has
                // none of its own, and unpacking whichever pane is inside it
                // would act on something nobody picked.
                let focused = self.tree.focused;
                if !self.tree.is_leaf(focused) {
                    return Ok(());
                }
                match self.unpack(focused).await? {
                    0 => self.note("this pane is a single tmux pane; nothing to unpack".into()),
                    n => self.note(format!("unpacked {n} tmux panes into tiles")),
                }
            }
            Action::UnpackAll => {
                let mut total = 0;
                for id in self.tree.leaves() {
                    let multi = self.tree.leaf(id).map(|l| l.panes > 1).unwrap_or(false);
                    if multi {
                        total += self.unpack(id).await?;
                    }
                }
                if total > 0 {
                    self.note(format!("unpacked {total} tmux panes into tiles"));
                }
            }
            Action::Input(bytes) => {
                if let Some(focused) = self.tree.focused_leaf() {
                    self.send_input(focused, &bytes);
                }
            }
            Action::InputTo { node, bytes } => self.send_input(node, &bytes),
            Action::ScrollHistory { node, lines } => self.scroll_history(node, lines).await?,
            Action::SendToWorkspace { node, target } => {
                self.send_to_workspace(node, &target).await?
            }
        }
        Ok(())
    }

    /// Scroll a pane's history view and read what it shows at the new offset.
    ///
    /// Two requests over the one control connection, no process and nothing
    /// polled. The history size is asked for first, every step, because the
    /// offset has to be clamped before capturing: a start above the oldest line
    /// makes `capture-pane` return a single line, not the top screenful, and a
    /// pane keeps writing history while its view is open. The capture then
    /// fills the view on the reader task when it comes back. Only one capture
    /// per pane is out at a time; a step taken meanwhile is dropped.
    async fn scroll_history(&mut self, id: NodeId, lines: i32) -> Result<()> {
        let Some(leaf) = self.tree.leaf(id) else { return Ok(()) };
        let (pane, content) = (leaf.pane.clone(), content_rect(leaf.rect));
        if pane.is_empty() || self.terms.history_pending(&pane) {
            return Ok(());
        }
        let Some(ctl) = self.ctl.as_ref() else { return Ok(()) };
        let reply = ctl.command(crate::history::size_cmd(&pane)).await?;
        let Some(history) = crate::history::parse_size(&reply) else { return Ok(()) };
        let (rows, cols) = (content.height.max(1), content.width.max(1));
        let Some(offset) = self.terms.aim_history(&pane, lines, history, rows, cols) else {
            return Ok(());
        };
        let terms = self.terms.clone();
        let target = pane.clone();
        let sent =
            ctl.command_then(&[crate::history::capture_cmd(&pane, offset, rows)], move |replies| {
                let painted = replies.first().and_then(|r| crate::history::painted(r, rows));
                let width = replies.first().map(|r| crate::history::widest(r, rows)).unwrap_or(0);
                terms.fill_history(&target, offset, rows, cols.max(width), painted.as_deref());
            });
        if sent.is_err() {
            // Nothing will come back, so the view must not wait for it.
            self.terms.fill_history(&pane, offset, rows, cols, None);
        }
        Ok(())
    }

    /// Unpack one leaf's tmux window: every pane but the first moves into a
    /// window of its own, and the leaf becomes the split structure tmux had.
    ///
    /// Nothing is killed or restarted. `break-pane` moves a pane to a new
    /// window with its process, scrollback and pane id intact, so the programs
    /// running there never notice. The structure comes from the window's own
    /// `#{window_layout}`, read before anything moves. Returns how many panes
    /// the window held, or 0 when it was a single pane already.
    pub async fn unpack(&mut self, id: NodeId) -> Result<usize> {
        let Some(window) = self.tree.leaf(id).map(|l| l.window.clone()) else { return Ok(0) };
        if window.is_empty() {
            return Ok(0);
        }
        let ctl = self.ctl.as_ref().ok_or_else(|| anyhow::anyhow!("not connected to tmux"))?;
        let reply = ctl
            .command(format!(
                "display-message -p -t {} '#{{window_layout}}'",
                tmux_tile::quote(&window)
            ))
            .await?;
        if reply.error {
            anyhow::bail!("reading the layout of {window}: {}", reply.text());
        }
        let cell = crate::tmux_layout::parse(&reply.first_line())?;
        if !cell.is_split() {
            return Ok(0);
        }
        let panes = cell.panes();
        // The first pane stays where it is; each of the others moves out, one
        // at a time, so a failure part way leaves every pane somewhere real.
        for pane in panes.iter().skip(1) {
            let moved = ctl.command(format!("break-pane -d -s {}", tmux_tile::quote(pane))).await?;
            if moved.error {
                self.windows_stale = true;
                anyhow::bail!("could not move {pane} to its own window: {}", moved.text());
            }
        }
        // Each pane now heads a window of its own; list them to learn which.
        let live = tmux_tile::list_windows(ctl, &self.session.id).await?;
        let mut missing = Vec::new();
        let leaves = self
            .tree
            .graft(id, &cell, &mut |pane| match live.iter().find(|w| w.pane == pane) {
                Some(info) => {
                    let mut leaf = Leaf::new(info.window.clone(), info.pane.clone());
                    leaf.title = info.name.clone();
                    leaf
                }
                None => {
                    missing.push(pane.to_string());
                    Leaf::new(String::new(), pane)
                }
            })
            .unwrap_or_default();
        for leaf in &leaves {
            let Some(l) = self.tree.leaf(*leaf) else { continue };
            let pane = l.pane.clone();
            if let Some(info) = live.iter().find(|w| w.pane == pane) {
                self.open_screen(&pane, info.height.max(1), info.width.max(1));
                self.terms.resize(&pane, info.height.max(1), info.width.max(1));
            }
        }
        // Anything not found is reconciled by the next window refresh rather
        // than guessed at here.
        if !missing.is_empty() {
            self.windows_stale = true;
        }
        self.layout_unsaved = Some(Instant::now());
        Ok(panes.len())
    }

    fn close_node(&mut self, id: NodeId) {
        let removed = self.tree.close(id);
        for leaf in removed {
            if !leaf.window.is_empty() {
                if let Some(ctl) = &self.ctl {
                    let _ = ctl.send(tmux_tile::kill_window_cmd(&leaf.window));
                }
            }
            if !leaf.pane.is_empty() {
                self.terms.remove(&leaf.pane);
            }
        }
        self.layout_unsaved = Some(Instant::now());
    }

    /// Write bytes to a leaf's pane. Fire and forget: the reply carries nothing
    /// and waiting for it would put a round trip in front of every keystroke.
    pub fn send_input(&self, node: NodeId, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let Some(leaf) = self.tree.leaf(node) else { return };
        if leaf.pane.is_empty() {
            return;
        }
        // Whatever is sent is about the live screen, so a pane scrolled back
        // into its history shows that again.
        self.terms.close_history(&leaf.pane);
        if let Some(ctl) = &self.ctl {
            for cmd in tmux_tile::send_keys_cmds(&leaf.pane, bytes) {
                let _ = ctl.send(cmd);
            }
        }
    }

    /// Recompute every rect from the weights. Cheap arithmetic, run every
    /// frame; it touches nothing outside this process.
    pub fn compute_layout(&mut self, area: Rect) {
        self.area = area;
        self.tree.layout_into(area, &mut self.rects);
    }

    /// Recompute the layout and push the result to tmux.
    pub fn relayout(&mut self, area: Rect) -> usize {
        self.compute_layout(area);
        self.push_sizes()
    }

    /// Tell tmux about the sizes it does not know yet.
    ///
    /// Deliberately separate from [`Engine::compute_layout`]: during a border
    /// drag the new rects are drawn every frame from frozen content, and this
    /// runs once when the drag ends. Coalescing falls out of the design, since
    /// only the latest computed rect is ever compared against the cache.
    /// Returns how many `resize-window` calls it actually issued, which is
    /// what the tests assert on: the guard is only real if an unchanged layout
    /// issues zero.
    pub fn push_sizes(&mut self) -> usize {
        let changed = self.tree.commit_layout(&self.rects);
        if changed.is_empty() {
            return 0;
        }
        let mut sent = 0;
        for id in changed {
            let Some(leaf) = self.tree.leaf(id) else { continue };
            if leaf.window.is_empty() {
                continue;
            }
            let inner = content_rect(leaf.rect);
            // A hidden tab has no area: leaving it at its last size means
            // switching to it does not have to wait for a resize round trip.
            if inner.width == 0 || inner.height == 0 {
                continue;
            }
            let (window, pane) = (leaf.window.clone(), leaf.pane.clone());
            // Parser first, so the repaint tmux sends back already fits.
            self.terms.resize(&pane, inner.height, inner.width);
            if let Some(ctl) = &self.ctl {
                let _ = ctl.send(tmux_tile::resize_window_cmd(&window, inner.width, inner.height));
                sent += 1;
            }
        }
        sent
    }

    /// Handle everything the control client has queued, without blocking.
    pub fn drain_notifications(&mut self) -> bool {
        let notes = self.notifications.drain();
        let saw_any = !notes.is_empty();
        for note in notes {
            self.handle_notification(note);
        }
        // Flow control: tmux paused a pane because we fell behind. Resume it,
        // having by now consumed the backlog.
        for pane in self.terms.take_paused() {
            if let Some(ctl) = &self.ctl {
                let _ = ctl.send(tmux_tile::resume_cmd(&pane));
            }
        }
        saw_any
    }

    pub fn handle_notification(&mut self, note: Notification) {
        match note {
            Notification::WindowClose { window } | Notification::UnlinkedWindowClose { window } => {
                // This is how a pane whose process exited is announced, but it
                // is not proof by itself: moving a window out of a session that
                // then dies (exactly what importing does) sends the same
                // notification for a window that is alive and now ours. Re-read
                // the window list and let what tmux actually has decide;
                // `refresh_windows` closes a pane only if its window really is
                // gone.
                if self.tree.leaf_by_window(&window).is_some() {
                    self.windows_stale = true;
                }
            }
            Notification::WindowRenamed { window, name } => {
                if let Some(id) = self.tree.leaf_by_window(&window) {
                    if let Some(leaf) = self.tree.leaf_mut(id) {
                        leaf.title = name;
                    }
                    self.tree.mark_dirty(id);
                }
            }
            Notification::WindowPaneChanged { window, pane } => {
                if let Some(id) = self.tree.leaf_by_window(&window) {
                    let content =
                        self.tree.leaf(id).map(|l| content_rect(l.rect)).unwrap_or_default();
                    if let Some(leaf) = self.tree.leaf_mut(id) {
                        if leaf.pane != pane {
                            leaf.pane = pane.clone();
                        }
                    }
                    self.open_screen(&pane, content.height.max(1), content.width.max(1));
                    self.tree.mark_dirty(id);
                }
                self.windows_stale = true;
            }
            Notification::LayoutChange { window, .. } => {
                // Someone split or unsplit the window in plain tmux. The pane
                // count is chrome-visible, so refresh it.
                if self.tree.leaf_by_window(&window).is_some() {
                    self.windows_stale = true;
                }
            }
            Notification::WindowAdd { window } => {
                // A window appeared in our session that we did not create.
                if self.tree.leaf_by_window(&window).is_none() {
                    self.windows_stale = true;
                }
            }
            Notification::Exit { reason } => self.connection_ended(reason),
            // Moved onto another session: ours is gone, and the control client
            // is now attached to somebody else's. `detach-on-destroy` should
            // prevent this, but a config that overrides it later must not leave
            // ttree-tile streaming one of the user's own sessions, so drop the
            // connection the moment it happens.
            Notification::SessionChanged { session, .. } if session != self.session.id => {
                self.connection_ended(Some("the session changed".into()))
            }
            // Output never arrives here: it goes straight into the leaf's
            // screen from the control client's reader task.
            Notification::Output { .. }
            | Notification::Pause { .. }
            | Notification::Continue { .. }
            | Notification::SessionChanged { .. }
            | Notification::SessionWindowChanged { .. }
            | Notification::SessionsChanged
            | Notification::Other { .. } => {}
        }
    }

    fn connection_ended(&mut self, reason: Option<String>) {
        self.status = Status::Reconnecting { attempts: 0, reason };
        self.ctl = None;
        // Check straight away: most of the time the session is simply gone
        // and there is nothing to wait for.
        self.retry_at = Some(Instant::now());
    }

    /// A pane's window is gone, so the pane goes too: its process exited, or
    /// someone killed the window. Nothing is killed here, since tmux already
    /// did that; the pane is removed from the tree and its screen dropped.
    fn close_gone(&mut self, id: NodeId) {
        for leaf in self.tree.close(id) {
            if !leaf.pane.is_empty() {
                self.terms.remove(&leaf.pane);
            }
        }
        self.closed.push(id);
        self.layout_unsaved = Some(Instant::now());
    }

    /// Panes that closed themselves since the last call, for the view to
    /// animate. Their rects are still in the view's last layout.
    pub fn take_closed(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.closed)
    }

    /// Re-read the window list when tmux told us it changed, adopting anything
    /// new and closing anything gone.
    pub async fn refresh_windows(&mut self) {
        if !self.windows_stale {
            return;
        }
        self.windows_stale = false;
        let Some(ctl) = self.ctl.as_ref() else { return };
        let live = match tmux_tile::list_windows(ctl, &self.session.id).await {
            Ok(l) => l,
            Err(_) => return,
        };
        let mut tagged = false;
        for info in &live {
            match self.tree.leaf_by_window(&info.window) {
                Some(id) => {
                    tagged |= self.ensure_key(id, info);
                    let changed = self
                        .tree
                        .leaf(id)
                        .map(|l| l.pane != info.pane || l.panes != info.panes)
                        .unwrap_or(false);
                    if changed {
                        self.adopt(id, info);
                        self.tree.mark_dirty(id);
                    }
                }
                None => {
                    // Adopt the stranger rather than leave it invisible.
                    let mut leaf = Leaf::new(info.window.clone(), info.pane.clone());
                    leaf.title = info.name.clone();
                    leaf.panes = info.panes;
                    let root = self.tree.root;
                    let id = self.tree.push_leaf(root, leaf);
                    tagged |= self.ensure_key(id, info);
                    let content = content_rect(self.area);
                    self.open_screen(&info.pane, content.height.max(1), content.width.max(1));
                    self.tree.mark_dirty(id);
                    self.note(format!("adopted {} from tmux", info.name));
                    self.layout_unsaved = Some(Instant::now());
                }
            }
        }
        // One reply covers every tag queued above it.
        if tagged {
            self.settle().await;
        }
        // Leaves whose window is no longer listed close, even if we somehow
        // missed the notification for them.
        for id in self.tree.leaves() {
            let window = self.tree.leaf(id).map(|l| l.window.clone()).unwrap_or_default();
            if window.is_empty() {
                continue;
            }
            if !live.iter().any(|w| w.window == window) {
                self.close_gone(id);
            }
        }
    }

    /// Decide what a dropped control connection means, and reconnect if it is
    /// worth reconnecting.
    ///
    /// The control stream looks the same however the connection ended, so the
    /// question is put to tmux instead: if the session still exists, the
    /// connection merely dropped and reattaching is right. If it does not, the
    /// workspace is over (its last pane exited, it was killed, or tmux itself
    /// went away) and ttree-tile ends with it rather than conjuring a fresh
    /// shell nobody asked for. The saved layout still brings the panes back on
    /// the next start.
    pub async fn tick_reconnect(&mut self) {
        let Status::Reconnecting { attempts, reason } = self.status.clone() else { return };
        match self.retry_at {
            Some(at) if at > Instant::now() => return,
            _ => {}
        }
        if !tmux_tile::session_exists(&self.socket, &self.session.id).await {
            self.ended = Some(if tmux_socket::server_running(&self.socket).await {
                format!("the tmux session {} ended", self.session.name)
            } else {
                "tmux exited".to_string()
            });
            return;
        }
        let content = content_rect(self.area);
        let attempt = attempts.saturating_add(1);
        let reconnected = async {
            let session =
                Session::ensure(&self.socket, &self.session.name, content.width, content.height)
                    .await
                    .ok()?;
            let (ctl, notes) =
                ControlClient::attach(&self.socket, &session.id, self.sink.clone()).await.ok()?;
            Some((session, ctl, notes))
        }
        .await;

        match reconnected {
            Some((session, ctl, notes)) => {
                // Same session, set up again: keep the values from before
                // ttree-tile first touched it, not the ones it set itself, or
                // exiting would "restore" them to ours.
                let previous_window_size = self.session.previous_window_size.take();
                let previous_detach_on_destroy = self.session.previous_detach_on_destroy.take();
                self.set_session(Session {
                    previous_window_size,
                    previous_detach_on_destroy,
                    ..session
                });
                self.ctl = Some(ctl);
                let connection = self.notifications.issue();
                self.notifications.make_current(connection);
                forward_notifications(notes, self.notifications.clone(), connection);
                // Whatever the panes printed while disconnected never arrived,
                // so each screen is read from tmux again, once.
                for id in self.tree.leaves() {
                    if let Some(pane) = self.tree.leaf(id).map(|l| l.pane.clone()) {
                        self.seed(&pane);
                    }
                }
                self.status = Status::Live;
                self.retry_at = None;
                self.windows_stale = true;
                // Every rect has to be pushed again: the new server knows
                // nothing about the sizes the old one had.
                for id in self.tree.leaves() {
                    if let Some(leaf) = self.tree.leaf_mut(id) {
                        leaf.rect = Rect::default();
                    }
                }
                // Anything that closed while disconnected closes here too.
                self.refresh_windows().await;
                self.note("reconnected to tmux".to_string());
            }
            None => {
                let backoff = Duration::from_millis((250u64 << attempt.min(5)).min(4000));
                self.retry_at = Some(Instant::now() + backoff);
                self.status = Status::Reconnecting { attempts: attempt, reason };
            }
        }
    }

    /// Give a pane its stable key if it has none, and make sure its window
    /// carries it, so a later start can tell this window from a reused id.
    /// Returns whether a tag went out, so a caller tagging a whole list can
    /// flush once at the end of it.
    fn ensure_key(&mut self, id: NodeId, info: &tmux_tile::WindowInfo) -> bool {
        let Some(leaf) = self.tree.leaf_mut(id) else { return false };
        if leaf.key.is_empty() {
            leaf.key = crate::restore::new_key();
            self.layout_unsaved = Some(Instant::now());
        }
        let key = leaf.key.clone();
        if info.key == key {
            return false;
        }
        self.tag_window(&info.window, &key);
        true
    }

    /// Record where a pane is and what it is running. A program that is
    /// momentarily unreadable keeps what was known.
    fn capture_programs(&mut self, id: NodeId, info: &tmux_tile::WindowInfo) {
        let cwd = (!info.path.is_empty()).then(|| info.path.clone());
        let argv = crate::procinfo::foreground_argv(info.pid);
        let Some(leaf) = self.tree.leaf_mut(id) else { return };
        if cwd.is_some() {
            leaf.cwd = cwd;
        }
        if argv.is_some() {
            leaf.argv = argv;
        }
    }

    /// Put a pane's key on its window, where a later start can check it.
    ///
    /// Queued, and then flushed with [`Engine::settle`] before anything can
    /// save that key. The two halves matter: a queued command is only in the
    /// writer task's channel, so a client dropped with a tag still in it left
    /// the window untagged while the layout file claimed a key, and the next
    /// start called that pane gone and appended its window at the root. One
    /// awaited reply covers every tag sent before it, since the connection is
    /// FIFO, which is why this queues rather than waiting per window: a
    /// workspace of twenty untagged windows would otherwise start with twenty
    /// round trips in a row.
    fn tag_window(&self, window: &str, key: &str) {
        if window.is_empty() || key.is_empty() {
            return;
        }
        if let Some(ctl) = &self.ctl {
            let _ = ctl.send(tmux_tile::tag_window_cmd(window, key));
        }
        self.set_window_options(window);
    }

    /// Save a named snapshot: every pane's directory and program, read now.
    /// Saving under an existing name replaces that snapshot.
    pub async fn save_snapshot(&mut self, name: &str) {
        let name = match name.trim() {
            "" => self.session.name.clone(),
            given => given.to_string(),
        };
        let Some(path) = self.snapshot_dir.as_deref().map(|d| persist::snapshot_file(d, &name))
        else {
            return;
        };
        let Some(ctl) = self.ctl.as_ref() else {
            self.note("not connected to tmux, so nothing to snapshot".into());
            return;
        };
        let live = match tmux_tile::list_windows(ctl, &self.session.id).await {
            Ok(live) => live,
            Err(e) => {
                self.note(format!("could not read the panes: {e}"));
                return;
            }
        };
        let mut tagged = false;
        for info in &live {
            if let Some(id) = self.tree.leaf_by_window(&info.window) {
                tagged |= self.ensure_key(id, info);
                self.capture_programs(id, info);
            }
        }
        // Before the file that names those keys is written.
        if tagged {
            self.settle().await;
        }
        let snapshot =
            persist::to_snapshot(&self.tree, &name, &self.session.name, self.sidebar.clone());
        match persist::save(&path, &snapshot) {
            Ok(()) => {
                let n = self.tree.leaves().len();
                self.note(format!("saved snapshot {name} ({n} panes); R lists snapshots"));
            }
            Err(e) => self.note(format!("could not save the snapshot: {e}")),
        }
    }

    /// Restore the saved snapshot into this workspace.
    ///
    /// Windows that are still running go back to their saved places, panes
    /// whose windows are gone are respawned (running what a restore rule says,
    /// or a shell), and anything running that the snapshot never knew about is
    /// kept. The only thing removed is the starter shell, and only while
    /// nothing has been run in it.
    pub async fn restore_snapshot(&mut self, name: &str) -> Result<()> {
        let Some(path) = self.snapshot_dir.as_deref().map(|d| persist::snapshot_file(d, name))
        else {
            return Ok(());
        };
        let saved = match persist::load(&path) {
            Ok(Some(saved)) => saved,
            Ok(None) => {
                self.note(format!("there is no snapshot named {name}"));
                return Ok(());
            }
            Err(e) => {
                self.note(format!("could not read the snapshot: {e}"));
                return Ok(());
            }
        };
        let ctl = self.ctl.as_ref().ok_or_else(|| anyhow::anyhow!("not connected to tmux"))?;
        let live = tmux_tile::list_windows(ctl, &self.session.id).await?;

        let mut tree = persist::from_saved(&saved);
        let plan = persist::reconcile(&mut tree, &live);
        let mut discard = None;
        let mut kept_starter = false;
        if let Some(starter) = self.starter.clone() {
            let idle = live
                .iter()
                .find(|w| w.window == starter)
                .is_some_and(|w| crate::procinfo::is_idle(w.pid));
            let extra = plan
                .appended
                .iter()
                .copied()
                .find(|id| tree.leaf(*id).is_some_and(|l| l.window == starter));
            match extra {
                Some(id) if idle && tree.leaves().len() > 1 => {
                    tree.close(id);
                    discard = Some(starter);
                }
                // Something is running in it, so it stays. Said out loud, or
                // it looks like the snapshot brought back one pane too many.
                Some(_) => kept_starter = true,
                None => {}
            }
        }

        let started = plan
            .respawn
            .iter()
            .filter(|id| {
                tree.leaf(**id).is_some_and(|l| {
                    l.command.is_some()
                        || l.argv
                            .as_deref()
                            .and_then(|argv| crate::restore::command_for(&self.rules, argv))
                            .is_some()
                })
            })
            .count();
        let old = std::mem::replace(&mut self.tree, tree);
        let mut tagged = false;
        for info in &live {
            if let Some(id) = self.tree.leaf_by_window(&info.window) {
                self.adopt(id, info);
                tagged |= self.ensure_key(id, info);
            }
        }
        if tagged {
            self.settle().await;
        }
        let respawned = plan.respawn.len();
        for id in plan.respawn {
            if let Err(e) = self.respawn(id).await {
                self.note(format!("could not respawn a pane: {e}"));
            }
        }
        if let Some(window) = discard {
            if let Some(pane) = old.leaf_by_window(&window).and_then(|id| old.leaf(id)) {
                self.terms.remove(&pane.pane);
            }
            if let Some(ctl) = &self.ctl {
                let _ = ctl.command(tmux_tile::kill_window_cmd(&window)).await;
            }
            self.starter = None;
        }
        // Every pane needs its size pushed again at its restored place.
        for id in self.tree.leaves() {
            if let Some(leaf) = self.tree.leaf_mut(id) {
                leaf.rect = Rect::default();
            }
            self.tree.mark_dirty(id);
        }
        let root = self.tree.root;
        self.tree.mark_dirty(root);
        self.layout_unsaved = Some(Instant::now());
        let kept = if kept_starter { "; kept the pane you started in, it is busy" } else { "" };
        self.note(format!(
            "restored {name}: {respawned} panes brought back, {started} running their \
             programs{kept}"
        ));
        Ok(())
    }

    /// Save the layout if it changed and has settled. Debounced so a drag does
    /// not write the file on every frame.
    pub fn save_layout_if_needed(&mut self, debounce: Duration) {
        let Some(changed_at) = self.layout_unsaved else { return };
        if changed_at.elapsed() < debounce {
            return;
        }
        self.layout_unsaved = None;
        self.save_layout_now();
    }

    pub fn save_layout_now(&mut self) {
        let Some(path) = self.layout_file.clone() else { return };
        let saved = persist::to_saved(&self.tree, &self.session.name, self.sidebar.clone());
        if let Err(e) = persist::save(&path, &saved) {
            self.note(format!("could not save the layout: {e}"));
        }
        self.layout_unsaved = None;
    }

    /// Record the sidebar's state, saving it with the layout if it changed.
    pub fn set_sidebar(&mut self, prefs: &sidebar::Prefs) {
        if *prefs != self.sidebar {
            self.sidebar = prefs.clone();
            self.layout_unsaved = Some(Instant::now());
        }
    }

    pub fn note(&mut self, text: String) {
        self.message = Some((text, Instant::now()));
    }

    /// Wait until tmux has run everything already sent to it.
    ///
    /// Resizes go out without waiting for their replies, and one still queued
    /// when a session is handed back would set `window-size manual` on it again
    /// as it lands. A reply to this means tmux has run everything sent before
    /// it. Bounded, so a tmux that stopped answering cannot hold up quitting.
    pub async fn settle(&self) {
        if let Some(ctl) = &self.ctl {
            let reply = ctl.command("display-message -p settled");
            let _ = tokio::time::timeout(Duration::from_secs(2), reply).await;
        }
    }

    /// When the current message ages out, so an idle loop can wake to clear it.
    pub fn message_expires(&self) -> Option<Instant> {
        let (_, at) = self.message.as_ref()?;
        let until = *at + Duration::from_secs(4);
        (until > Instant::now()).then_some(until)
    }

    /// The message to show, if it has not aged out.
    pub fn current_message(&self) -> Option<&str> {
        match &self.message {
            Some((text, at)) if at.elapsed() < Duration::from_secs(4) => Some(text.as_str()),
            _ => None,
        }
    }

    /// Save the layout and put the session's options and window sizes back:
    /// the exit path.
    pub fn shutdown(&mut self) {
        self.save_layout_now();
        self.session.restore_blocking(&self.socket);
    }
}

/// Apply an action that only rearranges the tree, returning whether the layout
/// changed; `None` for the actions that need tmux.
///
/// Apart from [`Engine::apply`] so that what each action acts on is tested
/// without a server. Layout commands act on the selection, which after `a` is a
/// whole container; focus changes land on a pane, except `a` and `d`.
pub fn arrange(tree: &mut Tree, action: &Action) -> Option<bool> {
    let changed = match action {
        Action::FocusNode(id) => {
            let target = tree.descend_focus(*id).unwrap_or(*id);
            tree.focus(target);
            false
        }
        Action::FocusDir(dir) => {
            tree.focus_dir(*dir);
            false
        }
        Action::FocusParent => {
            tree.focus_parent();
            false
        }
        Action::FocusChild => {
            tree.focus_child();
            false
        }
        Action::MoveDir(dir) => tree.move_node(tree.focused, *dir),
        Action::Retype(layout) => tree.retype(tree.focused, *layout),
        Action::Resize { dir, step } => tree.resize(tree.focused, *dir, *step),
        Action::SetSplit { container, index, share } => tree.set_split(*container, *index, *share),
        Action::ReparentBeside { id, target, layout, after } => {
            tree.reparent_beside(*id, *target, *layout, *after)
        }
        Action::ReparentIntoGroup { id, target, layout } => {
            tree.reparent_into_group(*id, *target, *layout)
        }
        // A container's name is ttree-tile's own, so naming one is a tree
        // change like any other and belongs here, where which node an action
        // acts on is unit tested. A leaf's name is its tmux window's, which
        // needs the connection, so `Engine::apply` keeps that half.
        Action::Rename { node, name } => {
            if !tree.set_name(*node, name) {
                return None;
            }
            true
        }
        Action::Split { .. }
        | Action::Close
        | Action::CloseNode(_)
        | Action::Import(_)
        | Action::SaveSnapshot(_)
        | Action::RestoreSnapshot(_)
        | Action::DeleteSnapshot(_)
        | Action::NewSession(_)
        | Action::RunCommand(_)
        | Action::RenameTarget { .. }
        | Action::KillTarget(_)
        | Action::Unpack
        | Action::UnpackAll
        | Action::Input(_)
        | Action::InputTo { .. }
        | Action::ScrollHistory { .. }
        | Action::SendToWorkspace { .. } => return None,
    };
    Some(changed)
}

/// Pump one control connection's notifications into the shared queue, under
/// the number [`Notifications::issue`] gave that connection.
fn forward_notifications(
    mut notes: tokio::sync::mpsc::UnboundedReceiver<Notification>,
    into: Arc<Notifications>,
    connection: u64,
) {
    tokio::spawn(async move {
        while let Some(note) = notes.recv().await {
            let last = matches!(note, Notification::Exit { .. });
            into.push(connection, note);
            if last {
                break;
            }
        }
    });
}
