//! Scrolling a pane's tmux history with the wheel.
//!
//! tmux's own copy mode cannot be used for this. It renders into a client's
//! screen, and a control client is only ever sent what the program in a pane
//! wrote (`%output`), never tmux's drawing, so a pane put in copy mode and
//! paged up produces nothing at all to show. The history itself is still
//! there: `capture-pane -S/-E` reads any stretch of it, and `#{history_size}`
//! says how much there is. So ttree-tile draws it: each wheel step reads the
//! rows the pane shows, at the new offset, into a screen of its own that is
//! drawn in place of the live one.
//!
//! Pure functions over commands and replies, so the arithmetic and the tmux
//! spelling are unit tested without a server; the state lives in
//! [`crate::terms`] and the requests go out from [`crate::engine`].

use crossterm::event::MouseEventKind;
use ttree_core::control_mode::Reply;

use crate::tmux_tile::quote;

/// Lines one wheel notch moves, as tmux's own wheel bindings and most
/// terminals scroll.
pub const STEP: i32 = 3;

/// What a wheel event over a pane means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wheel {
    /// The program asked for the mouse, so the event is its own.
    Forward,
    /// Scroll the pane's history by this many lines, positive going back.
    Scroll(i32),
    /// Nothing to do with it.
    Ignore,
}

/// Decide what a wheel event over a pane is for, from the mouse mode the
/// program in it asked for.
pub fn wheel(kind: &MouseEventKind, mode: vt100::MouseProtocolMode) -> Wheel {
    // The same gate a click goes through, so a program that asked for the
    // mouse keeps getting exactly what it got before history existed.
    if ttree_core::input::should_forward_mouse(kind, mode) {
        return Wheel::Forward;
    }
    match kind {
        MouseEventKind::ScrollUp => Wheel::Scroll(STEP),
        MouseEventKind::ScrollDown => Wheel::Scroll(-STEP),
        _ => Wheel::Ignore,
    }
}

/// Where scrolling `lines` from `current` lands, for a pane holding `history`
/// lines above its screen. 0 is the live screen.
///
/// Clamped before asking, never after: `capture-pane` with a start above the
/// oldest line does not return the top screenful, it returns a single line.
pub fn clamp_offset(current: u32, lines: i32, history: u32) -> u32 {
    let next = i64::from(current) + i64::from(lines);
    // In range by construction: between 0 and a u32.
    next.clamp(0, i64::from(history)) as u32
}

/// How much history a pane holds.
pub fn size_cmd(pane: &str) -> String {
    format!("display-message -p -t {} '#{{history_size}}'", quote(pane))
}

/// The history size out of [`size_cmd`]'s reply.
pub fn parse_size(reply: &Reply) -> Option<u32> {
    if reply.error {
        return None;
    }
    reply.first_line().parse().ok()
}

/// Read exactly the `rows` a pane shows when it is scrolled `offset` lines
/// back.
///
/// tmux numbers a pane's lines from the top of its screen, with the history
/// above it negative, and both ends are inclusive. `-e` keeps colors and `-N`
/// trailing spaces, as the seed capture does, so a colored background
/// survives. Nothing but these rows is read: a pane with a hundred thousand
/// lines of history costs one screenful per wheel step.
pub fn capture_cmd(pane: &str, offset: u32, rows: u16) -> String {
    let start = -i64::from(offset);
    let end = start + i64::from(rows.max(1)) - 1;
    format!("capture-pane -p -e -N -t {} -S {start} -E {end}", quote(pane))
}

/// Bytes that draw a capture on a fresh screen, or `None` when there is
/// nothing to draw.
pub fn painted(reply: &Reply, rows: u16) -> Option<Vec<u8>> {
    if reply.error || reply.lines.is_empty() {
        return None;
    }
    let mut bytes = b"\x1b[H\x1b[2J".to_vec();
    // Each row placed explicitly, and no reset between rows: `-e` carries
    // attributes from one line into the next rather than repeating them.
    for (row, line) in reply.lines.iter().take(usize::from(rows)).enumerate() {
        bytes.extend_from_slice(format!("\x1b[{};1H", row + 1).as_bytes());
        bytes.extend_from_slice(line);
    }
    // Nobody types into history, so it shows no cursor.
    bytes.extend_from_slice(b"\x1b[0m\x1b[?25l");
    Some(bytes)
}

/// The widest screen a capture may be drawn on.
const MAX_WIDTH: u16 = 1024;

/// How wide a screen a capture needs so that none of its lines wraps.
///
/// tmux keeps each history line at the width it was written, so after a pane
/// narrows its older lines are longer than it is wide, and vt100 has no way to
/// turn wrapping off. A wrapped line spilled into the row below, leaving its
/// tail after a shorter line, and on the last row scrolled the first one away.
/// Drawn on a screen this wide, every line stays on its row and the pane clips
/// it at its edge. Bytes rather than columns: colors and wide characters only
/// make a line longer in bytes than on screen, so the width is never short.
pub fn widest(reply: &Reply, rows: u16) -> u16 {
    reply
        .lines
        .iter()
        .take(usize::from(rows))
        .map(|line| line.len().min(usize::from(MAX_WIDTH)) as u16)
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::MouseButton;
    use vt100::MouseProtocolMode as M;

    fn reply(lines: &[&str]) -> Reply {
        Reply { lines: lines.iter().map(|l| l.as_bytes().to_vec()).collect(), error: false }
    }

    #[test]
    fn the_wheel_is_the_programs_when_it_asked_and_scrolls_history_when_not() {
        // A program that asked for the mouse gets the wheel, as before.
        for mode in [M::Press, M::PressRelease, M::ButtonMotion, M::AnyMotion] {
            assert_eq!(wheel(&MouseEventKind::ScrollUp, mode), Wheel::Forward, "{mode:?}");
            assert_eq!(wheel(&MouseEventKind::ScrollDown, mode), Wheel::Forward, "{mode:?}");
        }
        // A shell or a build log did not, so the wheel reads tmux's history:
        // up goes back, down comes towards the live screen.
        assert_eq!(wheel(&MouseEventKind::ScrollUp, M::None), Wheel::Scroll(STEP));
        assert_eq!(wheel(&MouseEventKind::ScrollDown, M::None), Wheel::Scroll(-STEP));
        // Sideways scrolling has no history to move through.
        assert_eq!(wheel(&MouseEventKind::ScrollLeft, M::None), Wheel::Ignore);
        assert_eq!(wheel(&MouseEventKind::Down(MouseButton::Left), M::None), Wheel::Ignore);
    }

    #[test]
    fn the_offset_stays_between_the_live_screen_and_the_oldest_line() {
        assert_eq!(clamp_offset(0, 3, 100), 3);
        assert_eq!(clamp_offset(3, 3, 100), 6);
        assert_eq!(clamp_offset(6, -3, 100), 3);
        // Past the live screen is the live screen.
        assert_eq!(clamp_offset(2, -3, 100), 0);
        assert_eq!(clamp_offset(0, -3, 100), 0);
        // Past the oldest line is the oldest line.
        assert_eq!(clamp_offset(99, 3, 100), 100);
        assert_eq!(clamp_offset(100, 3, 100), 100);
        // No history: nowhere to go.
        assert_eq!(clamp_offset(0, 3, 0), 0);
        // History that shrank (clear-history) pulls an open view back in.
        assert_eq!(clamp_offset(50, 3, 10), 10);
        assert_eq!(clamp_offset(u32::MAX, i32::MAX, u32::MAX), u32::MAX);
    }

    #[test]
    fn the_history_size_is_asked_of_the_pane() {
        assert_eq!(size_cmd("%4"), "display-message -p -t %4 '#{history_size}'");
        assert_eq!(parse_size(&reply(&["1523"])), Some(1523));
        assert_eq!(parse_size(&reply(&[" 0 "])), Some(0));
        assert_eq!(parse_size(&reply(&["nonsense"])), None);
        assert_eq!(parse_size(&reply(&[])), None);
        let gone = Reply { lines: vec![b"can't find pane: %9".to_vec()], error: true };
        assert_eq!(parse_size(&gone), None);
    }

    #[test]
    fn a_capture_reads_only_the_rows_the_pane_shows() {
        // tmux numbers lines from the top of the screen, history above it
        // negative, and -E is inclusive: six rows three lines back are -3..2.
        assert_eq!(capture_cmd("%4", 3, 6), "capture-pane -p -e -N -t %4 -S -3 -E 2");
        // Further back than a screenful, the whole capture is history.
        assert_eq!(capture_cmd("%4", 40, 10), "capture-pane -p -e -N -t %4 -S -40 -E -31");
        assert_eq!(capture_cmd("%12", 1, 1), "capture-pane -p -e -N -t %12 -S -1 -E -1");
        // A zero-height pane still reads one row rather than a reversed range.
        assert_eq!(capture_cmd("%4", 5, 0), "capture-pane -p -e -N -t %4 -S -5 -E -5");
    }

    #[test]
    fn a_capture_paints_its_rows_from_the_top_with_their_colors() {
        let bytes = painted(&reply(&["\x1b[31mLINE-7\x1b[39m", "LINE-8", "", "LINE-10"]), 3)
            .expect("something to draw");
        let mut parser = vt100::Parser::new(3, 20, 0);
        parser.process(b"stale\r\nstale\r\nstale");
        parser.process(&bytes);
        let rows: Vec<String> = parser.screen().rows(0, 20).collect();
        // Only as many rows as the pane has, starting from a cleared screen.
        assert_eq!(rows, vec!["LINE-7", "LINE-8", ""]);
        assert_eq!(parser.screen().cell(0, 0).unwrap().fgcolor(), vt100::Color::Idx(1));
        assert_eq!(parser.screen().cell(1, 0).unwrap().fgcolor(), vt100::Color::Default);

        let gone = Reply { lines: vec![b"can't find pane: %9".to_vec()], error: true };
        assert!(painted(&gone, 3).is_none());
        assert!(painted(&reply(&[]), 3).is_none(), "an empty capture draws nothing");

        // Lines wider than the pane stay on their rows when drawn that wide.
        let long = reply(&["x".repeat(50).as_str(), "short", "y".repeat(40).as_str()]);
        let width = widest(&long, 3);
        assert_eq!(width, 50);
        let mut wide = vt100::Parser::new(3, 10u16.max(width), 0);
        wide.process(&painted(&long, 3).unwrap());
        let shown: Vec<String> = wide.screen().rows(0, 10).collect();
        assert_eq!(shown, vec!["x".repeat(10), "short".to_string(), "y".repeat(10)]);
        let huge = reply(&["z".repeat(5000).as_str()]);
        assert_eq!(widest(&huge, 3), MAX_WIDTH);
    }
}
