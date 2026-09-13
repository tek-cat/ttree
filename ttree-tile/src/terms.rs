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
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use ttree_core::control_mode::OutputSink;
use ttree_core::input::Osc52Relay;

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
    fn feed(&mut self, data: &[u8]) {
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

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let screen = self.parser.screen();
        if screen.size() == (rows.max(MIN_SCREEN), cols.max(MIN_SCREEN)) {
            return;
        }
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
        // Held bytes and an open update belonged to the screen just replaced.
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
    wake: Mutex<Option<Arc<Wake>>>,
}

impl Default for Terms {
    fn default() -> Self {
        Terms {
            terms: RwLock::new(HashMap::new()),
            writes: AtomicU64::new(0),
            paused: Mutex::new(Vec::new()),
            clipboard_out: Box::new(Osc52Relay::emit),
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

    /// Wake this loop when output arrives.
    pub fn set_wake(&self, wake: Arc<Wake>) {
        if let Ok(mut slot) = self.wake.lock() {
            *slot = Some(wake);
        }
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
}

impl OutputSink for Terms {
    fn output(&self, pane: &str, data: &[u8]) {
        // A pane with no leaf (a window someone else added to the session) is
        // dropped rather than buffered: it has nowhere to be drawn.
        if let Some(term) = self.get(pane) {
            if let Ok(mut term) = term.lock() {
                term.clipboard.feed_with(data, &mut |payload| (self.clipboard_out)(payload));
                term.feed(data);
                term.paused = false;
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
