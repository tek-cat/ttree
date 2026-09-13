//! Selecting text in a pane with the mouse, and copying it.
//!
//! What tmux does with `mouse on`, done here because the drag never reaches
//! tmux as a client's mouse: a drag inside a pane whose program did not ask
//! for the mouse selects, and letting go copies. The selection is this
//! instance's own (nothing about it goes to tmux or to other instances), and
//! the text is read from the screen the pane is showing, so a pane scrolled
//! back into its history copies from its history.

use crate::tree::NodeId;

/// A stream selection in one pane, in the pane's own content coordinates as
/// `(column, row)`, the same shape as [`crate::hit::Hit::Leaf`]'s `local`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub id: NodeId,
    /// Where the press was.
    pub anchor: (u16, u16),
    /// Where the pointer is now.
    pub head: (u16, u16),
}

impl Selection {
    pub fn new(id: NodeId, at: (u16, u16)) -> Self {
        Selection { id, anchor: at, head: at }
    }

    /// Nothing was dragged: a click is not a selection.
    pub fn is_click(&self) -> bool {
        self.anchor == self.head
    }

    /// The two ends as `(row, column)`, in reading order, so they compare the
    /// way the text runs.
    fn ends(&self) -> ((u16, u16), (u16, u16)) {
        let (a, h) = ((self.anchor.1, self.anchor.0), (self.head.1, self.head.0));
        if a <= h {
            (a, h)
        } else {
            (h, a)
        }
    }

    /// Whether a cell is selected: the rest of the first row from where the
    /// selection starts, every row between, and the last row up to and
    /// including where it ends, as a terminal selects.
    pub fn contains(&self, col: u16, row: u16) -> bool {
        let (start, end) = self.ends();
        (start..=end).contains(&(row, col))
    }

    /// The selected text, one line per row, without the blanks a row is padded
    /// with.
    pub fn text(&self, screen: &vt100::Screen) -> String {
        let (rows, cols) = screen.size();
        if rows == 0 || cols == 0 {
            return String::new();
        }
        // A follower draws a pane's screen inside a rect of its own size, so
        // the pointer can be past the screen's last cell; vt100 subtracts
        // columns unchecked.
        let (start, end) = self.ends();
        let (sr, sc) = (start.0.min(rows - 1), start.1.min(cols - 1));
        let (er, ec) = (end.0.min(rows - 1), end.1.min(cols - 1));
        // vt100's end column is exclusive, and the cell under the pointer is
        // part of the selection.
        let raw = screen.contents_between(sr, sc, er, ec + 1);
        raw.split('\n').map(str::trim_end).collect::<Vec<_>>().join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Leaf, Tree};

    fn id() -> NodeId {
        Tree::with_leaf(Leaf::new("@1", "%1")).1
    }

    fn screen(text: &[u8]) -> vt100::Parser {
        let mut parser = vt100::Parser::new(5, 20, 0);
        parser.process(text);
        parser
    }

    #[test]
    fn a_selection_on_one_row_is_the_cells_between_its_ends_inclusive() {
        let parser = screen(b"hello world");
        let mut sel = Selection::new(id(), (0, 0));
        assert!(sel.is_click());
        sel.head = (4, 0);
        assert!(!sel.is_click());
        assert_eq!(sel.text(parser.screen()), "hello");
        // Dragged right to left, the same cells.
        let back = Selection { head: (0, 0), anchor: (4, 0), ..sel };
        assert_eq!(back.text(parser.screen()), "hello");
        let world = Selection { anchor: (6, 0), head: (10, 0), ..sel };
        assert_eq!(world.text(parser.screen()), "world");
    }

    #[test]
    fn a_selection_across_rows_takes_the_rest_of_the_first_and_the_start_of_the_last() {
        let parser = screen(b"first line\r\nsecond line\r\nthird row");
        let sel = Selection { id: id(), anchor: (6, 0), head: (4, 2) };
        assert_eq!(sel.text(parser.screen()), "line\nsecond line\nthird");
        // Upwards from below gives the same text.
        let up = Selection { anchor: (4, 2), head: (6, 0), ..sel };
        assert_eq!(up.text(parser.screen()), "line\nsecond line\nthird");
        // Past the end of a short row, only what is there.
        let wide = Selection { anchor: (0, 0), head: (19, 1), ..sel };
        assert_eq!(wide.text(parser.screen()), "first line\nsecond line");
    }

    #[test]
    fn the_highlight_covers_exactly_the_cells_the_text_comes_from() {
        let sel = Selection { id: id(), anchor: (6, 0), head: (4, 2) };
        assert!(!sel.contains(5, 0), "before the start");
        assert!(sel.contains(6, 0) && sel.contains(19, 0), "the rest of the first row");
        assert!(sel.contains(0, 1) && sel.contains(19, 1), "every row between");
        assert!(sel.contains(0, 2) && sel.contains(4, 2), "the last row up to the end");
        assert!(!sel.contains(5, 2), "after the end");
        assert!(!sel.contains(0, 3), "below");
        let row = Selection { anchor: (7, 1), head: (3, 1), ..sel };
        assert!(row.contains(3, 1) && row.contains(7, 1) && !row.contains(8, 1));
        assert!(!row.contains(2, 1) && !row.contains(5, 0));
    }
}
