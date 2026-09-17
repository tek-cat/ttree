//! Saving and restoring a tiling layout.
//!
//! TOML, in `~/.config/ttree/tile-layout-<name>.toml`, to match the convention
//! `state.toml` already set rather than adopting a second config language.
//!
//! The file is a nested structure rather than a dump of the arena: the arena's
//! keys are meaningless across runs, and a nested form is something a person
//! can read and edit. Reloading rebuilds a fresh tree, so a hand-edited file
//! with impossible weights still produces a valid layout.
//!
//! [`reconcile`] is the other half: tmux windows live longer than ttree-tile
//! does, so a saved leaf can come back to a window that is still running
//! (adopt it), a window that is gone (respawn it), and the session can hold
//! windows the layout has never seen (someone else added them, so append
//! them).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::sidebar;
use crate::tmux_tile::WindowInfo;
use crate::tree::{Layout, Leaf, NodeId, Tree};

/// Bumped only if the on-disk shape changes incompatibly. An unknown version
/// is ignored rather than guessed at, so a downgrade cannot scramble a layout.
pub const VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SavedLayout {
    pub version: u32,
    /// A snapshot's name as the user typed it; the file name is a sanitized
    /// form of it. Empty for the automatic layout.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub session: String,
    /// How the left pane was left: shown or hidden, how wide, which view,
    /// which sessions were folded and where the sessions view's cursor was.
    /// Optional in the file, field by field, so a layout saved before any of
    /// them existed still loads.
    #[serde(default)]
    pub sidebar: sidebar::Prefs,
    pub root: SavedNode,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SavedNode {
    Split {
        layout: Layout,
        /// What the user named this container, when they named it. Defaulted,
        /// so a layout saved before names existed still loads.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        name: String,
        children: Vec<SavedChild>,
    },
    Leaf {
        /// The tmux window this leaf had last time. Used to adopt the same
        /// window again if it is still alive; ignored if it is not.
        #[serde(default)]
        window: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        focused: bool,
        /// Where the pane was and what its foreground program was when this
        /// was saved. Only a restore rule in `tile.toml` ever runs anything
        /// from these; see [`crate::restore`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        argv: Option<Vec<String>>,
        /// The pane's stable id, exported to it as `TTREE_TILE_PANE`.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        key: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SavedChild {
    pub weight: f32,
    #[serde(flatten)]
    pub node: SavedNode,
}

/// Where the layout for a given tiling session lives: the arrangement of its
/// panes, kept up to date automatically so quitting and starting again
/// reattaches to everything still running. It never starts anything.
pub fn layout_path(session: &str, socket_slug: &str) -> Option<PathBuf> {
    let dir = ttree_core::config::config_dir()?;
    let name = if socket_slug == "default" {
        format!("tile-layout-{}.toml", sanitize(session))
    } else {
        format!("tile-layout-{}-{}.toml", sanitize(socket_slug), sanitize(session))
    };
    Some(dir.join(name))
}

/// Where named snapshots live. Shared by every workspace, so a snapshot saved
/// in one session can be restored into another.
pub fn snapshot_dir() -> Option<PathBuf> {
    Some(ttree_core::config::config_dir()?.join("snapshots"))
}

/// The file a snapshot of this name is saved in.
pub fn snapshot_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.toml", sanitize(name.trim())))
}

/// A saved snapshot, as the restore list shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotInfo {
    pub name: String,
    pub panes: usize,
    pub saved: std::time::SystemTime,
}

/// Every readable snapshot in `dir`, newest first. Files that do not parse
/// are left out rather than failing the list.
pub fn list_snapshots(dir: &Path) -> Vec<SnapshotInfo> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<SnapshotInfo> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "toml"))
        .filter_map(|e| {
            let path = e.path();
            let saved = e.metadata().and_then(|m| m.modified()).ok()?;
            let layout = load(&path).ok().flatten()?;
            let name = if layout.name.is_empty() {
                path.file_stem()?.to_string_lossy().into_owned()
            } else {
                layout.name.clone()
            };
            Some(SnapshotInfo { name, panes: count_leaves(&layout.root), saved })
        })
        .collect();
    out.sort_by(|a, b| b.saved.cmp(&a.saved).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Remove a saved snapshot.
pub fn delete_snapshot(dir: &Path, name: &str) -> Result<()> {
    let path = snapshot_file(dir, name);
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))
}

fn count_leaves(node: &SavedNode) -> usize {
    match node {
        SavedNode::Leaf { .. } => 1,
        SavedNode::Split { children, .. } => children.iter().map(|c| count_leaves(&c.node)).sum(),
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect()
}

/// Flatten a live tree into the automatic layout: the arrangement and each
/// pane's key, but not where panes were or what ran in them.
pub fn to_saved(tree: &Tree, session: &str, sidebar: sidebar::Prefs) -> SavedLayout {
    flatten(tree, "", session, sidebar, false)
}

/// Flatten a live tree into a named snapshot, with each pane's directory and
/// program as last captured.
pub fn to_snapshot(tree: &Tree, name: &str, session: &str, sidebar: sidebar::Prefs) -> SavedLayout {
    flatten(tree, name, session, sidebar, true)
}

fn flatten(
    tree: &Tree,
    name: &str,
    session: &str,
    sidebar: sidebar::Prefs,
    programs: bool,
) -> SavedLayout {
    let focused = tree.focused_leaf();
    SavedLayout {
        version: VERSION,
        name: name.to_string(),
        session: session.to_string(),
        sidebar,
        root: save_node(tree, tree.root, focused, programs),
    }
}

fn save_node(tree: &Tree, id: NodeId, focused: Option<NodeId>, programs: bool) -> SavedNode {
    if let Some(leaf) = tree.leaf(id) {
        return SavedNode::Leaf {
            window: leaf.window.clone(),
            title: leaf.title.clone(),
            command: leaf.command.clone(),
            focused: Some(id) == focused,
            cwd: leaf.cwd.clone().filter(|_| programs),
            argv: leaf.argv.clone().filter(|_| programs),
            key: leaf.key.clone(),
        };
    }
    let container = tree.container(id).expect("a node is a leaf or a container");
    let children = container
        .children
        .iter()
        .zip(container.weights.iter())
        .map(|(child, weight)| SavedChild {
            weight: *weight,
            node: save_node(tree, *child, focused, programs),
        })
        .collect();
    SavedNode::Split { layout: container.layout, name: container.name.clone(), children }
}

/// Rebuild a tree from a saved layout. Leaves come back with their recorded
/// window id, which [`reconcile`] then checks against reality.
pub fn from_saved(saved: &SavedLayout) -> Tree {
    let layout = match &saved.root {
        SavedNode::Split { layout, .. } => *layout,
        SavedNode::Leaf { .. } => Layout::SplitH,
    };
    let mut tree = Tree::new(layout);
    let root = tree.root;
    let mut focus = None;
    match &saved.root {
        SavedNode::Split { children, name, .. } => {
            tree.set_name(root, name);
            build_children(&mut tree, root, children, &mut focus);
        }
        leaf @ SavedNode::Leaf { .. } => {
            build_children(
                &mut tree,
                root,
                &[SavedChild { weight: 1.0, node: leaf.clone() }],
                &mut focus,
            );
        }
    }
    if let Some(f) = focus.or_else(|| tree.leaves().first().copied()) {
        tree.focus(f);
    }
    let _ = tree.take_dirty();
    tree
}

fn build_children(
    tree: &mut Tree,
    parent: NodeId,
    children: &[SavedChild],
    focus: &mut Option<NodeId>,
) {
    for child in children {
        match &child.node {
            SavedNode::Leaf { window, title, command, focused, cwd, argv, key } => {
                let mut leaf = Leaf::new(window.clone(), String::new());
                leaf.title = title.clone();
                leaf.command = command.clone();
                leaf.cwd = cwd.clone();
                leaf.argv = argv.clone();
                leaf.key = key.clone();
                let id = tree.push_leaf(parent, leaf);
                if *focused {
                    *focus = Some(id);
                }
            }
            SavedNode::Split { layout, name, children: grandchildren } => {
                let id = tree.push_container(parent, *layout);
                tree.set_name(id, name);
                build_children(tree, id, grandchildren, focus);
            }
        }
    }
    // Restore the saved proportions now that the children exist.
    let weights: Vec<f32> = children.iter().map(|c| c.weight).collect();
    tree.set_weights(parent, &weights);
}

/// What reconciliation decided to do about each leaf.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reconciled {
    /// Leaves whose saved window is still alive and was adopted, with the pane
    /// id to render.
    pub adopted: Vec<(NodeId, String)>,
    /// Leaves whose window is gone: the engine respawns these.
    pub respawn: Vec<NodeId>,
    /// Windows in the session that the layout did not know about. They are
    /// appended as leaves so nothing running in the session is invisible.
    pub appended: Vec<NodeId>,
}

/// Match a restored tree against the windows tmux actually still has.
///
/// Pure: the whole startup decision is unit tested without a tmux server.
pub fn reconcile(tree: &mut Tree, live: &[WindowInfo]) -> Reconciled {
    let mut out = Reconciled::default();
    let mut claimed: Vec<&str> = Vec::new();

    for id in tree.leaves() {
        let (window, key) =
            tree.leaf(id).map(|l| (l.window.clone(), l.key.clone())).unwrap_or_default();
        // Window ids restart from @0 when the tmux server does, so an id alone
        // can name a different window than the one saved. The key tmux keeps
        // on each window says whether it really is the same one; a layout saved
        // before keys existed still matches by id.
        let same = |w: &&WindowInfo| {
            !window.is_empty() && w.window == window && (key.is_empty() || w.key == key)
        };
        match live.iter().find(same) {
            Some(info) => {
                if let Some(leaf) = tree.leaf_mut(id) {
                    leaf.pane = info.pane.clone();
                    if leaf.title.is_empty() {
                        leaf.title = info.name.clone();
                    }
                }
                claimed.push(&info.window);
                out.adopted.push((id, info.pane.clone()));
            }
            None => {
                if let Some(leaf) = tree.leaf_mut(id) {
                    leaf.window.clear();
                    leaf.pane.clear();
                }
                out.respawn.push(id);
            }
        }
    }

    // Anything alive that no saved leaf claimed joins the workspace, rather
    // than being left running where the user cannot see it.
    for info in live {
        if claimed.contains(&info.window.as_str()) {
            continue;
        }
        let mut leaf = Leaf::new(info.window.clone(), info.pane.clone());
        leaf.title = info.name.clone();
        let id = tree.push_leaf(tree.root, leaf);
        out.appended.push(id);
    }

    // On a pane, not a container: a fresh tree's focus is its root, and a
    // selected root would make the first split or close act on everything.
    if !tree.is_leaf(tree.focused) {
        if let Some(first) = tree.focused_leaf().or(tree.leaves().first().copied()) {
            tree.focus(first);
        }
    }
    out
}

/// Write a layout, creating the config directory if needed.
pub fn save(path: &Path, layout: &SavedLayout) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let text = toml::to_string_pretty(layout).context("serializing the layout")?;
    // Write-then-rename, so a crash mid-save cannot leave a half-written
    // layout that refuses to load next time.
    let tmp = path.with_extension("toml.tmp");
    write_private(&tmp, text.as_bytes()).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Write a file only its owner can read: a layout records the command lines
/// running in every pane, and command lines can carry secrets.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // A file left over from an older build keeps its old mode through `open`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)
}

/// Read a layout. `Ok(None)` when there is no file yet or it is from a version
/// this build does not understand: both mean "start fresh", not "fail".
pub fn load(path: &Path) -> Result<Option<SavedLayout>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let layout: SavedLayout = match toml::from_str(&text) {
        Ok(l) => l,
        Err(e) => {
            anyhow::bail!("{} is not a layout file: {e}", path.display());
        }
    };
    if layout.version != VERSION {
        return Ok(None);
    }
    Ok(Some(layout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Direction;

    fn info(window: &str, pane: &str, name: &str) -> WindowInfo {
        WindowInfo {
            window: window.into(),
            pane: pane.into(),
            name: name.into(),
            command: "zsh".into(),
            panes: 1,
            width: 80,
            height: 24,
            path: String::new(),
            pid: 0,
            key: String::new(),
        }
    }

    fn sample_tree() -> Tree {
        // a | (b over c), focus on b, with a lopsided split.
        let (mut t, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("a"));
        let b = t.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("b")).unwrap();
        let c = t.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("c")).unwrap();
        t.leaf_mut(c).unwrap().command = Some("htop".into());
        t.set_split(t.root, 0, 0.3);
        t.focus(b);
        t
    }

    #[test]
    fn a_layout_round_trips_through_toml() {
        let mut tree = sample_tree();
        // Where the middle pane was, what it ran, and its id travel too.
        let middle = tree.leaves()[1];
        let leaf = tree.leaf_mut(middle).unwrap();
        leaf.cwd = Some("/home/u/project".into());
        leaf.argv = Some(vec!["claude".into(), "--continue".into()]);
        leaf.key = "0123456789abcdef".into();
        let tree = tree;
        let saved = to_snapshot(&tree, "work", "ttree-tile", sidebar::Prefs::default());
        let text = toml::to_string_pretty(&saved).unwrap();
        let back: SavedLayout = toml::from_str(&text).unwrap();
        assert_eq!(back, saved);

        let rebuilt = from_saved(&back);
        // Same shape, same windows in the same order.
        let windows: Vec<String> = rebuilt
            .leaves()
            .iter()
            .filter_map(|id| rebuilt.leaf(*id))
            .map(|l| l.window.clone())
            .collect();
        assert_eq!(windows, vec!["@1", "@2", "@3"]);
        // Same proportions.
        let w = &rebuilt.container(rebuilt.root).unwrap().weights;
        assert!((w[0] - 0.3).abs() < 1e-4, "weights were {w:?}");
        // Same nesting.
        let leaves = rebuilt.leaves();
        let inner = rebuilt.parent(leaves[2]).unwrap();
        assert_eq!(rebuilt.container(inner).unwrap().layout, Layout::SplitV);
        // Same focus, and the saved command came back.
        assert_eq!(
            rebuilt.focused_leaf().and_then(|id| rebuilt.leaf(id)).map(|l| l.window.clone()),
            Some("@2".to_string())
        );
        assert_eq!(rebuilt.leaf(leaves[2]).unwrap().command.as_deref(), Some("htop"));
        // And where the middle pane was, what it ran, and its id.
        let b = rebuilt.leaf(leaves[1]).unwrap();
        assert_eq!(b.cwd.as_deref(), Some("/home/u/project"));
        assert_eq!(b.argv.as_deref(), Some(&["claude".to_string(), "--continue".into()][..]));
        assert_eq!(b.key, "0123456789abcdef");
    }

    #[test]
    fn the_automatic_layout_keeps_keys_but_not_programs_or_directories() {
        let mut tree = sample_tree();
        let middle = tree.leaves()[1];
        let leaf = tree.leaf_mut(middle).unwrap();
        leaf.cwd = Some("/home/u/project".into());
        leaf.argv = Some(vec!["claude".into()]);
        leaf.key = "0123456789abcdef".into();
        let prefs = sidebar::Prefs::default();
        let text = toml::to_string_pretty(&to_saved(&tree, "s", prefs.clone())).unwrap();
        assert!(!text.contains("claude") && !text.contains("/home/u/project"), "{text}");
        assert!(text.contains("0123456789abcdef"), "{text}");
        let snap = toml::to_string_pretty(&to_snapshot(&tree, "n", "s", prefs)).unwrap();
        assert!(snap.contains("claude") && snap.contains("name = \"n\""), "{snap}");
    }

    #[test]
    fn snapshots_are_listed_newest_first_by_name_and_can_be_deleted() {
        let dir = std::env::temp_dir().join(format!("ttree-snaps-{}", crate::restore::new_key()));
        let prefs = sidebar::Prefs::default();
        let tree = sample_tree();
        save(&snapshot_file(&dir, "my work"), &to_snapshot(&tree, "my work", "s", prefs.clone()))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (single, _) = Tree::with_leaf(Leaf::new("@9", "%9"));
        save(&snapshot_file(&dir, "later"), &to_snapshot(&single, "later", "s", prefs)).unwrap();
        std::fs::write(dir.join("broken.toml"), "not a layout").unwrap();

        let list = list_snapshots(&dir);
        let names: Vec<(&str, usize)> = list.iter().map(|s| (s.name.as_str(), s.panes)).collect();
        assert_eq!(names, vec![("later", 1), ("my work", 3)]);
        assert!(snapshot_file(&dir, "my work").ends_with("my-work.toml"));

        delete_snapshot(&dir, "my work").unwrap();
        assert_eq!(list_snapshots(&dir).len(), 1);
        assert!(list_snapshots(&dir.join("missing")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_layout_is_readable_only_by_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ttree-persist-{}", crate::restore::new_key()));
        let path = dir.join("tile-layout-s.toml");
        std::fs::create_dir_all(&dir).unwrap();
        // Even over an older, world-readable file.
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        save(&path, &to_saved(&sample_tree(), "s", sidebar::Prefs::default())).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "mode was {mode:o}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reused_window_id_is_not_mistaken_for_the_saved_window() {
        // Saved: one pane in @0 with a key. After tmux restarts, a brand new
        // shell is @0 again, untagged: it must not stand in for the saved pane.
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@0", "%0"));
        tree.leaf_mut(a).unwrap().key = "k1".into();
        let plan = reconcile(&mut tree.clone(), &[info("@0", "%0", "zsh")]);
        assert_eq!(plan.respawn.len(), 1, "an untagged @0 is a different window");

        // The same window, still tagged: adopted.
        let mut tagged = info("@0", "%0", "zsh");
        tagged.key = "k1".into();
        let plan = reconcile(&mut tree.clone(), &[tagged]);
        assert_eq!(plan.adopted.len(), 1);
        assert!(plan.respawn.is_empty());

        // A layout saved before keys existed still matches by id.
        let (mut old, _) = Tree::with_leaf(Leaf::new("@0", "%0"));
        let plan = reconcile(&mut old, &[info("@0", "%0", "zsh")]);
        assert_eq!(plan.adopted.len(), 1);
    }

    #[test]
    fn sidebar_prefs_travel_with_the_layout() {
        // Folded sessions and the sessions view's cursor included, so a
        // restart opens the sidebar the way it was left.
        let prefs = sidebar::Prefs {
            visible: false,
            width: 41,
            view: sidebar::View::Sessions,
            collapsed: ["$2".to_string(), "$0".to_string()].into(),
            browse: Some("@9".into()),
        };
        let dir = std::env::temp_dir().join(format!("ttree-prefs-{}", crate::restore::new_key()));
        let path = dir.join("tile-layout-s.toml");
        save(&path, &to_saved(&sample_tree(), "s", prefs.clone())).unwrap();
        let back = load(&path).unwrap().expect("the layout just saved");
        assert_eq!(back.sidebar, prefs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sidebar_saved_before_folds_were_kept_still_loads() {
        let old = "version = 1\nsession = \"s\"\n\n[sidebar]\nvisible = false\nwidth = 33\n\
                   view = \"sessions\"\n\n[root]\nkind = \"leaf\"\nwindow = \"@1\"\n";
        let back: SavedLayout = toml::from_str(old).unwrap();
        assert_eq!(
            back.sidebar,
            sidebar::Prefs {
                visible: false,
                width: 33,
                view: sidebar::View::Sessions,
                ..sidebar::Prefs::default()
            }
        );
        assert!(back.sidebar.collapsed.is_empty() && back.sidebar.browse.is_none());
    }

    #[test]
    fn a_layout_saved_before_the_sidebar_existed_still_loads() {
        let saved = to_saved(&sample_tree(), "s", sidebar::Prefs::default());
        let text = toml::to_string_pretty(&saved).unwrap();
        // Strip the [sidebar] table the way an older build would have written
        // the file.
        let old: String = text
            .lines()
            .scan(false, |in_sidebar, line| {
                if line.starts_with("[sidebar]") {
                    *in_sidebar = true;
                    return Some(None);
                }
                if line.starts_with('[') {
                    *in_sidebar = false;
                }
                Some(if *in_sidebar { None } else { Some(line) })
            })
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old.contains("sidebar"), "{old}");
        let back: SavedLayout = toml::from_str(&old).unwrap();
        assert_eq!(back.sidebar, sidebar::Prefs::default());
        assert_eq!(from_saved(&back).leaves().len(), 3);
    }

    #[test]
    fn a_restored_layout_is_still_fully_mutable() {
        // A tree rebuilt from disk must behave exactly like one built live:
        // this is what catches a restore that leaves parents or focus order
        // inconsistent.
        let saved = to_saved(&sample_tree(), "s", sidebar::Prefs::default());
        let mut t = from_saved(&saved);
        let leaves = t.leaves();
        assert!(t.focus_dir(Direction::Left));
        assert_eq!(t.focused_leaf(), Some(leaves[0]));
        assert!(t.move_node(leaves[0], Direction::Right));
        assert_eq!(t.leaves().len(), 3);
        let removed = t.close(t.focused_leaf().unwrap());
        assert_eq!(removed.len(), 1);
        assert_eq!(t.leaves().len(), 2);
    }

    #[test]
    fn a_containers_name_is_saved_and_comes_back() {
        let mut tree = sample_tree();
        let root = tree.root;
        tree.set_name(root, "workbench");
        let saved = to_saved(&tree, "ttree-tile", sidebar::Prefs::default());
        let text = toml::to_string_pretty(&saved).unwrap();
        assert!(text.contains("workbench"), "{text}");
        let rebuilt = from_saved(&toml::from_str(&text).unwrap());
        assert_eq!(rebuilt.container(rebuilt.root).unwrap().name, "workbench");

        // A layout written before names existed still loads, unnamed.
        let older = text.replace("name = \"workbench\"\n", "");
        let rebuilt = from_saved(&toml::from_str(&older).unwrap());
        assert_eq!(rebuilt.container(rebuilt.root).unwrap().label(), "splith (2)");
    }

    #[test]
    fn saving_and_loading_a_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("ttree-tile-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tile-layout-x.toml");
        let saved = to_saved(&sample_tree(), "x", sidebar::Prefs::default());
        save(&path, &saved).unwrap();
        assert_eq!(load(&path).unwrap(), Some(saved));
        // No file is a fresh start, not an error.
        assert_eq!(load(&dir.join("missing.toml")).unwrap(), None);
        // A future version is ignored rather than misread.
        let mut future = to_saved(&sample_tree(), "x", sidebar::Prefs::default());
        future.version = VERSION + 9;
        save(&path, &future).unwrap();
        assert_eq!(load(&path).unwrap(), None);
        // Garbage is reported, not silently swallowed.
        std::fs::write(&path, "this is not toml {{{").unwrap();
        assert!(load(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_adopts_windows_that_are_still_alive() {
        let mut t = from_saved(&to_saved(&sample_tree(), "s", sidebar::Prefs::default()));
        let live = vec![info("@1", "%11", "a"), info("@2", "%22", "b"), info("@3", "%33", "c")];
        let r = reconcile(&mut t, &live);
        assert_eq!(r.respawn, vec![]);
        assert!(r.appended.is_empty());
        assert_eq!(r.adopted.len(), 3);
        // The pane ids are the new ones, since a restarted tmux hands out
        // different panes for the same windows.
        let panes: Vec<String> =
            t.leaves().iter().filter_map(|id| t.leaf(*id)).map(|l| l.pane.clone()).collect();
        assert_eq!(panes, vec!["%11", "%22", "%33"]);
    }

    #[test]
    fn reconcile_marks_missing_windows_for_respawn() {
        let mut t = from_saved(&to_saved(&sample_tree(), "s", sidebar::Prefs::default()));
        let live = vec![info("@1", "%11", "a")];
        let r = reconcile(&mut t, &live);
        assert_eq!(r.adopted.len(), 1);
        assert_eq!(r.respawn.len(), 2);
        // A leaf awaiting respawn holds no stale window id.
        for id in &r.respawn {
            let leaf = t.leaf(*id).unwrap();
            assert!(leaf.window.is_empty() && leaf.pane.is_empty());
        }
        // The shape is preserved: the layout is what the user saved, even
        // though two of its panes have to come back.
        assert_eq!(t.leaves().len(), 3);
    }

    #[test]
    fn reconcile_appends_windows_the_layout_never_saw() {
        let mut t = from_saved(&to_saved(&sample_tree(), "s", sidebar::Prefs::default()));
        let live = vec![
            info("@1", "%11", "a"),
            info("@2", "%22", "b"),
            info("@3", "%33", "c"),
            info("@9", "%99", "stranger"),
        ];
        let r = reconcile(&mut t, &live);
        assert_eq!(r.appended.len(), 1);
        let added = t.leaf(r.appended[0]).unwrap();
        assert_eq!(added.window, "@9");
        assert_eq!(added.title, "stranger");
        assert_eq!(t.parent(r.appended[0]), Some(t.root));
        assert_eq!(t.leaves().len(), 4);
    }

    #[test]
    fn reconcile_leaves_focus_somewhere_valid() {
        // A layout whose focused leaf is gone still has to come up focused.
        let mut t = Tree::new(Layout::SplitH);
        let r = reconcile(&mut t, &[info("@1", "%1", "only")]);
        assert_eq!(r.appended.len(), 1);
        assert_eq!(t.focused_leaf(), Some(r.appended[0]));
        assert_eq!(t.focused, r.appended[0], "the pane is selected, not the root around it");
    }

    #[test]
    fn the_layout_path_separates_sessions_and_servers() {
        // Only meaningful when a config dir resolves, which it does on any
        // normal system; skip rather than fail in a stripped sandbox.
        if let (Some(a), Some(b)) = (layout_path("work", "default"), layout_path("play", "default"))
        {
            assert_ne!(a, b);
            assert!(a.to_string_lossy().ends_with("tile-layout-work.toml"));
        }
        if let (Some(a), Some(b)) = (layout_path("work", "default"), layout_path("work", "L-test"))
        {
            assert_ne!(a, b, "two tmux servers must not share one layout file");
        }
    }
}
