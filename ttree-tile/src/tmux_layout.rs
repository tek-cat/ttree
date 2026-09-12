//! Reading tmux's own window layout.
//!
//! tmux describes a window's panes in one string, which `#{window_layout}`
//! hands over: a checksum, then nested cells.
//!
//! ```text
//! 94cb,120x40,0,0{60x40,0,0[60x20,0,0,0,60x19,0,21,3],59x40,61,0[...]}
//!      \______/ \_________________________________________________/
//!      the whole  one cell: size, position, then either a pane id or a
//!      window     group of child cells
//! ```
//!
//! `{}` holds cells side by side and `[]` holds them stacked, which is exactly
//! ttree-tile's `SplitH` and `SplitV`. The number after a cell's position is
//! the pane's numeric id, so `3` is pane `%3` (not its index, which for that
//! pane may well be 2).
//!
//! Parsing this is what lets an ordinary tmux session be converted into a
//! tiled workspace with its structure intact: each pane becomes its own
//! window, and this layout becomes the container tree over them.

use anyhow::{anyhow, Result};

/// One cell of a tmux layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cell {
    Pane { pane: String, width: u16, height: u16 },
    Split { horizontal: bool, width: u16, height: u16, children: Vec<Cell> },
}

impl Cell {
    pub fn width(&self) -> u16 {
        match self {
            Cell::Pane { width, .. } | Cell::Split { width, .. } => *width,
        }
    }

    pub fn height(&self) -> u16 {
        match self {
            Cell::Pane { height, .. } | Cell::Split { height, .. } => *height,
        }
    }

    /// Every pane id, in layout order.
    pub fn panes(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<String>) {
        match self {
            Cell::Pane { pane, .. } => out.push(pane.clone()),
            Cell::Split { children, .. } => children.iter().for_each(|c| c.collect(out)),
        }
    }

    /// How many panes the window holds.
    pub fn pane_count(&self) -> usize {
        match self {
            Cell::Pane { .. } => 1,
            Cell::Split { children, .. } => children.iter().map(Cell::pane_count).sum(),
        }
    }

    /// Whether anything would be gained by unpacking this window.
    pub fn is_split(&self) -> bool {
        matches!(self, Cell::Split { .. })
    }
}

/// Parse a `#{window_layout}` string.
pub fn parse(layout: &str) -> Result<Cell> {
    // Drop the checksum tmux puts in front. It never contains an `x`, and a
    // cell always starts with `WxH`, which is how the two are told apart.
    let trimmed = layout.trim();
    let body = match trimmed.split_once(',') {
        Some((head, rest)) if !head.contains('x') => rest,
        _ => trimmed,
    };
    let mut p = Parser { s: body.as_bytes(), i: 0 };
    let cell = p.cell()?;
    if p.i != p.s.len() {
        return Err(anyhow!("trailing junk in layout {layout:?} at byte {}", p.i));
    }
    Ok(cell)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> Result<()> {
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            Err(anyhow!("expected {:?} at byte {}", c as char, self.i))
        }
    }

    fn number(&mut self) -> Result<u16> {
        let start = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        if start == self.i {
            return Err(anyhow!("expected a number at byte {}", self.i));
        }
        std::str::from_utf8(&self.s[start..self.i])?
            .parse::<u32>()
            .map(|n| n.min(u16::MAX as u32) as u16)
            .map_err(Into::into)
    }

    fn cell(&mut self) -> Result<Cell> {
        let width = self.number()?;
        self.eat(b'x')?;
        let height = self.number()?;
        self.eat(b',')?;
        let _x = self.number()?;
        self.eat(b',')?;
        let _y = self.number()?;

        match self.peek() {
            // A group: `{}` side by side, `[]` stacked.
            Some(open @ (b'{' | b'[')) => {
                let horizontal = open == b'{';
                let close = if horizontal { b'}' } else { b']' };
                self.i += 1;
                let mut children = Vec::new();
                loop {
                    children.push(self.cell()?);
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(c) if c == close => {
                            self.i += 1;
                            break;
                        }
                        _ => return Err(anyhow!("unclosed group at byte {}", self.i)),
                    }
                }
                if children.len() < 2 {
                    return Err(anyhow!("a group with {} children", children.len()));
                }
                Ok(Cell::Split { horizontal, width, height, children })
            }
            // A pane: its numeric id.
            Some(b',') => {
                self.i += 1;
                let id = self.number()?;
                Ok(Cell::Pane { pane: format!("%{id}"), width, height })
            }
            _ => Err(anyhow!("expected a pane id or a group at byte {}", self.i)),
        }
    }
}

/// The share of its siblings each child should get, along the split's axis.
pub fn weights(horizontal: bool, children: &[Cell]) -> Vec<f32> {
    let sizes: Vec<f32> = children
        .iter()
        .map(|c| if horizontal { c.width() } else { c.height() }.max(1) as f32)
        .collect();
    let total: f32 = sizes.iter().sum();
    if total <= 0.0 {
        return vec![1.0 / children.len().max(1) as f32; children.len()];
    }
    sizes.into_iter().map(|s| s / total).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured from tmux 3.7c on a 120x40 window.
    const ONE: &str = "aafd,120x40,0,0,0";
    const SIDE_BY_SIDE: &str = "f91d,120x40,0,0{60x40,0,0,0,59x40,61,0,1}";
    const MIXED: &str = "95e4,120x40,0,0{60x40,0,0,0,59x40,61,0[59x20,61,0,1,59x19,61,21,2]}";
    const NESTED: &str =
        "94cb,120x40,0,0{60x40,0,0[60x20,0,0,0,60x19,0,21,3],59x40,61,0[59x20,61,0,1,59x19,61,21,2]}";
    const RESIZED: &str =
        "5571,120x40,0,0{30x40,0,0[30x20,0,0,0,30x19,0,21,3],89x40,31,0[89x20,31,0,1,89x19,31,21,2]}";

    #[test]
    fn a_single_pane_window_is_one_cell() {
        let cell = parse(ONE).unwrap();
        assert_eq!(cell, Cell::Pane { pane: "%0".into(), width: 120, height: 40 });
        assert!(!cell.is_split(), "nothing to unpack");
        assert_eq!(cell.pane_count(), 1);
        assert_eq!(cell.panes(), vec!["%0"]);
    }

    #[test]
    fn braces_are_side_by_side_and_brackets_are_stacked() {
        let cell = parse(SIDE_BY_SIDE).unwrap();
        let Cell::Split { horizontal, children, .. } = &cell else { panic!("{cell:?}") };
        assert!(*horizontal, "braces hold panes side by side");
        assert_eq!(children.len(), 2);
        assert_eq!(cell.panes(), vec!["%0", "%1"]);

        let stacked = parse("abcd,80x24,0,0[80x12,0,0,4,80x11,0,13,7]").unwrap();
        let Cell::Split { horizontal, children, .. } = &stacked else { panic!() };
        assert!(!*horizontal, "brackets hold them stacked");
        assert_eq!(stacked.panes(), vec!["%4", "%7"]);
        assert_eq!(children[0], Cell::Pane { pane: "%4".into(), width: 80, height: 12 });
    }

    #[test]
    fn the_trailing_number_is_the_pane_id_not_its_index() {
        // In this window, pane %3 has index 2: reading it as an index would
        // attach the wrong process to the wrong tile.
        assert_eq!(parse(NESTED).unwrap().panes(), vec!["%0", "%3", "%1", "%2"]);
    }

    #[test]
    fn nesting_comes_through_with_its_shape() {
        let cell = parse(MIXED).unwrap();
        let Cell::Split { horizontal, children, .. } = &cell else { panic!() };
        assert!(*horizontal);
        assert_eq!(children[0], Cell::Pane { pane: "%0".into(), width: 60, height: 40 });
        let Cell::Split { horizontal: inner, children: inner_children, .. } = &children[1] else {
            panic!("the right half should be a stack: {:?}", children[1])
        };
        assert!(!*inner);
        assert_eq!(inner_children.len(), 2);
        assert_eq!(cell.pane_count(), 3);

        // Two levels on both sides.
        let cell = parse(NESTED).unwrap();
        let Cell::Split { children, .. } = &cell else { panic!() };
        assert!(children.iter().all(Cell::is_split), "both halves are stacks");
        assert_eq!(cell.pane_count(), 4);
    }

    #[test]
    fn sizes_become_weights_along_the_split() {
        let cell = parse(SIDE_BY_SIDE).unwrap();
        let Cell::Split { horizontal, children, .. } = &cell else { panic!() };
        let w = weights(*horizontal, children);
        assert!((w[0] - 60.0 / 119.0).abs() < 1e-4, "{w:?}");
        assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5);

        // A resized window keeps its proportions: 30 against 89 columns.
        let cell = parse(RESIZED).unwrap();
        let Cell::Split { horizontal, children, .. } = &cell else { panic!() };
        let w = weights(*horizontal, children);
        assert!((w[0] - 30.0 / 119.0).abs() < 1e-4, "{w:?}");
        assert!(w[1] > w[0] * 2.0);

        // Heights, not widths, for a stack.
        let cell = parse("abcd,80x24,0,0[80x18,0,0,1,80x5,0,19,2]").unwrap();
        let Cell::Split { horizontal, children, .. } = &cell else { panic!() };
        let w = weights(*horizontal, children);
        assert!((w[0] - 18.0 / 23.0).abs() < 1e-4, "{w:?}");
    }

    #[test]
    fn nonsense_is_refused_rather_than_guessed_at() {
        for bad in [
            "",
            "aafd",
            "aafd,120x40",
            "aafd,120x40,0",
            "aafd,120x40,0,0",                           // no pane id and no group
            "aafd,120x40,0,0{60x40,0,0,0}",              // a group of one
            "aafd,120x40,0,0{60x40,0,0,0",               // unclosed
            "aafd,120x40,0,0{60x40,0,0,0,59x40,61,0,1]", // mismatched
            "aafd,120x40,0,0,0,extra",
        ] {
            assert!(parse(bad).is_err(), "should have refused {bad:?}");
        }
    }

    #[test]
    fn a_layout_with_no_checksum_still_parses() {
        // `display-message -p '#{window_layout}'` always includes one, but the
        // parser should not fall over if something hands it a bare cell.
        assert_eq!(
            parse("120x40,0,0,5").unwrap(),
            Cell::Pane { pane: "%5".into(), width: 120, height: 40 }
        );
    }
}
