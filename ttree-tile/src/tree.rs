//! The container tree: arbitrarily nested splits, tabs and stacks over live
//! tmux windows.
//!
//! Shape and rules both come from researching i3's and sway's internals (see
//! `docs/explorations/2026-09-12-i3-sway-data-structures-research.md`), because
//! performance is an explicit requirement of this feature rather than an
//! afterthought:
//!
//! - An **arena** with typed keys, not `Box`ed children or pointers, so moving
//!   a subtree is an index splice and nothing is reallocated or cloned.
//! - **Display order and focus order are separate lists** (i3's `nodes_head` /
//!   `focus_head`), so "the most recently focused child" is O(1) instead of a
//!   search, and re-focusing never disturbs on-screen order.
//! - **Weights are the persisted truth and rects are recomputed top-down every
//!   pass** (i3's `percent` versus its explicitly ephemeral `rect`). The cached
//!   `rect` on each node exists only as the equality guard that keeps the
//!   engine from issuing a tmux `resize-window` that would change nothing.
//! - Every mutation appends to a flat **dirty list** (sway's `dirty_nodes`)
//!   that the render loop drains, so an idle tree does no work at all.
//!
//! One deliberate deviation from the spec's sketch: the VT parser and its
//! `generation` counter are *not* fields on `Leaf`. They live in a side table
//! owned by the engine ([`crate::terms`]), because the tree itself has to
//! serialize - for the layout file (M3) and for the full-tree snapshot a second
//! instance receives over the socket (M7) - and a terminal screen neither can
//! nor should travel in either of those. The generation guard behaves exactly
//! as specified; only its storage moved.

use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};
use slotmap::{new_key_type, SecondaryMap, SlotMap};

use crate::tmux_layout::{self, Cell};

new_key_type! {
    /// Arena key for a node. Generational, so a stale id from a closed pane can
    /// never silently address whatever took its slot.
    pub struct NodeId;
}

/// How a container arranges its children.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    SplitH,
    SplitV,
    Tabbed,
    Stacked,
}

/// The axis focus and movement travel along inside a layout.
///
/// Tabbed counts as horizontal and stacked as vertical, which is what makes
/// left/right step through tabs and up/down step through a stack, exactly as
/// i3 behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Axis {
    Horizontal,
    Vertical,
}

impl Layout {
    pub fn axis(self) -> Axis {
        match self {
            Layout::SplitH | Layout::Tabbed => Axis::Horizontal,
            Layout::SplitV | Layout::Stacked => Axis::Vertical,
        }
    }

    /// Whether children share the screen (a split) or overlay each other with
    /// only the focused one visible (a group).
    pub fn is_group(self) -> bool {
        matches!(self, Layout::Tabbed | Layout::Stacked)
    }

    pub fn label(self) -> &'static str {
        match self {
            Layout::SplitH => "splith",
            Layout::SplitV => "splitv",
            Layout::Tabbed => "tabbed",
            Layout::Stacked => "stacked",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub fn axis(self) -> Axis {
        match self {
            Direction::Left | Direction::Right => Axis::Horizontal,
            Direction::Up | Direction::Down => Axis::Vertical,
        }
    }

    /// Whether this direction runs with the child order (right/down) or
    /// against it (left/up).
    pub fn forward(self) -> bool {
        matches!(self, Direction::Right | Direction::Down)
    }

    pub fn split_layout(self) -> Layout {
        match self.axis() {
            Axis::Horizontal => Layout::SplitH,
            Axis::Vertical => Layout::SplitV,
        }
    }
}

/// One row of chrome at the top of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    /// A tabbed container's strip: all of `group`'s children share the row.
    Tabs { group: NodeId },
    /// One child of a stacked container, on a row of its own.
    Title { group: NodeId, index: usize },
}

/// The glyph the stroke makes where it passes a header row.
///
/// A group's rows hang off one vertical line, so each row says whether that
/// line starts here, carries on past it, or ends with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guide {
    /// The stroke starts here and turns down into the body: `\u{250c}`.
    Corner,
    /// The line carries on below this row: `\u{251c}`.
    Branch,
    /// The last row of a nested level, whose line ends with it: `\u{2514}`.
    End,
}

/// A header row: where the stroke passes it, and the columns its own text has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderLine {
    pub band: Band,
    pub guide: Guide,
    /// The column the branch glyph sits in. The row's text starts
    /// [`HEADER_INDENT`] columns right of it, which is what leaves room for
    /// the glyph and the `\u{2500}` that carries the eye into the name.
    pub stroke: u16,
    /// The row's own text: a space and the name, or the whole tab strip. A
    /// click is tested against this, so the stroke in front of it picks
    /// nothing. A nested group's rows start under the row that names them.
    pub rect: Rect,
}

/// How far a row's text sits from the stroke that carries it, which is also
/// how far a nested group's rows sit inside the row that names them.
pub const HEADER_INDENT: u16 = 2;

/// The ` \u{2500}\u{2500}\u{2500}\u{2500}` joining two tabs: a space and the
/// line on to the next tab.
pub const TAB_SEPARATOR: u16 = 5;

/// A tab is a space and its name. The space is the column a marker used to
/// sit in before it, kept so the name does not run into the line.
///
/// Measured in columns, not chars: a CJK window name is two columns per char,
/// and this width is what the strip is packed with *and* what a click is
/// tested against, so counting chars drew a tab wider than its own span and
/// put the columns of one tab in the next tab's hit box.
fn tab_width(label: &str) -> u16 {
    let columns = unicode_width::UnicodeWidthStr::width(label);
    u16::try_from(columns.saturating_add(1)).unwrap_or(u16::MAX)
}

/// A strip before scrolling: where each tab starts and how wide it is, the
/// offset that keeps the open one whole, and the labels the widths came from.
struct TabGeometry {
    starts: Vec<u16>,
    widths: Vec<u16>,
    offset: u16,
    labels: Vec<String>,
}

/// The part of `[start, start + width)` in an unscrolled strip that is on
/// screen once it is scrolled by `offset`, and how many columns were cut off
/// its left.
///
/// Clipped at both ends: a piece scrolled off the left keeps no columns of its
/// own, and one running off the right keeps whatever fits, so a name is
/// truncated rather than lost.
fn clip_span(line: Rect, start: u16, width: u16, offset: u16) -> (Rect, u16) {
    let start = i32::from(start) - i32::from(offset);
    let first = start.max(0);
    let last = (start + i32::from(width)).min(i32::from(line.width));
    if last <= first {
        return (Rect::new(line.x, line.y, 0, 1), 0);
    }
    let span = Rect::new(
        line.x.saturating_add(u16::try_from(first).unwrap_or(0)),
        line.y,
        u16::try_from(last - first).unwrap_or(0),
        1,
    );
    (span, u16::try_from(first - start).unwrap_or(0))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Container {
    pub layout: Layout,
    /// What the user called this container, empty until they do. A pane's
    /// name is its tmux window's, but a container has no window of its own,
    /// so this is ttree-tile's alone and is saved with the layout.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub parent: Option<NodeId>,
    /// Display order. A `Vec` rather than a linked list: every layout pass
    /// walks all of them anyway, which is the tradeoff sway made too.
    pub children: Vec<NodeId>,
    /// Parallel to `children`, renormalized to sum to 1.0 on every attach and
    /// detach (i3's `con_fix_percent`).
    pub weights: Vec<f32>,
    /// Same members as `children`, most recently focused first (i3's
    /// `focus_head`).
    pub focus_order: Vec<NodeId>,
    /// Last computed rect. A cache for the resize guard, never input to layout.
    #[serde(skip)]
    pub rect: Rect,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Leaf {
    pub parent: Option<NodeId>,
    /// tmux window id, e.g. `@123`. Empty when this leaf is a placeholder
    /// waiting to be respawned from a saved layout.
    pub window: String,
    /// tmux pane id, e.g. `%45`. `%output` is keyed by pane, not window, so the
    /// engine needs both.
    pub pane: String,
    pub title: String,
    /// What to run when respawning this leaf from a saved layout. `None` means
    /// the user's shell.
    pub command: Option<String>,
    /// The pane's working directory, when last looked at.
    #[serde(default)]
    pub cwd: Option<String>,
    /// The pane's foreground program as its full argv, when last looked at.
    /// Only ever run again through a restore rule.
    #[serde(default)]
    pub argv: Option<Vec<String>>,
    /// A stable id across restarts, exported to the pane as `TTREE_TILE_PANE`.
    #[serde(default)]
    pub key: String,
    /// How many panes the backing tmux window holds. More than one means
    /// someone split it with plain tmux; only the active pane is composited,
    /// and the chrome says so rather than silently showing part of a window.
    #[serde(default)]
    pub panes: usize,
    /// Last rect this leaf was laid out at. The engine compares against it to
    /// decide whether tmux needs telling about a new size at all.
    #[serde(skip)]
    pub rect: Rect,
}

impl Leaf {
    pub fn new(window: impl Into<String>, pane: impl Into<String>) -> Self {
        Leaf {
            window: window.into(),
            pane: pane.into(),
            title: String::new(),
            panes: 1,
            ..Default::default()
        }
    }

    /// Test-only convenience: live leaves take their title from tmux.
    #[cfg(test)]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Node {
    Container(Container),
    Leaf(Leaf),
}

impl Node {
    pub fn parent(&self) -> Option<NodeId> {
        match self {
            Node::Container(c) => c.parent,
            Node::Leaf(l) => l.parent,
        }
    }

    fn set_parent(&mut self, parent: Option<NodeId>) {
        match self {
            Node::Container(c) => c.parent = parent,
            Node::Leaf(l) => l.parent = parent,
        }
    }
}

/// Smallest rect a leaf can occupy and still show a cell of content inside its
/// border.
pub const MIN_LEAF: u16 = 3;

/// Lower bound on a single child's weight, so a drag or a long run of resizes
/// can never collapse a pane to nothing (i3 clamps the same way).
const MIN_WEIGHT: f32 = 0.02;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tree {
    nodes: SlotMap<NodeId, Node>,
    pub root: NodeId,
    /// The selection: a leaf, or a whole container after `a` climbs to one.
    /// O(1) "what is active" (i3's global `focused`), and what the layout
    /// commands act on.
    pub focused: NodeId,
    /// Flat, idempotent, drained once per render tick.
    #[serde(skip)]
    dirty: Vec<NodeId>,
}

impl Container {
    fn new(layout: Layout) -> Self {
        Container {
            layout,
            name: String::new(),
            parent: None,
            children: Vec::new(),
            weights: Vec::new(),
            focus_order: Vec::new(),
            rect: Rect::default(),
        }
    }

    /// What this container is called on its own: the user's name for it, or
    /// what it does with its children.
    pub fn called(&self) -> &str {
        if self.name.is_empty() {
            self.layout.label()
        } else {
            &self.name
        }
    }

    /// How it is labelled on screen and in the sidebar, which is its name and
    /// how many children it holds. The count stays either way: it is what
    /// says how much is folded into a tab strip or hidden in a stack.
    pub fn label(&self) -> String {
        format!("{} ({})", self.called(), self.children.len())
    }
}

impl Tree {
    /// An empty workspace: a root container with no children.
    pub fn new(layout: Layout) -> Self {
        let mut nodes = SlotMap::with_key();
        let root = nodes.insert(Node::Container(Container::new(layout)));
        Tree { nodes, root, focused: root, dirty: vec![root] }
    }

    /// A workspace holding one leaf.
    ///
    /// Test-only: the real startup path builds the root, then fills it from the
    /// saved layout and the live window list.
    #[cfg(test)]
    pub fn with_leaf(leaf: Leaf) -> (Self, NodeId) {
        let mut tree = Tree::new(Layout::SplitH);
        let id = tree.push_leaf(tree.root, leaf);
        tree.focus(id);
        (tree, id)
    }

    // ---- read-only access -------------------------------------------------

    pub fn container(&self, id: NodeId) -> Option<&Container> {
        match self.nodes.get(id) {
            Some(Node::Container(c)) => Some(c),
            _ => None,
        }
    }

    pub fn container_mut(&mut self, id: NodeId) -> Option<&mut Container> {
        match self.nodes.get_mut(id) {
            Some(Node::Container(c)) => Some(c),
            _ => None,
        }
    }

    /// Name a container, or clear its name with an empty one. Returns whether
    /// `id` was a container at all: a leaf is named by renaming its tmux
    /// window, which is the engine's to do.
    pub fn set_name(&mut self, id: NodeId, name: &str) -> bool {
        let Some(container) = self.container_mut(id) else { return false };
        container.name = name.trim().to_string();
        self.mark_dirty(id);
        true
    }

    pub fn leaf(&self, id: NodeId) -> Option<&Leaf> {
        match self.nodes.get(id) {
            Some(Node::Leaf(l)) => Some(l),
            _ => None,
        }
    }

    pub fn leaf_mut(&mut self, id: NodeId) -> Option<&mut Leaf> {
        match self.nodes.get_mut(id) {
            Some(Node::Leaf(l)) => Some(l),
            _ => None,
        }
    }

    pub fn is_leaf(&self, id: NodeId) -> bool {
        matches!(self.nodes.get(id), Some(Node::Leaf(_)))
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id).and_then(|n| n.parent())
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        match self.nodes.get(id) {
            Some(Node::Container(c)) => &c.children,
            _ => &[],
        }
    }

    /// Node count, including containers. Test-only: nothing in the running
    /// program cares how many nodes there are, but the pruning tests do.
    #[cfg(test)]
    pub fn get_node_for_test(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.children(self.root).is_empty()
    }

    /// Every leaf, in display order.
    pub fn leaves(&self) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.collect_leaves(self.root, &mut out);
        out
    }

    fn collect_leaves(&self, id: NodeId, out: &mut Vec<NodeId>) {
        match self.nodes.get(id) {
            Some(Node::Leaf(_)) => out.push(id),
            Some(Node::Container(c)) => {
                for child in &c.children {
                    self.collect_leaves(*child, out);
                }
            }
            None => {}
        }
    }

    /// Every node in the subtree rooted at `id`, `id` included.
    pub fn subtree(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = vec![id];
        let mut i = 0;
        while i < out.len() {
            let cur = out[i];
            if let Some(Node::Container(c)) = self.nodes.get(cur) {
                out.extend(c.children.iter().copied());
            }
            i += 1;
        }
        out
    }

    pub fn leaf_by_window(&self, window: &str) -> Option<NodeId> {
        self.nodes
            .iter()
            .find(|(_, n)| matches!(n, Node::Leaf(l) if l.window == window))
            .map(|(id, _)| id)
    }

    #[cfg(test)]
    pub fn leaf_by_pane(&self, pane: &str) -> Option<NodeId> {
        self.nodes
            .iter()
            .find(|(_, n)| matches!(n, Node::Leaf(l) if l.pane == pane))
            .map(|(id, _)| id)
    }

    /// The focused leaf: `focused` itself when it is a leaf, otherwise the
    /// most-recently-focused descendant of it.
    pub fn focused_leaf(&self) -> Option<NodeId> {
        self.descend_focus(self.focused)
    }

    /// Follow `focus_order` down from `id` to a leaf.
    pub fn descend_focus(&self, id: NodeId) -> Option<NodeId> {
        match self.nodes.get(id)? {
            Node::Leaf(_) => Some(id),
            Node::Container(c) => {
                let next =
                    c.focus_order.first().copied().or_else(|| c.children.first().copied())?;
                self.descend_focus(next)
            }
        }
    }

    /// Index of `child` within its parent's display order.
    pub fn index_in_parent(&self, child: NodeId) -> Option<usize> {
        let parent = self.parent(child)?;
        self.container(parent)?.children.iter().position(|c| *c == child)
    }

    /// A short name for a node: a leaf's title, or what a container holds.
    /// Here rather than in the renderer because the header's own geometry
    /// depends on how wide these are.
    pub fn node_label(&self, id: NodeId) -> String {
        if let Some(leaf) = self.leaf(id) {
            if !leaf.title.is_empty() {
                return leaf.title.clone();
            }
            if !leaf.window.is_empty() {
                return leaf.window.clone();
            }
            return "pane".to_string();
        }
        match self.container(id) {
            Some(c) => c.label(),
            None => String::new(),
        }
    }

    /// Where each tab sits in a strip drawn in `line`.
    ///
    /// Packed from the left, each as wide as its own name, rather than equal
    /// shares of the width: a stretched strip leaves a lake of empty columns
    /// between a tab and its name, and puts the rows nested under a tab half a
    /// screen away from it. When they do not all fit, the strip is scrolled
    /// just far enough to keep the open tab whole, so the one that matters is
    /// never the one that is cut off.
    pub fn tab_spans(&self, group: NodeId, line: Rect) -> Vec<Rect> {
        self.tab_layout(group, line).into_iter().map(|(span, _)| span).collect()
    }

    /// The same strip, with each tab's label beside its span.
    ///
    /// The renderer needs both and the labels are what the widths are measured
    /// from, so asking for them together is one pass over the children instead
    /// of the three it took to build the spans, build them again and then
    /// build every label a second time to draw.
    pub fn tab_layout(&self, group: NodeId, line: Rect) -> Vec<(Rect, String)> {
        let Some(strip) = self.tab_geometry(group, line) else { return Vec::new() };
        let offset = strip.offset;
        strip
            .starts
            .iter()
            .zip(&strip.widths)
            .zip(strip.labels)
            .map(|((start, width), label)| (clip_span(line, *start, *width, offset).0, label))
            .collect()
    }

    /// Where each join between two tabs sits in the same strip, and how many
    /// of its columns the scroll cut off on the left.
    ///
    /// Measured with the very offset the tabs are, so a join cut part way
    /// shows its tail in front of the next tab, as a cut tab shows its own,
    /// rather than leaving the columns it still has blank.
    pub fn tab_joins(&self, group: NodeId, line: Rect) -> Vec<(Rect, u16)> {
        let Some(strip) = self.tab_geometry(group, line) else { return Vec::new() };
        strip
            .starts
            .iter()
            .zip(&strip.widths)
            .take(strip.starts.len().saturating_sub(1))
            .map(|(start, width)| {
                clip_span(line, start.saturating_add(*width), TAB_SEPARATOR, strip.offset)
            })
            .collect()
    }

    /// Every tab's start and width in the unscrolled strip, the offset that
    /// keeps the open one whole, and the labels the widths came from.
    fn tab_geometry(&self, group: NodeId, line: Rect) -> Option<TabGeometry> {
        let c = self.container(group)?;
        let labels: Vec<String> = c.children.iter().map(|child| self.node_label(*child)).collect();
        let widths: Vec<u16> = labels.iter().map(|label| tab_width(label)).collect();
        let mut starts = Vec::with_capacity(widths.len());
        let mut at = 0u16;
        for width in &widths {
            starts.push(at);
            at = at.saturating_add(*width).saturating_add(TAB_SEPARATOR);
        }
        let total = at.saturating_sub(TAB_SEPARATOR);
        let open = self
            .visible_child(group)
            .and_then(|v| c.children.iter().position(|child| *child == v))
            .unwrap_or(0);
        let offset = if total <= line.width {
            0
        } else {
            let want = starts
                .get(open)
                .copied()
                .unwrap_or(0)
                .saturating_add(widths.get(open).copied().unwrap_or(0));
            want.saturating_sub(line.width)
        };
        Some(TabGeometry { starts, widths, offset, labels })
    }

    /// The rows of chrome a group draws at the top of `rect`, in order, each
    /// with the strip of screen it occupies.
    ///
    /// A group nested inside a group folds its own rows in under the row that
    /// names it rather than leaving them below the whole list: a tabbed pair
    /// that is the second of three stacked panes used to draw its strip under
    /// the third one's title, a gap away from its own name. Those rows start
    /// under the tab or row that names them and run on to the end of the
    /// header: kept inside a tab's own width, a short tab name left room for
    /// one of the names under it, and the rest were scrolled off.
    ///
    /// In a stack every group is expanded, open or closed, so the rows are
    /// the same whichever of them is open and the pane under them keeps its
    /// size. Under a strip it is the same: every tab that is a group hangs
    /// its rows under its own name, the lists side by side.
    pub fn header_lines(&self, id: NodeId, rect: Rect) -> Vec<HeaderLine> {
        let mut out = Vec::new();
        self.walk_header(id, rect, &mut |line| out.push(line));
        out
    }

    /// How many rows that comes to, without building the list: the layout pass
    /// asks this for every group on every frame.
    ///
    /// The same walk as [`Tree::header_lines`], counted instead of collected,
    /// because it has to be the same answer. Counting the rows a second way
    /// drifted from what was drawn as soon as the walk learned to stop (a
    /// group too narrow for its indent draws nothing), and the rows reserved
    /// but never drawn showed up as a blank band above the pane that no
    /// drawing test could see.
    fn header_rows(&self, id: NodeId, rect: Rect) -> usize {
        // Down to the deepest row rather than one per line: the lists under a
        // strip sit side by side, sharing rows.
        let mut bottom = rect.y;
        self.walk_header(id, rect, &mut |line| bottom = bottom.max(line.rect.y.saturating_add(1)));
        usize::from(bottom - rect.y)
    }

    fn walk_header(&self, id: NodeId, rect: Rect, out: &mut dyn FnMut(HeaderLine)) {
        // A group's box starts at its own first column, nested or not.
        let stroke = rect.x;
        let x = stroke.saturating_add(HEADER_INDENT);
        // The last column is the loop's right side, which climbs to the open
        // row, so no row's text is ever given it.
        let width = rect.right().saturating_sub(1).saturating_sub(x);
        let mut y = rect.y;
        self.push_header_lines(id, stroke, x, width, true, Guide::Corner, &mut y, out);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_header_lines(
        &self,
        id: NodeId,
        stroke: u16,
        x: u16,
        width: u16,
        outer: bool,
        first: Guide,
        y: &mut u16,
        out: &mut dyn FnMut(HeaderLine),
    ) {
        let Some(c) = self.container(id) else { return };
        if width == 0 {
            return;
        }
        match c.layout {
            Layout::Tabbed => {
                // A strip is its group's only row, so a nested one ends the
                // branch it hangs on.
                let guide = if outer { first } else { Guide::End };
                self.push_strip(id, stroke, x, width, guide, y, out);
            }
            Layout::Stacked => {
                let last = c.children.len().saturating_sub(1);
                for (index, child) in c.children.iter().enumerate() {
                    // The outermost group's line carries on into its body, so
                    // even its last row is a branch; a nested one's ends.
                    let guide = if outer {
                        if index == 0 {
                            first
                        } else {
                            Guide::Branch
                        }
                    } else if index == last {
                        Guide::End
                    } else {
                        Guide::Branch
                    };
                    // A tabbed group's row is its strip: a row naming the
                    // group with the strip hung under it said the same thing
                    // twice and pushed the tabs a level in.
                    if self.container(*child).is_some_and(|g| g.layout == Layout::Tabbed) {
                        self.push_strip(*child, stroke, x, width, guide, y, &mut *out);
                        continue;
                    }
                    out(HeaderLine {
                        band: Band::Title { group: id, index },
                        guide,
                        stroke,
                        rect: Rect::new(x, *y, width, 1),
                    });
                    *y = y.saturating_add(1);
                    // A nested group hangs off the row that names it: its own
                    // line runs down the column that row's text starts in.
                    // Open or closed, so the list is the whole tree, its
                    // height does not change as the open row moves, and any
                    // pane in it is one click away.
                    if self.container(*child).is_some_and(|g| g.layout.is_group()) {
                        self.push_header_lines(
                            *child,
                            x,
                            x.saturating_add(HEADER_INDENT),
                            width.saturating_sub(HEADER_INDENT),
                            false,
                            Guide::Branch,
                            y,
                            &mut *out,
                        );
                    }
                }
            }
            _ => {}
        }
    }

    /// A tabbed group's strip, and under it the rows of every tab that is a
    /// group itself, each list under the tab that names it, side by side.
    #[allow(clippy::too_many_arguments)]
    fn push_strip(
        &self,
        id: NodeId,
        stroke: u16,
        x: u16,
        width: u16,
        guide: Guide,
        y: &mut u16,
        out: &mut dyn FnMut(HeaderLine),
    ) {
        let Some(c) = self.container(id) else { return };
        let line = Rect::new(x, *y, width, 1);
        out(HeaderLine { band: Band::Tabs { group: id }, guide, stroke, rect: line });
        *y = y.saturating_add(1);
        // Every group's list, open or closed, as a stack shows every group:
        // only the open tab's used to hang here, so moving along the strip
        // swapped one list for another and the closed one's panes were a
        // click and a look away. Each list runs from its own tab to one
        // column short of the next list's, and the last on to the strip's
        // end; the strip is as tall as its longest list.
        let spans = self.tab_spans(id, line);
        let lists: Vec<(NodeId, Rect)> = c
            .children
            .iter()
            .zip(&spans)
            .filter(|(child, span)| {
                span.width > 0 && self.container(**child).is_some_and(|g| g.layout.is_group())
            })
            .map(|(child, span)| (*child, *span))
            .collect();
        let top = *y;
        for (k, (child, span)) in lists.iter().enumerate() {
            let x = span.x.saturating_add(HEADER_INDENT);
            let end = lists.get(k + 1).map_or(line.right(), |(_, next)| next.x.saturating_sub(1));
            let mut row = top;
            self.push_header_lines(
                *child,
                span.x,
                x,
                end.saturating_sub(x),
                false,
                Guide::Branch,
                &mut row,
                &mut *out,
            );
            *y = (*y).max(row);
        }
    }

    /// Whether `child` is the one `group` shows, and `group` is itself on
    /// screen: what a name at full strength says. A closed group's rows are
    /// drawn too, but nothing in them is on screen, so every name there is
    /// faint.
    pub fn shows(&self, group: NodeId, child: NodeId) -> bool {
        if self.visible_child(group) != Some(child) {
            return false;
        }
        let mut cur = group;
        while let Some(parent) = self.parent(cur) {
            if self.container(parent).is_some_and(|p| p.layout.is_group())
                && self.visible_child(parent) != Some(cur)
            {
                return false;
            }
            cur = parent;
        }
        true
    }

    /// Whether the group above this one draws its chrome. The group a group
    /// is showing has its rows folded into that list, so it reserves none
    /// inside its own rect.
    pub fn header_hoisted(&self, id: NodeId) -> bool {
        let Some(parent) = self.parent(id) else { return false };
        self.container(id).is_some_and(|c| c.layout.is_group())
            && self.container(parent).is_some_and(|p| p.layout.is_group())
            && self.visible_child(parent) == Some(id)
    }

    /// Whether this group draws a box of its own: every group does, except
    /// one whose rows were folded into the list above it, which is inside
    /// that list's box.
    pub fn draws_box(&self, id: NodeId) -> bool {
        self.container(id).is_some_and(|c| c.layout.is_group()) && !self.header_hoisted(id)
    }

    /// Where the chain of groups opened out from this one ends: the first
    /// node down its visible children that is not itself a group.
    pub fn chain_end(&self, id: NodeId) -> NodeId {
        let mut cur = id;
        while let Some(c) = self.container(cur) {
            if !c.layout.is_group() {
                break;
            }
            match self.visible_child(cur) {
                Some(child) => cur = child,
                None => break,
            }
        }
        cur
    }

    /// Whether a group's last header row is also the top edge of the pane it
    /// opens onto. It is whenever that is a single pane: the open row already
    /// names it, so a title rule under the list would say it twice. A split
    /// keeps the rule, since its panes have names the list does not.
    pub fn merges_top(&self, id: NodeId) -> bool {
        let end = self.chain_end(id);
        end != id && self.is_leaf(end)
    }

    /// Everything a group's header leaves its content: the rect less the rows
    /// above the body. Square, with no column of its own for the stroke: the
    /// left side of the first pane is the group's left side.
    pub fn group_body(&self, id: NodeId, rect: Rect) -> Rect {
        let header = self.header_height(id, rect);
        Rect::new(
            rect.x,
            rect.y.saturating_add(header),
            rect.width,
            rect.height.saturating_sub(header),
        )
    }

    /// How many header rows are drawn at the top of `rect`: every row the walk
    /// makes, as long as one row is left under them.
    pub fn header_extent(&self, id: NodeId, rect: Rect) -> u16 {
        if self.header_hoisted(id) {
            return 0;
        }
        let rows = u16::try_from(self.header_rows(id, rect)).unwrap_or(u16::MAX);
        rows.min(rect.height.saturating_sub(1))
    }

    /// The rows this container takes off the top of `rect` before its body
    /// starts, which is what both the layout and the renderer measure from.
    /// One fewer than it draws when the last row doubles as the pane's top.
    pub fn header_height(&self, id: NodeId, rect: Rect) -> u16 {
        let extent = self.header_extent(id, rect);
        if extent > 0 && self.merges_top(id) {
            extent - 1
        } else {
            extent
        }
    }

    /// The visible child of a tabbed/stacked container: only one is on screen.
    pub fn visible_child(&self, container: NodeId) -> Option<NodeId> {
        let c = self.container(container)?;
        c.focus_order.first().copied().or_else(|| c.children.first().copied())
    }

    // ---- dirty tracking ---------------------------------------------------

    pub fn mark_dirty(&mut self, id: NodeId) {
        if !self.dirty.contains(&id) {
            self.dirty.push(id);
        }
    }

    pub fn is_dirty(&self) -> bool {
        !self.dirty.is_empty()
    }

    pub fn take_dirty(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.dirty)
    }

    // ---- structural mutation ---------------------------------------------

    /// Append a leaf to a container, sharing space equally with its siblings.
    pub fn push_leaf(&mut self, parent: NodeId, leaf: Leaf) -> NodeId {
        let id = self.nodes.insert(Node::Leaf(leaf));
        let index = self.children(parent).len();
        self.attach(parent, id, index, None);
        id
    }

    /// Append an empty container. Used when rebuilding a saved layout, where
    /// the nesting is known before the leaves that go in it.
    pub fn push_container(&mut self, parent: NodeId, layout: Layout) -> NodeId {
        let id = self.nodes.insert(Node::Container(Container::new(layout)));
        let index = self.children(parent).len();
        self.attach(parent, id, index, None);
        id
    }

    /// Replace a container's weights wholesale, for restoring saved
    /// proportions. A wrong-length or nonsensical list is normalized rather
    /// than trusted, so a hand-edited layout file cannot produce a broken
    /// screen.
    pub fn set_weights(&mut self, id: NodeId, weights: &[f32]) {
        if let Some(c) = self.container_mut(id) {
            if c.children.len() == weights.len() {
                c.weights = weights.to_vec();
            }
        }
        self.fix_weights(id);
        self.mark_dirty(id);
    }

    /// Insert `child` into `parent` at `index`. `weight` of `None` means "an
    /// equal share", which is what a brand new sibling gets.
    ///
    /// This is the equalization rule for the whole tree: the newcomer gets the
    /// average of its siblings' weights and everything is renormalized, so the
    /// existing children all shrink by the same factor. Panes that were never
    /// resized stay even with each other and the newcomer; panes that were
    /// resized keep their ratios to each other.
    fn attach(&mut self, parent: NodeId, child: NodeId, index: usize, weight: Option<f32>) {
        if let Some(node) = self.nodes.get_mut(child) {
            node.set_parent(Some(parent));
        }
        let Some(c) = self.container_mut(parent) else { return };
        let index = index.min(c.children.len());
        // "An equal share" is the average of the existing weights, not
        // `1/(n+1)`: weights are renormalized after every attach, so a literal
        // `1/(n+1)` inserted into an already-normalized list comes out smaller
        // than its siblings. The average is the value that survives
        // normalization as an equal share.
        let w = weight.unwrap_or_else(|| {
            if c.weights.is_empty() {
                1.0
            } else {
                (c.weights.iter().sum::<f32>() / c.weights.len() as f32).max(MIN_WEIGHT)
            }
        });
        c.children.insert(index, child);
        c.weights.insert(index, w);
        c.focus_order.push(child);
        self.fix_weights(parent);
        self.mark_dirty(parent);
    }

    /// Remove `child` from its parent, returning where it was. The node itself
    /// stays in the arena so it can be re-attached elsewhere (that is what a
    /// move is), and degenerate wrappers left behind are pruned.
    fn detach(&mut self, child: NodeId) -> Option<(NodeId, usize, f32)> {
        let parent = self.parent(child)?;
        let c = self.container_mut(parent)?;
        let index = c.children.iter().position(|x| *x == child)?;
        c.children.remove(index);
        let weight = c.weights.remove(index);
        c.focus_order.retain(|x| *x != child);
        if let Some(node) = self.nodes.get_mut(child) {
            node.set_parent(None);
        }
        self.fix_weights(parent);
        self.mark_dirty(parent);
        Some((parent, index, weight))
    }

    /// Swap `old` out for `new` in its parent, keeping the exact slot and
    /// weight.
    ///
    /// Wrapping goes through this rather than detach-then-attach because a
    /// detach renormalizes the parent's weights, which would quietly resize
    /// every *other* child of that parent as a side effect of splitting one of
    /// them. The wrapper inherits the weight verbatim, so nothing else on
    /// screen moves.
    fn replace_child(&mut self, old: NodeId, new: NodeId) -> Option<(NodeId, usize, f32)> {
        let parent = self.parent(old)?;
        let index = self.index_in_parent(old)?;
        let weight = self.container(parent)?.weights.get(index).copied().unwrap_or(1.0);
        if let Some(c) = self.container_mut(parent) {
            c.children[index] = new;
            c.focus_order.iter_mut().for_each(|x| {
                if *x == old {
                    *x = new;
                }
            });
        }
        if let Some(node) = self.nodes.get_mut(new) {
            node.set_parent(Some(parent));
        }
        if let Some(node) = self.nodes.get_mut(old) {
            node.set_parent(None);
        }
        self.mark_dirty(parent);
        Some((parent, index, weight))
    }

    /// Renormalize a container's weights so they sum to 1.0 and none is
    /// degenerate (i3's `con_fix_percent`).
    fn fix_weights(&mut self, id: NodeId) {
        let Some(c) = self.container_mut(id) else { return };
        let n = c.children.len();
        c.weights.truncate(n);
        while c.weights.len() < n {
            c.weights.push(1.0 / n as f32);
        }
        if n == 0 {
            return;
        }
        let sum: f32 = c.weights.iter().copied().filter(|w| w.is_finite() && *w > 0.0).sum();
        if sum <= 0.0 || !sum.is_finite() {
            let equal = 1.0 / n as f32;
            c.weights.iter_mut().for_each(|w| *w = equal);
            return;
        }
        for w in c.weights.iter_mut() {
            if !w.is_finite() || *w <= 0.0 {
                *w = MIN_WEIGHT;
            }
            *w /= sum;
        }
        // Re-normalize once more in case clamping perturbed the total.
        let sum: f32 = c.weights.iter().sum();
        for w in c.weights.iter_mut() {
            *w /= sum;
        }
    }

    /// Focus a node, bubbling the choice up so every ancestor records which of
    /// its children leads to the focus (i3's `focus_head` maintenance).
    pub fn focus(&mut self, id: NodeId) {
        if !self.nodes.contains_key(id) {
            return;
        }
        self.focused = id;
        let mut cur = id;
        while let Some(parent) = self.parent(cur) {
            if let Some(c) = self.container_mut(parent) {
                c.focus_order.retain(|x| *x != cur);
                c.focus_order.insert(0, cur);
            }
            self.mark_dirty(parent);
            cur = parent;
        }
        self.mark_dirty(id);
    }

    /// Select the parent of the selection, i3's `focus parent`. Stops at the
    /// root.
    pub fn focus_parent(&mut self) -> bool {
        match self.parent(self.focused) {
            Some(parent) => {
                self.focus(parent);
                true
            }
            None => false,
        }
    }

    /// Go back down one level from a selected container, to the child the
    /// selection last came up through, so repeating it ends on that pane.
    pub fn focus_child(&mut self) -> bool {
        let Some(c) = self.container(self.focused) else { return false };
        let Some(next) = c.focus_order.first().copied().or_else(|| c.children.first().copied())
        else {
            return false;
        };
        self.focus(next);
        true
    }

    /// Split `target` and put `leaf` beside it.
    ///
    /// When `target`'s parent already runs along the requested layout, this is
    /// a plain insert with an equal share (see [`Tree::attach`]); otherwise `target` is
    /// wrapped in a new container of that layout, inheriting its weight so the
    /// rest of the screen does not move.
    pub fn split(&mut self, target: NodeId, layout: Layout, leaf: Leaf) -> Option<NodeId> {
        if self.container(target).is_some() && self.children(target).is_empty() {
            // An empty container (a fresh workspace) just takes the leaf.
            let id = self.push_leaf(target, leaf);
            self.focus(id);
            return Some(id);
        }
        if target == self.root {
            return self.split_root(layout, leaf);
        }
        let parent = self.parent(target)?;
        let parent_layout = self.container(parent)?.layout;
        let index = self.index_in_parent(target)?;

        // A parent holding nothing but `target` just changes orientation:
        // wrapping a lone child in a new container would leave a wrapper that
        // does nothing, which is exactly the accumulation i3 avoids by
        // retyping instead. A one-tab group is not such a wrapper, so it keeps
        // its layout and `target` is wrapped inside it below.
        if self.children(parent).len() == 1 && !parent_layout.is_group() {
            if let Some(c) = self.container_mut(parent) {
                c.layout = layout;
            }
            let id = self.nodes.insert(Node::Leaf(leaf));
            if let Some(c) = self.container_mut(parent) {
                if let Some(w) = c.weights.get_mut(index) {
                    *w = 0.5;
                }
            }
            self.attach(parent, id, index + 1, Some(0.5));
            self.focus(id);
            return Some(id);
        }

        if parent_layout == layout {
            // An equal share, not half of the target's: repeated splits in one
            // direction come out even, and siblings that were resized keep
            // their proportions to each other while making room.
            let id = self.nodes.insert(Node::Leaf(leaf));
            self.attach(parent, id, index + 1, None);
            self.focus(id);
            return Some(id);
        }

        // Wrap: a new container takes target's slot and weight, then holds
        // target plus the new leaf.
        let wrapper = self.nodes.insert(Node::Container(Container::new(layout)));
        self.replace_child(target, wrapper)?;
        self.attach(wrapper, target, 0, None);
        let id = self.nodes.insert(Node::Leaf(leaf));
        self.attach(wrapper, id, 1, None);
        self.focus(id);
        Some(id)
    }

    /// Split the selected root: the new pane goes beside everything else.
    fn split_root(&mut self, layout: Layout, leaf: Leaf) -> Option<NodeId> {
        let root = self.root;
        if let [only] = self.children(root) {
            if !self.container(root)?.layout.is_group() {
                // A plain root around one node is that node, split.
                let only = *only;
                return self.split(only, layout, leaf);
            }
        }
        let dir = match layout.axis() {
            Axis::Horizontal => Direction::Right,
            Axis::Vertical => Direction::Down,
        };
        let id = self.nodes.insert(Node::Leaf(leaf));
        self.wrap_root(id, dir);
        Some(id)
    }

    /// Add `leaf` to `target`'s tab/stack group, creating the group if
    /// `target` is a bare leaf. This is what dropping onto the center of a
    /// leaf does.
    pub fn add_to_group(&mut self, target: NodeId, layout: Layout, leaf: Leaf) -> Option<NodeId> {
        let parent = self.parent(target)?;
        if self.container(parent)?.layout == layout {
            let index = self.index_in_parent(target)? + 1;
            let id = self.nodes.insert(Node::Leaf(leaf));
            self.attach(parent, id, index, None);
            self.focus(id);
            return Some(id);
        }
        self.split(target, layout, leaf)
    }

    /// Change a container's layout. Passing a leaf retypes its parent, which is
    /// what the keybinding actually wants ("make this pane's container
    /// tabbed").
    pub fn retype(&mut self, id: NodeId, layout: Layout) -> bool {
        let target = if self.is_leaf(id) {
            match self.parent(id) {
                Some(p) => p,
                None => return false,
            }
        } else {
            id
        };
        let Some(c) = self.container_mut(target) else { return false };
        if c.layout == layout {
            return false;
        }
        c.layout = layout;
        let lone = c.children.len() == 1;
        self.mark_dirty(target);
        // A one-tab group turned into a split is a wrapper around one node now,
        // which is exactly what pruning removes.
        if lone && !layout.is_group() && target != self.root {
            self.prune(target);
        }
        true
    }

    /// Close a node and everything under it.
    ///
    /// Returns the leaves that went away so the engine can kill their tmux
    /// windows. Focus lands on the next entry in the old parent's focus order,
    /// which is i3's behavior and the only choice that does not feel random.
    pub fn close(&mut self, id: NodeId) -> Vec<Leaf> {
        if id == self.root {
            // A selected root holds the whole workspace, so closing it closes
            // everything. One child at a time, because each close may prune
            // or absorb what is left.
            let mut removed = Vec::new();
            while let Some(child) = self.children(self.root).first().copied() {
                let before = self.nodes.len();
                removed.extend(self.close(child));
                if self.nodes.len() == before {
                    break;
                }
            }
            return removed;
        }
        let parent = match self.parent(id) {
            Some(p) => p,
            None => return Vec::new(),
        };
        // Where focus should go: the next-most-recently-focused sibling,
        // falling back to the parent itself.
        let next_focus = self
            .container(parent)
            .and_then(|c| c.focus_order.iter().find(|x| **x != id).copied())
            .unwrap_or(parent);

        let doomed = self.subtree(id);
        // A pane exiting somewhere else must not take the selection away.
        let selection_survives = !doomed.contains(&self.focused);
        let mut removed = Vec::new();
        self.detach(id);
        for node in doomed {
            if let Some(Node::Leaf(l)) = self.nodes.remove(node) {
                removed.push(l);
            }
        }
        self.prune(parent);
        if selection_survives && self.nodes.contains_key(self.focused) {
            let keep = self.focused;
            self.focus(keep);
            return removed;
        }
        let focus = if self.nodes.contains_key(next_focus) { next_focus } else { self.root };
        let focus = self.descend_focus(focus).unwrap_or(self.root);
        self.focus(focus);
        removed
    }

    /// Prune degenerate wrappers from `start` upward (i3's `tree_flatten`), so
    /// unlimited nesting cannot silently become unbounded wrapper
    /// accumulation. Two cases: a container with no children at all goes away,
    /// and a non-root split with exactly one child is replaced by that child.
    ///
    /// A tab or stack group with one child stays. It is still a group on
    /// screen, with a tab strip to move panes back into, and dissolving it is
    /// a move of its own (see [`Tree::move_node`]).
    fn prune(&mut self, start: NodeId) {
        let mut cur = Some(start);
        while let Some(id) = cur {
            let Some(c) = self.container(id) else { break };
            let parent = c.parent;
            let n = c.children.len();
            let group = c.layout.is_group();
            if id == self.root {
                // The root absorbs a lone child container rather than keeping a
                // pointless wrapper between itself and the content.
                if n == 1 {
                    let only = c.children[0];
                    if let Some(inner) = self.container(only).cloned() {
                        let layout = inner.layout;
                        for child in &inner.children {
                            if let Some(node) = self.nodes.get_mut(*child) {
                                node.set_parent(Some(id));
                            }
                        }
                        if let Some(root) = self.container_mut(id) {
                            root.layout = layout;
                            root.children = inner.children.clone();
                            root.weights = inner.weights.clone();
                            root.focus_order = inner.focus_order.clone();
                        }
                        self.nodes.remove(only);
                        self.fix_weights(id);
                        self.mark_dirty(id);
                        // The root now is that container, selection included.
                        if self.focused == only {
                            self.focus(id);
                        }
                    }
                }
                break;
            }
            if n == 0 {
                self.detach(id);
                self.nodes.remove(id);
                cur = parent;
                continue;
            }
            if n == 1 && !group {
                let only = c.children[0];
                let Some(grandparent) = parent else { break };
                // Swap the wrapper for its lone child in place, keeping the
                // wrapper's exact slot and share. Detaching the wrapper and
                // re-attaching the child instead renormalizes the grandparent's
                // weights in between, quietly leaving the child smaller than
                // the space the wrapper held.
                if let Some(wrapper) = self.container_mut(id) {
                    wrapper.children.clear();
                    wrapper.weights.clear();
                    wrapper.focus_order.clear();
                }
                if self.replace_child(id, only).is_some() {
                    self.nodes.remove(id);
                    // A selected wrapper passes the selection to what it held,
                    // which occupies the same box on screen.
                    if self.focused == id {
                        self.focus(only);
                    }
                    cur = Some(grandparent);
                    continue;
                }
            }
            cur = parent;
        }
    }

    /// The node focus should move to when travelling `dir` from `from`.
    ///
    /// Walks up until an ancestor runs along that axis and has a sibling on
    /// that side, then descends that sibling's focus order to a leaf: i3's
    /// directional focus, which is why focus feels spatial instead of
    /// list-like.
    pub fn focus_target(&self, from: NodeId, dir: Direction) -> Option<NodeId> {
        let mut cur = from;
        while let Some(parent) = self.parent(cur) {
            let c = self.container(parent)?;
            if c.layout.axis() == dir.axis() {
                let index = c.children.iter().position(|x| *x == cur)?;
                let target =
                    if dir.forward() { index.checked_add(1) } else { index.checked_sub(1) };
                if let Some(t) = target {
                    if let Some(sibling) = c.children.get(t) {
                        return self.descend_focus(*sibling);
                    }
                }
            }
            cur = parent;
        }
        None
    }

    /// Move focus in a direction. `false` when there is nothing that way.
    ///
    /// Travels from the selection itself, so a selected container moves focus
    /// out of its own edge rather than between the panes inside it.
    pub fn focus_dir(&mut self, dir: Direction) -> bool {
        match self.focus_target(self.focused, dir) {
            Some(target) => {
                self.focus(target);
                true
            }
            None => false,
        }
    }

    /// Move the focused node in a direction, i3-style: swap with a sibling
    /// leaf, descend into a sibling container, bubble up to an ancestor that
    /// runs along the axis, or, as a last resort, grow a new root container in
    /// that direction. A node whose parent is a tab or stack group follows the
    /// group's own rules first (see [`Tree::move_from_group`]).
    pub fn move_node(&mut self, id: NodeId, dir: Direction) -> bool {
        if id == self.root || !self.nodes.contains_key(id) {
            return false;
        }
        if let Some(moved) = self.move_from_group(id, dir) {
            return moved;
        }
        let mut cur = id;
        while let Some(parent) = self.parent(cur) {
            let Some(c) = self.container(parent) else { return false };
            let layout = c.layout;
            let children = c.children.clone();
            let index = match children.iter().position(|x| *x == cur) {
                Some(i) => i,
                None => return false,
            };
            if layout.axis() == dir.axis() {
                let target = if dir.forward() { index + 1 } else { index.wrapping_sub(1) };
                if dir.forward() && target < children.len() || !dir.forward() && index > 0 {
                    let neighbor = children[target];
                    if cur == id && self.is_leaf(neighbor) {
                        // Two leaves side by side: swap their slots, keeping
                        // each one's share of the screen where it was.
                        if let Some(c) = self.container_mut(parent) {
                            c.children.swap(index, target);
                            c.weights.swap(index, target);
                        }
                        self.mark_dirty(parent);
                        self.focus(id);
                        return true;
                    }
                    if self.container(neighbor).is_some() {
                        // Move into the neighboring container, entering from
                        // the side we are travelling towards.
                        let insert = if dir.forward() { 0 } else { self.children(neighbor).len() };
                        self.relocate(id, neighbor, insert);
                        return true;
                    }
                    // Bubbled up: land beside the ancestor we came through.
                    let insert = if dir.forward() { target } else { index };
                    self.relocate(id, parent, insert);
                    return true;
                }
                if cur != id {
                    // At the edge of an ancestor that runs the right way:
                    // become its sibling on that side.
                    let insert = if dir.forward() { index + 1 } else { index };
                    self.relocate(id, parent, insert);
                    return true;
                }
            }
            cur = parent;
        }
        self.grow_root(id, dir)
    }

    /// The moves of a node whose own parent is a tab or stack group, or `None`
    /// when the general rules apply.
    ///
    /// A group's only child leaves it in any direction, and the group
    /// dissolves into its slot. The first or last child moving along the
    /// group's axis steps out to sit beside the group, on the side it moved
    /// towards; the general rules would find no ancestor to move along from a
    /// tabbed root and do nothing. Moving back in is the general rule for
    /// entering a neighboring container, which lands on the nearest tab, so
    /// the two moves undo each other.
    fn move_from_group(&mut self, id: NodeId, dir: Direction) -> Option<bool> {
        let group = self.parent(id)?;
        let c = self.container(group)?;
        if !c.layout.is_group() {
            return None;
        }
        if c.children.len() == 1 {
            self.ungroup(group, id, dir);
            return Some(true);
        }
        if c.layout.axis() != dir.axis() {
            return None;
        }
        let index = c.children.iter().position(|x| *x == id)?;
        let at_edge = if dir.forward() { index + 1 == c.children.len() } else { index == 0 };
        if !at_edge {
            return None;
        }
        match self.parent(group) {
            Some(outer) if self.container(outer).map(|o| o.layout.axis()) == Some(dir.axis()) => {
                let slot = self.index_in_parent(group)? + usize::from(dir.forward());
                self.relocate(id, outer, slot);
            }
            Some(_) => self.wrap_beside(group, id, dir),
            None => self.wrap_root(id, dir),
        }
        Some(true)
    }

    /// Take `id` out of `group` and wrap the group where it stands in a new
    /// split along `dir`, holding `id` on that side. The wrapper takes the
    /// group's slot and share, so nothing else on screen moves.
    fn wrap_beside(&mut self, group: NodeId, id: NodeId, dir: Direction) {
        self.detach(id);
        let wrapper = self.new_container(dir.split_layout());
        if self.replace_child(group, wrapper).is_none() {
            self.nodes.remove(wrapper);
            return;
        }
        let (first, second) = if dir.forward() { (group, id) } else { (id, group) };
        self.attach(wrapper, first, 0, None);
        self.attach(wrapper, second, 1, None);
        self.focus(id);
    }

    /// Dissolve a group holding only `id`, which takes the group's exact slot
    /// and share.
    fn ungroup(&mut self, group: NodeId, id: NodeId, dir: Direction) {
        if self.parent(group).is_some() {
            if let Some(g) = self.container_mut(group) {
                g.children.clear();
                g.weights.clear();
                g.focus_order.clear();
            }
            if self.replace_child(group, id).is_some() {
                self.nodes.remove(group);
            }
        } else {
            // The root has no slot to give away, so it stops being a group,
            // oriented the way the move pointed. A lone container under it is
            // absorbed as always.
            if let Some(root) = self.container_mut(group) {
                root.layout = dir.split_layout();
            }
            self.mark_dirty(group);
            self.prune(group);
        }
        let focus = if self.nodes.contains_key(id) { id } else { self.root };
        self.focus(focus);
    }

    fn new_container(&mut self, layout: Layout) -> NodeId {
        self.nodes.insert(Node::Container(Container::new(layout)))
    }

    /// Detach `id`, put it into `new_parent` at `index`, prune whatever it left
    /// behind, and follow it with the focus.
    ///
    /// Every move goes through here so the old parent is always pruned: a
    /// container left holding one child is the wrapper accumulation this tree
    /// is specifically meant not to grow.
    fn relocate(&mut self, id: NodeId, new_parent: NodeId, index: usize) {
        let old_parent = self.parent(id);
        self.detach(id);
        self.attach(new_parent, id, index, None);
        if let Some(p) = old_parent {
            if p != new_parent && self.nodes.contains_key(p) {
                self.prune(p);
            }
        }
        // The moved node stays selected, so a moved container can keep moving.
        self.focus(id);
    }

    /// Nothing above ran along the requested axis, so the workspace itself
    /// grows one level (see [`Tree::wrap_root`]).
    fn grow_root(&mut self, id: NodeId, dir: Direction) -> bool {
        let root = self.root;
        let Some(root_layout) = self.container(root).map(|c| c.layout) else { return false };
        if self.children(root).len() <= 1 && self.parent(id) == Some(root) {
            // A single child: just reorient the workspace, which is what i3
            // does rather than creating a container that holds one thing.
            if let Some(c) = self.container_mut(root) {
                c.layout = dir.split_layout();
            }
            self.mark_dirty(root);
            return true;
        }
        if self.parent(id) == Some(root) && root_layout.axis() == dir.axis() {
            return false;
        }
        self.wrap_root(id, dir);
        true
    }

    /// The root becomes a split along `dir` holding the old content and `id`,
    /// with `id` on that side and an even share each.
    ///
    /// The old content keeps the root's layout in a new inner container,
    /// unless it is a single node under a plain split: a split around one
    /// node is exactly the wrapper pruning exists to remove.
    fn wrap_root(&mut self, id: NodeId, dir: Direction) {
        let root = self.root;
        let Some(c) = self.container(root) else { return };
        let old_parent = self.parent(id);
        let root_layout = c.layout;
        self.detach(id);
        let Some(c) = self.container(root) else { return };
        let (children, weights, focus_order) =
            (c.children.clone(), c.weights.clone(), c.focus_order.clone());
        let rest = match children.as_slice() {
            [] => None,
            [only] if !root_layout.is_group() => Some(*only),
            _ => {
                let inner = self.new_container(root_layout);
                if let Some(c) = self.container_mut(inner) {
                    c.children = children.clone();
                    c.weights = weights;
                    c.focus_order = focus_order;
                }
                for child in &children {
                    if let Some(node) = self.nodes.get_mut(*child) {
                        node.set_parent(Some(inner));
                    }
                }
                Some(inner)
            }
        };
        if let Some(c) = self.container_mut(root) {
            c.layout = dir.split_layout();
            c.children.clear();
            c.weights.clear();
            c.focus_order.clear();
        }
        match rest {
            Some(rest) => {
                let (first, second) = if dir.forward() { (rest, id) } else { (id, rest) };
                self.attach(root, first, 0, None);
                self.attach(root, second, 1, None);
            }
            None => self.attach(root, id, 0, None),
        }
        if let Some(p) = old_parent {
            if p != root && self.nodes.contains_key(p) {
                self.prune(p);
            }
        }
        self.focus(id);
    }

    /// Move a border of `id` by `step` of its split, in `dir`: the key names
    /// which way the border goes, not whether the pane grows.
    ///
    /// This is tmux's own `resize-pane` rule. The nearest split along `dir`'s
    /// axis is used (tab and stack groups have no borders, so they are passed
    /// over), and within it the border after `id` moves, or the one before it
    /// when `id` is last. So in a top/bottom pair, down grows the top pane and
    /// shrinks the bottom one whichever of them has focus: the shared border
    /// goes down either way, which is what makes the keys spatial. Every key
    /// works on every pane; a middle pane's keys both move its trailing border.
    pub fn resize(&mut self, id: NodeId, dir: Direction, step: f32) -> bool {
        let axis = dir.axis();
        let mut cur = id;
        while let Some(parent) = self.parent(cur) {
            let Some(c) = self.container(parent) else { return false };
            if c.layout.axis() == axis && !c.layout.is_group() && c.children.len() > 1 {
                let Some(index) = c.children.iter().position(|x| *x == cur) else {
                    return false;
                };
                // The border between `before` and the child after it.
                let before = if index + 1 < c.children.len() { index } else { index - 1 };
                let (first, second) = (c.weights[before], c.weights[before + 1]);
                let wanted = if dir.forward() { step } else { -step };
                // Bounds kept in order even when floating-point error leaves a
                // weight a hair under the minimum: `clamp` panics otherwise.
                let lowest = (MIN_WEIGHT - first).min(0.0);
                let highest = (second - MIN_WEIGHT).max(0.0);
                let delta = wanted.clamp(lowest, highest);
                if delta == 0.0 {
                    // The border is already as far that way as it can go.
                    return false;
                }
                if let Some(c) = self.container_mut(parent) {
                    c.weights[before] = first + delta;
                    c.weights[before + 1] = second - delta;
                }
                self.fix_weights(parent);
                self.mark_dirty(parent);
                return true;
            }
            cur = parent;
        }
        false
    }

    /// Set the boundary between `index` and `index + 1` of a container to
    /// `first_share` of their combined weight. This is the border-drag entry
    /// point: absolute rather than relative, so a drag follows the pointer
    /// exactly instead of accumulating rounding error.
    pub fn set_split(&mut self, container: NodeId, index: usize, first_share: f32) -> bool {
        let Some(c) = self.container(container) else { return false };
        if index + 1 >= c.children.len() {
            return false;
        }
        let pair = c.weights[index] + c.weights[index + 1];
        let share = first_share.clamp(MIN_WEIGHT, 1.0 - MIN_WEIGHT);
        if let Some(c) = self.container_mut(container) {
            c.weights[index] = pair * share;
            c.weights[index + 1] = pair * (1.0 - share);
        }
        self.fix_weights(container);
        self.mark_dirty(container);
        true
    }

    /// Replace a leaf with the split structure a tmux layout describes.
    ///
    /// This is the tree half of unpacking a tmux window that holds several
    /// panes: once each pane has a window of its own, the leaf that stood for
    /// the whole window becomes containers over one leaf per pane, nested and
    /// proportioned the way tmux had them. The structure takes the leaf's slot
    /// and its share of the parent, so nothing else on screen moves.
    ///
    /// `leaf_for` builds the leaf for each pane id. Returns the new leaves in
    /// layout order, or `None` if `target` is not a leaf or `cell` is a single
    /// pane with nothing to unpack.
    pub fn graft(
        &mut self,
        target: NodeId,
        cell: &Cell,
        leaf_for: &mut dyn FnMut(&str) -> Leaf,
    ) -> Option<Vec<NodeId>> {
        if !self.is_leaf(target) || !cell.is_split() {
            return None;
        }
        let parent = self.parent(target)?;
        let mut leaves = Vec::new();
        let built = self.build_cell(cell, leaf_for, &mut leaves);
        self.replace_child(target, built)?;
        self.nodes.remove(target);
        // A leaf that was the workspace's only pane leaves the root holding one
        // container, which the root absorbs rather than keeping a wrapper.
        self.prune(parent);
        if let Some(first) = leaves.first().copied() {
            self.focus(first);
        }
        Some(leaves)
    }

    fn build_cell(
        &mut self,
        cell: &Cell,
        leaf_for: &mut dyn FnMut(&str) -> Leaf,
        leaves: &mut Vec<NodeId>,
    ) -> NodeId {
        match cell {
            Cell::Pane { pane, .. } => {
                let id = self.nodes.insert(Node::Leaf(leaf_for(pane)));
                leaves.push(id);
                id
            }
            Cell::Split { horizontal, children, .. } => {
                let layout = if *horizontal { Layout::SplitH } else { Layout::SplitV };
                let id = self.nodes.insert(Node::Container(Container::new(layout)));
                for (index, child) in children.iter().enumerate() {
                    let built = self.build_cell(child, leaf_for, leaves);
                    self.attach(id, built, index, None);
                }
                self.set_weights(id, &tmux_layout::weights(*horizontal, children));
                id
            }
        }
    }

    /// Move an existing node (not a new leaf) to sit beside `target`, splitting
    /// `target` along `layout`. This is the drop half of drag-and-drop
    /// re-parenting.
    pub fn reparent_beside(
        &mut self,
        id: NodeId,
        target: NodeId,
        layout: Layout,
        after: bool,
    ) -> bool {
        if id == target || id == self.root || !self.nodes.contains_key(target) {
            return false;
        }
        if self.subtree(id).contains(&target) {
            // Dropping a container into its own descendant would detach the
            // tree from its root.
            return false;
        }
        let old_parent = self.parent(id);
        let Some(parent) = self.parent(target) else { return false };
        let parent_layout = self.container(parent).map(|c| c.layout);
        self.detach(id);

        if parent_layout == Some(layout) {
            let index = match self.index_in_parent(target) {
                Some(i) => i,
                None => return false,
            };
            // Same rule as a split: the dropped pane takes an equal share.
            let insert = if after { index + 1 } else { index };
            self.attach(parent, id, insert, None);
        } else {
            let wrapper = self.nodes.insert(Node::Container(Container::new(layout)));
            if self.replace_child(target, wrapper).is_none() {
                return false;
            }
            let (first, second) = if after { (target, id) } else { (id, target) };
            self.attach(wrapper, first, 0, None);
            self.attach(wrapper, second, 1, None);
        }
        if let Some(p) = old_parent {
            if self.nodes.contains_key(p) {
                self.prune(p);
            }
        }
        let focus = self.descend_focus(id).unwrap_or(id);
        self.focus(focus);
        true
    }

    /// Move an existing node into `target`'s tab/stack group.
    pub fn reparent_into_group(&mut self, id: NodeId, target: NodeId, layout: Layout) -> bool {
        if id == target || id == self.root || !self.nodes.contains_key(target) {
            return false;
        }
        if self.subtree(id).contains(&target) {
            return false;
        }
        let old_parent = self.parent(id);
        // Dropping onto a leaf whose parent is already this kind of group joins
        // the group; otherwise the target gets wrapped in a new one.
        let group = match self.parent(target) {
            Some(p) if self.container(p).map(|c| c.layout) == Some(layout) => p,
            _ => {
                let wrapper = self.nodes.insert(Node::Container(Container::new(layout)));
                if self.replace_child(target, wrapper).is_none() {
                    return false;
                }
                self.attach(wrapper, target, 0, None);
                wrapper
            }
        };
        self.detach(id);
        let index = self.children(group).len();
        self.attach(group, id, index, None);
        if let Some(p) = old_parent {
            if self.nodes.contains_key(p) && p != group {
                self.prune(p);
            }
        }
        let focus = self.descend_focus(id).unwrap_or(id);
        self.focus(focus);
        true
    }

    // ---- layout -----------------------------------------------------------

    /// Recompute every node's rect from the weights, top down.
    ///
    /// Cheap arithmetic over a small tree, run on every pass rather than
    /// maintained incrementally: i3's own position is that correct and simple
    /// beats clever here, and the cost that actually matters is the
    /// `resize-window` call this lets the engine skip.
    pub fn layout_into(&self, area: Rect, out: &mut SecondaryMap<NodeId, Rect>) {
        out.clear();
        self.place(self.root, area, out);
    }

    /// Allocating form of [`Tree::layout_into`]. The render loop uses the
    /// reusing one; this is for tests and one-off computations.
    #[cfg(test)]
    pub fn layout(&self, area: Rect) -> SecondaryMap<NodeId, Rect> {
        let mut out = SecondaryMap::new();
        self.layout_into(area, &mut out);
        out
    }

    fn place(&self, id: NodeId, rect: Rect, out: &mut SecondaryMap<NodeId, Rect>) {
        out.insert(id, rect);
        let Some(c) = self.container(id) else { return };
        if c.children.is_empty() {
            return;
        }
        match c.layout {
            Layout::SplitH | Layout::SplitV => {
                let vertical = c.layout == Layout::SplitV;
                let total = if vertical { rect.height } else { rect.width };
                let sizes = split_sizes(&c.weights, total);
                let mut offset = 0u16;
                for (child, size) in c.children.iter().zip(sizes) {
                    let child_rect = if vertical {
                        Rect::new(rect.x, rect.y.saturating_add(offset), rect.width, size)
                    } else {
                        Rect::new(rect.x.saturating_add(offset), rect.y, size, rect.height)
                    };
                    self.place(*child, child_rect, out);
                    offset = offset.saturating_add(size);
                }
            }
            Layout::Tabbed => {
                // The strip, plus any nested group's rows folded under it, and
                // then everything under them.
                let body = self.group_body(id, rect);
                let visible = self.visible_child(id);
                for child in &c.children {
                    let r = if Some(*child) == visible {
                        body
                    } else {
                        Rect::new(body.x, body.y, 0, 0)
                    };
                    self.place(*child, r, out);
                }
            }
            Layout::Stacked => {
                // One title row per child, plus the rows of a group nested
                // under the visible one, then that child below them all.
                let body = self.group_body(id, rect);
                let visible = self.visible_child(id);
                for child in &c.children {
                    let r = if Some(*child) == visible {
                        body
                    } else {
                        Rect::new(body.x, body.y, 0, 0)
                    };
                    self.place(*child, r, out);
                }
            }
        }
    }

    /// Commit a computed layout into the cached rects, and report which leaves
    /// actually changed size. That returned list is the engine's whole tmux
    /// workload: a leaf whose rect is unchanged must never be resized again.
    pub fn commit_layout(&mut self, rects: &SecondaryMap<NodeId, Rect>) -> Vec<NodeId> {
        let mut changed = Vec::new();
        for (id, rect) in rects.iter() {
            match self.nodes.get_mut(id) {
                Some(Node::Container(c)) => c.rect = *rect,
                Some(Node::Leaf(l)) if l.rect != *rect => {
                    l.rect = *rect;
                    changed.push(id);
                }
                // A leaf already at this rect is the case that matters: it is
                // the guard that keeps tmux calls proportional to real change.
                Some(Node::Leaf(_)) | None => {}
            }
        }
        changed
    }
}

/// The area inside a leaf's chrome.
///
/// Every leaf is drawn in a one-cell border box, so the tmux window behind it
/// is two cells narrower and shorter than the rect the layout handed out. The
/// engine sizes tmux windows through this function and the renderer draws
/// content through it too: if the two disagreed, every pane's content would be
/// offset from its own frame.
pub fn content_rect(rect: Rect) -> Rect {
    if rect.width < MIN_LEAF || rect.height < MIN_LEAF {
        return Rect::new(rect.x, rect.y, 0, 0);
    }
    Rect::new(rect.x + 1, rect.y + 1, rect.width - 2, rect.height - 2)
}

/// Divide `total` cells among `weights`, exactly.
///
/// Rounding the running total rather than each share is what keeps the pieces
/// summing to `total` with no drift, and every child is guaranteed at least one
/// cell as long as there are enough cells to go around.
pub fn split_sizes(weights: &[f32], total: u16) -> Vec<u16> {
    let n = weights.len();
    if n == 0 {
        return Vec::new();
    }
    let sum: f32 = weights.iter().sum();
    let sum = if sum > 0.0 && sum.is_finite() { sum } else { n as f32 };
    let mut sizes = Vec::with_capacity(n);
    let mut acc = 0.0f32;
    let mut placed = 0u16;
    for (i, w) in weights.iter().enumerate() {
        let w = if w.is_finite() && *w > 0.0 { *w } else { 0.0 };
        acc += w / sum;
        let edge = if i + 1 == n { total } else { (acc * total as f32).round() as u16 };
        let edge = edge.min(total);
        let size = edge.saturating_sub(placed);
        sizes.push(size);
        placed = edge;
    }
    // Nobody gets zero while there is a cell to spare: take from the largest.
    if total as usize >= n {
        while let Some(zero) = sizes.iter().position(|s| *s == 0) {
            let (big, _) = sizes
                .iter()
                .enumerate()
                .max_by_key(|(_, s)| **s)
                .map(|(i, s)| (i, *s))
                .unwrap_or((0, 0));
            if sizes[big] < 2 {
                break;
            }
            sizes[big] -= 1;
            sizes[zero] += 1;
        }
    }
    sizes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(name: &str) -> Leaf {
        Leaf::new(format!("@{name}"), format!("%{name}")).with_title(name)
    }

    fn tree2() -> (Tree, NodeId, NodeId) {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        (t, a, b)
    }

    fn windows_in_order(t: &Tree) -> Vec<String> {
        t.leaves().iter().filter_map(|id| t.leaf(*id)).map(|l| l.window.clone()).collect()
    }

    #[test]
    fn a_fresh_tree_holds_one_focused_leaf() {
        let (t, a) = Tree::with_leaf(leaf("a"));
        assert_eq!(t.leaves(), vec![a]);
        assert_eq!(t.focused_leaf(), Some(a));
        assert_eq!(t.parent(a), Some(t.root));
    }

    #[test]
    fn splitting_along_the_parent_layout_inserts_a_sibling() {
        let (t, a, b) = tree2();
        assert_eq!(t.children(t.root), &[a, b]);
        assert_eq!(t.focused_leaf(), Some(b));
        // Weights stay normalized and the two panes share evenly.
        let w = &t.container(t.root).unwrap().weights;
        assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        assert!((w[0] - 0.5).abs() < 1e-5, "weights were {w:?}");
    }

    #[test]
    fn splitting_across_the_parent_layout_wraps_in_a_new_container() {
        let (mut t, _a, b) = tree2();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        // b and c now live in a vertical container that took b's slot.
        let wrapper = t.parent(c).unwrap();
        assert_ne!(wrapper, t.root);
        assert_eq!(t.container(wrapper).unwrap().layout, Layout::SplitV);
        assert_eq!(t.children(wrapper), &[b, c]);
        assert_eq!(t.container(t.root).unwrap().children.len(), 2);
        // The wrapper inherited b's half, so a is untouched.
        let w = &t.container(t.root).unwrap().weights;
        assert!((w[0] - 0.5).abs() < 1e-5, "weights were {w:?}");
    }

    #[test]
    fn every_equal_share_really_is_equal() {
        // Weights are renormalized after each attach, so "equal" has to mean
        // the average of the existing weights. Getting this wrong produced a
        // 2:1 wrap that looked deliberate.
        let (mut t, _a, b) = tree2();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        let wrapper = t.parent(c).unwrap();
        let w = t.container(wrapper).unwrap().weights.clone();
        assert!((w[0] - 0.5).abs() < 1e-5 && (w[1] - 0.5).abs() < 1e-5, "wrap gave {w:?}");
        let rects = t.layout(Rect::new(0, 0, 100, 40));
        assert_eq!(rects[b].height, 20);
        assert_eq!(rects[c].height, 20);

        // A third sibling makes even thirds, not a shrinking tail.
        let d = t.push_leaf(t.root, leaf("d"));
        let w = t.container(t.root).unwrap().weights.clone();
        assert!(w.iter().all(|x| (x - 1.0 / 3.0).abs() < 1e-5), "thirds gave {w:?}");
        let _ = d;

        // And growing the workspace splits it down the middle.
        let (mut t, a, _b) = tree2();
        assert!(t.move_node(a, Direction::Up));
        let w = t.container(t.root).unwrap().weights.clone();
        assert!((w[0] - 0.5).abs() < 1e-5, "grow_root gave {w:?}");
    }

    #[test]
    fn repeated_splits_in_one_direction_come_out_even() {
        // Splitting the newest pane again and again, the way `%` repeats, used
        // to halve it each time (1/2, 1/4, 1/8...). Every pane now gets the same
        // share.
        let (mut t, a) = Tree::with_leaf(leaf("0"));
        let mut cur = a;
        for n in 1..6 {
            cur = t.split(cur, Layout::SplitH, leaf(&n.to_string())).unwrap();
            let w = root_weights(&t);
            let even = 1.0 / (n + 1) as f32;
            assert!(w.iter().all(|x| (x - even).abs() < 1e-4), "after {} panes: {w:?}", n + 1);
        }
        // Splitting an older pane is no different.
        let first = t.children(t.root)[0];
        t.split(first, Layout::SplitH, leaf("x")).unwrap();
        assert!(root_weights(&t).iter().all(|x| (x - 1.0 / 7.0).abs() < 1e-4));
        // And the cells follow: seven panes over 140 columns are 20 each.
        let rects = t.layout(Rect::new(0, 0, 140, 20));
        assert!(t.leaves().iter().all(|id| rects[*id].width == 20));
    }

    #[test]
    fn resized_panes_keep_their_ratios_when_another_is_added() {
        // Three panes, the first resized to twice the others: 2:1:1. A new
        // pane gets the average share, and the three keep 2:1:1 among
        // themselves rather than snapping back to even.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        t.set_weights(t.root, &[0.5, 0.25, 0.25]);
        let d = t.split(c, Layout::SplitH, leaf("d")).unwrap();
        let w = root_weights(&t);
        assert_eq!(t.children(t.root), &[a, b, c, d]);
        assert!((w[0] / w[1] - 2.0).abs() < 1e-3, "2:1 kept: {w:?}");
        assert!((w[1] / w[2] - 1.0).abs() < 1e-3, "1:1 kept: {w:?}");
        let mean_before = (0.5 + 0.25 + 0.25) / 3.0;
        assert!((w[3] / w[0] - mean_before / 0.5).abs() < 1e-3, "newcomer gets the mean: {w:?}");
        assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn closing_a_pane_keeps_the_others_ratios() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        let _d = t.split(c, Layout::SplitH, leaf("d")).unwrap();
        t.set_weights(t.root, &[0.4, 0.2, 0.2, 0.2]);
        t.close(c);
        let w = root_weights(&t);
        assert!((w[0] / w[1] - 2.0).abs() < 1e-3, "{w:?}");
        assert!((w[1] / w[2] - 1.0).abs() < 1e-3, "{w:?}");
    }

    #[test]
    fn a_pane_dropped_beside_others_takes_an_equal_share_too() {
        // a | b | c, then d (from elsewhere) dropped to the right of b.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let _c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        let d = t.split(a, Layout::SplitV, leaf("d")).unwrap();
        assert!(t.reparent_beside(d, b, Layout::SplitH, true));
        let w = root_weights(&t);
        assert_eq!(w.len(), 4);
        assert!(w.iter().all(|x| (x - 0.25).abs() < 1e-4), "{w:?}");
    }

    #[test]
    fn a_pane_left_alone_in_a_wrapper_keeps_the_wrappers_whole_share() {
        // a | (b over c), each side half. Closing c prunes the wrapper, and b
        // must take over its half exactly, not whatever renormalizing a
        // detach-then-attach leaves over (it used to come out at a third).
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        assert!(root_weights(&t).iter().all(|w| (w - 0.5).abs() < 1e-5));
        t.close(c);
        assert_eq!(t.children(t.root), &[a, b]);
        let w = root_weights(&t);
        assert!(w.iter().all(|x| (x - 0.5).abs() < 1e-5), "b should keep the whole half: {w:?}");

        // With three across and an uneven split, the survivor keeps its
        // share to the digit and its neighbors are untouched.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        t.set_weights(t.root, &[0.2, 0.5, 0.3]);
        let d = t.split(b, Layout::SplitV, leaf("d")).unwrap();
        t.close(d);
        assert_eq!(t.children(t.root), &[a, b, c]);
        let w = root_weights(&t);
        for (got, want) in w.iter().zip([0.2, 0.5, 0.3]) {
            assert!((got - want).abs() < 1e-5, "{w:?}");
        }
    }

    #[test]
    fn nesting_has_no_depth_limit() {
        let (mut t, mut cur) = Tree::with_leaf(leaf("0"));
        for i in 1..12 {
            let layout = if i % 2 == 0 { Layout::SplitH } else { Layout::SplitV };
            cur = t.split(cur, layout, leaf(&i.to_string())).unwrap();
        }
        assert_eq!(t.leaves().len(), 12);
        // Every leaf is still reachable from the root and gets real screen.
        let rects = t.layout(Rect::new(0, 0, 200, 60));
        for id in t.leaves() {
            assert!(rects.get(id).is_some(), "leaf {id:?} got no rect");
        }
    }

    #[test]
    fn focus_order_is_separate_from_display_order() {
        let (mut t, a, b) = tree2();
        t.focus(a);
        assert_eq!(t.children(t.root), &[a, b], "display order must not move");
        assert_eq!(t.container(t.root).unwrap().focus_order, vec![a, b]);
        t.focus(b);
        assert_eq!(t.container(t.root).unwrap().focus_order, vec![b, a]);
        assert_eq!(t.children(t.root), &[a, b]);
    }

    #[test]
    fn directional_focus_walks_up_to_a_matching_axis() {
        // Layout: a | (b over c)
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        t.focus(c);
        // Left from c has no horizontal sibling in c's own parent, so it
        // bubbles to the root and lands on a.
        assert_eq!(t.focus_target(c, Direction::Left), Some(a));
        assert_eq!(t.focus_target(c, Direction::Up), Some(b));
        assert_eq!(t.focus_target(c, Direction::Down), None);
        // From a, right descends into the vertical container's focused child.
        assert_eq!(t.focus_target(a, Direction::Right), Some(c));
        t.focus(b);
        assert_eq!(t.focus_target(a, Direction::Right), Some(b));
    }

    #[test]
    fn focus_dir_reports_when_there_is_nowhere_to_go() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        assert!(!t.focus_dir(Direction::Right));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        assert!(t.focus_dir(Direction::Left));
        assert_eq!(t.focused_leaf(), Some(a));
        assert!(t.focus_dir(Direction::Right));
        assert_eq!(t.focused_leaf(), Some(b));
    }

    #[test]
    fn tabs_move_horizontally_and_stacks_vertically() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        t.retype(a, Layout::Tabbed);
        assert_eq!(t.container(t.root).unwrap().layout, Layout::Tabbed);
        assert_eq!(t.focus_target(a, Direction::Right), Some(b));
        assert_eq!(t.focus_target(a, Direction::Down), None);
        t.retype(a, Layout::Stacked);
        assert_eq!(t.focus_target(a, Direction::Down), Some(b));
        assert_eq!(t.focus_target(a, Direction::Right), None);
    }

    #[test]
    fn closing_a_leaf_returns_its_window_and_refocuses() {
        let (mut t, a, b) = tree2();
        t.focus(b);
        let removed = t.close(b);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].window, "@b");
        assert_eq!(t.leaves(), vec![a]);
        assert_eq!(t.focused_leaf(), Some(a));
    }

    #[test]
    fn closing_a_container_reports_every_window_under_it() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        let wrapper = t.parent(c).unwrap();
        let removed = t.close(wrapper);
        let mut windows: Vec<_> = removed.iter().map(|l| l.window.clone()).collect();
        windows.sort();
        assert_eq!(windows, vec!["@b", "@c"]);
        assert_eq!(t.leaves(), vec![a]);
        assert_eq!(t.focused_leaf(), Some(a));
    }

    #[test]
    fn detaching_prunes_the_wrapper_it_leaves_behind() {
        // a | (b over c): closing c must not leave a one-child vertical
        // container wrapping b, or repeated splits would stack wrappers up.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        let before = t.len();
        t.close(c);
        assert_eq!(t.children(t.root), &[a, b]);
        assert_eq!(t.parent(b), Some(t.root));
        assert_eq!(t.len(), before - 2, "the wrapper container must be gone too");
        let w = &t.container(t.root).unwrap().weights;
        assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn splitting_a_lone_child_reorients_its_parent() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitV, leaf("b")).unwrap();
        // The root held only `a`, so it changed orientation rather than
        // growing a wrapper container around a single child.
        assert_eq!(t.container(t.root).unwrap().layout, Layout::SplitV);
        assert_eq!(t.children(t.root), &[a, b]);
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn closing_the_last_leaf_empties_the_tree_without_losing_the_root() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        t.close(a);
        assert!(t.is_empty());
        assert!(t.nodes.contains_key(t.root));
        assert_eq!(t.focused, t.root);
    }

    #[test]
    fn moving_swaps_two_side_by_side_leaves() {
        let (mut t, a, _b) = tree2();
        assert!(t.move_node(a, Direction::Right));
        assert_eq!(windows_in_order(&t), vec!["@b", "@a"]);
        assert_eq!(t.focused_leaf(), Some(a));
        assert!(!t.move_node(a, Direction::Right), "already at the edge");
    }

    #[test]
    fn moving_into_a_neighboring_container_enters_from_the_near_side() {
        // a | (b over c); moving a right should put it inside the vertical
        // container, at the top.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        assert!(t.move_node(a, Direction::Right));
        // Root was left holding only the vertical container, so it absorbed it:
        // the result is one vertical workspace with a on top, not a workspace
        // wrapping a container wrapping everything.
        assert_eq!(t.container(t.root).unwrap().layout, Layout::SplitV);
        assert_eq!(t.children(t.root), &[a, b, c]);
        assert_eq!(t.focused_leaf(), Some(a));
    }

    #[test]
    fn moving_out_of_a_container_bubbles_to_the_ancestor() {
        // a | (b over c): moving c left should make it a's sibling at the root.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        assert!(t.move_node(c, Direction::Left));
        assert_eq!(t.parent(c), Some(t.root));
        assert_eq!(t.children(t.root), &[a, c, b]);
        // b's wrapper was pruned on the way out.
        assert_eq!(t.parent(b), Some(t.root));
    }

    #[test]
    fn moving_against_every_axis_grows_the_workspace() {
        let (mut t, a, _b) = tree2();
        // Root is horizontal; moving a up has no vertical ancestor at all.
        assert!(t.move_node(a, Direction::Up));
        assert_eq!(t.container(t.root).unwrap().layout, Layout::SplitV);
        assert_eq!(t.children(t.root).len(), 2);
        assert_eq!(t.children(t.root)[0], a, "moved up means placed first");
        assert_eq!(t.leaves().len(), 2);
        assert_eq!(t.focused_leaf(), Some(a));
    }

    #[test]
    fn a_single_leaf_reorients_the_workspace_instead_of_wrapping_it() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        assert!(t.move_node(a, Direction::Down));
        assert_eq!(t.container(t.root).unwrap().layout, Layout::SplitV);
        assert_eq!(t.len(), 2);
    }

    /// Weights of the root's children.
    fn root_weights(t: &Tree) -> Vec<f32> {
        t.container(t.root).unwrap().weights.clone()
    }

    #[test]
    fn a_top_bottom_pair_moves_its_shared_border_the_way_the_key_points() {
        // The requested behavior: down grows the top pane and shrinks the
        // bottom one, from either pane, because the border goes down.
        let (mut t, top) = Tree::with_leaf(leaf("top"));
        let bottom = t.split(top, Layout::SplitV, leaf("bottom")).unwrap();
        for (focus, dir, top_grows) in [
            (top, Direction::Down, true),
            (top, Direction::Up, false),
            (bottom, Direction::Down, true),
            (bottom, Direction::Up, false),
        ] {
            t.set_split(t.root, 0, 0.5);
            assert!(t.resize(focus, dir, 0.1), "{dir:?} from {focus:?} did nothing");
            let w = root_weights(&t);
            assert_eq!(w[0] > 0.55, top_grows, "{dir:?} from {focus:?} gave {w:?}");
            assert_eq!(w[1] < 0.45, top_grows, "{dir:?} from {focus:?} gave {w:?}");
        }
    }

    #[test]
    fn a_left_right_pair_does_the_same_with_left_and_right() {
        let (mut t, left, right) = tree2();
        for (focus, dir, left_grows) in [
            (left, Direction::Right, true),
            (left, Direction::Left, false),
            (right, Direction::Right, true),
            (right, Direction::Left, false),
        ] {
            t.set_split(t.root, 0, 0.5);
            assert!(t.resize(focus, dir, 0.1), "{dir:?} from {focus:?} did nothing");
            assert_eq!(root_weights(&t)[0] > 0.55, left_grows, "{dir:?} from {focus:?}");
        }
    }

    #[test]
    fn a_middle_pane_moves_its_trailing_border() {
        // a | b | c: both of b's keys move the b|c border, as tmux does, and a
        // is never touched.
        let (mut t, _a, b) = tree2();
        let _c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        let before = root_weights(&t);
        assert!(t.resize(b, Direction::Right, 0.05));
        let grown = root_weights(&t);
        assert!((grown[0] - before[0]).abs() < 1e-5, "a must not move");
        assert!(grown[1] > before[1] && grown[2] < before[2], "{before:?} -> {grown:?}");
        assert!(t.resize(b, Direction::Left, 0.1));
        let shrunk = root_weights(&t);
        assert!((shrunk[0] - before[0]).abs() < 1e-5, "a must not move");
        assert!(shrunk[1] < before[1] && shrunk[2] > before[2], "{before:?} -> {shrunk:?}");
    }

    #[test]
    fn a_vertical_key_inside_a_row_moves_the_border_above_the_row() {
        // (a over (b | c)), focus c: the row has no vertical border of its
        // own, so the border between a and the row moves. The row is last, so
        // up raises that border and the row grows; down lowers it.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitV, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        assert_ne!(t.parent(c), Some(t.root));
        assert!(t.resize(c, Direction::Up, 0.1));
        let w = root_weights(&t);
        assert!(w[1] > w[0], "up should raise the border and grow the row: {w:?}");
        assert!(t.resize(c, Direction::Down, 0.2));
        let w = root_weights(&t);
        assert!(w[1] < w[0], "down should lower it: {w:?}");
    }

    #[test]
    fn a_group_has_no_borders_so_the_split_around_it_moves() {
        // (a | tabbed[b, c]): resizing from inside the tabs moves the border
        // between a and the tab group.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        t.retype(c, Layout::Tabbed);
        let group = t.parent(c).unwrap();
        assert!(t.resize(c, Direction::Left, 0.1));
        let w = root_weights(&t);
        assert!(w[1] > w[0], "moving the border left grows the group: {w:?}");
        assert_eq!(t.container(group).unwrap().layout, Layout::Tabbed);
    }

    #[test]
    fn a_border_stops_at_the_minimum_and_says_so() {
        let (mut t, a, b) = tree2();
        while t.resize(b, Direction::Left, 0.2) {}
        let w = root_weights(&t);
        assert!(w[0] >= MIN_WEIGHT * 0.9 && w[0] < 0.05, "{w:?}");
        assert!(!t.resize(a, Direction::Left, 0.2), "no further left to go");
        assert!(t.resize(a, Direction::Right, 0.2), "but it can come back");
        assert!(w.iter().all(|x| *x >= MIN_WEIGHT * 0.9), "{w:?}");
        // With no split along the axis at all, there is no border to move.
        assert!(!t.resize(a, Direction::Up, 0.1));
    }

    #[test]
    fn set_split_places_a_border_absolutely() {
        let (mut t, _a, _b) = tree2();
        assert!(t.set_split(t.root, 0, 0.25));
        let w = &t.container(t.root).unwrap().weights;
        assert!((w[0] - 0.25).abs() < 1e-5, "weights were {w:?}");
        // Out-of-range clamps instead of inverting the panes.
        assert!(t.set_split(t.root, 0, -5.0));
        let w = &t.container(t.root).unwrap().weights;
        assert!(w[0] > 0.0 && w[0] < 0.1, "weights were {w:?}");
        assert!(!t.set_split(t.root, 9, 0.5));
    }

    #[test]
    fn rects_come_out_of_weights_and_tile_the_area_exactly() {
        let (mut t, _a, _b) = tree2();
        t.set_split(t.root, 0, 0.3);
        let area = Rect::new(0, 0, 100, 40);
        let rects = t.layout(area);
        let leaves = t.leaves();
        let a = rects[leaves[0]];
        let b = rects[leaves[1]];
        assert_eq!(a.width + b.width, 100, "the split must consume the whole width");
        assert_eq!(a.x, 0);
        assert_eq!(b.x, a.width);
        assert_eq!(a.height, 40);
        assert_eq!(a.width, 30);
    }

    #[test]
    fn split_sizes_never_drift_and_never_starve() {
        for total in [1u16, 3, 7, 80, 97, 200] {
            for n in 1..8usize {
                let weights = vec![1.0 / n as f32; n];
                let sizes = split_sizes(&weights, total);
                assert_eq!(sizes.iter().sum::<u16>(), total, "n={n} total={total}");
                if total as usize >= n {
                    assert!(sizes.iter().all(|s| *s > 0), "n={n} total={total} -> {sizes:?}");
                }
            }
        }
        // Lopsided weights still add up.
        let sizes = split_sizes(&[0.05, 0.9, 0.05], 37);
        assert_eq!(sizes.iter().sum::<u16>(), 37);
        assert!(sizes.iter().all(|s| *s > 0), "{sizes:?}");
    }

    #[test]
    fn tabbed_shows_only_the_focused_child_under_a_header() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        t.retype(a, Layout::Tabbed);
        t.focus(b);
        // The strip is the open pane's top edge, so the pane's rect is the
        // whole group: its frame is the box.
        let rects = t.layout(Rect::new(0, 0, 80, 24));
        assert_eq!(rects[b], Rect::new(0, 0, 80, 24), "focused tab fills the body");
        assert_eq!(rects[a].height, 0, "hidden tabs get no area");
        t.focus(a);
        let rects = t.layout(Rect::new(0, 0, 80, 24));
        assert_eq!(rects[a], Rect::new(0, 0, 80, 24));
        assert_eq!(rects[b].height, 0);
    }

    #[test]
    fn tabs_and_joins_tile_the_strip_at_every_width() {
        // What is drawn and what is clicked come from these spans, so at every
        // width and whichever tab is open they must tile the strip from its
        // left edge: no overlap, no gap (a join cut part way keeps its tail),
        // nothing past the end. Names of one, two and wide chars, so a count
        // of chars standing in for a count of columns would show.
        let names = ["a", "beta", "\u{65e5}\u{672c}", "gamma-delta", "z"];
        let (mut t, first) = Tree::with_leaf(leaf(names[0]));
        let mut ids = vec![first];
        for name in &names[1..] {
            let last = *ids.last().unwrap();
            ids.push(t.split(last, Layout::SplitH, leaf(name)).unwrap());
        }
        t.retype(first, Layout::Tabbed);
        let root = t.root;
        for open in &ids {
            t.focus(*open);
            for width in 1..60u16 {
                let line = Rect::new(3, 0, width, 1);
                let mut pieces: Vec<Rect> = t.tab_spans(root, line);
                pieces.extend(t.tab_joins(root, line).into_iter().map(|(join, _)| join));
                pieces.retain(|r| r.width > 0);
                pieces.sort_by_key(|r| r.x);
                let mut at = line.x;
                for piece in &pieces {
                    assert_eq!(piece.x, at, "width {width}, open {open:?}: {pieces:?}");
                    at = piece.right();
                }
                assert!(at <= line.right(), "width {width}: past the end: {pieces:?}");
                // And the open tab is always whole.
                let index = ids.iter().position(|id| id == open).unwrap();
                let span = t.tab_spans(root, line)[index];
                let whole = tab_width(&t.node_label(*open));
                if whole <= width {
                    assert_eq!(span.width, whole, "width {width}: the open tab was cut");
                }
            }
        }
    }

    #[test]
    fn the_reserved_header_height_is_exactly_what_gets_drawn() {
        // The rows the layout reserves and the rows the renderer draws are two
        // walks over the same shape. When they drifted apart, a stack with a
        // group in it reserved rows nobody drew and left a blank band above
        // the pane, which no test noticed because every test looked at what
        // was drawn rather than at what was kept clear for it.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        t.retype(c, Layout::Tabbed);
        t.retype(a, Layout::Stacked);
        // Every size worth doubting, not just a comfortable one: a terminal
        // narrower than a nested group's indent makes the walk stop early, and
        // one shorter than the header makes the reservation clamp. A header
        // taller than its rect is allowed to lose its tail (there is nowhere
        // to put it), so the two are compared through the same cap the
        // renderer and the hit test apply.
        for area in [
            Rect::new(0, 0, 80, 24),
            Rect::new(0, 0, 40, 24),
            Rect::new(0, 0, 6, 24),
            Rect::new(0, 0, 3, 24),
            Rect::new(0, 0, 2, 24),
            Rect::new(0, 0, 1, 24),
            Rect::new(0, 0, 80, 6),
            Rect::new(0, 0, 80, 4),
            Rect::new(0, 0, 80, 2),
            Rect::new(0, 0, 80, 1),
        ] {
            for focus in [a, b, c] {
                t.focus(focus);
                let reserved = t.header_extent(t.root, area);
                let drawn = t.header_lines(t.root, area).len().min(usize::from(reserved));
                assert_eq!(
                    u16::try_from(drawn).unwrap(),
                    reserved,
                    "{area:?} focused {focus:?}: reserved rows that nothing draws"
                );
            }
        }
    }

    #[test]
    fn stacked_reserves_a_title_row_per_child() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        t.retype(a, Layout::Stacked);
        t.focus(c);
        // Three titles, the last of them doubling as the pane's top edge:
        // the open row already names it, so no rule says it again.
        let rects = t.layout(Rect::new(0, 0, 80, 24));
        assert_eq!(rects[c], Rect::new(0, 2, 80, 22));
        assert_eq!(rects[a].height, 0);
        assert_eq!(rects[b].height, 0);
    }

    #[test]
    fn commit_layout_reports_only_leaves_that_actually_moved() {
        let (mut t, a, b) = tree2();
        let area = Rect::new(0, 0, 100, 40);
        let rects = t.layout(area);
        let changed = t.commit_layout(&rects);
        assert_eq!(changed.len(), 2, "first pass moves both leaves off the default rect");
        // Same area again: nothing changed, so the engine has no tmux work.
        let rects = t.layout(area);
        assert!(t.commit_layout(&rects).is_empty());
        // Only one side of a border move is enough to make both neighbors dirty.
        t.set_split(t.root, 0, 0.8);
        let rects = t.layout(area);
        let changed = t.commit_layout(&rects);
        assert_eq!(changed.len(), 2);
        assert!(changed.contains(&a) && changed.contains(&b));
    }

    #[test]
    fn mutations_mark_the_tree_dirty_and_draining_clears_it() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let _ = t.take_dirty();
        assert!(!t.is_dirty(), "a freshly drained tree is idle");
        t.split(a, Layout::SplitV, leaf("b"));
        assert!(t.is_dirty());
        let d = t.take_dirty();
        assert!(!d.is_empty());
        assert!(!t.is_dirty());
        // Focus is a mutation too: the chrome has to redraw.
        t.focus(a);
        assert!(t.is_dirty());
    }

    #[test]
    fn a_container_is_labelled_by_its_name_when_it_has_one() {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1"));
        let b = tree.split(a, Layout::SplitV, Leaf::new("@2", "%2")).unwrap();
        let parent = tree.parent(b).unwrap();
        assert_eq!(tree.container(parent).unwrap().label(), "splitv (2)");

        assert!(tree.set_name(parent, "  agents  "), "a container takes a name");
        let container = tree.container(parent).unwrap();
        assert_eq!(container.name, "agents", "trimmed as typed");
        assert_eq!(container.label(), "agents (2)", "and it still says how many");
        assert_eq!(container.called(), "agents");

        // A pane's name is its tmux window's, which is the engine's to set.
        assert!(!tree.set_name(a, "nope"));
        assert!(tree.leaf(a).is_some());

        // Emptied, it says what it is again.
        tree.set_name(parent, "");
        assert_eq!(tree.container(parent).unwrap().label(), "splitv (2)");
    }

    #[test]
    fn dirty_entries_are_idempotent() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let _ = t.take_dirty();
        t.mark_dirty(a);
        t.mark_dirty(a);
        t.mark_dirty(a);
        assert_eq!(t.take_dirty(), vec![a]);
    }

    #[test]
    fn reparent_beside_moves_an_existing_subtree() {
        // a | b | c, then drop c to the left of a.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        assert!(t.reparent_beside(c, a, Layout::SplitH, false));
        assert_eq!(windows_in_order(&t), vec!["@c", "@a", "@b"]);
        assert_eq!(t.focused_leaf(), Some(c));
    }

    #[test]
    fn reparent_beside_across_the_axis_wraps_the_target() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        // Drop c below a: a gets wrapped in a vertical container.
        assert!(t.reparent_beside(c, a, Layout::SplitV, true));
        let wrapper = t.parent(c).unwrap();
        assert_eq!(t.container(wrapper).unwrap().layout, Layout::SplitV);
        assert_eq!(t.children(wrapper), &[a, c]);
        assert_eq!(t.children(t.root), &[wrapper, b]);
    }

    #[test]
    fn reparent_into_group_creates_the_group_on_demand() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        assert!(t.reparent_into_group(c, a, Layout::Tabbed));
        let group = t.parent(c).unwrap();
        assert_eq!(t.container(group).unwrap().layout, Layout::Tabbed);
        assert_eq!(t.children(group), &[a, c]);
        assert_eq!(t.children(t.root), &[group, b]);
        // Dropping onto a member of an existing group just joins it.
        let d = t.split(b, Layout::SplitH, leaf("d")).unwrap();
        assert!(t.reparent_into_group(d, a, Layout::Tabbed));
        assert_eq!(t.children(group), &[a, c, d]);
    }

    #[test]
    fn a_node_cannot_be_dropped_into_its_own_descendant() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        let wrapper = t.parent(c).unwrap();
        assert!(!t.reparent_beside(wrapper, c, Layout::SplitH, true));
        assert!(!t.reparent_into_group(wrapper, b, Layout::Tabbed));
        // The tree survived the refusal intact.
        assert_eq!(t.leaves().len(), 3);
        assert_eq!(t.parent(c), Some(wrapper));
    }

    #[test]
    fn content_sits_inside_the_chrome_and_vanishes_when_there_is_no_room() {
        assert_eq!(content_rect(Rect::new(4, 2, 20, 10)), Rect::new(5, 3, 18, 8));
        // Exactly at the minimum there is one cell of content left.
        assert_eq!(content_rect(Rect::new(0, 0, 3, 3)), Rect::new(1, 1, 1, 1));
        // Below it, and for a hidden tab, there is no content area at all.
        assert_eq!(content_rect(Rect::new(7, 7, 2, 9)).width, 0);
        assert_eq!(content_rect(Rect::new(7, 7, 0, 0)).height, 0);
    }

    fn pane_leaf(pane: &str) -> Leaf {
        let n = pane.trim_start_matches('%');
        Leaf::new(format!("@w{n}"), pane).with_title(pane)
    }

    #[test]
    fn a_tmux_layout_grafts_in_with_its_shape_and_proportions() {
        // a | b, then b turns out to be a tmux window split four ways:
        // (%0 over %3) beside (%1 over %2), 30 against 89 columns.
        let (mut t, a, b) = tree2();
        let cell = crate::tmux_layout::parse(
            "5571,120x40,0,0{30x40,0,0[30x20,0,0,0,30x19,0,21,3],89x40,31,0[89x20,31,0,1,89x19,31,21,2]}",
        )
        .unwrap();
        let before = t.container(t.root).unwrap().weights.clone();
        let leaves = t.graft(b, &cell, &mut |pane| pane_leaf(pane)).unwrap();

        // One leaf per pane, in layout order, and the old leaf is gone.
        let panes: Vec<String> =
            leaves.iter().map(|id| t.leaf(*id).unwrap().pane.clone()).collect();
        assert_eq!(panes, vec!["%0", "%3", "%1", "%2"]);
        assert!(t.get_node_for_test(b).is_none(), "the leaf that stood for the window is gone");

        // It took b's slot and exactly b's share: a did not move.
        assert_eq!(t.children(t.root)[0], a);
        assert_eq!(t.container(t.root).unwrap().weights, before);

        // The shape is tmux's.
        let outer = t.children(t.root)[1];
        assert_eq!(t.container(outer).unwrap().layout, Layout::SplitH);
        let halves = t.children(outer).to_vec();
        assert!(halves.iter().all(|h| t.container(*h).map(|c| c.layout) == Some(Layout::SplitV)));
        let w = &t.container(outer).unwrap().weights;
        assert!((w[0] - 30.0 / 119.0).abs() < 1e-4, "the proportions came across: {w:?}");

        assert_eq!(t.focused_leaf(), Some(leaves[0]));
        assert_eq!(t.leaves().len(), 5);
    }

    #[test]
    fn grafting_the_only_pane_makes_the_workspace_that_split() {
        let (mut t, a) = Tree::with_leaf(Leaf::new("@1", "%0"));
        let cell = crate::tmux_layout::parse("f91d,120x40,0,0{60x40,0,0,0,59x40,61,0,1}").unwrap();
        let leaves = t.graft(a, &cell, &mut |pane| pane_leaf(pane)).unwrap();
        // No pointless wrapper between the root and the split.
        assert_eq!(t.container(t.root).unwrap().layout, Layout::SplitH);
        assert_eq!(t.children(t.root), leaves.as_slice());
    }

    #[test]
    fn a_single_pane_or_a_container_is_not_grafted() {
        let (mut t, a, _b) = tree2();
        let one = crate::tmux_layout::parse("aafd,120x40,0,0,0").unwrap();
        assert!(t.graft(a, &one, &mut |pane| pane_leaf(pane)).is_none());
        let split = crate::tmux_layout::parse("f91d,120x40,0,0{60x40,0,0,0,59x40,61,0,1}").unwrap();
        assert!(t.graft(t.root, &split, &mut |pane| pane_leaf(pane)).is_none());
        assert_eq!(t.leaves().len(), 2, "a refused graft changes nothing");
    }

    #[test]
    fn a_grafted_tree_is_as_mutable_as_any_other() {
        let (mut t, a) = Tree::with_leaf(Leaf::new("@1", "%0"));
        let cell = crate::tmux_layout::parse(
            "95e4,120x40,0,0{60x40,0,0,0,59x40,61,0[59x20,61,0,1,59x19,61,21,2]}",
        )
        .unwrap();
        let leaves = t.graft(a, &cell, &mut |pane| pane_leaf(pane)).unwrap();
        t.focus(leaves[2]);
        assert!(t.focus_dir(Direction::Up));
        assert_eq!(t.focused_leaf(), Some(leaves[1]));
        assert!(t.focus_dir(Direction::Left));
        assert_eq!(t.focused_leaf(), Some(leaves[0]));
        assert!(t.move_node(leaves[0], Direction::Right));
        assert_eq!(t.close(leaves[1]).len(), 1);
        assert_eq!(t.leaves().len(), 2);
    }

    #[test]
    fn leaves_are_addressable_by_tmux_id() {
        let (t, a, b) = tree2();
        assert_eq!(t.leaf_by_window("@a"), Some(a));
        assert_eq!(t.leaf_by_pane("%b"), Some(b));
        assert_eq!(t.leaf_by_window("@nope"), None);
    }

    #[test]
    fn a_tree_round_trips_through_serialization() {
        // M3 persistence and M7's full-tree snapshot both depend on this.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitV, leaf("b")).unwrap();
        t.retype(b, Layout::Tabbed);
        t.focus(a);
        let json = serde_json::to_string(&t).unwrap();
        let back: Tree = serde_json::from_str(&json).unwrap();
        assert_eq!(back.leaves().len(), 2);
        assert_eq!(
            back.focused_leaf().and_then(|id| back.leaf(id)).map(|l| l.window.clone()),
            Some("@a".to_string())
        );
        assert_eq!(back.container(back.root).unwrap().layout, Layout::Tabbed);
        assert_eq!(windows_in_order(&back), vec!["@a", "@b"]);
    }

    // ---- groups: moving out at the edge, one-tab groups, selection ---------

    /// A tabbed root holding a and b, with b focused.
    fn tabbed_root() -> (Tree, NodeId, NodeId) {
        let (mut t, a, b) = tree2();
        t.retype(a, Layout::Tabbed);
        (t, a, b)
    }

    /// x beside a tabbed group of a and b: `splith[x, tabbed[a, b]]`.
    fn group_beside_x() -> (Tree, NodeId, NodeId, NodeId, NodeId) {
        let (mut t, x) = Tree::with_leaf(leaf("x"));
        let a = t.split(x, Layout::SplitH, leaf("a")).unwrap();
        let b = t.split(a, Layout::SplitV, leaf("b")).unwrap();
        t.retype(b, Layout::Tabbed);
        let group = t.parent(b).unwrap();
        assert_eq!(t.children(t.root), &[x, group]);
        (t, x, a, b, group)
    }

    fn layout_of(t: &Tree, id: NodeId) -> Layout {
        t.container(id).unwrap().layout
    }

    fn assert_even(w: &[f32]) {
        let even = 1.0 / w.len() as f32;
        assert!(w.iter().all(|x| (x - even).abs() < 1e-5), "not even: {w:?}");
    }

    #[test]
    fn the_end_tabs_of_a_tabbed_root_step_out_beside_it() {
        // Leftmost moved left: the pane goes left of the group, which stays.
        let (mut t, a, b) = tabbed_root();
        t.focus(a);
        assert!(t.move_node(a, Direction::Left));
        assert_eq!(layout_of(&t, t.root), Layout::SplitH);
        let group = t.children(t.root)[1];
        assert_eq!(t.children(t.root), &[a, group]);
        assert_eq!(layout_of(&t, group), Layout::Tabbed);
        assert_eq!(t.children(group), &[b]);
        assert_even(&root_weights(&t));
        assert_eq!(t.focused, a);

        // Rightmost moved right: the pane goes right of it.
        let (mut t, a, b) = tabbed_root();
        assert!(t.move_node(b, Direction::Right));
        let group = t.children(t.root)[0];
        assert_eq!(t.children(t.root), &[group, b]);
        assert_eq!(t.children(group), &[a]);
        assert_eq!(layout_of(&t, group), Layout::Tabbed);
        assert_eq!(t.focused, b);
    }

    #[test]
    fn the_end_panes_of_a_stacked_root_step_out_above_and_below_it() {
        let (mut t, a, b) = tabbed_root();
        t.retype(a, Layout::Stacked);
        t.focus(a);
        assert!(t.move_node(a, Direction::Up));
        assert_eq!(layout_of(&t, t.root), Layout::SplitV);
        let group = t.children(t.root)[1];
        assert_eq!(t.children(t.root), &[a, group]);
        assert_eq!(layout_of(&t, group), Layout::Stacked);
        assert_eq!(t.children(group), &[b]);

        let (mut t, a, b) = tabbed_root();
        t.retype(a, Layout::Stacked);
        assert!(t.move_node(b, Direction::Down));
        assert_eq!(layout_of(&t, t.root), Layout::SplitV);
        let group = t.children(t.root)[0];
        assert_eq!(t.children(t.root), &[group, b]);
        assert_eq!(t.children(group), &[a]);
    }

    #[test]
    fn a_middle_tab_still_swaps_and_the_cross_axis_still_grows_the_root() {
        let (mut t, a, b) = tabbed_root();
        let c = t.push_leaf(t.root, leaf("c"));
        assert!(t.move_node(b, Direction::Right));
        assert_eq!(t.children(t.root), &[a, c, b], "a middle tab swaps with its neighbor");
        assert_eq!(layout_of(&t, t.root), Layout::Tabbed);
    }

    #[test]
    fn a_group_in_a_perpendicular_split_is_wrapped_where_it_stands() {
        // x over tabbed[a, b], the group holding 70%.
        let (mut t, x) = Tree::with_leaf(leaf("x"));
        let a = t.split(x, Layout::SplitV, leaf("a")).unwrap();
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        t.retype(b, Layout::Tabbed);
        let group = t.parent(b).unwrap();
        t.set_weights(t.root, &[0.3, 0.7]);

        assert!(t.move_node(b, Direction::Right));
        let wrapper = t.children(t.root)[1];
        assert_eq!(t.children(t.root), &[x, wrapper]);
        assert_eq!(layout_of(&t, wrapper), Layout::SplitH);
        assert_eq!(t.children(wrapper), &[group, b]);
        assert_eq!(t.children(group), &[a]);
        // The wrap took the group's share, and splits it evenly.
        let w = root_weights(&t);
        assert!((w[0] - 0.3).abs() < 1e-5 && (w[1] - 0.7).abs() < 1e-5, "{w:?}");
        assert_even(&t.container(wrapper).unwrap().weights);

        // And moving back undoes it exactly.
        assert!(t.move_node(b, Direction::Left));
        assert_eq!(t.children(t.root), &[x, group]);
        assert_eq!(t.children(group), &[a, b]);
        let w = root_weights(&t);
        assert!((w[0] - 0.3).abs() < 1e-5, "{w:?}");
        assert_eq!(t.focused, b);
    }

    #[test]
    fn a_group_in_a_parallel_split_gets_a_sibling_and_takes_it_back() {
        // x | tabbed[a, b] | (y over z)
        let (mut t, x, a, b, group) = group_beside_x();
        let y = t.push_leaf(t.root, leaf("y"));
        let z = t.split(y, Layout::SplitV, leaf("z")).unwrap();
        let yz = t.parent(z).unwrap();
        assert_even(&root_weights(&t));

        // Out to the right: beside the group, not into the stack beyond it.
        assert!(t.move_node(b, Direction::Right));
        assert_eq!(t.children(t.root), &[x, group, b, yz]);
        assert_eq!(t.children(group), &[a]);
        assert_even(&root_weights(&t));

        // Back to the left: the nearest tab again, and everything as it was.
        assert!(t.move_node(b, Direction::Left));
        assert_eq!(t.children(t.root), &[x, group, yz]);
        assert_eq!(t.children(group), &[a, b]);
        assert_even(&root_weights(&t));

        // The first tab leaves to the left the same way, and comes back first.
        assert!(t.move_node(a, Direction::Left));
        assert_eq!(t.children(t.root), &[x, a, group, yz]);
        assert!(t.move_node(a, Direction::Right));
        assert_eq!(t.children(group), &[a, b]);
    }

    #[test]
    fn a_tab_moved_back_into_a_tabbed_root_restores_the_root() {
        let (mut t, a, b) = tabbed_root();
        let nodes = t.len();
        assert!(t.move_node(b, Direction::Right));
        assert!(t.move_node(b, Direction::Left));
        assert_eq!(layout_of(&t, t.root), Layout::Tabbed);
        assert_eq!(t.children(t.root), &[a, b]);
        assert_eq!(t.len(), nodes, "no wrapper left behind");
    }

    #[test]
    fn a_one_tab_group_persists_when_the_other_tab_closes() {
        let (mut t, _x, a, b, group) = group_beside_x();
        t.close(b);
        assert_eq!(t.parent(a), Some(group));
        assert_eq!(layout_of(&t, group), Layout::Tabbed);
        assert_eq!(t.children(group), &[a]);
        // Closing its last pane does remove it.
        t.close(a);
        assert!(t.get_node_for_test(group).is_none());
    }

    #[test]
    fn moving_the_only_pane_of_a_group_ungroups_it_in_place() {
        let (mut t, x, a, b, group) = group_beside_x();
        t.close(b);
        t.set_weights(t.root, &[0.3, 0.7]);
        let nodes = t.len();

        // Any direction: the pane takes the group's slot and share, and that is
        // all that happens on this press.
        assert!(t.move_node(a, Direction::Up));
        assert_eq!(t.children(t.root), &[x, a]);
        assert_eq!(layout_of(&t, t.root), Layout::SplitH);
        let w = root_weights(&t);
        assert!((w[0] - 0.3).abs() < 1e-5 && (w[1] - 0.7).abs() < 1e-5, "{w:?}");
        assert!(t.get_node_for_test(group).is_none());
        assert_eq!(t.len(), nodes - 1);
        assert_eq!(t.focused, a);

        // The next press moves it as any pane.
        assert!(t.move_node(a, Direction::Up));
        assert_eq!(layout_of(&t, t.root), Layout::SplitV);
        assert_eq!(t.children(t.root), &[a, x]);
    }

    #[test]
    fn the_only_pane_of_a_tabbed_root_ungroups_it_too() {
        let (mut t, a, b) = tabbed_root();
        t.close(b);
        assert_eq!(layout_of(&t, t.root), Layout::Tabbed, "the root group persists");
        assert!(t.move_node(a, Direction::Left));
        assert!(!layout_of(&t, t.root).is_group());
        assert_eq!(t.children(t.root), &[a]);
    }

    #[test]
    fn split_wrappers_with_one_child_are_still_pruned() {
        // x | (a over b): closing b leaves no wrapper around a.
        let (mut t, x) = Tree::with_leaf(leaf("x"));
        let a = t.split(x, Layout::SplitH, leaf("a")).unwrap();
        let b = t.split(a, Layout::SplitV, leaf("b")).unwrap();
        let wrapper = t.parent(b).unwrap();
        t.close(b);
        assert_eq!(t.children(t.root), &[x, a]);
        assert!(t.get_node_for_test(wrapper).is_none());

        // A one-tab group retyped to a split is a plain wrapper, so it goes too.
        let (mut t, x, a, b, group) = group_beside_x();
        t.close(b);
        assert!(t.retype(a, Layout::SplitV));
        assert_eq!(t.children(t.root), &[x, a]);
        assert!(t.get_node_for_test(group).is_none());
    }

    #[test]
    fn a_selected_group_moves_as_one() {
        // tabbed[a, b] | x, the group selected.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let x = t.split(a, Layout::SplitH, leaf("x")).unwrap();
        let b = t.split(a, Layout::SplitV, leaf("b")).unwrap();
        t.retype(b, Layout::Tabbed);
        let group = t.parent(b).unwrap();
        t.focus(group);
        assert!(t.move_node(group, Direction::Right));
        assert_eq!(t.children(t.root), &[x, group]);
        assert_eq!(t.children(group), &[a, b]);
        assert_eq!(t.focused, group, "the selection stays on the group");

        // A selected group at the end of a tabbed root steps out of it too.
        let (mut t, x, a, b, group) = group_beside_x();
        t.retype(x, Layout::Tabbed);
        assert_eq!(t.children(t.root), &[x, group]);
        t.focus(group);
        assert!(t.move_node(group, Direction::Right));
        assert_eq!(layout_of(&t, t.root), Layout::SplitH);
        let rest = t.children(t.root)[0];
        assert_eq!(t.children(t.root), &[rest, group]);
        assert_eq!(layout_of(&t, rest), Layout::Tabbed);
        assert_eq!(t.children(rest), &[x]);
        assert_eq!(t.children(group), &[a, b]);
        assert_eq!(t.focused, group);
    }

    #[test]
    fn a_selected_container_is_what_splits_retypes_resizes_and_closes() {
        let (mut t, x, a, b, group) = group_beside_x();
        t.focus(group);

        // A split puts the new pane beside the whole group.
        let c = t.split(group, Layout::SplitH, leaf("c")).unwrap();
        assert_eq!(t.children(t.root), &[x, group, c]);
        assert_eq!(t.children(group), &[a, b]);

        // Retyping changes the group itself, not its parent.
        t.focus(group);
        assert!(t.retype(group, Layout::Stacked));
        assert_eq!(layout_of(&t, group), Layout::Stacked);
        assert_eq!(layout_of(&t, t.root), Layout::SplitH);

        // Resizing moves the group's own border.
        let before = root_weights(&t);
        assert!(t.resize(group, Direction::Right, 0.1));
        let after = root_weights(&t);
        assert!(after[1] > before[1] && after[2] < before[2], "{before:?} -> {after:?}");

        // Closing it closes every pane in it.
        let removed = t.close(group);
        let mut windows: Vec<_> = removed.iter().map(|l| l.window.clone()).collect();
        windows.sort();
        assert_eq!(windows, vec!["@a", "@b"]);
        assert_eq!(t.leaves(), vec![x, c]);
    }

    #[test]
    fn splitting_or_closing_the_selected_root_covers_the_whole_workspace() {
        let (mut t, a, b) = tabbed_root();
        t.focus(t.root);
        let c = t.split(t.root, Layout::SplitH, leaf("c")).unwrap();
        assert_eq!(layout_of(&t, t.root), Layout::SplitH);
        let rest = t.children(t.root)[0];
        assert_eq!(t.children(t.root), &[rest, c]);
        assert_eq!(layout_of(&t, rest), Layout::Tabbed);
        assert_eq!(t.children(rest), &[a, b]);
        assert_even(&root_weights(&t));

        t.focus(t.root);
        let removed = t.close(t.root);
        assert_eq!(removed.len(), 3);
        assert!(t.is_empty());
        assert_eq!(t.focused, t.root);
    }

    #[test]
    fn a_climbs_to_the_root_and_d_comes_back_down_the_same_way() {
        let (mut t, _x, a, b, group) = group_beside_x();
        t.focus(a);
        assert!(t.focus_parent());
        assert_eq!(t.focused, group);
        assert_eq!(t.focused_leaf(), Some(a), "the pane inside is still the one keys reach");
        assert!(t.focus_parent());
        assert_eq!(t.focused, t.root);
        assert!(!t.focus_parent(), "the root is as far as it goes");
        assert_eq!(t.focused, t.root);

        assert!(t.focus_child());
        assert_eq!(t.focused, group);
        assert!(t.focus_child());
        assert_eq!(t.focused, a);
        assert!(!t.focus_child(), "a pane has nothing below it");

        // Down follows the pane the selection came up from.
        t.focus(b);
        t.focus_parent();
        t.focus_parent();
        t.focus_child();
        t.focus_child();
        assert_eq!(t.focused, b);
    }

    #[test]
    fn focus_moves_from_a_selected_container_and_lands_on_a_pane() {
        // top over (a | b), with (a | b) selected from a.
        let (mut t, top) = Tree::with_leaf(leaf("top"));
        let a = t.split(top, Layout::SplitV, leaf("a")).unwrap();
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let row = t.parent(b).unwrap();
        t.focus(a);
        t.focus_parent();
        assert_eq!(t.focused, row);
        // From a, right would be b; from the row there is nothing to the right.
        assert!(!t.focus_dir(Direction::Right));
        assert_eq!(t.focused, row);
        assert!(t.focus_dir(Direction::Up));
        assert_eq!(t.focused, top);
    }

    #[test]
    fn a_selected_container_survives_serialization() {
        // Followers get the tree as JSON, so the selection has to travel too.
        let (mut t, _x, _a, _b, group) = group_beside_x();
        t.focus(group);
        let back: Tree = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert!(!back.is_leaf(back.focused));
        assert_eq!(back.container(back.focused).unwrap().layout, Layout::Tabbed);
        assert_eq!(back.children(back.focused).len(), 2);
    }

    #[test]
    fn splitting_inside_a_one_tab_group_keeps_the_group() {
        let (mut t, _x, a, b, group) = group_beside_x();
        t.close(b);
        let c = t.split(a, Layout::SplitH, leaf("c")).unwrap();
        assert_eq!(layout_of(&t, group), Layout::Tabbed);
        let inner = t.parent(c).unwrap();
        assert_eq!(t.children(group), &[inner]);
        assert_eq!(t.children(inner), &[a, c]);
    }

    #[test]
    fn something_else_closing_leaves_the_selection_alone() {
        let (mut t, x, _a, b, group) = group_beside_x();
        let y = t.push_leaf(t.root, leaf("y"));
        t.focus(group);
        t.close(x);
        assert_eq!(t.focused, group);
        t.close(b);
        assert_eq!(t.focused, group);
        // Left alone under the root, the group is absorbed into it, and the
        // selection goes with it.
        t.close(y);
        assert_eq!(t.focused, t.root);
        assert_eq!(layout_of(&t, t.root), Layout::Tabbed);
    }
}
