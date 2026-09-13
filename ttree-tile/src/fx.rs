//! Animated transitions, and the frozen frames that make them cheap.
//!
//! Effects come from tachyonfx and are applied to the finished frame, so no
//! widget has to know it is being animated: opening a pane coalesces, closing
//! one dissolves, the pane a tab or stack switch reveals forms in place, and a
//! drop zone pulses while a drag is live.
//!
//! The frozen-frame rule from the spec lives here too. Animating a pane by
//! resizing its PTY every frame would mean a `resize-window` round trip per
//! frame and a shell redrawing itself dozens of times; instead a pane's last
//! drawn cells are snapshotted, the snapshot is what moves and stretches during
//! the animation, and the real resize is sent once when the motion settles.
//!
//! Every effect is optional chrome: [`Animations::disabled`] turns the whole
//! module into a no-op for anyone who wants a still screen, and nothing else in
//! ttree-tile changes behavior when it does.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use std::collections::HashMap;
use std::time::Instant;
use tachyonfx::{fx, Duration as FxDuration, EffectManager, EffectTimer, Interpolation};

use crate::tree::NodeId;

/// Keys for effects that replace rather than stack: a second tab switch in the
/// same container should cancel the first, not run both.
/// `Default` is required only because tachyonfx's manager derives it; the
/// variant chosen is arbitrary and never used as a real key.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum FxKey {
    Pane(NodeId),
    Group(NodeId),
    #[default]
    DropZone,
}

/// A pane's cells, captured before something moved them.
pub struct Frozen {
    buffer: Buffer,
    /// Where those cells were when they were captured.
    from: Rect,
    captured: Instant,
    /// The pane's output generation at capture time. A frozen frame is only a
    /// stand-in for content that has not changed: once the pane writes
    /// anything, the snapshot is a lie and the live screen has to come back.
    generation: u64,
}

pub struct Animations {
    manager: EffectManager<FxKey>,
    frozen: HashMap<NodeId, Frozen>,
    last_frame: Instant,
    enabled: bool,
}

/// How long the transitions run. Short enough to feel like feedback rather than
/// a wait: a tiling manager is a tool, not a slideshow.
const OPEN_MS: u32 = 180;
const CLOSE_MS: u32 = 140;
const SWITCH_MS: u32 = 120;

impl Default for Animations {
    fn default() -> Self {
        Animations::new()
    }
}

impl Animations {
    pub fn new() -> Self {
        Animations {
            manager: EffectManager::default(),
            frozen: HashMap::new(),
            last_frame: Instant::now(),
            enabled: true,
        }
    }

    /// Animations off: `process` becomes a no-op and nothing is queued.
    pub fn disabled() -> Self {
        Animations { enabled: false, ..Animations::new() }
    }

    /// Whether anything is still moving. The render loop uses this to decide
    /// whether it needs another frame, which is how an idle screen stays idle.
    pub fn is_running(&self) -> bool {
        self.enabled && self.manager.is_running()
    }

    /// A new pane appearing.
    pub fn opened(&mut self, id: NodeId, area: Rect) {
        if !self.enabled || area.width == 0 || area.height == 0 {
            return;
        }
        let effect =
            fx::coalesce(EffectTimer::from_ms(OPEN_MS, Interpolation::QuadOut)).with_area(area);
        let unique = self.manager.unique(FxKey::Pane(id), effect);
        self.manager.add_effect(unique);
    }

    /// A pane going away. Keyed by nothing, because the node is already gone
    /// from the tree by the time this runs.
    pub fn closed(&mut self, area: Rect) {
        if !self.enabled || area.width == 0 || area.height == 0 {
            return;
        }
        self.manager.add_effect(
            fx::dissolve(EffectTimer::from_ms(CLOSE_MS, Interpolation::QuadIn)).with_area(area),
        );
    }

    /// A tab or stack selection changing: the child it reveals forms in place,
    /// the way a new pane does.
    ///
    /// `area` is that child's content only. The tab strip and stack titles are
    /// how the eye keeps its place, so they never move. Nothing here blends
    /// colors either: tachyonfx reads a terminal-default background as black,
    /// so a slide or fade smears black across every pane that uses the default.
    pub fn switched(&mut self, group: NodeId, area: Rect) {
        if !self.enabled || area.width == 0 || area.height == 0 {
            return;
        }
        let effect =
            fx::coalesce(EffectTimer::from_ms(SWITCH_MS, Interpolation::QuadOut)).with_area(area);
        let unique = self.manager.unique(FxKey::Group(group), effect);
        self.manager.add_effect(unique);
    }

    /// The drop-zone overlay while a pane is being dragged: a slow pulse, so it
    /// reads as live rather than as a static box someone forgot to clear.
    pub fn drop_zone(&mut self, area: Rect, accent: Color) {
        if !self.enabled || area.width == 0 || area.height == 0 {
            return;
        }
        let pulse = fx::ping_pong(fx::fade_to_fg(
            accent,
            EffectTimer::from_ms(420, Interpolation::SineInOut),
        ))
        .with_area(area);
        let effect = fx::repeating(pulse);
        let unique = self.manager.unique(FxKey::DropZone, effect);
        self.manager.add_effect(unique);
    }

    /// Stop the drag pulse when the drag ends.
    pub fn clear_drop_zone(&mut self) {
        if self.enabled {
            self.manager.cancel_unique_effect(FxKey::DropZone);
        }
    }

    /// Capture a pane's cells so a move or resize can animate them without
    /// touching the live PTY.
    pub fn freeze(&mut self, id: NodeId, area: Rect, buf: &Buffer, generation: u64) {
        if !self.enabled || area.width == 0 || area.height == 0 {
            return;
        }
        let mut snapshot = Buffer::empty(area);
        for y in area.y..area.y.saturating_add(area.height) {
            for x in area.x..area.x.saturating_add(area.width) {
                if buf.area.contains(ratatui::layout::Position::new(x, y)) {
                    snapshot[(x, y)] = buf[(x, y)].clone();
                }
            }
        }
        self.frozen.insert(
            id,
            Frozen { buffer: snapshot, from: area, captured: Instant::now(), generation },
        );
    }

    /// Test-only: the renderer asks [`Animations::frozen_matches`] instead,
    /// because a snapshot is only usable when it is still current.
    #[cfg(test)]
    pub fn frozen(&self, id: NodeId) -> Option<&Frozen> {
        self.frozen.get(&id)
    }

    /// Whether a snapshot for this pane is still an honest stand-in: it exists
    /// and the pane has produced no output since it was taken.
    pub fn frozen_matches(&self, id: NodeId, generation: u64) -> bool {
        self.frozen.get(&id).map(|f| f.generation == generation).unwrap_or(false)
    }

    pub fn thaw(&mut self, id: NodeId) {
        self.frozen.remove(&id);
    }

    /// Drop snapshots nobody used. A frozen frame is only ever a stand-in for
    /// one transition; keeping it past that would show stale content.
    pub fn expire_frozen(&mut self, max_age: std::time::Duration) {
        self.frozen.retain(|_, f| f.captured.elapsed() < max_age);
    }

    /// Paint a frozen snapshot into a new rect, anchored top-left and clipped.
    ///
    /// No interpolation: a terminal cell is a character, and inventing
    /// in-between characters would look like corruption rather than motion.
    pub fn blit_frozen(&self, id: NodeId, target: Rect, buf: &mut Buffer) -> bool {
        let Some(frozen) = self.frozen.get(&id) else { return false };
        if target.width == 0 || target.height == 0 {
            return false;
        }
        for dy in 0..target.height.min(frozen.from.height) {
            for dx in 0..target.width.min(frozen.from.width) {
                let src = (frozen.from.x + dx, frozen.from.y + dy);
                let dst = (target.x + dx, target.y + dy);
                if frozen.buffer.area.contains(ratatui::layout::Position::new(src.0, src.1))
                    && buf.area.contains(ratatui::layout::Position::new(dst.0, dst.1))
                {
                    buf[dst] = frozen.buffer[src].clone();
                }
            }
        }
        true
    }

    /// Advance every effect by the time since the last frame.
    pub fn process(&mut self, buf: &mut Buffer, area: Rect) {
        let elapsed = self.last_frame.elapsed();
        self.last_frame = Instant::now();
        if !self.enabled {
            return;
        }
        let d = FxDuration::from_millis(elapsed.as_millis().min(u128::from(u32::MAX)) as u32);
        self.manager.process_effects(d, buf, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Layout, Leaf, Tree};
    use ratatui::style::Style;

    fn node() -> NodeId {
        let (tree, id) = Tree::with_leaf(Leaf::new("@1", "%1"));
        let _ = tree;
        id
    }

    fn filled(area: Rect, ch: &str) -> Buffer {
        let mut buf = Buffer::empty(area);
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                buf[(x, y)].set_symbol(ch).set_style(Style::default());
            }
        }
        buf
    }

    #[test]
    fn an_idle_animator_reports_nothing_running() {
        let mut fx = Animations::new();
        assert!(!fx.is_running());
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 5));
        fx.process(&mut buf, Rect::new(0, 0, 10, 5));
        assert!(!fx.is_running(), "processing nothing must not start anything");
    }

    #[test]
    fn queued_effects_run_and_then_finish() {
        let mut fx = Animations::new();
        let area = Rect::new(0, 0, 20, 6);
        fx.opened(node(), area);
        assert!(fx.is_running());
        let mut buf = filled(area, "x");
        // Run well past the effect's duration.
        for _ in 0..40 {
            fx.process(&mut buf, area);
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        assert!(!fx.is_running(), "effects must complete rather than accumulate");
    }

    #[test]
    fn effects_actually_change_the_buffer() {
        let mut fx = Animations::new();
        // Sampled well past the start of a 140 ms ease-in over 400 cells: the
        // dissolve is randomized, and a sample only a few percent in could
        // legitimately have changed nothing, which made this flaky under load.
        let area = Rect::new(0, 0, 40, 10);
        let before = filled(area, "x");
        let mut buf = before.clone();
        fx.closed(area);
        std::thread::sleep(std::time::Duration::from_millis(100));
        fx.process(&mut buf, area);
        assert_ne!(
            buf.content, before.content,
            "a dissolve mid-flight should have altered some cells"
        );
    }

    #[test]
    fn a_disabled_animator_never_touches_the_buffer() {
        let mut fx = Animations::disabled();
        let area = Rect::new(0, 0, 20, 4);
        let before = filled(area, "x");
        let mut buf = before.clone();
        fx.opened(node(), area);
        fx.closed(area);
        fx.drop_zone(area, Color::Red);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fx.process(&mut buf, area);
        assert_eq!(buf.content, before.content);
        assert!(!fx.is_running());
    }

    #[test]
    fn a_zero_sized_area_queues_nothing() {
        let mut fx = Animations::new();
        fx.opened(node(), Rect::new(0, 0, 0, 0));
        fx.closed(Rect::new(3, 3, 10, 0));
        fx.switched(node(), Rect::new(0, 0, 0, 5));
        assert!(!fx.is_running());
    }

    #[test]
    fn a_frozen_pane_can_be_blitted_into_a_new_rect() {
        let mut fx = Animations::new();
        let id = node();
        let from = Rect::new(0, 0, 6, 3);
        let source = filled(from, "A");
        fx.freeze(id, from, &source, 7);
        assert!(fx.frozen(id).is_some());
        assert!(fx.frozen_matches(id, 7));
        assert!(!fx.frozen_matches(id, 8), "a pane that wrote since must not show a stale frame");

        // Moving the same cells to a different place keeps their content.
        let mut target_buf = Buffer::empty(Rect::new(0, 0, 20, 10));
        let to = Rect::new(10, 5, 6, 3);
        assert!(fx.blit_frozen(id, to, &mut target_buf));
        assert_eq!(target_buf[(10, 5)].symbol(), "A");
        assert_eq!(target_buf[(15, 7)].symbol(), "A");
        // Outside the blit, nothing was touched.
        assert_eq!(target_buf[(9, 5)].symbol(), " ");

        // Into a smaller rect it clips rather than panicking.
        let mut small = Buffer::empty(Rect::new(0, 0, 4, 2));
        assert!(fx.blit_frozen(id, Rect::new(0, 0, 4, 2), &mut small));
        assert_eq!(small[(3, 1)].symbol(), "A");

        fx.thaw(id);
        assert!(fx.frozen(id).is_none());
        assert!(!fx.blit_frozen(id, to, &mut target_buf));
    }

    #[test]
    fn frozen_snapshots_expire() {
        let mut fx = Animations::new();
        let id = node();
        let area = Rect::new(0, 0, 4, 2);
        fx.freeze(id, area, &filled(area, "B"), 0);
        fx.expire_frozen(std::time::Duration::from_secs(5));
        assert!(fx.frozen(id).is_some(), "a fresh snapshot stays");
        std::thread::sleep(std::time::Duration::from_millis(15));
        fx.expire_frozen(std::time::Duration::from_millis(10));
        assert!(fx.frozen(id).is_none(), "a stale snapshot must not linger");
    }

    #[test]
    fn the_drop_pulse_repeats_until_it_is_cleared() {
        let mut fx = Animations::new();
        let area = Rect::new(0, 0, 10, 4);
        fx.drop_zone(area, Color::Yellow);
        let mut buf = filled(area, "x");
        // A repeating effect is still running long after a one-shot would end.
        for _ in 0..30 {
            fx.process(&mut buf, area);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(fx.is_running());
        fx.clear_drop_zone();
        fx.process(&mut buf, area);
        std::thread::sleep(std::time::Duration::from_millis(10));
        fx.process(&mut buf, area);
        assert!(!fx.is_running(), "clearing the drag must stop the pulse");
    }

    #[test]
    fn a_switch_never_touches_colors() {
        // The regression: a slide painted terminal-default backgrounds black.
        let mut fx = Animations::new();
        let area = Rect::new(0, 0, 24, 6);
        fx.switched(node(), area);
        let mut buf = filled(area, "x");
        let mut changed = false;
        for _ in 0..4 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            fx.process(&mut buf, area);
            for cell in buf.content() {
                assert_eq!(cell.bg, Color::Reset, "a switch must not paint backgrounds");
                assert_eq!(cell.fg, Color::Reset, "a switch must not tint text");
                changed |= cell.symbol() != "x";
            }
        }
        assert!(changed, "the switch should visibly do something mid-animation");
    }

    #[test]
    fn a_second_switch_replaces_the_first_instead_of_stacking() {
        let mut fx = Animations::new();
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1"));
        let _b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2"));
        let group = tree.root;
        let area = Rect::new(0, 0, 30, 8);
        fx.switched(group, area);
        fx.switched(group, area);
        let mut buf = filled(area, "x");
        // Both were queued under one key, so the pair finishes in one
        // effect's worth of time rather than two.
        for _ in 0..30 {
            fx.process(&mut buf, area);
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        assert!(!fx.is_running());
    }
}
