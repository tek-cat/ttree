//! Images a program draws with the kitty graphics protocol, such as Claude
//! Code's thumbnails.
//!
//! A program inside tmux sends an image's data to the terminal wrapped in
//! tmux's passthrough, and draws it with Unicode placeholders: ordinary text
//! cells holding U+10EEEE, whose combining marks say which part of the image
//! the cell shows and whose foreground color is the image's id.
//!
//! ```text
//! ESC P tmux; ESC ESC _Ga=T,U=1,q=2,f=100,i=174,c=17,r=8;<base64> ESC ESC \ ESC \
//! ```
//!
//! That form suits a compositor: the cells go through the pane's screen like
//! any text, so an image moves, clips and hides with its pane. What is left
//! to do is here. [`Scanner`] takes the data out of a pane's output, [`Pool`]
//! gives each image an id of ttree-tile's own (two panes may both use 174)
//! and holds what the terminal is to be sent, and [`recolor`] puts that id in
//! the cells of a frame.
//!
//! Only placeholder images are passed on. One placed at the cursor would be
//! drawn wherever the terminal's cursor is, which is nowhere near the pane.
//!
//! Spec: <https://sw.kovidgoyal.net/kitty/graphics-protocol/>.

use std::borrow::Cow;
use std::collections::HashMap;

use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

/// Tells Claude Code to draw images although it is inside tmux, where it
/// cannot see which terminal is outside.
pub const CLAUDE_IMAGES_ENV: &str = "CLAUDE_CODE_FORCE_TERMINAL_IMAGES";

/// The character every cell of a placeholder image holds.
const PLACEHOLDER: char = '\u{10EEEE}';

/// ttree-tile's image ids: this and the next 65535. They are 24 bits, since
/// a cell carries one as an RGB color.
const FIRST_ID: u32 = 0x74_0000;
const LAST_ID: u32 = 0x74_FFFF;

/// The most one image may be, encoded. Past this it is dropped.
const MAX_IMAGE: usize = 16 << 20;
/// The most kept to send again after the terminal was handed over.
const MAX_KEPT: usize = 64 << 20;
/// The most base64 one escape may carry.
const CHUNK: usize = 4096;

/// Whether the terminal ttree-tile runs in draws placeholder images. `TERM`
/// is what reaches the far end of an SSH connection. Inside another tmux the
/// terminal is tmux, which would drop them.
pub fn supported() -> bool {
    supported_by(|name| std::env::var(name).ok())
}

fn supported_by(var: impl Fn(&str) -> Option<String>) -> bool {
    var("TMUX").is_none_or(|t| t.is_empty())
        && var("TERM").is_some_and(|t| t == "xterm-ghostty" || t == "xterm-kitty")
}

/// What a program asked for, with its own image id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Send or place an image: the keys to pass on (the id left out) and its
    /// data.
    Send {
        id: u32,
        keys: String,
        data: Vec<u8>,
        places_only: bool,
    },
    Delete {
        id: u32,
    },
    DeleteAll,
}

/// Takes graphics commands out of a byte stream cut anywhere.
#[derive(Debug, Default)]
pub struct Scanner {
    state: State,
    /// The escape being read, as it arrived, for giving back when it turns
    /// out to be something else.
    raw: Vec<u8>,
    /// What a tmux passthrough holds, its doubled ESCs undone.
    inner: Vec<u8>,
    /// An image arriving in several escapes (`m=1`).
    partial: Option<Command>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// After ESC.
    Escape,
    /// After `ESC _`: whether this is graphics shows in the next byte.
    Apc,
    /// In `ESC _ G`.
    Graphics,
    GraphicsEscape,
    /// After `ESC P`, matching `tmux;`.
    Dcs,
    /// In a tmux passthrough.
    Passthrough,
    PassthroughEscape,
}

const TMUX: &[u8] = b"\x1bPtmux;";

impl Scanner {
    /// Take `data`; return it without the graphics, which go to `out`.
    /// Borrowed when there was nothing to take, which is nearly always.
    pub fn feed<'a>(&mut self, data: &'a [u8], out: &mut Vec<Command>) -> Cow<'a, [u8]> {
        if self.state == State::Ground && !data.contains(&0x1b) {
            return Cow::Borrowed(data);
        }
        // Nothing held and no string of ours opening: the usual redraw.
        let opens = |w: &[u8]| w[0] == 0x1b && (w[1] == b'_' || w[1] == b'P');
        if self.state == State::Ground && data.last() != Some(&0x1b) && !data.windows(2).any(opens)
        {
            return Cow::Borrowed(data);
        }
        let mut text = Vec::with_capacity(data.len());
        for &b in data {
            self.step(b, &mut text, out);
        }
        Cow::Owned(text)
    }

    fn step(&mut self, b: u8, text: &mut Vec<u8>, out: &mut Vec<Command>) {
        match self.state {
            State::Ground => {
                if b == 0x1b {
                    self.raw.push(b);
                    self.state = State::Escape;
                } else {
                    text.push(b);
                }
            }
            State::Escape => match b {
                b'_' => self.hold(b, State::Apc),
                b'P' => self.hold(b, State::Dcs),
                _ => self.give_back(b, text),
            },
            State::Apc if b == b'G' => self.hold(b, State::Graphics),
            State::Dcs if TMUX.get(self.raw.len()) == Some(&b) => {
                let next =
                    if self.raw.len() + 1 == TMUX.len() { State::Passthrough } else { State::Dcs };
                self.hold(b, next);
            }
            State::Apc | State::Dcs => self.give_back(b, text),
            State::Graphics if b == 0x1b => self.state = State::GraphicsEscape,
            State::Graphics => self.keep(b),
            State::GraphicsEscape => {
                // `ESC \` ends it. So does any other ESC, as a terminal has
                // it, and that one opens whatever comes next.
                let command = std::mem::take(&mut self.inner);
                self.reset();
                self.command(&command, out);
                if b != b'\\' {
                    self.raw.push(0x1b);
                    self.state = State::Escape;
                    self.step(b, text, out);
                }
            }
            State::Passthrough if b == 0x1b => self.state = State::PassthroughEscape,
            State::Passthrough => self.keep(b),
            State::PassthroughEscape if b == 0x1b => {
                self.keep(b);
                self.state = State::Passthrough;
            }
            State::PassthroughEscape => {
                let inner = std::mem::take(&mut self.inner);
                self.reset();
                self.unwrapped(&inner, out);
                if b != b'\\' {
                    self.raw.push(0x1b);
                    self.state = State::Escape;
                    self.step(b, text, out);
                }
            }
        }
    }

    fn hold(&mut self, b: u8, next: State) {
        self.raw.push(b);
        self.state = next;
    }

    /// Past the limit the rest is read and dropped, so it never reaches the
    /// screen as text; the command it leaves is cut short and refused.
    fn keep(&mut self, b: u8) {
        if self.inner.len() <= MAX_IMAGE {
            self.inner.push(b);
        }
    }

    fn reset(&mut self) {
        self.raw.clear();
        self.inner.clear();
        self.state = State::Ground;
    }

    /// Not ours after all.
    fn give_back(&mut self, b: u8, text: &mut Vec<u8>) {
        text.append(&mut self.raw);
        self.state = State::Ground;
        if b == 0x1b {
            self.raw.push(b);
            self.state = State::Escape;
        } else {
            text.push(b);
        }
    }

    /// The graphics in an unwrapped passthrough. Anything else in it was
    /// meant for the terminal, past tmux, and is dropped as it always was.
    fn unwrapped(&mut self, inner: &[u8], out: &mut Vec<Command>) {
        let mut rest = inner;
        while let Some(at) = find(rest, b"\x1b_G") {
            rest = &rest[at + 3..];
            let Some(end) = find(rest, b"\x1b\\") else { return };
            self.command(&rest[..end], out);
            rest = &rest[end + 2..];
        }
    }

    /// One graphics escape, without its `ESC _ G` and `ESC \`.
    fn command(&mut self, body: &[u8], out: &mut Vec<Command>) {
        let cut = body.iter().position(|b| *b == b';').unwrap_or(body.len());
        let (keys, data) = (&body[..cut], body.get(cut + 1..).unwrap_or_default());
        let Ok(keys) = std::str::from_utf8(keys) else { return };
        // Only what cannot end the escape early goes on to the terminal.
        let is_base64 = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=');
        if body.len() > MAX_IMAGE || !data.iter().all(is_base64) {
            self.partial = None;
            return;
        }
        let get = |key: &str| {
            keys.split(',')
                .find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key))
                .map(|kv| kv.1)
        };
        let more = get("m") == Some("1");
        if let Some(Command::Send { data: held, .. }) = &mut self.partial {
            held.extend_from_slice(data);
            let too_big = held.len() > MAX_IMAGE;
            if too_big {
                self.partial = None;
            } else if !more {
                out.extend(self.partial.take());
            }
            return;
        }
        let id = get("i").and_then(|i| i.parse::<u32>().ok()).filter(|i| *i > 0);
        let action = get("a").unwrap_or("t");
        if action == "d" {
            out.extend(match (get("d").unwrap_or("a"), id) {
                ("i" | "I", Some(id)) => Some(Command::Delete { id }),
                ("a" | "A", _) => Some(Command::DeleteAll),
                _ => None,
            });
            return;
        }
        // A file or shared memory is on the program's machine, which over SSH
        // is not the terminal's.
        let wanted = match action {
            "T" | "p" => get("U") == Some("1"),
            "t" => true,
            _ => false,
        };
        let (Some(id), true, "d") = (id, wanted, get("t").unwrap_or("d")) else { return };
        let keys = keys
            .split(',')
            .filter(|kv| {
                kv.split_once('=').is_some_and(|(k, v)| {
                    matches!(
                        k,
                        "a" | "U" | "f" | "s" | "v" | "o" | "c" | "r" | "x" | "y" | "w" | "h" | "p"
                    ) && !v.is_empty()
                        && v.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            })
            .collect::<Vec<_>>()
            .join(",");
        let command = Command::Send { id, keys, data: data.to_vec(), places_only: action == "p" };
        if more {
            self.partial = Some(command);
        } else {
            out.push(command);
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

struct Image {
    id: u32,
    /// The keys and data of what draws it, for a terminal that has lost it or
    /// never had it.
    sent: Vec<(String, Vec<u8>)>,
}

impl Image {
    fn escapes(&self, id: u32) -> Vec<u8> {
        self.sent.iter().flat_map(|(keys, data)| encode(id, keys, data)).collect()
    }

    fn size(&self) -> usize {
        self.sent.iter().map(|(keys, data)| keys.len() + data.len()).sum()
    }
}

/// Every pane's images, under ids of ttree-tile's own, and what the terminal
/// has yet to be sent about them.
pub struct Pool {
    supported: bool,
    images: HashMap<(String, u32), Image>,
    last_id: u32,
    pending: Vec<u8>,
}

impl Pool {
    pub fn new(supported: bool) -> Self {
        Pool { supported, images: HashMap::new(), last_id: LAST_ID, pending: Vec::new() }
    }

    pub fn apply(&mut self, pane: &str, command: Command) {
        if !self.supported {
            return;
        }
        match command {
            Command::Send { id, keys, data, places_only } => {
                let key = (pane.to_string(), id);
                if places_only && !self.images.contains_key(&key) {
                    // Nothing to place. Claude Code asks for one it knows is
                    // not there, to hear whether anybody answers.
                    return;
                }
                let own = match self.images.get(&key) {
                    Some(image) => image.id,
                    None => self.next_id(),
                };
                self.pending.extend(encode(own, &keys, &data));
                let kept: usize = self.images.values().map(Image::size).sum();
                let image = self.images.entry(key).or_insert(Image { id: own, sent: Vec::new() });
                if !places_only {
                    image.sent.clear();
                }
                if kept + keys.len() + data.len() <= MAX_KEPT {
                    image.sent.push((keys, data));
                }
            }
            Command::Delete { id } => {
                if let Some(image) = self.images.remove(&(pane.to_string(), id)) {
                    self.pending.extend(delete(image.id));
                }
            }
            Command::DeleteAll => self.remove_pane(pane),
        }
    }

    pub fn remove_pane(&mut self, pane: &str) {
        let pending = &mut self.pending;
        self.images.retain(|(p, _), image| {
            let gone = p == pane;
            if gone {
                pending.extend(delete(image.id));
            }
            !gone
        });
    }

    /// ttree-tile's id for a pane's image.
    pub fn id(&self, pane: &str, theirs: u32) -> Option<u32> {
        self.images.iter().find(|((p, i), _)| *i == theirs && p == pane).map(|(_, i)| i.id)
    }

    /// What to write to the terminal before the next frame.
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    /// Send every image again: the terminal was somebody else's for a while.
    pub fn resend(&mut self) {
        self.pending = self.images.values().flat_map(|i| i.escapes(i.id)).collect();
    }

    /// A pane's images as its program sent them, one after another, for an
    /// instance that joins after they went by.
    pub fn replay(&self, pane: &str) -> Vec<Vec<u8>> {
        self.images
            .iter()
            .filter(|((p, _), _)| p == pane)
            .map(|((_, i), m)| m.escapes(*i))
            .collect()
    }

    fn next_id(&mut self) -> u32 {
        loop {
            self.last_id = if self.last_id >= LAST_ID { FIRST_ID } else { self.last_id + 1 };
            if self.images.len() >= (LAST_ID - FIRST_ID) as usize
                || self.images.values().all(|i| i.id != self.last_id)
            {
                return self.last_id;
            }
        }
    }
}

/// `q=2`: no answer, which would arrive as keys.
fn encode(id: u32, keys: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    let mut chunks = data.chunks(CHUNK).peekable();
    let first = chunks.next().unwrap_or_default();
    let more = |last: bool| if last { "" } else { ",m=1" };
    out.extend(format!("\x1b_G{keys},i={id},q=2{};", more(chunks.peek().is_none())).bytes());
    out.extend_from_slice(first);
    out.extend_from_slice(b"\x1b\\");
    while let Some(chunk) = chunks.next() {
        out.extend(format!("\x1b_Gm={},q=2;", u8::from(chunks.peek().is_some())).bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

fn delete(id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\").into_bytes()
}

/// Frees every image ttree-tile may have sent, for handing the terminal back.
/// A range, so a panic can write it without knowing what was sent.
pub fn delete_every_image() -> String {
    format!("\x1b_Ga=d,d=R,x={FIRST_ID},y={LAST_ID},q=2\x1b\\")
}

/// Give a pane's placeholder cells ttree-tile's ids. A cell whose image is
/// not known, or any of them on a terminal that draws none, is left blank:
/// the character itself shows as a box.
pub fn recolor(buffer: &mut Buffer, area: Rect, id: impl Fn(u32) -> Option<u32>) {
    let area = area.intersection(buffer.area);
    for position in area.positions() {
        let Some(cell) = buffer.cell_mut(position) else { continue };
        if !cell.symbol().starts_with(PLACEHOLDER) {
            continue;
        }
        match cell_id(cell).and_then(&id) {
            Some(id) => {
                let [_, r, g, b] = id.to_be_bytes();
                let bg = cell.bg;
                cell.set_style(Style::reset().fg(Color::Rgb(r, g, b)).bg(bg));
            }
            None => {
                cell.set_symbol(" ");
            }
        }
    }
}

/// The program's id, from the cell's color. A third mark would be the id's
/// highest byte, which nothing seen uses, so such a cell is taken for unknown.
fn cell_id(cell: &Cell) -> Option<u32> {
    if cell.symbol().chars().count() > 3 {
        return None;
    }
    match cell.fg {
        Color::Indexed(i) => Some(u32::from(i)),
        Color::Rgb(r, g, b) => Some(u32::from_be_bytes([0, r, g, b])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Claude Code sends for a thumbnail, data shortened.
    const SHOW: &str =
        "\x1bPtmux;\x1b\x1b_Ga=T,U=1,q=2,f=100,i=174,c=17,r=8,p=1;iVBORw0KGgo=\x1b\x1b\\\x1b\\";

    fn scan(pieces: &[&[u8]]) -> (Vec<u8>, Vec<Command>) {
        let (mut scanner, mut text, mut out) = (Scanner::default(), Vec::new(), Vec::new());
        for piece in pieces {
            text.extend_from_slice(&scanner.feed(piece, &mut out));
        }
        (text, out)
    }

    fn shown() -> Command {
        Command::Send {
            id: 174,
            keys: "a=T,U=1,f=100,c=17,r=8,p=1".into(),
            data: b"iVBORw0KGgo=".to_vec(),
            places_only: false,
        }
    }

    #[test]
    fn an_image_is_taken_out_of_the_output_wherever_it_is_cut() {
        let stream = format!("before{SHOW}\x1b[31mafter");
        for at in 0..stream.len() {
            let (first, second) = stream.as_bytes().split_at(at);
            let (text, out) = scan(&[first, second]);
            assert_eq!(String::from_utf8(text).unwrap(), "before\x1b[31mafter", "cut at {at}");
            assert_eq!(out, [shown()], "cut at {at}");
        }
        // Bare, as a program outside tmux sends it, and two in one wrapper.
        let (text, out) = scan(&[b"\x1b_Ga=d,d=I,i=174,q=2\x1b\\x"]);
        assert_eq!((text.as_slice(), out), (b"x".as_slice(), vec![Command::Delete { id: 174 }]));
        let both = SHOW.replace("\x1b\x1b_Ga=T", "\x1b\x1b_Ga=d,d=I,i=174\x1b\x1b\\\x1b\x1b_Ga=T");
        assert_eq!(scan(&[both.as_bytes()]).1, [Command::Delete { id: 174 }, shown()]);
    }

    #[test]
    fn other_escapes_come_through_as_they_were() {
        for other in [
            "\x1b[0m\x1b(0lqk\x1b(B",
            "\x1bP1$r0m\x1b\\",
            "\x1bPtmuxed\x1b\\",
            "\x1b_not graphics\x1b\\",
            "\x1b\x1b[A",
            "\x1b]0;title\x07",
        ] {
            for at in 0..=other.len() {
                let (first, second) = other.as_bytes().split_at(at);
                // A last byte, so an ESC at the end is not still being held.
                let (text, out) = scan(&[first, second, b"."]);
                assert_eq!(text, format!("{other}.").into_bytes(), "{other:?} cut at {at}");
                assert!(out.is_empty());
            }
        }
        assert!(matches!(
            Scanner::default().feed(b"\x1b[1mplain\x1b[0m", &mut Vec::new()),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn an_image_in_several_escapes_is_one_command() {
        let (_, out) = scan(&[
            b"\x1b_Ga=T,U=1,i=7,m=1;AAAA\x1b\\",
            b"\x1b_Gm=1;BBBB\x1b\\\x1b_Gm=0;CC==\x1b\\",
        ]);
        let [Command::Send { id: 7, keys, data, .. }] = &out[..] else { panic!("{out:?}") };
        assert_eq!((keys.as_str(), data.as_slice()), ("a=T,U=1", b"AAAABBBBCC==".as_slice()));
    }

    #[test]
    fn what_a_pane_could_not_show_or_must_not_send_is_dropped() {
        for dropped in [
            // Placed at the cursor, a file, shared memory, a query, no id.
            "a=T,i=1,f=100;AAAA",
            "a=T,U=1,i=1,t=f;L3RtcC94",
            "a=T,U=1,i=1,t=s;L3RtcC94",
            "a=q,i=1;AAAA",
            "a=T,U=1;AAAA",
            // Not base64.
            "a=T,U=1,i=1;AA\u{7}AA",
        ] {
            let (text, out) = scan(&[format!("\x1b_G{dropped}\x1b\\").as_bytes()]);
            assert!(text.is_empty() && out.is_empty(), "{dropped}: {out:?}");
        }
        // A key that is not one of the protocol's does not go on.
        let (_, out) = scan(&[b"\x1b_Ga=T,U=1,i=1,c=\x07,evil=1;AAAA\x1b\\"]);
        let [Command::Send { keys, .. }] = &out[..] else { panic!("{out:?}") };
        assert_eq!(keys, "a=T,U=1");
    }

    #[test]
    fn two_panes_using_one_id_get_two() {
        let mut pool = Pool::new(true);
        pool.apply("%1", shown());
        pool.apply("%2", shown());
        let (one, two) = (pool.id("%1", 174).unwrap(), pool.id("%2", 174).unwrap());
        assert_ne!(one, two);
        let sent = String::from_utf8(pool.take()).unwrap();
        let wire = |id| format!("\x1b_Ga=T,U=1,f=100,c=17,r=8,p=1,i={id},q=2;iVBORw0KGgo=\x1b\\");
        assert_eq!(sent, wire(one) + &wire(two));
        assert!(pool.take().is_empty());

        // Sent again by its program, it keeps its id.
        pool.apply("%1", shown());
        assert_eq!(pool.id("%1", 174), Some(one));
        pool.take();
        // A pane that closes takes only its own along.
        pool.remove_pane("%1");
        assert_eq!(pool.take(), delete(one));
        assert_eq!((pool.id("%1", 174), pool.id("%2", 174)), (None, Some(two)));
        assert_eq!(pool.replay("%2"), [wire(174).into_bytes()]);
        pool.resend();
        assert_eq!(String::from_utf8(pool.take()).unwrap(), wire(two));
        // Claude Code places an image it never sent, to see who answers.
        let probe =
            Command::Send { id: 9, keys: "a=p,U=1".into(), data: Vec::new(), places_only: true };
        pool.apply("%2", probe);
        assert!(pool.take().is_empty());
    }

    #[test]
    fn a_large_image_goes_out_in_pieces_the_protocol_allows() {
        let data = vec![b'A'; CHUNK * 2 + 4];
        let wire = encode(5, "a=T,U=1", &data);
        let (_, out) = scan(&[&wire]);
        let [Command::Send { id: 5, data: back, .. }] = &out[..] else { panic!() };
        assert_eq!(*back, data);
        let sent = String::from_utf8(wire).unwrap();
        let sizes: Vec<_> =
            sent.split("\x1b\\").filter_map(|e| e.split_once(';')).map(|e| e.1.len()).collect();
        assert_eq!(sizes, [CHUNK, CHUNK, 4]);
    }

    #[test]
    fn placeholder_cells_take_the_terminals_id_or_go_blank() {
        let area = Rect::new(0, 0, 4, 1);
        let mut buffer = Buffer::empty(area);
        let mark = "\u{10EEEE}\u{305}\u{30D}";
        for (x, fg) in [(0, Color::Indexed(174)), (1, Color::Indexed(9)), (2, Color::Rgb(1, 2, 3))]
        {
            buffer[(x, 0)].set_symbol(mark).set_fg(fg);
        }
        buffer[(3, 0)].set_symbol("x").set_fg(Color::Indexed(174));
        recolor(&mut buffer, area, |id| match id {
            174 => Some(0x74_0001),
            0x01_0203 => Some(0x74_0002),
            _ => None,
        });
        assert_eq!((buffer[(0, 0)].symbol(), buffer[(0, 0)].fg), (mark, Color::Rgb(0x74, 0, 1)));
        assert_eq!(buffer[(1, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].fg, Color::Rgb(0x74, 0, 2));
        assert_eq!((buffer[(3, 0)].symbol(), buffer[(3, 0)].fg), ("x", Color::Indexed(174)));
    }

    #[test]
    fn images_are_for_ghostty_and_kitty_outside_tmux() {
        let with = |term: &str, tmux: Option<&str>| {
            supported_by(|name| match name {
                "TERM" => Some(term.to_string()),
                "TMUX" => tmux.map(str::to_string),
                _ => None,
            })
        };
        assert!(with("xterm-ghostty", None) && with("xterm-kitty", None));
        assert!(!with("xterm-256color", None));
        assert!(!with("xterm-ghostty", Some("/tmp/tmux-1000/default,1,0")));
    }
}
