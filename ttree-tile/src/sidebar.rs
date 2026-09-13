//! The left tree pane, preserved from ttree.
//!
//! It has four views. `Tab` swaps the first two, and the others open with
//! their own keys:
//!
//! - **Workspace**: the container tree of what is tiled, splits and tabs and
//!   stacks with their panes under them. Its highlight *is* the selection, so
//!   moving focus with `h`/`j`/`k`/`l` moves it, the way ttree's selection
//!   moves through its tree, and `a` puts it on a container row.
//! - **Sessions**: every session and window on the tmux server, with the ones
//!   already tiled marked. This view is for finding something to pull in, so it
//!   has its own cursor and `Enter` imports the window under it.
//! - **Snapshots**: the saved snapshots, newest first, opened with `R`. Its
//!   cursor picks one, `Enter` restores it and `x` deletes it.
//! - **Workspaces**: every tmux session ttree-tile tiles, opened with `W`,
//!   numbered the way `1` to `9` count them, the one on screen marked. `Enter`
//!   switches to the one under the cursor and `n` makes a new one.
//!
//! `/` filters whichever view is shown, as ttree's `/` filters its tree: a
//! row that matches keeps the rows it hangs from, so the tree stays a tree.
//!
//! Rows are built by pure functions from the tree and from one parsed tmux
//! query, so everything here is unit tested without a terminal.

use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};

use crate::tree::{NodeId, Tree};

/// ttree's preview mirrors a session through a grouped `ttree-mirror-…`
/// session. Those are an implementation detail of ttree, not something to list
/// or import, and ttree hides them from its own tree for the same reason (see
/// `MIRROR_SESSION_PREFIX` in `src/main.rs`).
const MIRROR_SESSION_PREFIX: &str = "ttree-mirror-";

pub const DEFAULT_WIDTH: u16 = 28;
pub const MIN_WIDTH: u16 = 12;
/// How far one `<` or `>` moves the sidebar's edge.
pub const STEP: u16 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    #[default]
    Workspace,
    Sessions,
    Snapshots,
    Workspaces,
}

/// What persists about the sidebar, in the layout file beside the tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default = "yes")]
    pub visible: bool,
    #[serde(default = "default_width")]
    pub width: u16,
    #[serde(default)]
    pub view: View,
    /// Sessions folded in the sessions view, by session id, the way ttree
    /// remembers its expanded rows. A sorted set, so saving a sidebar that
    /// has not changed writes the same file.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub collapsed: BTreeSet<String>,
    /// The sessions view's cursor, by row id. Only that view's: the snapshots
    /// list is read from disk again every time it opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browse: Option<String>,
}

fn yes() -> bool {
    true
}

fn default_width() -> u16 {
    DEFAULT_WIDTH
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            visible: true,
            width: DEFAULT_WIDTH,
            view: View::Workspace,
            collapsed: BTreeSet::new(),
            browse: None,
        }
    }
}

impl Prefs {
    /// Widen (`delta` > 0) or narrow the sidebar from the keyboard.
    ///
    /// Starts from the width actually on screen and stays inside the same
    /// bounds the mouse drag uses. Storing past the maximum would mean presses
    /// that change nothing now and have to be undone later before `<` visibly
    /// does anything. A hidden sidebar is shown instead, at its saved width.
    pub fn nudge(&mut self, delta: i16, terminal_width: u16) {
        if !self.visible {
            self.visible = true;
            return;
        }
        let current = self.clamped_width(terminal_width) as i32;
        let max = terminal_width.saturating_sub(20).max(MIN_WIDTH) as i32;
        self.width = (current + delta as i32).clamp(MIN_WIDTH as i32, max) as u16;
    }

    /// The width actually used for a terminal this wide: never so narrow the
    /// tree is unreadable, never so wide the panes have nowhere to go. Mirrors
    /// the bounds ttree puts on its own sidebar drag.
    pub fn clamped_width(&self, terminal_width: u16) -> u16 {
        let max = terminal_width.saturating_sub(20).max(MIN_WIDTH);
        self.width.clamp(MIN_WIDTH, max).min(terminal_width)
    }
}

/// What a row stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    Container(NodeId),
    Leaf(NodeId),
    Session(String),
    Window {
        id: String,
        tiled: bool,
    },
    Snapshot(String),
    /// A workspace, by name, and whether it is the one on screen.
    Workspace {
        name: String,
        current: bool,
    },
}

/// One line of the sidebar, ready to draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub depth: u16,
    pub label: String,
    pub kind: RowKind,
    /// Collapsed sessions show a closed marker; containers are always open.
    pub expanded: bool,
    /// Drawn dimmer: a window that is already tiled.
    pub dim: bool,
}

impl Row {
    /// The stable id a selection is kept by, so a refresh that reorders rows
    /// does not move the cursor onto something else.
    pub fn id(&self) -> String {
        match &self.kind {
            RowKind::Container(n) | RowKind::Leaf(n) => format!("{n:?}"),
            RowKind::Session(id) => id.clone(),
            RowKind::Window { id, .. } => id.clone(),
            RowKind::Snapshot(name) => format!("snapshot:{name}"),
            RowKind::Workspace { name, .. } => format!("workspace:{name}"),
        }
    }
}

/// The workspace view: every container and pane, in display order.
pub fn workspace_rows(tree: &Tree) -> Vec<Row> {
    let mut rows = Vec::new();
    push_node(tree, tree.root, 0, &mut rows);
    rows
}

fn push_node(tree: &Tree, id: NodeId, depth: u16, rows: &mut Vec<Row>) {
    if let Some(leaf) = tree.leaf(id) {
        let label = if leaf.title.is_empty() {
            if leaf.window.is_empty() {
                "pane".to_string()
            } else {
                leaf.window.clone()
            }
        } else {
            leaf.title.clone()
        };
        rows.push(Row { depth, label, kind: RowKind::Leaf(id), expanded: false, dim: false });
        return;
    }
    let Some(c) = tree.container(id) else { return };
    rows.push(Row {
        depth,
        label: format!("{} ({})", c.layout.label(), c.children.len()),
        kind: RowKind::Container(id),
        expanded: true,
        dim: false,
    });
    for child in &c.children {
        push_node(tree, *child, depth + 1, rows);
    }
}

/// The row a workspace view highlights: the selection, which is a pane or,
/// after `a`, a container.
pub fn workspace_selected(tree: &Tree, rows: &[Row]) -> Option<usize> {
    let selected = tree.focused;
    rows.iter().position(
        |r| matches!(r.kind, RowKind::Leaf(id) | RowKind::Container(id) if id == selected),
    )
}

/// One session on the server, with its windows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub windows: Vec<Window>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub id: String,
    pub name: String,
    /// Its panes' ids, which is how ttree-tile finds the window it runs in.
    pub panes: Vec<String>,
}

const FIELD: char = '\u{001f}';

/// Arguments for one tmux invocation that lists every session and window.
///
/// One process rather than two, tagged per line, the same trick
/// `ttree-core`'s snapshot uses to keep ttree's own refresh cheap.
pub fn server_query_args() -> Vec<String> {
    vec![
        "list-sessions".into(),
        "-F".into(),
        format!("S#{{session_id}}{FIELD}#{{session_name}}"),
        ";".into(),
        "list-windows".into(),
        "-a".into(),
        "-F".into(),
        format!(
            "W#{{window_id}}{FIELD}#{{session_id}}{FIELD}#{{window_name}}{FIELD}#{{P:#{{pane_id}} }}"
        ),
    ]
}

/// Parse what [`server_query_args`] prints, hiding ttree's mirror sessions.
pub fn parse_server(text: &str) -> Vec<Session> {
    let mut sessions: Vec<Session> = Vec::new();
    let mut windows: Vec<(String, Window)> = Vec::new();
    for line in text.lines() {
        let Some(tag) = line.chars().next() else { continue };
        let parts: Vec<&str> = line[tag.len_utf8()..].split(FIELD).collect();
        match (tag, parts.as_slice()) {
            ('S', [id, name, ..]) if !name.starts_with(MIRROR_SESSION_PREFIX) => {
                sessions.push(Session {
                    id: id.to_string(),
                    name: name.to_string(),
                    windows: Vec::new(),
                });
            }
            ('W', [id, session, name, rest @ ..]) => {
                let panes = rest
                    .first()
                    .map(|p| p.split_whitespace().map(str::to_string).collect())
                    .unwrap_or_default();
                let window = Window { id: id.to_string(), name: name.to_string(), panes };
                windows.push((session.to_string(), window));
            }
            _ => {}
        }
    }
    for (session, window) in windows {
        if let Some(s) = sessions.iter_mut().find(|s| s.id == session) {
            // Grouped sessions list the same window more than once; keep one.
            if !s.windows.iter().any(|w| w.id == window.id) {
                s.windows.push(window);
            }
        }
    }
    sessions
}

/// The session a sessions-view row belongs to, with the window when the row is
/// one. Grouped sessions list a window under each; the first one wins.
pub fn locate<'a>(sessions: &'a [Session], id: &str) -> Option<(&'a Session, Option<&'a Window>)> {
    sessions.iter().find_map(|s| {
        if s.id == id {
            return Some((s, None));
        }
        s.windows.iter().find(|w| w.id == id).map(|w| (s, Some(w)))
    })
}

/// The window holding `pane`, if any window on the server does.
pub fn window_holding<'a>(sessions: &'a [Session], pane: &str) -> Option<&'a Window> {
    sessions.iter().flat_map(|s| &s.windows).find(|w| w.panes.iter().any(|p| p == pane))
}

/// The sessions view.
///
/// The workspace's own session comes first, since it is the one being looked
/// at; the rest keep tmux's order. Windows already in the workspace are marked
/// and dimmed, because importing them again would do nothing.
pub fn session_rows(
    sessions: &[Session],
    own_session: &str,
    tiled: &HashSet<String>,
    collapsed: &BTreeSet<String>,
) -> Vec<Row> {
    let mut ordered: Vec<&Session> = sessions.iter().collect();
    ordered.sort_by_key(|s| s.id != own_session && s.name != own_session);
    let mut rows = Vec::new();
    for session in ordered {
        let expanded = !collapsed.contains(&session.id);
        rows.push(Row {
            depth: 0,
            label: session.name.clone(),
            kind: RowKind::Session(session.id.clone()),
            expanded,
            dim: false,
        });
        if !expanded {
            continue;
        }
        for window in &session.windows {
            let is_tiled = tiled.contains(&window.id);
            rows.push(Row {
                depth: 1,
                label: format!("{} {}", window.id, window.name),
                kind: RowKind::Window { id: window.id.clone(), tiled: is_tiled },
                expanded: false,
                dim: is_tiled,
            });
        }
    }
    rows
}

/// The snapshots view: one row per snapshot, newest first, with how many panes
/// it holds and how long ago it was saved.
pub fn snapshot_rows(
    snapshots: &[crate::persist::SnapshotInfo],
    now: std::time::SystemTime,
) -> Vec<Row> {
    snapshots
        .iter()
        .map(|s| {
            let panes =
                if s.panes == 1 { "1 pane".to_string() } else { format!("{} panes", s.panes) };
            Row {
                depth: 0,
                label: format!("{}  {panes}, {}", s.name, ago(s.saved, now)),
                kind: RowKind::Snapshot(s.name.clone()),
                expanded: false,
                dim: false,
            }
        })
        .collect()
}

/// The workspaces view: one row per workspace, numbered as the number keys
/// count them, with the one on screen marked and how many windows each holds.
pub fn workspace_list_rows(list: &[crate::workspaces::Workspace], current: &str) -> Vec<Row> {
    list.iter()
        .enumerate()
        .map(|(i, w)| {
            let is_current = w.name == current;
            let mark = if is_current { " ●" } else { "" };
            let windows = if w.windows == 1 {
                "1 window".to_string()
            } else {
                format!("{} windows", w.windows)
            };
            Row {
                depth: 0,
                label: format!("{} {}{mark}  {windows}", i + 1, w.name),
                kind: RowKind::Workspace { name: w.name.clone(), current: is_current },
                expanded: false,
                dim: false,
            }
        })
        .collect()
}

fn ago(then: std::time::SystemTime, now: std::time::SystemTime) -> String {
    let secs = now.duration_since(then).map(|d| d.as_secs()).unwrap_or(0);
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86_399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// Narrow rows to the ones whose label fuzzy-matches `query`, as ttree's own
/// filter does, keeping every row above a match that it hangs from.
///
/// A pane or window that matches means little on its own, so its containers
/// or session stay too and the tree stays a tree. Rows come parents first
/// with a depth each, which is all it takes to know what hangs from what, so
/// one rule serves all three views. An empty query keeps everything.
pub fn filter_rows(rows: Vec<Row>, query: &str) -> Vec<Row> {
    if query.is_empty() {
        return rows;
    }
    let matcher = SkimMatcherV2::default();
    let mut keep = vec![false; rows.len()];
    // The rows the current one hangs from, outermost first.
    let mut above: Vec<usize> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        while above.last().is_some_and(|&a| rows[a].depth >= row.depth) {
            above.pop();
        }
        if matcher.fuzzy_match(&row.label, query).is_some() {
            keep[i] = true;
            for &a in &above {
                keep[a] = true;
            }
        }
        above.push(i);
    }
    rows.into_iter().zip(keep).filter_map(|(row, kept)| kept.then_some(row)).collect()
}

/// Whether a row matches the query itself, as opposed to being kept only
/// because something under it does.
pub fn matches(row: &Row, query: &str) -> bool {
    query.is_empty() || SkimMatcherV2::default().fuzzy_match(&row.label, query).is_some()
}

/// Move a cursor kept by id through a list of rows, clamped at both ends.
/// An id that is no longer present (its window closed) lands on the first row
/// rather than nowhere.
pub fn step(rows: &[Row], selected: Option<&str>, delta: isize) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let current = selected.and_then(|id| rows.iter().position(|r| r.id() == id));
    let next = match current {
        None => 0,
        Some(i) => (i as isize + delta).clamp(0, rows.len() as isize - 1) as usize,
    };
    Some(rows[next].id())
}

/// The first row index to draw so `selected` stays on screen, moving the view
/// as little as possible from where it was.
pub fn scroll(selected: Option<usize>, height: usize, previous: usize, total: usize) -> usize {
    if height == 0 || total <= height {
        return 0;
    }
    let max = total - height;
    let Some(sel) = selected else { return previous.min(max) };
    if sel < previous {
        sel
    } else if sel >= previous + height {
        (sel + 1 - height).min(max)
    } else {
        previous.min(max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Layout, Leaf};

    fn sample_tree() -> (Tree, NodeId, NodeId, NodeId) {
        // (a | b) over a tabbed pair, which is the shape from the design sketch.
        let (mut t, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("nvim"));
        let b = t.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("cargo")).unwrap();
        let c = t.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("logs")).unwrap();
        t.retype(c, Layout::Tabbed);
        (t, a, b, c)
    }

    #[test]
    fn the_workspace_view_lists_containers_and_panes_in_order() {
        let (t, _a, _b, _c) = sample_tree();
        let rows = workspace_rows(&t);
        let shape: Vec<(u16, &str)> = rows.iter().map(|r| (r.depth, r.label.as_str())).collect();
        assert_eq!(
            shape,
            vec![(0, "splith (2)"), (1, "nvim"), (1, "tabbed (2)"), (2, "cargo"), (2, "logs")]
        );
    }

    #[test]
    fn the_workspace_highlight_is_pane_focus() {
        let (mut t, a, _b, c) = sample_tree();
        let rows = workspace_rows(&t);
        assert_eq!(rows[workspace_selected(&t, &rows).unwrap()].kind, RowKind::Leaf(c));
        t.focus(a);
        assert_eq!(rows[workspace_selected(&t, &rows).unwrap()].kind, RowKind::Leaf(a));
    }

    #[test]
    fn a_selected_container_highlights_its_own_row() {
        let (mut t, _a, _b, c) = sample_tree();
        let rows = workspace_rows(&t);
        let group = t.parent(c).unwrap();
        t.focus(group);
        let selected = workspace_selected(&t, &rows).unwrap();
        assert_eq!(rows[selected].kind, RowKind::Container(group));
        assert_eq!(rows[selected].label, "tabbed (2)");
    }

    fn server_text() -> String {
        [
            "S$0\u{1f}ttree-tile",
            "S$1\u{1f}kairos",
            "S$2\u{1f}ttree-mirror-123-4",
            "S$3\u{1f}cswap",
            "W@1\u{1f}$0\u{1f}nvim",
            "W@2\u{1f}$0\u{1f}cargo",
            "W@3\u{1f}$1\u{1f}build",
            "W@4\u{1f}$1\u{1f}agent",
            "W@3\u{1f}$2\u{1f}build",
            "W@6\u{1f}$3\u{1f}shell",
        ]
        .join("\n")
    }

    #[test]
    fn the_server_query_parses_and_hides_ttree_mirrors() {
        let sessions = parse_server(&server_text());
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["ttree-tile", "kairos", "cswap"]);
        assert_eq!(sessions[1].windows.len(), 2);
        assert_eq!(
            sessions[1].windows[1],
            Window { id: "@4".into(), name: "agent".into(), panes: Vec::new() }
        );
        // Noise does not become a session.
        assert!(parse_server("\nnonsense\nW@9\u{1f}$nope\u{1f}x").is_empty());
    }

    #[test]
    fn the_server_query_knows_which_window_holds_a_pane() {
        // ttree-tile running inside tmux must be able to tell which window it
        // is drawn in, or importing that window tiles ttree-tile into itself.
        let text =
            "S$0\u{1f}work\nW@1\u{1f}$0\u{1f}editor\u{1f}%1 %4 \nW@2\u{1f}$0\u{1f}shell\u{1f}%2 ";
        let sessions = parse_server(text);
        assert_eq!(sessions[0].windows[0].panes, vec!["%1", "%4"]);
        assert_eq!(window_holding(&sessions, "%4").map(|w| w.id.as_str()), Some("@1"));
        assert_eq!(window_holding(&sessions, "%2").map(|w| w.id.as_str()), Some("@2"));
        assert!(window_holding(&sessions, "%9").is_none());
        assert!(server_query_args().iter().any(|a| a.contains("#{P:#{pane_id} }")));
    }

    #[test]
    fn a_sessions_row_is_found_in_its_session() {
        let sessions = parse_server(&server_text());
        let (session, window) = locate(&sessions, "$1").unwrap();
        assert_eq!((session.name.as_str(), window), ("kairos", None));
        let (session, window) = locate(&sessions, "@4").unwrap();
        assert_eq!(session.name, "kairos");
        assert_eq!(window.map(|w| w.name.as_str()), Some("agent"));
        assert!(locate(&sessions, "@99").is_none());
    }

    #[test]
    fn the_query_is_one_tmux_invocation_with_two_commands() {
        let args = server_query_args();
        assert_eq!(args.iter().filter(|a| *a == ";").count(), 1);
        assert_eq!(args[0], "list-sessions");
        assert!(args.contains(&"list-windows".to_string()));
    }

    #[test]
    fn the_sessions_view_puts_the_workspace_first_and_marks_tiled_windows() {
        let sessions = parse_server(&server_text());
        let tiled: HashSet<String> = ["@1".to_string(), "@2".to_string()].into();
        let rows = session_rows(&sessions, "ttree-tile", &tiled, &BTreeSet::new());
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "ttree-tile",
                "@1 nvim",
                "@2 cargo",
                "kairos",
                "@3 build",
                "@4 agent",
                "cswap",
                "@6 shell"
            ]
        );
        let nvim = &rows[1];
        assert_eq!(nvim.kind, RowKind::Window { id: "@1".into(), tiled: true });
        assert!(nvim.dim);
        let build = &rows[4];
        assert_eq!(build.kind, RowKind::Window { id: "@3".into(), tiled: false });
        assert!(!build.dim);
    }

    #[test]
    fn a_collapsed_session_hides_its_windows() {
        let sessions = parse_server(&server_text());
        let collapsed: BTreeSet<String> = ["$1".to_string()].into();
        let rows = session_rows(&sessions, "ttree-tile", &HashSet::new(), &collapsed);
        let kairos = rows.iter().position(|r| r.label == "kairos").unwrap();
        assert!(!rows[kairos].expanded);
        assert_eq!(rows[kairos + 1].label, "cswap", "kairos's windows should be hidden");
    }

    #[test]
    fn the_cursor_moves_by_id_and_stops_at_the_ends() {
        let sessions = parse_server(&server_text());
        let rows = session_rows(&sessions, "ttree-tile", &HashSet::new(), &BTreeSet::new());
        let first = step(&rows, None, 1).unwrap();
        assert_eq!(first, "$0", "no selection starts at the top");
        let next = step(&rows, Some("$0"), 1).unwrap();
        assert_eq!(next, "@1");
        assert_eq!(step(&rows, Some("$0"), -5).unwrap(), "$0");
        assert_eq!(step(&rows, Some("@6"), 5).unwrap(), "@6");
        // A selection whose row vanished lands somewhere real.
        assert_eq!(step(&rows, Some("@99"), 1).unwrap(), "$0");
        assert_eq!(step(&[], Some("@1"), 1), None);
    }

    fn labels(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.label.as_str()).collect()
    }

    #[test]
    fn a_filter_keeps_matches_and_the_containers_they_hang_from() {
        let (t, _a, _b, _c) = sample_tree();
        let rows = filter_rows(workspace_rows(&t), "carg");
        // The pane alone would not say where it is, so its groups stay.
        assert_eq!(labels(&rows), vec!["splith (2)", "tabbed (2)", "cargo"]);
        // A container can match on its own, without dragging its panes in.
        let rows = filter_rows(workspace_rows(&t), "tabbed");
        assert_eq!(labels(&rows), vec!["splith (2)", "tabbed (2)"]);
    }

    #[test]
    fn a_filter_keeps_a_window_under_its_session() {
        let sessions = parse_server(&server_text());
        let all = session_rows(&sessions, "ttree-tile", &HashSet::new(), &BTreeSet::new());
        let rows = filter_rows(all.clone(), "agent");
        assert_eq!(labels(&rows), vec!["kairos", "@4 agent"]);
        // The session is there for context; only the window is a match.
        assert!(!matches(&rows[0], "agent") && matches(&rows[1], "agent"));
        // A session matching by name keeps only itself; its windows did not match.
        let rows = filter_rows(all.clone(), "cswap");
        assert_eq!(labels(&rows), vec!["cswap"]);
        // Fuzzy, as ttree's is: letters in order, not a substring.
        let rows = filter_rows(all.clone(), "agnt");
        assert_eq!(labels(&rows), vec!["kairos", "@4 agent"]);
        // Nothing typed yet hides nothing, and nothing matching hides everything.
        assert_eq!(filter_rows(all.clone(), ""), all);
        assert!(filter_rows(all, "zzzz").is_empty());
    }

    #[test]
    fn a_filter_narrows_a_flat_list_too() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let snaps: Vec<_> = ["work", "old", "weekend"]
            .into_iter()
            .map(|name| crate::persist::SnapshotInfo { name: name.into(), panes: 2, saved: now })
            .collect();
        let rows = filter_rows(snapshot_rows(&snaps, now), "wk");
        let names: Vec<&str> = rows.iter().map(|r| r.label.split("  ").next().unwrap()).collect();
        assert_eq!(names, vec!["work", "weekend"]);
    }

    #[test]
    fn the_snapshots_view_lists_names_sizes_and_ages() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let snaps = vec![
            crate::persist::SnapshotInfo { name: "work".into(), panes: 4, saved: now },
            crate::persist::SnapshotInfo {
                name: "old".into(),
                panes: 1,
                saved: now - Duration::from_secs(3 * 86_400),
            },
        ];
        let rows = snapshot_rows(&snaps, now);
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["work  4 panes, just now", "old  1 pane, 3d ago"]);
        assert_eq!(rows[0].kind, RowKind::Snapshot("work".into()));
        assert_eq!(step(&rows, Some(&rows[0].id()), 1).unwrap(), rows[1].id());
        assert_eq!(ago(now - Duration::from_secs(120), now), "2m ago");
        assert_eq!(ago(now - Duration::from_secs(7200), now), "2h ago");
    }

    #[test]
    fn the_workspaces_view_numbers_them_marks_the_current_one_and_counts_windows() {
        let list = crate::workspaces::parse(
            &["$0\u{1f}work\u{1f}3\u{1f}1", "$2\u{1f}alpha\u{1f}1\u{1f}1"].join("\n"),
        );
        let rows = workspace_list_rows(&list, "work");
        // Numbered as the number keys count, in the list's name order.
        assert_eq!(labels(&rows), vec!["1 alpha  1 window", "2 work ●  3 windows"]);
        assert_eq!(rows[1].kind, RowKind::Workspace { name: "work".into(), current: true });
        assert_eq!(rows[0].kind, RowKind::Workspace { name: "alpha".into(), current: false });
        assert_eq!(rows[0].id(), "workspace:alpha");
        assert!(rows.iter().all(|r| r.depth == 0));
        assert_eq!(step(&rows, Some(&rows[0].id()), 1).unwrap(), rows[1].id());
        assert_eq!(labels(&filter_rows(rows, "wrk")), vec!["2 work ●  3 windows"]);
    }

    #[test]
    fn scrolling_keeps_the_selection_visible_and_otherwise_holds_still() {
        // Everything fits: no scrolling at all.
        assert_eq!(scroll(Some(3), 10, 0, 8), 0);
        // Moving below the window scrolls just enough.
        assert_eq!(scroll(Some(12), 10, 0, 30), 3);
        // Moving above it scrolls back up to the selection.
        assert_eq!(scroll(Some(2), 10, 5, 30), 2);
        // Inside the window, the view does not move.
        assert_eq!(scroll(Some(8), 10, 5, 30), 5);
        // Never past the end.
        assert_eq!(scroll(Some(29), 10, 25, 30), 20);
    }

    #[test]
    fn nudging_moves_the_edge_and_stops_at_both_ends() {
        let mut p = Prefs::default();
        p.nudge(STEP as i16, 120);
        assert_eq!(p.width, DEFAULT_WIDTH + STEP);
        p.nudge(-(STEP as i16) * 2, 120);
        assert_eq!(p.width, DEFAULT_WIDTH - STEP);

        // Pressed many times at the maximum, a single step back is visible at
        // once rather than working through invisible surplus.
        for _ in 0..200 {
            p.nudge(STEP as i16, 120);
        }
        assert_eq!(p.width, 100, "at most the terminal less twenty columns");
        p.nudge(-(STEP as i16), 120);
        assert_eq!(p.width, 98);

        for _ in 0..200 {
            p.nudge(-(STEP as i16), 120);
        }
        assert_eq!(p.width, MIN_WIDTH);

        // A width saved on a wide terminal starts from what fits this one.
        let mut wide = Prefs { width: 150, ..Prefs::default() };
        wide.nudge(-(STEP as i16), 100);
        assert_eq!(wide.width, 78);
    }

    #[test]
    fn nudging_a_hidden_sidebar_brings_it_back_unchanged() {
        let mut p = Prefs { visible: false, width: 40, ..Prefs::default() };
        p.nudge(STEP as i16, 120);
        assert!(p.visible);
        assert_eq!(p.width, 40);
    }

    #[test]
    fn prefs_default_to_a_visible_workspace_view_and_clamp_their_width() {
        let p = Prefs::default();
        assert!(p.visible);
        assert_eq!(p.view, View::Workspace);
        assert_eq!(p.clamped_width(200), DEFAULT_WIDTH);
        // A width saved on a big screen does not swallow a small one.
        let wide = Prefs { width: 150, ..p.clone() };
        assert_eq!(wide.clamped_width(100), 80);
        // Nor does a tiny saved width become unreadable.
        let thin = Prefs { width: 2, ..p.clone() };
        assert_eq!(thin.clamped_width(100), MIN_WIDTH);
        // On a terminal narrower than the minimum, it simply fits.
        assert_eq!(p.clamped_width(8), 8);
    }

    #[test]
    fn prefs_survive_toml_and_an_older_file_without_them() {
        #[derive(Serialize, Deserialize)]
        struct Holder {
            #[serde(default)]
            sidebar: Prefs,
        }
        let prefs = Prefs {
            visible: false,
            width: 40,
            view: View::Sessions,
            collapsed: ["$4".to_string(), "$1".to_string()].into(),
            browse: Some("@7".into()),
        };
        let text = toml::to_string(&Holder { sidebar: prefs.clone() }).unwrap();
        let back: Holder = toml::from_str(&text).unwrap();
        assert_eq!(back.sidebar, prefs);
        assert!(text.contains(r#"collapsed = ["$1", "$4"]"#), "in a stable order: {text}");
        let old: Holder = toml::from_str("").unwrap();
        assert_eq!(old.sidebar, Prefs::default());
        // A sidebar table from before folds and the cursor were kept.
        let older: Holder =
            toml::from_str("[sidebar]\nvisible = false\nwidth = 33\nview = \"sessions\"\n")
                .unwrap();
        assert_eq!(
            older.sidebar,
            Prefs { visible: false, width: 33, view: View::Sessions, ..Prefs::default() }
        );
        let listing: Holder = toml::from_str("[sidebar]\nview = \"workspaces\"\n").unwrap();
        assert_eq!(listing.sidebar.view, View::Workspaces);
    }
}
