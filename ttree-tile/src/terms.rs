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
use ttree_core::control_mode::OutputSink;

/// One leaf's screen.
pub struct LeafTerm {
    pub parser: vt100::Parser,
    /// Bumped every time bytes are fed in. The renderer compares this against
    /// what it last drew, so a screen nobody wrote to is not re-blitted.
    pub generation: u64,
    /// Set when tmux paused this pane for flow control, cleared when it
    /// resumes. Shown as a hint in the leaf's chrome.
    pub paused: bool,
}

impl LeafTerm {
    fn new(rows: u16, cols: u16) -> Self {
        // No scrollback: the scrollback that matters lives in tmux, which is
        // still the terminal engine here, and a per-leaf copy of it would
        // multiply memory by the number of leaves for nothing.
        LeafTerm {
            parser: vt100::Parser::new(rows.max(1), cols.max(1), 0),
            generation: 0,
            paused: false,
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let screen = self.parser.screen();
        if screen.size() == (rows.max(1), cols.max(1)) {
            return;
        }
        self.parser.screen_mut().set_size(rows.max(1), cols.max(1));
        self.generation += 1;
    }
}

/// The pane-keyed table of screens.
pub struct Terms {
    terms: RwLock<HashMap<String, Arc<Mutex<LeafTerm>>>>,
    /// Total bytes written across all panes, so the render loop can tell
    /// "something arrived" from "nothing arrived" with one atomic read instead
    /// of locking every screen.
    writes: AtomicU64,
    /// Panes tmux paused for flow control, for the engine to resume.
    paused: Mutex<Vec<String>>,
}

impl Default for Terms {
    fn default() -> Self {
        Terms {
            terms: RwLock::new(HashMap::new()),
            writes: AtomicU64::new(0),
            paused: Mutex::new(Vec::new()),
        }
    }
}

impl Terms {
    pub fn new() -> Arc<Self> {
        Arc::new(Terms::default())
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
                term.parser.process(data);
                term.generation += 1;
                term.paused = false;
            }
            self.writes.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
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
