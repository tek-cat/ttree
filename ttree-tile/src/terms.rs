//! Per-leaf terminal screens, keyed by tmux pane id.
//!
//! This is the side table the tree docs refer to: the VT parser and its
//! `generation` counter live here instead of on `Leaf`, so the tree stays
//! serializable for the layout file and for the snapshot a second instance
//! receives over the socket.
//!
//! It is also the [`OutputSink`] the control client writes into. `%output`
//! arrives on the reader task and is parsed straight into the matching screen
//! with no intermediate queue, which is what keeps a burst of output from
//! turning into unbounded memory (see the throughput note on
//! [`ttree_core::control_mode::OutputSink`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};
use ttree_core::charset::Charsets;
use ttree_core::control_mode::OutputSink;
use ttree_core::input::Osc52Relay;

use crate::graphics::{self, Pool, Scanner};

/// The one thing the render loop waits on.
///
/// Pane output, tmux notifications and follower requests all arrive on other
/// tasks and all mean the same thing to the loop: there is something to do.
/// Collapsing them into a single wake-up is what lets the loop block outright
/// when nothing is happening, instead of polling on a timer, which is the
/// spec's "zero work on an idle tick" taken literally.
#[derive(Default)]
pub struct Wake {
    notify: tokio::sync::Notify,
}

impl Wake {
    pub fn new() -> Arc<Self> {
        Arc::new(Wake::default())
    }

    /// Cheap and coalescing: a permit is stored, so a hundred thousand writes
    /// a second still wake the loop once.
    pub fn notify(&self) {
        self.notify.notify_one();
    }

    pub async fn wait(&self) {
        self.notify.notified().await;
    }
}

/// The smallest screen a pane is parsed at.
///
/// vt100 0.16 underflows in `Grid::col_wrap` when a wrap scrolls a one-row
/// screen, which panics the reader task and freezes every pane. Panes get a
/// placeholder screen before their first layout (a respawned pane's rect is
/// still empty), so a shell prompt alone was enough to hit it.
const MIN_SCREEN: u16 = 2;

/// One leaf's screen.
pub struct LeafTerm {
    pub parser: vt100::Parser,
    /// Bumped every time bytes are fed in. The renderer compares this against
    /// what it last drew, so a screen nobody wrote to is not re-blitted.
    pub generation: u64,
    /// Set when tmux paused this pane for flow control, cleared when it
    /// resumes. Shown as a hint in the leaf's chrome.
    pub paused: bool,
    sync: SyncScan,
    /// Output inside an open synchronized update, not yet parsed.
    held: Vec<u8>,
    /// When the open update began, or None when there is none.
    held_since: Option<Instant>,
    /// Clipboard escapes seen in this pane's output are re-emitted to the
    /// terminal ttree-tile is running in, so copying inside a tiled pane
    /// reaches the user's real clipboard. vt100 drops OSC 52, so it has to be
    /// scanned for before the bytes go into the parser, exactly as ttree's
    /// preview does. One per pane: a single shared scanner let another pane's
    /// output land inside a copy split across chunks, and a bell there ended
    /// the copy early with the wrong text.
    clipboard: Osc52Relay,
    /// DEC line drawing, translated on the way in. vt100 implements no
    /// character sets, so an ncurses program's box came out as the letters
    /// `lqqk` / `mqqj` / `x` spilling over the pane's own frame. See
    /// [`ttree_core::charset`].
    charsets: Charsets,
    /// Images, taken out on the way in: vt100 drops them, and only the cells
    /// that show them belong on the screen. See [`crate::graphics`].
    graphics: Scanner,
    /// The pane scrolled back into its tmux history, drawn instead of the live
    /// screen while it is open. See [`crate::history`].
    history: Option<History>,
}

/// A pane scrolled back into its tmux history.
///
/// A parser of its own, so the live screen keeps taking the pane's output
/// underneath while this is on screen and nothing is missed or disturbed:
/// leaving shows the live screen as it is by then.
struct History {
    /// Lines back from the live screen. Never 0 once filled: coming back to 0
    /// drops the view.
    offset: u32,
    /// A capture is out for this pane.
    pending: bool,
    /// The first capture has come back; until then the live screen shows.
    filled: bool,
    parser: vt100::Parser,
}

impl History {
    fn new(rows: u16, cols: u16) -> Self {
        History {
            offset: 0,
            pending: false,
            filled: false,
            parser: vt100::Parser::new(rows.max(MIN_SCREEN), cols.max(MIN_SCREEN), 0),
        }
    }

    /// Draw a capture of the view at `offset`, at the size it was read for.
    fn fill(&mut self, offset: u32, rows: u16, cols: u16, bytes: &[u8]) {
        let mut parser = vt100::Parser::new(rows.max(MIN_SCREEN), cols.max(MIN_SCREEN), 0);
        parser.process(bytes);
        self.parser = parser;
        self.offset = offset;
        self.pending = false;
        self.filled = true;
    }
}

/// How long an open synchronized update may hold a pane's output back before
/// it is drawn anyway, so a program that never closes one cannot freeze its
/// pane.
pub const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

/// Past this much held output, draw as it comes rather than keep buffering.
const SYNC_MAX: usize = 1 << 20;

/// Finds `\e[?2026h` (begin synchronized update) and `\e[?2026l` (end) in a
/// byte stream whose chunks can split them anywhere.
#[derive(Default)]
struct SyncScan {
    matched: usize,
}

impl SyncScan {
    const INTRO: &'static [u8] = b"\x1b[?2026";

    /// Some(true) when a begin marker ends at this byte, Some(false) for an end.
    fn step(&mut self, b: u8) -> Option<bool> {
        if self.matched == Self::INTRO.len() {
            self.matched = 0;
            match b {
                b'h' => return Some(true),
                b'l' => return Some(false),
                _ => {}
            }
        } else if b == Self::INTRO[self.matched] {
            self.matched += 1;
            return None;
        }
        self.matched = usize::from(b == Self::INTRO[0]);
        None
    }
}

impl LeafTerm {
    fn new(rows: u16, cols: u16) -> Self {
        // No scrollback: the scrollback that matters lives in tmux, which is
        // still the terminal engine here, and a per-leaf copy of it would
        // multiply memory by the number of leaves for nothing.
        LeafTerm {
            parser: vt100::Parser::new(rows.max(MIN_SCREEN), cols.max(MIN_SCREEN), 0),
            generation: 0,
            paused: false,
            sync: SyncScan::default(),
            held: Vec::new(),
            held_since: None,
            clipboard: Osc52Relay::default(),
            charsets: Charsets::default(),
            graphics: Scanner::default(),
            history: None,
        }
    }

    /// Parse output, holding back whatever is inside a synchronized update.
    ///
    /// Programs such as Claude Code wrap each redraw in `?2026h` ... `?2026l`
    /// so a terminal never shows a half-drawn frame. vt100 does not know the
    /// mode, and a frame drawn mid-update shows rows already erased but not yet
    /// rewritten, with the cursor at the write position instead of the input.
    /// Holding the bytes rather than a copy of the screen keeps this as cheap
    /// as the output itself.
    ///
    /// Returns the image commands that were in it, for the terminal.
    fn feed(&mut self, data: &[u8]) -> Vec<graphics::Command> {
        let mut images = Vec::new();
        let data = self.graphics.feed(data, &mut images);
        // Line drawing first, so everything below - the synchronized-update
        // scan and the parser - sees the characters the program meant.
        let translated = self.charsets.translate(&data);
        let data: &[u8] = &translated;
        let mut start = 0;
        for (i, &b) in data.iter().enumerate() {
            match self.sync.step(b) {
                Some(true) if self.held_since.is_none() => {
                    self.parser.process(&data[start..=i]);
                    self.held_since = Some(Instant::now());
                    start = i + 1;
                }
                Some(false) if self.held_since.is_some() => {
                    self.held.extend_from_slice(&data[start..=i]);
                    self.release();
                    start = i + 1;
                }
                _ => {}
            }
        }
        let rest = &data[start..];
        if self.held_since.is_some() {
            self.held.extend_from_slice(rest);
            if self.held.len() > SYNC_MAX {
                self.release();
            }
        } else {
            self.parser.process(rest);
        }
        self.generation += 1;
        images
    }

    /// Parse everything held and close the update.
    fn release(&mut self) {
        let held = std::mem::take(&mut self.held);
        self.parser.process(&held);
        // Keep the allocation: a busy program opens an update every frame.
        self.held = held;
        self.held.clear();
        self.held_since = None;
    }

    /// Draw an update that has been open too long. Returns whether it did.
    fn release_if_expired(&mut self, now: Instant) -> bool {
        match self.held_since {
            Some(since) if now.duration_since(since) >= SYNC_TIMEOUT => {
                self.release();
                self.generation += 1;
                true
            }
            _ => false,
        }
    }

    /// The screen to draw: the history view while one is on screen, otherwise
    /// the live one.
    pub fn shown(&self) -> &vt100::Screen {
        match self.history.as_ref().filter(|h| h.filled) {
            Some(view) => view.parser.screen(),
            None => self.parser.screen(),
        }
    }

    /// How far back this pane is scrolled, when its history view is on screen.
    pub fn history_offset(&self) -> Option<u32> {
        self.history.as_ref().filter(|h| h.filled).map(|h| h.offset)
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let screen = self.parser.screen();
        if screen.size() == (rows.max(MIN_SCREEN), cols.max(MIN_SCREEN)) {
            return;
        }
        // The history view's lines were captured for the old width.
        self.history = None;
        // Held output was laid out for the old size; let it land first.
        if self.held_since.is_some() {
            self.release();
        }
        self.parser.screen_mut().set_size(rows.max(MIN_SCREEN), cols.max(MIN_SCREEN));
        self.generation += 1;
    }

    /// Start over from `screen`, a whole screen drawn at `rows` x `cols`,
    /// then keep the size this pane's screen already had: the engine chose it,
    /// and a resize tmux has not applied yet may already be on its way, so
    /// output after this is laid out for that size, not the captured one.
    fn reset(&mut self, rows: u16, cols: u16, screen: &[u8]) {
        let size = self.parser.screen().size();
        let mut parser = vt100::Parser::new(rows.max(MIN_SCREEN), cols.max(MIN_SCREEN), 0);
        parser.process(screen);
        if parser.screen().size() != size {
            parser.screen_mut().set_size(size.0, size.1);
        }
        self.parser = parser;
        // A reseed follows a reconnect or a pane change, and a history capture
        // that was out went with the old connection: keeping the view would
        // leave the pane waiting for a reply that never comes.
        self.history = None;
        // Held bytes and an open update belonged to the screen just replaced.
        // The designated character set is not one of them: it belongs to the
        // program, which a reseed does not restart, and nothing re-announces
        // it. Clearing it here left an ncurses program that had designated
        // graphics once, long ago, drawing `lqqk` as letters again for the
        // rest of its life. The capture itself never passes through the
        // translation, so it cannot be confused by a designation either.
        self.sync = SyncScan::default();
        self.held.clear();
        self.held_since = None;
        self.generation += 1;
    }
}

/// Where a finished clipboard write goes: the terminal ttree-tile is running
/// in, or a test's collector.
pub type ClipboardOut = Box<dyn Fn(&[u8]) + Send + Sync>;

/// The pane-keyed table of screens.
pub struct Terms {
    terms: RwLock<HashMap<String, Arc<Mutex<LeafTerm>>>>,
    /// Total bytes written across all panes, so the render loop can tell
    /// "something arrived" from "nothing arrived" with one atomic read instead
    /// of locking every screen.
    writes: AtomicU64,
    /// Panes tmux paused for flow control, for the engine to resume.
    paused: Mutex<Vec<String>>,
    /// Where a complete clipboard write from any pane goes: the real terminal,
    /// or a test.
    clipboard_out: ClipboardOut,
    /// The images every pane has sent, for the terminal this draws on. Each
    /// instance has its own, since a follower's terminal is another one.
    images: Mutex<Pool>,
    wake: Mutex<Option<Arc<Wake>>>,
}

impl Default for Terms {
    fn default() -> Self {
        Terms {
            terms: RwLock::new(HashMap::new()),
            writes: AtomicU64::new(0),
            paused: Mutex::new(Vec::new()),
            clipboard_out: Box::new(Osc52Relay::emit),
            images: Mutex::new(Pool::new(false)),
            wake: Mutex::new(None),
        }
    }
}

impl Terms {
    pub fn new() -> Arc<Self> {
        Arc::new(Terms::default())
    }

    /// A table whose clipboard writes go to `out` instead of the terminal.
    pub fn with_clipboard(out: ClipboardOut) -> Arc<Self> {
        Arc::new(Terms { clipboard_out: out, ..Terms::default() })
    }

    /// Write a clipboard payload where a pane's own copies go: the terminal
    /// ttree-tile runs in, or a test's collector.
    pub fn copy_to_clipboard(&self, payload: &[u8]) {
        (self.clipboard_out)(payload);
    }

    /// Wake this loop when output arrives.
    pub fn set_wake(&self, wake: Arc<Wake>) {
        if let Ok(mut slot) = self.wake.lock() {
            *slot = Some(wake);
        }
    }

    /// A table whose panes' images go to a terminal that can draw them, when
    /// it can.
    pub fn with_images(supported: bool) -> Arc<Self> {
        Arc::new(Terms { images: Mutex::new(Pool::new(supported)), ..Terms::default() })
    }

    pub fn images(&self) -> MutexGuard<'_, Pool> {
        self.images.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Get or create the screen for a pane.
    pub fn ensure(&self, pane: &str, rows: u16, cols: u16) -> Arc<Mutex<LeafTerm>> {
        if let Some(t) = self.terms.read().ok().and_then(|m| m.get(pane).cloned()) {
            return t;
        }
        let term = Arc::new(Mutex::new(LeafTerm::new(rows, cols)));
        if let Ok(mut map) = self.terms.write() {
            map.entry(pane.to_string()).or_insert_with(|| term.clone()).clone()
        } else {
            term
        }
    }

    pub fn get(&self, pane: &str) -> Option<Arc<Mutex<LeafTerm>>> {
        self.terms.read().ok().and_then(|m| m.get(pane).cloned())
    }

    pub fn remove(&self, pane: &str) {
        if let Ok(mut map) = self.terms.write() {
            map.remove(pane);
        }
        self.images().remove_pane(pane);
    }

    /// Resize a pane's screen to match what tmux was told to make the window.
    pub fn resize(&self, pane: &str, rows: u16, cols: u16) {
        if let Some(t) = self.get(pane) {
            if let Ok(mut t) = t.lock() {
                t.resize(rows, cols);
            }
        }
    }

    /// A monotonically increasing count of writes. Equal across two ticks means
    /// no pane produced output, which combined with an empty dirty list is the
    /// spec's "do zero work on an idle tick".
    pub fn write_count(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }

    /// Panes tmux paused since the last call, drained.
    pub fn take_paused(&self) -> Vec<String> {
        self.paused.lock().map(|mut p| std::mem::take(&mut *p)).unwrap_or_default()
    }

    /// Draw every synchronized update that has been open longer than
    /// [`SYNC_TIMEOUT`]. Returns whether any screen changed.
    pub fn release_expired(&self) -> bool {
        let now = Instant::now();
        let Ok(map) = self.terms.read() else { return false };
        let mut any = false;
        for term in map.values() {
            if let Ok(mut term) = term.lock() {
                any |= term.release_if_expired(now);
            }
        }
        any
    }

    /// When the oldest open synchronized update times out, so an otherwise
    /// quiet loop wakes to draw it.
    pub fn sync_deadline(&self) -> Option<Instant> {
        let map = self.terms.read().ok()?;
        map.values()
            .filter_map(|t| t.lock().ok().and_then(|t| t.held_since))
            .min()
            .map(|since| since + SYNC_TIMEOUT)
    }

    fn wake_loop(&self) {
        if let Ok(wake) = self.wake.lock() {
            if let Some(wake) = wake.as_ref() {
                wake.notify();
            }
        }
    }

    /// The screen's generation, for the renderer's skip check.
    pub fn generation(&self, pane: &str) -> u64 {
        self.get(pane).and_then(|t| t.lock().ok().map(|t| t.generation)).unwrap_or(0)
    }

    /// Whether a history capture is already out for this pane.
    pub fn history_pending(&self, pane: &str) -> bool {
        self.get(pane)
            .and_then(|t| t.lock().ok().map(|t| t.history.as_ref().is_some_and(|h| h.pending)))
            .unwrap_or(false)
    }

    /// Scroll a pane's history view `lines` from where it is (positive going
    /// back), for a pane tmux says holds `history` lines, drawn at `rows` x
    /// `cols`.
    ///
    /// Returns the offset to capture, and marks the capture as out. `None`
    /// when there is nothing to ask tmux for: a capture is already out (one
    /// at a time, so a spun wheel cannot queue a hundred), the view is already
    /// as far as it goes, or it came back to the live screen, which drops it.
    pub fn aim_history(
        &self,
        pane: &str,
        lines: i32,
        history: u32,
        rows: u16,
        cols: u16,
    ) -> Option<u32> {
        let term = self.get(pane)?;
        let mut term = term.lock().ok()?;
        if term.history.as_ref().is_some_and(|h| h.pending) {
            return None;
        }
        let current = term.history.as_ref().map(|h| h.offset).unwrap_or(0);
        let next = crate::history::clamp_offset(current, lines, history);
        if next == 0 {
            // Everything the pane printed meanwhile is already on the live
            // screen, so dropping the view is all leaving takes.
            if term.history.take().is_some() {
                drop(term);
                self.writes.fetch_add(1, Ordering::Relaxed);
                self.wake_loop();
            }
            return None;
        }
        if next == current {
            return None;
        }
        let view = term.history.get_or_insert_with(|| History::new(rows, cols));
        view.pending = true;
        Some(next)
    }

    /// A history capture came back: `bytes` draws the whole view at `offset`,
    /// or is `None` when the capture failed, which puts the pane back on its
    /// live screen rather than leaving it waiting.
    pub fn fill_history(
        &self,
        pane: &str,
        offset: u32,
        rows: u16,
        cols: u16,
        bytes: Option<&[u8]>,
    ) {
        let Some(term) = self.get(pane) else { return };
        if let Ok(mut term) = term.lock() {
            match bytes {
                // A view closed while its capture was out stays closed.
                Some(bytes) => {
                    if let Some(view) = term.history.as_mut() {
                        view.fill(offset, rows, cols, bytes);
                    }
                }
                None => term.history = None,
            }
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.wake_loop();
    }

    /// Leave a pane's history view. Returns whether one was open.
    pub fn close_history(&self, pane: &str) -> bool {
        let Some(term) = self.get(pane) else { return false };
        let closed = term.lock().ok().and_then(|mut t| t.history.take()).is_some();
        if closed {
            self.writes.fetch_add(1, Ordering::Relaxed);
            self.wake_loop();
        }
        closed
    }

    /// How far back a pane is scrolled, when its history view is on screen.
    pub fn history_offset(&self, pane: &str) -> Option<u32> {
        self.get(pane).and_then(|t| t.lock().ok().and_then(|t| t.history_offset()))
    }
}

impl OutputSink for Terms {
    fn output(&self, pane: &str, data: &[u8]) {
        // A pane with no leaf (a window someone else added to the session) is
        // dropped rather than buffered: it has nowhere to be drawn.
        if let Some(term) = self.get(pane) {
            let mut images = Vec::new();
            if let Ok(mut term) = term.lock() {
                term.clipboard.feed_with(data, &mut |payload| (self.clipboard_out)(payload));
                images = term.feed(data);
                term.paused = false;
            }
            if !images.is_empty() {
                let mut pool = self.images();
                for command in images {
                    pool.apply(pane, command);
                }
            }
            self.writes.fetch_add(data.len() as u64, Ordering::Relaxed);
            self.wake_loop();
        }
    }

    fn reset(&self, pane: &str, rows: u16, cols: u16, screen: &[u8]) {
        // A pane closed before its seed came back stays closed.
        let Some(term) = self.get(pane) else { return };
        if let Ok(mut term) = term.lock() {
            term.reset(rows, cols, screen);
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.wake_loop();
    }

    fn paused(&self, pane: &str) {
        if let Some(term) = self.get(pane) {
            if let Ok(mut t) = term.lock() {
                t.paused = true;
            }
        }
        if let Ok(mut p) = self.paused.lock() {
            p.push(pane.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_lands_in_the_matching_pane_only() {
        let terms = Terms::new();
        terms.ensure("%1", 24, 80);
        terms.ensure("%2", 24, 80);
        terms.output("%1", b"hello");
        let t1 = terms.get("%1").unwrap();
        let screen = &t1.lock().unwrap().parser;
        assert!(screen.screen().contents().contains("hello"));
        let t2 = terms.get("%2").unwrap();
        assert_eq!(t2.lock().unwrap().parser.screen().contents().trim(), "");
    }

    #[test]
    fn a_reseed_keeps_the_character_set_the_program_designated() {
        // A program designates the graphics set once and then draws with it
        // for as long as it runs. A reconnect reseeds the screen but does not
        // restart the program, and nothing re-announces the designation, so
        // forgetting it here brought back the bug the translation exists for.
        let terms = Terms::new();
        terms.ensure("%1", 24, 80);
        terms.output("%1", b"\x1b(0");
        terms.reset("%1", 24, 80, b"seeded");

        terms.output("%1", b"lqqk");
        let term = terms.get("%1").unwrap();
        let screen = term.lock().unwrap().parser.screen().contents();
        assert!(screen.contains("\u{250c}\u{2500}\u{2500}\u{2510}"), "{screen:?}");
    }

    #[test]
    fn generation_tracks_writes_so_the_renderer_can_skip() {
        let terms = Terms::new();
        terms.ensure("%1", 24, 80);
        assert_eq!(terms.generation("%1"), 0);
        terms.output("%1", b"a");
        assert_eq!(terms.generation("%1"), 1);
        let before = terms.write_count();
        terms.output("%1", b"bcd");
        assert_eq!(terms.generation("%1"), 2);
        assert_eq!(terms.write_count(), before + 3);
        // Output for an unknown pane changes nothing at all.
        terms.output("%9", b"xyz");
        assert_eq!(terms.write_count(), before + 3);
    }

    #[test]
    fn resizing_is_a_no_op_when_the_size_already_matches() {
        let terms = Terms::new();
        terms.ensure("%1", 24, 80);
        terms.resize("%1", 24, 80);
        assert_eq!(terms.generation("%1"), 0, "an identical resize must not dirty the screen");
        terms.resize("%1", 10, 40);
        assert_eq!(terms.generation("%1"), 1);
        let t = terms.get("%1").unwrap();
        assert_eq!(t.lock().unwrap().parser.screen().size(), (10, 40));
    }

    #[test]
    fn pause_is_recorded_for_the_engine_to_resume() {
        let terms = Terms::new();
        terms.ensure("%1", 24, 80);
        terms.paused("%1");
        assert!(terms.get("%1").unwrap().lock().unwrap().paused);
        assert_eq!(terms.take_paused(), vec!["%1".to_string()]);
        assert!(terms.take_paused().is_empty(), "draining clears the list");
        // Output clears the paused flag, because it means tmux resumed us.
        terms.output("%1", b"x");
        assert!(!terms.get("%1").unwrap().lock().unwrap().paused);
    }

    #[tokio::test]
    async fn output_wakes_a_waiting_loop() {
        let terms = Terms::new();
        let wake = Wake::new();
        terms.set_wake(wake.clone());
        terms.ensure("%1", 5, 10);
        // The permit is stored, so a wait started after the write still
        // returns immediately: the loop can never sleep through output it has
        // not drained yet.
        terms.output("%1", b"x");
        tokio::time::timeout(std::time::Duration::from_millis(200), wake.wait())
            .await
            .expect("output should have woken the loop");
    }

    #[test]
    fn a_synchronized_update_is_shown_only_when_it_is_complete() {
        // Claude Code and other Ink apps wrap each redraw in `?2026h` ... `?2026l`.
        // Drawing the middle of one shows half-erased rows and the cursor at the
        // write position instead of the input.
        let terms = Terms::new();
        terms.ensure("%1", 4, 40);
        terms.output("%1", b"before");
        terms.output("%1", b"\r\x1b[2K\x1b[?2026hhalf");
        let shown = |terms: &Terms| {
            let t = terms.get("%1").unwrap();
            let t = t.lock().unwrap();
            t.parser.screen().contents()
        };
        assert!(
            !shown(&terms).contains("half"),
            "an open update must not be drawn: {:?}",
            shown(&terms)
        );
        terms.output("%1", b"-done\x1b[?20");
        assert!(!shown(&terms).contains("done"), "a marker split across chunks still holds");
        terms.output("%1", b"26l");
        assert_eq!(shown(&terms).trim(), "half-done");
    }

    #[test]
    fn an_update_that_never_closes_is_drawn_after_the_timeout() {
        let terms = Terms::new();
        terms.ensure("%1", 4, 40);
        assert!(terms.sync_deadline().is_none());
        terms.output("%1", b"\x1b[?2026hstuck");
        assert!(terms.sync_deadline().is_some(), "the loop has to wake for it");
        assert!(!terms.release_expired(), "not yet");
        std::thread::sleep(SYNC_TIMEOUT + Duration::from_millis(20));
        assert!(terms.release_expired());
        let t = terms.get("%1").unwrap();
        assert!(t.lock().unwrap().parser.screen().contents().contains("stuck"));
        drop(t);
        assert!(terms.sync_deadline().is_none());
    }

    #[test]
    fn two_frames_in_one_chunk_show_the_finished_one() {
        let terms = Terms::new();
        terms.ensure("%1", 4, 40);
        terms.output("%1", b"\x1b[?2026hone\x1b[?2026l\r\x1b[?2026htwo");
        let t = terms.get("%1").unwrap();
        let shown = t.lock().unwrap().parser.screen().contents();
        assert_eq!(shown.trim(), "one", "the second frame is still open");
    }

    #[test]
    fn text_that_wraps_on_a_one_row_screen_does_not_panic() {
        // vt100 0.16 underflows in `col_wrap` when a wrap scrolls a screen
        // with a single row, and the reader task dies with it. A pane is
        // given a placeholder screen before its first layout, so this is the
        // first thing a respawned shell's prompt did.
        let terms = Terms::new();
        terms.ensure("%1", 1, 1);
        terms.output("%1", b"user@host ~ $ ");
        terms.ensure("%2", 1, 80);
        terms.output("%2", &[b'x'; 200]);
        terms.ensure("%3", 0, 0);
        terms.resize("%3", 0, 0);
        terms.output("%3", "wide \u{754c}\u{754c} chars".as_bytes());
    }

    #[test]
    fn a_clipboard_write_split_across_chunks_survives_another_panes_output() {
        // One relay for every pane let a bell in another pane's output end a
        // copy half way, so the clipboard got the wrong text and the rest of
        // the copy was lost.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let terms = {
            let seen = seen.clone();
            Terms::with_clipboard(Box::new(move |payload: &[u8]| {
                seen.lock().unwrap().push(payload.to_vec());
            }))
        };
        terms.ensure("%1", 5, 20);
        terms.ensure("%2", 5, 20);
        terms.output("%1", b"\x1b]52;c;aGVs");
        terms.output("%2", b"prompt\x07");
        terms.output("%1", b"bG8=\x07");
        assert_eq!(*seen.lock().unwrap(), vec![b"c;aGVsbG8=".to_vec()]);
    }

    #[test]
    fn a_reset_replaces_the_screen_and_keeps_the_size_the_engine_chose() {
        let terms = Terms::new();
        let wake = Wake::new();
        terms.set_wake(wake.clone());
        terms.ensure("%1", 4, 30);
        terms.output("%1", b"stale\x1b[?2026hheld");
        let before = terms.generation("%1");
        let writes = terms.write_count();
        // Captured at tmux's size, which can differ from the parser's until
        // the next resize lands.
        terms.reset("%1", 3, 10, b"\x1b[1;1Hfresh");
        {
            let t = terms.get("%1").unwrap();
            let t = t.lock().unwrap();
            assert_eq!(t.parser.screen().contents().trim(), "fresh");
            assert_eq!(t.parser.screen().size(), (4, 30));
            assert!(t.generation > before);
        }
        assert!(terms.sync_deadline().is_none(), "held bytes belonged to the old screen");
        assert!(terms.write_count() > writes, "the loop has to notice and draw it");
        // Output after the reset lands on the new screen.
        terms.output("%1", b" and after");
        assert!(terms
            .get("%1")
            .unwrap()
            .lock()
            .unwrap()
            .parser
            .screen()
            .contents()
            .contains("fresh and after"));
        // A pane closed before its seed came back is not brought back.
        terms.reset("%9", 3, 10, b"ghost");
        assert!(terms.get("%9").is_none());
    }

    fn shown(terms: &Terms, pane: &str) -> String {
        terms.get(pane).unwrap().lock().unwrap().shown().contents()
    }

    #[test]
    fn a_history_view_is_drawn_in_place_of_the_live_screen_until_it_is_back_at_zero() {
        let terms = Terms::new();
        terms.ensure("%1", 3, 20);
        terms.output("%1", b"live");
        assert_eq!(terms.history_offset("%1"), None);

        // Nothing is shown until the capture comes back, and only one capture
        // may be out for a pane at a time.
        assert_eq!(terms.aim_history("%1", 3, 100, 3, 20), Some(3));
        assert!(terms.history_pending("%1"));
        assert_eq!(
            terms.aim_history("%1", 3, 100, 3, 20),
            None,
            "a second request while one is out"
        );
        assert_eq!(terms.history_offset("%1"), None);
        assert!(shown(&terms, "%1").contains("live"));

        let writes = terms.write_count();
        terms.fill_history("%1", 3, 3, 20, Some(b"\x1b[H\x1b[2JLINE-7"));
        assert!(terms.write_count() > writes, "the loop has to draw it");
        assert!(!terms.history_pending("%1"));
        assert_eq!(terms.history_offset("%1"), Some(3));
        assert_eq!(shown(&terms, "%1").trim(), "LINE-7");

        // Output keeps landing on the live screen underneath, untouched by the
        // view and not shown over it.
        terms.output("%1", b" and more");
        assert_eq!(shown(&terms, "%1").trim(), "LINE-7");
        let live = terms.get("%1").unwrap().lock().unwrap().parser.screen().contents();
        assert_eq!(live.trim(), "live and more");

        // Already at the oldest line: nothing to fetch.
        terms.fill_history("%1", 3, 3, 20, Some(b"LINE-7"));
        assert_eq!(terms.aim_history("%1", 3, 3, 3, 20), None);

        // Back down to zero drops the view, with no request, and the live
        // screen shows everything that arrived meanwhile.
        let writes = terms.write_count();
        assert_eq!(terms.aim_history("%1", -3, 100, 3, 20), None);
        assert_eq!(terms.history_offset("%1"), None);
        assert!(terms.write_count() > writes, "the loop has to draw the live screen again");
        assert_eq!(shown(&terms, "%1").trim(), "live and more");

        // A pane with no history never opens a view.
        assert_eq!(terms.aim_history("%1", 3, 0, 3, 20), None);
        assert_eq!(terms.history_offset("%1"), None);
    }

    #[test]
    fn a_failed_capture_a_close_a_resize_or_a_reseed_leave_the_history_view() {
        let open = |terms: &Terms| {
            terms.aim_history("%1", 3, 100, 3, 20);
            terms.fill_history("%1", 3, 3, 20, Some(b"LINE-7"));
            assert_eq!(terms.history_offset("%1"), Some(3));
        };
        let terms = Terms::new();
        terms.ensure("%1", 3, 20);

        // A capture that failed (the pane went away) is the live screen again,
        // and not stuck waiting for a reply that will never come.
        terms.aim_history("%1", 3, 100, 3, 20);
        terms.fill_history("%1", 3, 3, 20, None);
        assert_eq!(terms.history_offset("%1"), None);
        assert!(!terms.history_pending("%1"));

        open(&terms);
        assert!(terms.close_history("%1"));
        assert_eq!(terms.history_offset("%1"), None);
        assert!(!terms.close_history("%1"), "nothing left to close");

        // The lines were captured for the old width.
        open(&terms);
        terms.resize("%1", 5, 30);
        assert_eq!(terms.history_offset("%1"), None);

        // A reseed replaces the screen, and a reply that was out went with the
        // old connection.
        terms.aim_history("%1", 3, 100, 5, 30);
        terms.reset("%1", 5, 30, b"fresh");
        assert!(!terms.history_pending("%1"));
        assert_eq!(terms.aim_history("%1", 3, 100, 5, 30), Some(3), "scrolling works again");

        // Unknown panes have nothing to scroll.
        assert_eq!(terms.aim_history("%9", 3, 100, 3, 20), None);
        terms.fill_history("%9", 3, 3, 20, Some(b"ghost"));
        assert!(terms.get("%9").is_none());
    }

    #[test]
    fn removing_a_pane_drops_its_screen() {
        let terms = Terms::new();
        terms.ensure("%1", 24, 80);
        terms.remove("%1");
        assert!(terms.get("%1").is_none());
        terms.output("%1", b"x");
        assert_eq!(terms.write_count(), 0);
    }
}
