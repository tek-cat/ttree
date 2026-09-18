//! DEC line-drawing translation, in front of the VT parser.
//!
//! vt100 0.16 implements no character sets at all: `ESC ( 0` reaches
//! `unhandled_escape` and `SO`/`SI` are explicitly ignored, so every byte stays
//! ASCII. A program that draws its boxes the old way - ncurses with a terminfo
//! that uses `acsc`, `dialog`, `whiptail`, and anything else that designates
//! the DEC Special Graphics set rather than writing UTF-8 - therefore paints
//! `lqqqk` / `mqqqj` / `x` as those letters, which read as junk spilling over
//! the frames around it.
//!
//! So the bytes are translated on the way in: the graphic characters of the
//! designated set become the Unicode the parser can already hold, and every
//! other byte passes through untouched. Only text in the ground state is
//! rewritten, never the inside of an escape sequence, because `m` and `q` are
//! also CSI final bytes (`\e[0m` is a reset, not `\e[0└`) and an OSC string
//! can hold any letter at all.
//!
//! The designations themselves are passed through rather than dropped: vt100
//! ignores them, and anything else watching the same stream (the OSC 52
//! scanner, the synchronized-update scan) sees exactly the bytes tmux sent.

use std::borrow::Cow;

/// A character set a terminal can designate into one of its four slots. Only
/// the one that changes what a byte means is tracked; everything else is the
/// identity, which is what `Ascii` stands for here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Set {
    #[default]
    Ascii,
    /// DEC Special Graphics and Line Drawing, `ESC ( 0`.
    Graphics,
}

/// Where the scanner is in the byte stream. Escape sequences can be split
/// across `%output` chunks anywhere, so this is a field rather than a local.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// `ESC` seen.
    Esc,
    /// `ESC` and an intermediate byte, such as the `(` of `ESC ( 0`.
    EscIntermediate(u8),
    /// Inside `\e[...`, up to its final byte.
    Csi,
    /// Inside a string: OSC, DCS, APC, PM or SOS. `osc` is whether it is the
    /// one that `BEL` may end; the others run to `ST`, and a `BEL` in their
    /// payload is payload.
    Str { osc: bool },
    /// An `ESC` inside a string, which is `ST` when `\` follows.
    StrEsc { osc: bool },
}

/// The parser's view of which sets are designated where.
#[derive(Clone, Debug, Default)]
pub struct Charsets {
    /// G0 to G3, designated by `ESC (`, `ESC )`, `ESC *` and `ESC +`.
    sets: [Set; 4],
    /// Which of them the graphic bytes currently come from: G0 (`SI`) or
    /// G1 (`SO`). Single shifts are not tracked; nothing in practice uses
    /// them for line drawing.
    gl: usize,
    state: State,
}

impl Charsets {
    /// Rewrite a chunk of a pane's output for the parser behind it.
    ///
    /// Borrows unless a graphic byte actually changed, so the cost of this
    /// sitting in front of every pane is one pass over the bytes and no
    /// allocation at all for the programs (nearly all of them) that write
    /// their box drawing as UTF-8.
    pub fn translate<'a>(&mut self, data: &'a [u8]) -> Cow<'a, [u8]> {
        // Nothing here can designate a set or shift into one, and none is in
        // force, so no byte can change meaning and no state can move.
        if self.transparent() && !data.iter().any(|b| matches!(b, 0x1b | 0x0e | 0x0f)) {
            return Cow::Borrowed(data);
        }
        let mut out: Option<Vec<u8>> = None;
        for (i, &byte) in data.iter().enumerate() {
            match self.step(byte) {
                // The first translated byte is where a copy becomes
                // unavoidable: everything before it is still the input.
                Some(glyph) => {
                    let buf = out.get_or_insert_with(|| {
                        let mut buf = Vec::with_capacity(data.len() + 16);
                        buf.extend_from_slice(&data[..i]);
                        buf
                    });
                    buf.extend_from_slice(glyph.as_bytes());
                }
                None => {
                    if let Some(buf) = out.as_mut() {
                        buf.push(byte);
                    }
                }
            }
        }
        match out {
            Some(buf) => Cow::Owned(buf),
            None => Cow::Borrowed(data),
        }
    }

    /// Whether, right now, every byte would pass through unchanged.
    fn transparent(&self) -> bool {
        self.state == State::Ground && self.sets[self.gl] == Set::Ascii
    }

    /// Start over: a pane reseeded from `capture-pane` is UTF-8 already, and
    /// the state a previous connection left behind does not describe it.
    pub fn reset(&mut self) {
        *self = Charsets::default();
    }

    /// Take one byte and say what it draws: `Some(glyph)` when the designated
    /// set makes it something other than itself, `None` when it stands as it
    /// is, which includes every byte inside an escape sequence.
    fn step(&mut self, byte: u8) -> Option<&'static str> {
        match self.state {
            State::Ground => match byte {
                0x1b => {
                    self.state = State::Esc;
                    None
                }
                // Locking shifts. Passed on as well: vt100 ignores them, and
                // the bytes they select have already been translated.
                0x0e => {
                    self.gl = 1;
                    None
                }
                0x0f => {
                    self.gl = 0;
                    None
                }
                _ if self.sets[self.gl] == Set::Graphics => graphic(byte),
                _ => None,
            },
            State::Esc => {
                self.state = match byte {
                    // `(`, `)`, `*`, `+`, and the rest of the intermediates.
                    0x20..=0x2f => State::EscIntermediate(byte),
                    b'[' => State::Csi,
                    b']' => State::Str { osc: true },
                    b'P' | b'X' | b'^' | b'_' => State::Str { osc: false },
                    _ => State::Ground,
                };
                None
            }
            State::EscIntermediate(intermediate) => {
                if matches!(byte, 0x20..=0x2f) {
                    // Another intermediate: the final byte is still to come.
                    self.state = State::EscIntermediate(byte);
                    return None;
                }
                self.state = State::Ground;
                let slot = match intermediate {
                    b'(' => 0,
                    b')' => 1,
                    b'*' => 2,
                    b'+' => 3,
                    _ => return None,
                };
                // `0` is the graphics set; `B` (ASCII) and everything else a
                // program designates leaves its bytes as they are.
                self.sets[slot] = if byte == b'0' { Set::Graphics } else { Set::Ascii };
                None
            }
            State::Csi => {
                if (0x40..=0x7e).contains(&byte) {
                    self.state = State::Ground;
                }
                None
            }
            State::Str { osc } => {
                self.state = match byte {
                    // Only OSC ends on `BEL`, and only because xterm allows
                    // it. Ending a DCS or APC there dropped the scanner into
                    // Ground inside a payload, and the rest of that payload
                    // was then rewritten as though it were text.
                    0x07 if osc => State::Ground,
                    0x1b => State::StrEsc { osc },
                    _ => State::Str { osc },
                };
                None
            }
            State::StrEsc { osc } => {
                self.state = match byte {
                    b'\\' => State::Ground,
                    0x1b => State::StrEsc { osc },
                    _ => State::Str { osc },
                };
                None
            }
        }
    }
}

/// The DEC Special Graphics glyph for a byte, as xterm maps it. Bytes outside
/// `_` to `~` are the same in both sets.
fn graphic(byte: u8) -> Option<&'static str> {
    Some(match byte {
        b'_' => " ",
        b'`' => "\u{25c6}", // ◆
        b'a' => "\u{2592}", // ▒
        b'b' => "\u{2409}", // ␉
        b'c' => "\u{240c}", // ␌
        b'd' => "\u{240d}", // ␍
        b'e' => "\u{240a}", // ␊
        b'f' => "\u{00b0}", // °
        b'g' => "\u{00b1}", // ±
        b'h' => "\u{2424}", // ␤
        b'i' => "\u{240b}", // ␋
        b'j' => "\u{2518}", // ┘
        b'k' => "\u{2510}", // ┐
        b'l' => "\u{250c}", // ┌
        b'm' => "\u{2514}", // └
        b'n' => "\u{253c}", // ┼
        b'o' => "\u{23ba}", // ⎺
        b'p' => "\u{23bb}", // ⎻
        b'q' => "\u{2500}", // ─
        b'r' => "\u{23bc}", // ⎼
        b's' => "\u{23bd}", // ⎽
        b't' => "\u{251c}", // ├
        b'u' => "\u{2524}", // ┤
        b'v' => "\u{2534}", // ┴
        b'w' => "\u{252c}", // ┬
        b'x' => "\u{2502}", // │
        b'y' => "\u{2264}", // ≤
        b'z' => "\u{2265}", // ≥
        b'{' => "\u{03c0}", // π
        b'|' => "\u{2260}", // ≠
        b'}' => "\u{00a3}", // £
        b'~' => "\u{00b7}", // ·
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(bytes: &[u8]) -> String {
        String::from_utf8(bytes.to_vec()).expect("utf-8")
    }

    fn run(cs: &mut Charsets, input: &str) -> String {
        text(&cs.translate(input.as_bytes()))
    }

    #[test]
    fn only_an_osc_ends_on_bel() {
        // `BEL` ends an OSC because xterm allows it; a DCS, APC, PM or SOS
        // runs to `ST`, so a `BEL` in one of those is payload. Ending the
        // string there dropped the scanner into Ground inside the payload and
        // the rest of it was rewritten as text: exactly what this module
        // promises never to do to a sequence.
        let mut cs = Charsets::default();
        // Graphics designated, so anything wrongly treated as text is visible.
        assert_eq!(run(&mut cs, "\x1b(0"), "\x1b(0");
        // A DCS holding a BEL, then the same letters after it.
        assert_eq!(
            run(&mut cs, "\x1bPq\x07lqqk\x1b\\"),
            "\x1bPq\x07lqqk\x1b\\",
            "a DCS payload was translated"
        );
        // Back in Ground, the graphics set is still designated.
        assert_eq!(run(&mut cs, "lqqk"), "\u{250c}\u{2500}\u{2500}\u{2510}");

        // An OSC still ends on BEL, and text after it is translated again.
        assert_eq!(run(&mut cs, "\x1b]0;lqqk\x07"), "\x1b]0;lqqk\x07", "a title is not drawing");
        assert_eq!(run(&mut cs, "x"), "\u{2502}");
    }

    #[test]
    fn output_that_changes_nothing_is_borrowed() {
        let mut cs = Charsets::default();
        // Plain text, and text with escapes in it: neither can be a copy,
        // because this sits in front of every byte every pane writes.
        for data in [&b"qwerty mqqqj"[..], &b"qwerty \x1b[1mbold\x1b[0m mqqqj"[..]] {
            assert!(matches!(cs.translate(data), Cow::Borrowed(_)), "{}", text(data));
            assert_eq!(text(&cs.translate(data)), text(data));
        }
        // And a chunk that does translate keeps the part in front of it.
        let out = cs.translate(b"ab\x1b(0qq");
        assert!(matches!(out, Cow::Owned(_)));
        assert_eq!(text(&out), "ab\x1b(0──");
    }

    #[test]
    fn a_designated_graphics_set_draws_a_box() {
        let mut cs = Charsets::default();
        // What ncurses emits for a box: designate, draw, designate back.
        let drawn = run(&mut cs, "\x1b(0lqqk\x1b(B done");
        assert!(drawn.contains("┌──┐"), "{drawn}");
        assert!(drawn.ends_with(" done"), "back to ASCII after ESC ( B: {drawn}");
    }

    #[test]
    fn a_dialogs_bottom_row_is_not_letters() {
        let mut cs = Charsets::default();
        // The shape from the bug report: `mqqq` was showing as itself.
        assert_eq!(run(&mut cs, "\x1b(0mqqqqj\x1b(B"), "\x1b(0└────┘\x1b(B");
    }

    #[test]
    fn escape_sequences_are_never_translated() {
        let mut cs = Charsets::default();
        // `m` ends an SGR and `q` a DECSCUSR; in graphics mode both used to be
        // ordinary text to this scanner.
        let out = run(&mut cs, "\x1b(0\x1b[31mq\x1b[0m\x1b[2 q");
        assert_eq!(out, "\x1b(0\x1b[31m─\x1b[0m\x1b[2 q");
    }

    #[test]
    fn an_osc_string_keeps_its_letters() {
        let mut cs = Charsets::default();
        let out = run(&mut cs, "\x1b(0\x1b]0;my query\x07q\x1b]2;x\x1b\\q");
        assert_eq!(out, "\x1b(0\x1b]0;my query\x07─\x1b]2;x\x1b\\─");
    }

    #[test]
    fn state_survives_a_chunk_boundary_anywhere() {
        let whole = b"\x1b(0lqk\x1b(Bq";
        for split in 0..whole.len() {
            let mut cs = Charsets::default();
            let mut out = Vec::new();
            out.extend_from_slice(&cs.translate(&whole[..split]));
            out.extend_from_slice(&cs.translate(&whole[split..]));
            assert_eq!(text(&out), "\x1b(0┌─┐\x1b(Bq", "split at {split}");
        }
    }

    #[test]
    fn shift_out_selects_g1_and_shift_in_comes_back() {
        let mut cs = Charsets::default();
        // The other half of the convention: G1 holds the graphics set and
        // SO/SI switch between them mid-line.
        assert_eq!(run(&mut cs, "\x1b)0a\x0eqqq\x0fa"), "\x1b)0a\x0e───\x0fa");
    }

    #[test]
    fn a_reseeded_pane_starts_from_ascii() {
        let mut cs = Charsets::default();
        assert_eq!(run(&mut cs, "\x1b(0q"), "\x1b(0─");
        cs.reset();
        assert_eq!(run(&mut cs, "q"), "q");
    }
}
