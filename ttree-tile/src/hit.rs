//! What is under the pointer.
//!
//! Both the mouse handler and the renderer go through this module, for the same
//! reason the engine and renderer share `content_rect`: if the tab strip were
//! drawn by one calculation and clicked by another, tabs would select the wrong
//! pane at some widths and nowhere else.
//!
//! Pure functions over a computed layout, so every case below is unit tested
//! with no terminal and no tmux.

use ratatui::layout::Rect;
use slotmap::SecondaryMap;

use crate::tree::{content_rect, Axis, Band, Layout, NodeId, Tree};

/// What a click landed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// The boundary between two children of a split container: a resize drag.
    Border {
        container: NodeId,
        index: usize,
        axis: Axis,
    },
    /// A tab label or a stacked title row.
    Tab {
        container: NodeId,
        index: usize,
    },
    /// Inside a leaf. `local` is the position within the leaf's content area,
    /// which is what a mouse event forwarded to tmux needs.
    Leaf {
        id: NodeId,
        local: (u16, u16),
    },
    /// A leaf's chrome, but not a draggable boundary: focuses without
    /// forwarding.
    Chrome {
        id: NodeId,
    },
    None,
}

/// Where in a target leaf a dragged pane would land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    Left,
    Right,
    Top,
    Bottom,
    /// The middle: join the target's tab/stack group, creating one if needed.
    Center,
}

impl Zone {
    /// The split this zone implies, and whether the dropped pane goes after the
    /// target in display order.
    pub fn as_split(self) -> Option<(Layout, bool)> {
        match self {
            Zone::Left => Some((Layout::SplitH, false)),
            Zone::Right => Some((Layout::SplitH, true)),
            Zone::Top => Some((Layout::SplitV, false)),
            Zone::Bottom => Some((Layout::SplitV, true)),
            Zone::Center => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Zone::Left => "split left",
            Zone::Right => "split right",
            Zone::Top => "split above",
            Zone::Bottom => "split below",
            Zone::Center => "join as tab",
        }
    }
}

/// A drag in progress.
///
/// Border drags change weights live and only reach tmux on release: a pane
/// reflowing on every frame of a drag would be both slow and unreadable, which
/// is why the spec calls for animating chrome and resizing once at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drag {
    Border {
        container: NodeId,
        index: usize,
        axis: Axis,
    },
    /// A pane being re-parented. `over` is the live drop preview.
    Pane {
        id: NodeId,
        over: Option<(NodeId, Zone)>,
    },
}

/// How close to a boundary counts as grabbing it. One cell either side, which
/// is the two adjacent border columns two neighbors draw.
const GRAB: u16 = 1;

fn contains(rect: Rect, x: u16, y: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && x >= rect.x
        && x < rect.x.saturating_add(rect.width)
        && y >= rect.y
        && y < rect.y.saturating_add(rect.height)
}

/// The header rows a container reserves at the top of its rect: one row of tabs
/// for `Tabbed`, one row per child for `Stacked`, nothing for a split.
pub fn header_height(tree: &Tree, id: NodeId, rect: Rect) -> u16 {
    tree.header_height(id, rect)
}

pub fn stack_rows(count: usize, rect: Rect) -> Vec<Rect> {
    let rows = header_height_for(count, rect);
    (0..rows.min(count as u16)).map(|i| Rect::new(rect.x, rect.y + i, rect.width, 1)).collect()
}

fn header_height_for(count: usize, rect: Rect) -> u16 {
    (count as u16).min(rect.height.saturating_sub(1))
}

/// Classify a point. Boundaries win over content, matching the priority
/// ttree's sidebar separator already has: a drag that silently selects
/// something instead of resizing is the worse surprise.
pub fn hit_test(tree: &Tree, rects: &SecondaryMap<NodeId, Rect>, x: u16, y: u16) -> Hit {
    if let Some(hit) = border_at(tree, rects, tree.root, x, y) {
        return hit;
    }
    node_at(tree, rects, tree.root, x, y)
}

/// Depth-first search for a boundary under the point. Deeper containers are
/// checked first so an inner split's border wins over the outer one it sits in.
fn border_at(
    tree: &Tree,
    rects: &SecondaryMap<NodeId, Rect>,
    id: NodeId,
    x: u16,
    y: u16,
) -> Option<Hit> {
    let container = tree.container(id)?;
    let rect = rects.get(id).copied()?;
    if !contains(rect, x, y) {
        return None;
    }
    for child in &container.children {
        if let Some(hit) = border_at(tree, rects, *child, x, y) {
            return Some(hit);
        }
    }
    if container.layout.is_group() {
        return None;
    }
    let vertical = container.layout == Layout::SplitV;
    for index in 0..container.children.len().saturating_sub(1) {
        let next = rects.get(container.children[index + 1]).copied()?;
        if vertical {
            let boundary = next.y;
            if y.abs_diff(boundary) <= GRAB || y + 1 == boundary {
                return Some(Hit::Border { container: id, index, axis: Axis::Vertical });
            }
        } else {
            let boundary = next.x;
            if x.abs_diff(boundary) <= GRAB || x + 1 == boundary {
                return Some(Hit::Border { container: id, index, axis: Axis::Horizontal });
            }
        }
    }
    None
}

fn node_at(tree: &Tree, rects: &SecondaryMap<NodeId, Rect>, id: NodeId, x: u16, y: u16) -> Hit {
    let Some(rect) = rects.get(id).copied() else { return Hit::None };
    if !contains(rect, x, y) {
        return Hit::None;
    }
    if tree.is_leaf(id) {
        let content = content_rect(rect);
        if contains(content, x, y) {
            return Hit::Leaf { id, local: (x - content.x, y - content.y) };
        }
        return Hit::Chrome { id };
    }
    let Some(container) = tree.container(id) else { return Hit::None };

    // A click in the header picks a tab or a title, in whichever group owns
    // that row: the rows of a nested group are drawn in this one's header,
    // under the row that names them.
    if container.layout.is_group() && !tree.header_hoisted(id) {
        let height = tree.header_height(id, rect);
        let header = Rect::new(rect.x, rect.y, rect.width, height);
        if contains(header, x, y) {
            for line in tree.header_lines(id, rect).into_iter().take(usize::from(height)) {
                if !contains(line.rect, x, y) {
                    continue;
                }
                return match line.band {
                    Band::Title { group, index } => Hit::Tab { container: group, index },
                    Band::Tabs { group } => {
                        for (index, span) in tree.tab_spans(group, line.rect).iter().enumerate() {
                            if contains(*span, x, y) {
                                return Hit::Tab { container: group, index };
                            }
                        }
                        Hit::None
                    }
                    // The rule is a line, not something to pick.
                    Band::Rule => Hit::None,
                };
            }
            // Inside the header, but on a column no row reaches: the indent
            // in front of a nested row belongs to nothing that can be picked.
            return Hit::None;
        }
    }

    for child in &container.children {
        let hit = node_at(tree, rects, *child, x, y);
        if hit != Hit::None {
            return hit;
        }
    }
    Hit::None
}

/// Which third of a leaf the pointer is in, for a drag's drop preview.
///
/// The outer thirds mean "split on that side" and the middle means "join the
/// tab group", which is the convention the spec calls for.
pub fn zone_at(rect: Rect, x: u16, y: u16) -> Zone {
    if rect.width == 0 || rect.height == 0 {
        return Zone::Center;
    }
    let dx = x.saturating_sub(rect.x);
    let dy = y.saturating_sub(rect.y);
    let third_w = (rect.width / 3).max(1);
    let third_h = (rect.height / 3).max(1);
    let left = dx < third_w;
    let right = dx >= rect.width.saturating_sub(third_w);
    let top = dy < third_h;
    let bottom = dy >= rect.height.saturating_sub(third_h);

    // A corner belongs to whichever edge the pointer is proportionally nearer,
    // so the preview never flickers between two zones along a diagonal.
    let horizontal_bias = {
        let hx = dx.min(rect.width.saturating_sub(1).saturating_sub(dx)) as f32
            / rect.width.max(1) as f32;
        let hy = dy.min(rect.height.saturating_sub(1).saturating_sub(dy)) as f32
            / rect.height.max(1) as f32;
        hx <= hy
    };
    match (left, right, top, bottom) {
        (true, _, true, _) | (true, _, _, true) if !horizontal_bias => {
            if top {
                Zone::Top
            } else {
                Zone::Bottom
            }
        }
        (_, true, true, _) | (_, true, _, true) if !horizontal_bias => {
            if top {
                Zone::Top
            } else {
                Zone::Bottom
            }
        }
        (true, _, _, _) => Zone::Left,
        (_, true, _, _) => Zone::Right,
        (_, _, true, _) => Zone::Top,
        (_, _, _, true) => Zone::Bottom,
        _ => Zone::Center,
    }
}

/// The rect a drop preview should highlight inside `rect`.
pub fn preview_rect(rect: Rect, zone: Zone) -> Rect {
    let half_w = (rect.width / 2).max(1);
    let half_h = (rect.height / 2).max(1);
    match zone {
        Zone::Left => Rect::new(rect.x, rect.y, half_w, rect.height),
        Zone::Right => {
            Rect::new(rect.x + rect.width.saturating_sub(half_w), rect.y, half_w, rect.height)
        }
        Zone::Top => Rect::new(rect.x, rect.y, rect.width, half_h),
        Zone::Bottom => {
            Rect::new(rect.x, rect.y + rect.height.saturating_sub(half_h), rect.width, half_h)
        }
        Zone::Center => rect,
    }
}

/// The share for a drag, expressed relative to just the two panes being
/// resized rather than the whole container.
pub fn pair_share(first: Rect, second: Rect, axis: Axis, x: u16, y: u16) -> f32 {
    match axis {
        Axis::Horizontal => {
            let start = first.x as f32;
            let span = (first.width + second.width).max(1) as f32;
            ((x as f32 - start) / span).clamp(0.02, 0.98)
        }
        Axis::Vertical => {
            let start = first.y as f32;
            let span = (first.height + second.height).max(1) as f32;
            ((y as f32 - start) / span).clamp(0.02, 0.98)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Leaf;

    fn leaf(name: &str) -> Leaf {
        Leaf::new(format!("@{name}"), format!("%{name}")).with_title(name)
    }

    /// a | b, 100x40.
    fn side_by_side() -> (Tree, NodeId, NodeId, SecondaryMap<NodeId, Rect>) {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let rects = t.layout(Rect::new(0, 0, 100, 40));
        (t, a, b, rects)
    }

    #[test]
    fn a_click_inside_a_pane_reports_local_coordinates() {
        let (t, a, _b, rects) = side_by_side();
        // Content starts one cell in from the leaf's border.
        match hit_test(&t, &rects, 10, 5) {
            Hit::Leaf { id, local } => {
                assert_eq!(id, a);
                assert_eq!(local, (9, 4));
            }
            other => panic!("expected a leaf hit, got {other:?}"),
        }
    }

    #[test]
    fn a_click_on_the_shared_edge_is_a_border_drag() {
        let (t, _a, _b, rects) = side_by_side();
        // a is 0..50, b starts at 50: both edge columns grab the boundary.
        for x in [49u16, 50, 51] {
            match hit_test(&t, &rects, x, 20) {
                Hit::Border { index, axis, .. } => {
                    assert_eq!(index, 0);
                    assert_eq!(axis, Axis::Horizontal);
                }
                other => panic!("x={x} gave {other:?}"),
            }
        }
        // Well away from it, the same row is just content.
        assert!(matches!(hit_test(&t, &rects, 20, 20), Hit::Leaf { .. }));
    }

    #[test]
    fn a_vertical_split_grabs_its_horizontal_boundary() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let _b = t.split(a, Layout::SplitV, leaf("b")).unwrap();
        let rects = t.layout(Rect::new(0, 0, 80, 40));
        match hit_test(&t, &rects, 40, 20) {
            Hit::Border { index, axis, .. } => {
                assert_eq!(index, 0);
                assert_eq!(axis, Axis::Vertical);
            }
            other => panic!("expected a vertical border, got {other:?}"),
        }
    }

    #[test]
    fn an_inner_border_wins_over_the_outer_one_it_sits_in() {
        // a | (b over c): the horizontal boundary inside the right column must
        // take priority over the outer vertical one at the same point.
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let _c = t.split(b, Layout::SplitV, leaf("c")).unwrap();
        let rects = t.layout(Rect::new(0, 0, 100, 40));
        match hit_test(&t, &rects, 75, 20) {
            Hit::Border { axis, .. } => assert_eq!(axis, Axis::Vertical),
            other => panic!("expected the inner border, got {other:?}"),
        }
    }

    #[test]
    fn clicking_a_tab_reports_its_index() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let _c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        t.retype(a, Layout::Tabbed);
        let rects = t.layout(Rect::new(0, 0, 90, 30));
        // Packed from the left, each as wide as its own name: `▸ a` is three
        // columns, then three for the dot between, so 0..3, 6..9, 12..15.
        assert_eq!(hit_test(&t, &rects, 1, 0), Hit::Tab { container: t.root, index: 0 });
        assert_eq!(hit_test(&t, &rects, 7, 0), Hit::Tab { container: t.root, index: 1 });
        assert_eq!(hit_test(&t, &rects, 13, 0), Hit::Tab { container: t.root, index: 2 });
        // The dot between two tabs belongs to neither, and so does the empty
        // run after the last one.
        assert_eq!(hit_test(&t, &rects, 4, 0), Hit::None);
        assert_eq!(hit_test(&t, &rects, 60, 0), Hit::None);
        // Below the strip is the visible tab's content.
        assert!(matches!(hit_test(&t, &rects, 45, 10), Hit::Leaf { .. }));
    }

    #[test]
    fn clicking_a_stacked_title_reports_its_index() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        let _c = t.split(b, Layout::SplitH, leaf("c")).unwrap();
        t.retype(a, Layout::Stacked);
        let rects = t.layout(Rect::new(0, 0, 90, 30));
        assert_eq!(hit_test(&t, &rects, 10, 0), Hit::Tab { container: t.root, index: 0 });
        assert_eq!(hit_test(&t, &rects, 10, 1), Hit::Tab { container: t.root, index: 1 });
        assert_eq!(hit_test(&t, &rects, 10, 2), Hit::Tab { container: t.root, index: 2 });
        assert!(matches!(hit_test(&t, &rects, 10, 10), Hit::Leaf { .. }));
    }

    #[test]
    fn hidden_tabs_cannot_be_clicked() {
        let (mut t, a) = Tree::with_leaf(leaf("a"));
        let b = t.split(a, Layout::SplitH, leaf("b")).unwrap();
        t.retype(a, Layout::Tabbed);
        t.focus(b);
        let rects = t.layout(Rect::new(0, 0, 80, 24));
        // Everything below the strip belongs to b, the visible tab.
        match hit_test(&t, &rects, 40, 12) {
            Hit::Leaf { id, .. } => assert_eq!(id, b),
            other => panic!("expected the visible tab, got {other:?}"),
        }
    }

    #[test]
    fn a_click_outside_everything_hits_nothing() {
        let (t, _a, _b, rects) = side_by_side();
        assert_eq!(hit_test(&t, &rects, 200, 200), Hit::None);
    }

    #[test]
    fn tab_spans_pack_from_the_left_and_keep_the_open_one_whole() {
        let (mut t, a) = Tree::with_leaf(leaf("alpha"));
        let b = t.split(a, Layout::SplitH, leaf("beta")).unwrap();
        let c = t.split(b, Layout::SplitH, leaf("gamma")).unwrap();
        t.retype(a, Layout::Tabbed);
        let root = t.root;

        // Room for all three: each is its name plus its marker and a space,
        // with three columns of separator between them.
        let line = Rect::new(0, 0, 80, 1);
        let spans = t.tab_spans(root, line);
        assert_eq!(spans.iter().map(|s| s.width).collect::<Vec<_>>(), vec![7, 6, 7]);
        assert_eq!(spans.iter().map(|s| s.x).collect::<Vec<_>>(), vec![0, 10, 19]);
        // In order, no overlaps, nothing past the end.
        for pair in spans.windows(2) {
            assert!(pair[0].right() <= pair[1].x, "{spans:?}");
        }
        assert!(spans.iter().all(|s| s.right() <= line.right()), "{spans:?}");

        // Too narrow for all of them: the strip scrolls just far enough that
        // the open one is whole, rather than cutting off the one in use.
        t.focus(c);
        let narrow = Rect::new(0, 0, 12, 1);
        let spans = t.tab_spans(root, narrow);
        assert_eq!(spans[2].width, 7, "the open tab is never the one cut: {spans:?}");
        assert!(spans[2].right() <= narrow.right(), "{spans:?}");
        assert_eq!(spans[0].width, 0, "the one scrolled off keeps no columns");
    }

    #[test]
    fn drop_zones_follow_the_outer_thirds() {
        let r = Rect::new(0, 0, 30, 30);
        assert_eq!(zone_at(r, 1, 15), Zone::Left);
        assert_eq!(zone_at(r, 28, 15), Zone::Right);
        assert_eq!(zone_at(r, 15, 1), Zone::Top);
        assert_eq!(zone_at(r, 15, 28), Zone::Bottom);
        assert_eq!(zone_at(r, 15, 15), Zone::Center);
    }

    #[test]
    fn drop_zones_resolve_corners_to_one_edge() {
        // A corner is in both an outer third horizontally and vertically; it
        // has to pick one, and pick the same one every time.
        let r = Rect::new(0, 0, 30, 30);
        let corner = zone_at(r, 0, 0);
        assert!(matches!(corner, Zone::Left | Zone::Top));
        assert_eq!(zone_at(r, 0, 0), corner, "the same point must not flicker");
        // A wide, short pane resolves its corner to the vertical edge, because
        // the pointer is proportionally closer to the top than to the side.
        let wide = Rect::new(0, 0, 120, 9);
        assert_eq!(zone_at(wide, 2, 0), Zone::Top);
    }

    #[test]
    fn zones_map_to_the_tree_operation_they_imply() {
        assert_eq!(Zone::Left.as_split(), Some((Layout::SplitH, false)));
        assert_eq!(Zone::Right.as_split(), Some((Layout::SplitH, true)));
        assert_eq!(Zone::Top.as_split(), Some((Layout::SplitV, false)));
        assert_eq!(Zone::Bottom.as_split(), Some((Layout::SplitV, true)));
        assert_eq!(Zone::Center.as_split(), None);
    }

    #[test]
    fn preview_rects_stay_inside_the_target() {
        let r = Rect::new(10, 5, 40, 20);
        for zone in [Zone::Left, Zone::Right, Zone::Top, Zone::Bottom, Zone::Center] {
            let p = preview_rect(r, zone);
            assert!(p.x >= r.x && p.y >= r.y, "{zone:?} -> {p:?}");
            assert!(p.x + p.width <= r.x + r.width, "{zone:?} -> {p:?}");
            assert!(p.y + p.height <= r.y + r.height, "{zone:?} -> {p:?}");
            assert!(p.width > 0 && p.height > 0);
        }
        assert_eq!(preview_rect(r, Zone::Right).x, 30);
        assert_eq!(preview_rect(r, Zone::Bottom).y, 15);
    }

    #[test]
    fn a_border_drag_maps_the_pointer_to_a_share_of_the_pair() {
        let first = Rect::new(0, 0, 50, 40);
        let second = Rect::new(50, 0, 50, 40);
        assert!((pair_share(first, second, Axis::Horizontal, 50, 20) - 0.5).abs() < 0.02);
        assert!((pair_share(first, second, Axis::Horizontal, 25, 20) - 0.25).abs() < 0.02);
        // Dragging past either end clamps instead of inverting the panes.
        assert!(pair_share(first, second, Axis::Horizontal, 0, 20) > 0.0);
        assert!(pair_share(first, second, Axis::Horizontal, 500, 20) < 1.0);
        let top = Rect::new(0, 0, 80, 10);
        let bottom = Rect::new(0, 10, 80, 30);
        assert!((pair_share(top, bottom, Axis::Vertical, 40, 20) - 0.5).abs() < 0.02);
    }

    #[test]
    fn a_pair_drag_in_a_three_way_split_only_moves_that_boundary() {
        // The share is relative to the two panes involved, so the third pane's
        // width is not part of the arithmetic at all.
        let first = Rect::new(0, 0, 20, 40);
        let second = Rect::new(20, 0, 20, 40);
        let share = pair_share(first, second, Axis::Horizontal, 30, 5);
        assert!((share - 0.75).abs() < 0.03, "share was {share}");
    }
}
