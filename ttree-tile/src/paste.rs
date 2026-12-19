//! Pastes through the kitty clipboard protocol (OSC 5522), which is how an
//! image on the clipboard of the machine the terminal runs on reaches a pane
//! here, over SSH included.
//!
//! A terminal (Ghostty 1.4, kitty) with paste events on (`CSI ? 5522 h`)
//! sends no bracketed paste any more. Every paste is an offer: a list of the
//! MIME types on its clipboard and a one-time password, framed as a read
//! reply. ttree picks one type and asks for it with that password, which the
//! terminal honours without a permission prompt, and gets the data back in
//! base64 chunks:
//!
//! ```text
//! T: OSC 5522;type=read:status=OK:pw=<b64> ST
//! T: OSC 5522;type=read:status=DATA:mime=Lg==:pw=<b64>;<b64 of "text/plain image/png"> ST
//! T: OSC 5522;type=read:status=DONE:pw=<b64> ST
//! A: OSC 5522;type=read:pw=<b64>:name=UGFzdGUgZXZlbnQ=;<b64 of "image/png"> ST
//! T: OSC 5522;type=read:status=OK ST
//! T: OSC 5522;type=read:status=DATA:mime=<b64 of "image/png">;<b64, at most 4096 bytes> ST
//! T: OSC 5522;type=read:status=DONE ST
//! ```
//!
//! Text then takes the same way a bracketed paste always has. An image is
//! saved to a private file on the machine ttree runs on ([`save_image`]) and
//! its path is pasted, which Claude Code turns into an attached image. Not
//! the clipboard and Ctrl+V: a program started from an SSH session has no
//! display to reach a clipboard through, so Claude Code there answers Ctrl+V
//! with "no image over SSH" whatever the clipboard holds.
//!
//! crossterm cannot parse an OSC from the terminal: it reads `ESC ]` as
//! Alt+`]` and every byte after it as a keypress. [`Assembler`] sits in the
//! input thread and turns that run of keys back into the packet, and lets
//! anything that is not one through untouched. The packet then travels the
//! input channel as an [`Event::Paste`] holding [`MARK`] and the packet's
//! body, so nothing between the thread and the handler has to know about it;
//! a real paste cannot hold the marker.
//!
//! Spec: <https://sw.kovidgoyal.net/kitty/clipboard/> and the paste events
//! extension at <https://rockorager.dev/misc/bracketed-paste-mime/>.

use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ttree_core::base64;

/// Turn paste events on. A terminal that does not know mode 5522 ignores it
/// and keeps sending bracketed pastes, which still work.
pub const ENABLE: &str = "\x1b[?5522h";
/// Turn them off again, on exit and before handing the terminal to tmux.
pub const DISABLE: &str = "\x1b[?5522l";

/// Prefix of the [`Event::Paste`] that carries a reassembled OSC 5522 body.
/// Private-use characters, which a terminal's bracketed paste never sends
/// here: with paste events on there is no bracketed paste at all, and
/// without them no OSC 5522 arrives to be marked.
pub const MARK: &str = "\u{f8ff}ttree-osc5522\u{f8ff}";

/// Everything a packet body starts with after `ESC ]`.
const PREFIX: &str = "5522;";

/// The most an OSC body may hold before it is taken for something else: a
/// 4096-byte chunk is 5464 characters of base64.
const MAX_BODY: usize = 64 * 1024;

/// The human name the extension asks a paste event's password to carry.
const PASTE_EVENT_NAME: &str = "Paste event";

/// How long to wait for what follows a bare Escape. Short, because it delays
/// every Escape typed; the rest of a sequence split there is already on its
/// way.
const AFTER_ESCAPE: Duration = Duration::from_millis(25);
/// How long to wait after an Alt+`]` that may have been typed by hand.
const AFTER_INTRO: Duration = Duration::from_millis(200);
/// How long to wait for the rest of what is certainly a packet, or for the
/// next packet of a paste under way: as long as a slow link may pause.
const INSIDE_PACKET: Duration = Duration::from_secs(5);

/// Reassembles OSC 5522 packets from the keypresses crossterm made of them.
///
/// The bytes arrive in pieces, and a piece can end anywhere. crossterm
/// reports an `ESC` at the end of a piece as the Escape key, with the `]` or
/// `\` after it as a plain character, so both spellings of each are taken:
/// an image over SSH is hundreds of pieces, and some always end there.
#[derive(Default)]
pub struct Assembler {
    /// The keys taken so far, handed back if they turn out to be typing
    /// rather than a packet.
    held: Vec<Event>,
    /// Their characters, `5522;...` once it is a packet.
    body: String,
    stage: Stage,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Stage {
    #[default]
    Idle,
    /// A bare Escape: the first half of `ESC ]`, or the key.
    Escape,
    /// After `ESC ]`.
    Body,
    /// A bare Escape inside a body: the first half of `ESC \`.
    BodyEscape,
}

impl Assembler {
    /// How long the input thread may wait for the next key before calling
    /// [`Assembler::flush`], or None when nothing is held.
    pub fn patience(&self) -> Option<Duration> {
        match self.stage {
            Stage::Idle => None,
            _ if self.is_packet() => Some(INSIDE_PACKET),
            Stage::Escape => Some(AFTER_ESCAPE),
            Stage::Body | Stage::BodyEscape => Some(AFTER_INTRO),
        }
    }

    /// Whether what is held can only be a packet. Nobody types
    /// Alt+`]` `5522;` and means it, so from here on it is never given back
    /// as typing: a broken packet is dropped, not spilled into a pane.
    fn is_packet(&self) -> bool {
        self.body.starts_with(PREFIX)
    }

    /// Take one event; return what goes on to the loop, in order.
    pub fn feed(&mut self, event: Event) -> Vec<Event> {
        let escape = is_key(&event, KeyCode::Esc, KeyModifiers::NONE);
        match self.stage {
            Stage::Idle => {
                self.stage = if is_key(&event, KeyCode::Char(']'), KeyModifiers::ALT) {
                    Stage::Body
                } else if escape {
                    Stage::Escape
                } else {
                    return vec![event];
                };
                self.held.push(event);
                return Vec::new();
            }
            Stage::Escape => {
                if plain_char(&event) == Some(']') {
                    self.stage = Stage::Body;
                    self.held.push(event);
                    return Vec::new();
                }
                return self.give_up(event);
            }
            Stage::Body | Stage::BodyEscape => {}
        }
        // A resize or a focus change can land between two pieces of a packet
        // and is no part of it.
        if !matches!(event, Event::Key(_)) && self.is_packet() {
            return vec![event];
        }
        let split_end = self.stage == Stage::BodyEscape && plain_char(&event) == Some('\\');
        let terminator = split_end
            || is_key(&event, KeyCode::Char('\\'), KeyModifiers::ALT)
            || is_key(&event, KeyCode::Char('g'), KeyModifiers::CONTROL);
        if terminator && self.is_packet() {
            let body = std::mem::take(&mut self.body);
            self.held.clear();
            self.stage = Stage::Idle;
            return vec![Event::Paste(format!("{MARK}{}", &body[PREFIX.len()..]))];
        }
        if self.stage == Stage::Body {
            if escape && self.is_packet() {
                self.stage = Stage::BodyEscape;
                return Vec::new();
            }
            if let Some(c) = plain_char(&event) {
                self.body.push(c);
                if self.is_packet() {
                    // Certain now, so the keys are not needed back.
                    self.held.clear();
                    if self.body.len() <= MAX_BODY {
                        return Vec::new();
                    }
                    return self.flush();
                }
                self.held.push(event);
                if PREFIX.starts_with(self.body.as_str()) {
                    return Vec::new();
                }
                return self.flush();
            }
        }
        self.give_up(event)
    }

    /// What was held was no packet, or a broken one. The event that showed
    /// it may start a run of its own.
    fn give_up(&mut self, event: Event) -> Vec<Event> {
        // The Escape that broke off a packet may open the next one, when the
        // end of this one was lost.
        let reopened = self.stage == Stage::BodyEscape && plain_char(&event) == Some(']');
        let mut out = self.flush();
        if reopened {
            self.stage = Stage::Body;
            return out;
        }
        out.extend(self.feed(event));
        out
    }

    /// Give back whatever is held, as it arrived, or drop it if it was part
    /// of a packet.
    pub fn flush(&mut self) -> Vec<Event> {
        self.stage = Stage::Idle;
        self.body.clear();
        std::mem::take(&mut self.held)
    }
}

fn is_key(event: &Event, code: KeyCode, modifiers: KeyModifiers) -> bool {
    matches!(event, Event::Key(KeyEvent { code: c, modifiers: m, kind: KeyEventKind::Press, .. })
        if *c == code && *m == modifiers)
}

/// The character of an unmodified (or only shifted) keypress.
fn plain_char(event: &Event) -> Option<char> {
    match event {
        Event::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers,
            kind: KeyEventKind::Press,
            ..
        }) if (*modifiers - KeyModifiers::SHIFT).is_empty() => Some(*c),
        _ => None,
    }
}

/// One packet: its `key=value` metadata and its payload, both as sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub meta: Vec<(String, String)>,
    pub payload: String,
}

impl Packet {
    /// Parse a body as [`Assembler`] marks it: everything after `5522;`.
    pub fn parse(body: &str) -> Option<Packet> {
        let (meta, payload) = body.split_once(';').unwrap_or((body, ""));
        let meta = meta
            .split(':')
            .filter(|kv| !kv.is_empty())
            .map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (k.to_string(), v.to_string())
            })
            .collect::<Vec<_>>();
        if meta.is_empty() {
            return None;
        }
        Some(Packet { meta, payload: payload.to_string() })
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.meta.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// What a paste comes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Nothing yet.
    Wait,
    /// Write this request to the terminal.
    Send(String),
    /// Text was pasted.
    Text(String),
    /// A PNG was pasted.
    Image(Vec<u8>),
    /// The paste came to nothing, and this says why.
    Failed(String),
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Idle,
    /// A paste event's list is arriving.
    Offer { pw: String, loc: Option<String>, mimes: Vec<String> },
    /// The type asked for is arriving.
    Reading { mime: String, data: Vec<u8> },
}

/// One paste at a time, from the offer to the data.
#[derive(Debug, Default)]
pub struct Session {
    state: State,
}

impl Session {
    /// Take one packet; say what follows from it.
    pub fn on_packet(&mut self, packet: &Packet) -> Step {
        if packet.get("type") != Some("read") {
            return Step::Wait;
        }
        let status = packet.get("status").unwrap_or("");
        // A paste event opens with its password; a reply to a read does not.
        // A new paste replaces one still in flight, which can only be a
        // reply that never finished.
        if status == "OK" {
            if let Some(pw) = packet.get("pw") {
                self.state = State::Offer {
                    pw: pw.to_string(),
                    loc: packet.get("loc").map(str::to_string),
                    mimes: Vec::new(),
                };
                return Step::Wait;
            }
        }
        match (&mut self.state, status) {
            (State::Offer { mimes, .. }, "DATA") if packet.get("mime") == Some("Lg==") => {
                if let Some(list) = base64::decode(&packet.payload) {
                    let list = String::from_utf8_lossy(&list).into_owned();
                    mimes.extend(list.split_ascii_whitespace().map(str::to_string));
                }
                Step::Wait
            }
            (State::Offer { .. }, "DONE") => {
                let State::Offer { pw, loc, mimes } = std::mem::take(&mut self.state) else {
                    return Step::Wait;
                };
                match choose(&mimes) {
                    Some(mime) => {
                        let request = read_request(&pw, loc.as_deref(), &mime);
                        self.state = State::Reading { mime, data: Vec::new() };
                        Step::Send(request)
                    }
                    None if mimes.is_empty() => Step::Wait,
                    None => Step::Failed(format!("nothing here can paste {}", mimes.join(", "))),
                }
            }
            (State::Reading { .. }, "OK") => Step::Wait,
            (State::Reading { data, .. }, "DATA") => match base64::decode(&packet.payload) {
                Some(chunk) => {
                    data.extend_from_slice(&chunk);
                    Step::Wait
                }
                None => {
                    self.state = State::Idle;
                    Step::Failed("the terminal sent a paste ttree could not read".into())
                }
            },
            (State::Reading { .. }, "DONE") => {
                let State::Reading { mime, data } = std::mem::take(&mut self.state) else {
                    return Step::Wait;
                };
                if mime == "image/png" {
                    if is_whole_png(&data) {
                        Step::Image(data)
                    } else {
                        Step::Failed("the image arrived incomplete; paste it again".into())
                    }
                } else {
                    Step::Text(String::from_utf8_lossy(&data).into_owned())
                }
            }
            (State::Reading { .. }, error @ ("EPERM" | "ENOSYS" | "EBUSY" | "EIO" | "EINVAL")) => {
                self.state = State::Idle;
                Step::Failed(match error {
                    "EPERM" => "the terminal refused the paste".to_string(),
                    "EBUSY" => "the terminal's clipboard was busy; paste again".to_string(),
                    other => format!("the terminal could not paste ({other})"),
                })
            }
            _ => Step::Wait,
        }
    }
}

/// Whether every chunk of a PNG is there, through the closing `IEND`. A lost
/// packet leaves a file that starts like an image and fails to open, which is
/// better said here than by the program it is pasted into.
fn is_whole_png(data: &[u8]) -> bool {
    let Some(mut rest) = data.strip_prefix(b"\x89PNG\r\n\x1a\n") else { return false };
    // Each chunk: length, type, that much data, checksum.
    while let Some((head, tail)) = rest.split_first_chunk::<8>() {
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(next) = len.checked_add(4).and_then(|n| tail.get(n..)) else { return false };
        if &head[4..] == b"IEND" {
            return true;
        }
        rest = next;
    }
    false
}

/// Which of the offered types to ask for: text when there is any, since a
/// copy from a page or an editor offers an image of it as well, otherwise a
/// PNG.
fn choose(mimes: &[String]) -> Option<String> {
    let text = mimes
        .iter()
        .find(|m| *m == "text/plain")
        .or_else(|| mimes.iter().find(|m| m.starts_with("text/plain;") || *m == "UTF8_STRING"));
    text.or_else(|| mimes.iter().find(|m| *m == "image/png")).cloned()
}

/// The request for one type, with the paste event's password and name.
/// `pw` is passed on exactly as the terminal sent it, base64 and all.
fn read_request(pw: &str, loc: Option<&str>, mime: &str) -> String {
    let loc = loc.map(|l| format!(":loc={l}")).unwrap_or_default();
    format!(
        "\x1b]5522;type=read{loc}:pw={pw}:name={};{}\x1b\\",
        base64::encode(PASTE_EVENT_NAME.as_bytes()),
        base64::encode(mime.as_bytes())
    )
}

/// How long a pasted image is kept. Long enough for the program to have read
/// it, short enough that screenshots do not pile up.
const KEEP_IMAGES: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Where pasted images are saved: the runtime directory when there is one
/// (per user, private, and gone at logout), else a directory of this user's
/// own under the temporary directory.
pub fn image_dir() -> std::path::PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => std::path::PathBuf::from(dir).join("ttree-paste"),
        _ => std::env::temp_dir().join(format!("ttree-paste-{}", unsafe { libc::getuid() })),
    }
}

/// Save a pasted PNG in `dir` and answer its path, for pasting into the pane.
///
/// The directory is made `0700` and refused unless it is a real directory
/// (not a link) owned by this user and closed to everyone else, since under
/// the temporary directory someone else could have made it first. The file
/// is created new, `0600`. Images older than [`KEEP_IMAGES`] are removed.
pub fn save_image(dir: &std::path::Path, png: &[u8]) -> Result<std::path::PathBuf, String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let shown = dir.display();
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{shown}: {e}")),
    }
    let meta = std::fs::symlink_metadata(dir).map_err(|e| format!("{shown}: {e}"))?;
    if !meta.is_dir()
        || meta.uid() != unsafe { libc::getuid() }
        || meta.permissions().mode() & 0o077 != 0
    {
        return Err(format!("{shown} is not a private directory of this user's"));
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_some_and(|age| age > KEEP_IMAGES);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    for n in 0..100u32 {
        let path = dir.join(format!("paste-{stamp}-{n}.png"));
        let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path);
        match file {
            Ok(mut file) => {
                file.write_all(png).map_err(|e| format!("{}: {e}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Err(format!("{shown}: no free file name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    /// The keys crossterm makes of `bytes`: ESC and the byte after it is
    /// that key with Alt, a control byte is Ctrl and a letter, an upper case
    /// letter is shifted.
    fn crossterm_keys(bytes: &str) -> Vec<Event> {
        let mut out = Vec::new();
        let mut chars = bytes.chars();
        while let Some(c) = chars.next() {
            out.push(match c {
                '\x1b' => key(KeyCode::Char(chars.next().unwrap()), KeyModifiers::ALT),
                '\x07' => key(KeyCode::Char('g'), KeyModifiers::CONTROL),
                c if c.is_ascii_uppercase() => key(KeyCode::Char(c), KeyModifiers::SHIFT),
                c => key(KeyCode::Char(c), KeyModifiers::NONE),
            });
        }
        out
    }

    fn assemble(bytes: &str) -> Vec<Event> {
        let mut a = Assembler::default();
        let mut out: Vec<Event> =
            crossterm_keys(bytes).into_iter().flat_map(|e| a.feed(e)).collect();
        out.extend(a.flush());
        out
    }

    fn body_of(event: &Event) -> Option<&str> {
        match event {
            Event::Paste(text) => text.strip_prefix(MARK),
            _ => None,
        }
    }

    #[test]
    fn a_packet_comes_back_whole_from_the_keys_crossterm_made_of_it() {
        // The extension's own example, ended with ST and then with BEL.
        let out = assemble("\x1b]5522;type=read:status=OK:pw=c2VjcmV0MTIz\x1b\\");
        assert_eq!(out.len(), 1);
        assert_eq!(body_of(&out[0]), Some("type=read:status=OK:pw=c2VjcmV0MTIz"));
        let out = assemble("\x1b]5522;type=read:status=DONE\x07");
        assert_eq!(body_of(&out[0]), Some("type=read:status=DONE"));
        // Two in a row, as a reply arrives.
        let out =
            assemble("\x1b]5522;type=read:status=OK\x1b\\\x1b]5522;type=read:status=DONE\x1b\\");
        assert_eq!(
            out.iter().filter_map(body_of).collect::<Vec<_>>(),
            ["type=read:status=OK", "type=read:status=DONE"]
        );
    }

    #[test]
    fn typing_that_only_looks_like_the_start_of_a_packet_goes_through_unchanged() {
        // Alt+] then ordinary letters: every key reaches the loop, in order.
        let keys = crossterm_keys("\x1b]abc");
        assert_eq!(assemble("\x1b]abc"), keys);
        // A prefix that stops matching part way.
        let keys = crossterm_keys("\x1b]552x");
        assert_eq!(assemble("\x1b]552x"), keys);
        // A non-character key ends it too, and is itself delivered.
        let mut a = Assembler::default();
        let mut out = Vec::new();
        for e in crossterm_keys("\x1b]55") {
            out.extend(a.feed(e));
        }
        out.extend(a.feed(key(KeyCode::Enter, KeyModifiers::NONE)));
        let mut want = crossterm_keys("\x1b]55");
        want.push(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(out, want);
        assert_eq!(a.patience(), None);
        // A lone Alt+] is held only until flushed.
        let mut a = Assembler::default();
        assert!(a.feed(key(KeyCode::Char(']'), KeyModifiers::ALT)).is_empty());
        assert_eq!(a.patience(), Some(AFTER_INTRO));
        assert_eq!(a.flush(), vec![key(KeyCode::Char(']'), KeyModifiers::ALT)]);
    }

    /// The keys crossterm makes of `bytes` arriving in two pieces: an ESC
    /// that ends the first piece is the Escape key.
    fn in_two_pieces(bytes: &str, at: usize) -> Vec<Event> {
        let (first, second) = bytes.split_at(at);
        let mut keys = match first.strip_suffix('\x1b') {
            Some(start) => {
                let mut keys = crossterm_keys(start);
                keys.push(key(KeyCode::Esc, KeyModifiers::NONE));
                keys
            }
            None => crossterm_keys(first),
        };
        keys.extend(crossterm_keys(second));
        keys
    }

    #[test]
    fn a_packet_cut_anywhere_is_still_one_packet() {
        // Every chunk of an image whose piece ended on an ESC was typed into
        // the pane as base64, and was missing from the image.
        let bytes =
            "\x1b]5522;type=read:status=DATA;AAAA\x1b\\\x1b]5522;type=read:status=DONE\x1b\\";
        for at in 1..bytes.len() {
            let mut a = Assembler::default();
            let out: Vec<Event> =
                in_two_pieces(bytes, at).into_iter().flat_map(|e| a.feed(e)).collect();
            assert_eq!(
                out.iter().map(body_of).collect::<Vec<_>>(),
                [Some("type=read:status=DATA;AAAA"), Some("type=read:status=DONE")],
                "cut at {at}"
            );
            assert_eq!(a.patience(), None, "cut at {at}");
        }
    }

    #[test]
    fn a_broken_packet_is_dropped_and_never_typed() {
        // The rest never comes.
        let mut a = Assembler::default();
        for e in crossterm_keys("\x1b]5522;type=read:status=DATA;AAAA") {
            assert!(a.feed(e).is_empty());
        }
        assert_eq!(a.patience(), Some(INSIDE_PACKET), "a slow link is waited for");
        assert!(a.flush().is_empty());
        // Its end is lost and the next one opens, the ESC split off or not.
        let lost = "\x1b]5522;type=read:status=DATA;AAAA";
        let next = "\x1b]5522;type=read:status=DONE\x1b\\";
        for at in [lost.len(), lost.len() + 1] {
            let mut a = Assembler::default();
            let out: Vec<Event> = in_two_pieces(&format!("{lost}{next}"), at)
                .into_iter()
                .flat_map(|e| a.feed(e))
                .collect();
            let bodies: Vec<_> = out.iter().map(body_of).collect();
            assert_eq!(bodies, [Some("type=read:status=DONE")], "cut at {at}");
        }
        // A resize between two pieces goes through and breaks nothing.
        let mut a = Assembler::default();
        let mut out = Vec::new();
        for e in crossterm_keys("\x1b]5522;type=read:st") {
            out.extend(a.feed(e));
        }
        out.extend(a.feed(Event::Resize(80, 24)));
        for e in crossterm_keys("atus=DONE\x1b\\") {
            out.extend(a.feed(e));
        }
        assert_eq!(out[0], Event::Resize(80, 24));
        assert_eq!(body_of(&out[1]), Some("type=read:status=DONE"));
    }

    #[test]
    fn an_escape_is_held_only_a_moment_and_then_goes_through() {
        let esc = || key(KeyCode::Esc, KeyModifiers::NONE);
        let mut a = Assembler::default();
        assert!(a.feed(esc()).is_empty());
        assert_eq!(a.patience(), Some(AFTER_ESCAPE));
        assert_eq!(a.flush(), vec![esc()]);
        // Followed straight away by other keys, in order.
        let j = key(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(a.feed(esc()).is_empty());
        assert_eq!(a.feed(j.clone()), vec![esc(), j]);
        // Twice: the second is held in its turn.
        assert!(a.feed(esc()).is_empty());
        assert_eq!(a.feed(esc()), vec![esc()]);
        assert_eq!(a.flush(), vec![esc()]);
    }

    #[test]
    fn a_png_missing_its_end_is_not_whole() {
        let png = base64::decode(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
        )
        .unwrap();
        assert!(is_whole_png(&png));
        for cut in 0..png.len() - 4 {
            assert!(!is_whole_png(&png[..cut]), "cut to {cut}");
        }
        // A piece gone from the middle, the end still there.
        let holed: Vec<u8> = png[..45].iter().chain(&png[50..]).copied().collect();
        assert!(!is_whole_png(&holed));
    }

    #[test]
    fn an_image_is_saved_privately_and_old_ones_are_cleared() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ttree-paste-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        let dir = root.join("images");
        let first = save_image(&dir, b"one").unwrap();
        let second = save_image(&dir, b"two").unwrap();
        assert_ne!(first, second, "two pastes in one millisecond keep both");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        assert!(second.extension().is_some_and(|e| e == "png"));
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&second), 0o600);
        // A day old: removed by the next save.
        let day_ago =
            std::time::SystemTime::now() - KEEP_IMAGES - std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&first).unwrap().set_modified(day_ago).unwrap();
        save_image(&dir, b"three").unwrap();
        // By content: the new image may take the name the old one freed.
        let mut kept: Vec<Vec<u8>> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| std::fs::read(e.path()).unwrap())
            .collect();
        kept.sort();
        assert_eq!(kept, vec![b"three".to_vec(), b"two".to_vec()]);
        // A directory others can enter is refused, as is a link to one.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(save_image(&dir, b"x").is_err());
        let link = root.join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(save_image(&link, b"x").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn packet(body: &str) -> Packet {
        Packet::parse(body).unwrap()
    }

    fn offer(session: &mut Session, mimes: &str) -> Step {
        assert_eq!(session.on_packet(&packet("type=read:status=OK:pw=c2VjcmV0MTIz")), Step::Wait);
        let list = base64::encode(mimes.as_bytes());
        assert_eq!(
            session.on_packet(&packet(&format!(
                "type=read:status=DATA:mime=Lg==:pw=c2VjcmV0MTIz;{list}"
            ))),
            Step::Wait
        );
        session.on_packet(&packet("type=read:status=DONE:pw=c2VjcmV0MTIz"))
    }

    #[test]
    fn a_text_paste_is_asked_for_with_its_password_and_comes_back_as_text() {
        let mut s = Session::default();
        let step = offer(&mut s, "text/plain\n");
        // The extension's own request, byte for byte.
        assert_eq!(
            step,
            Step::Send(
                "\x1b]5522;type=read:pw=c2VjcmV0MTIz:name=UGFzdGUgZXZlbnQ=;dGV4dC9wbGFpbg==\x1b\\"
                    .into()
            )
        );
        assert_eq!(s.on_packet(&packet("type=read:status=OK")), Step::Wait);
        assert_eq!(
            s.on_packet(&packet(
                "type=read:status=DATA:mime=dGV4dC9wbGFpbg==;SGVsbG8sIHdvcmxkIQ=="
            )),
            Step::Wait
        );
        assert_eq!(
            s.on_packet(&packet("type=read:status=DONE")),
            Step::Text("Hello, world!".into())
        );
    }

    #[test]
    fn an_image_arrives_in_chunks_and_text_wins_when_both_are_offered() {
        let mut s = Session::default();
        let Step::Send(request) = offer(&mut s, "image/png text/html") else { panic!() };
        assert!(
            request.ends_with(&format!(";{}\x1b\\", base64::encode(b"image/png"))),
            "{request:?}"
        );
        // A PNG in outline, its one data chunk longer than a packet carries.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, len) in [(b"IDAT", 10_000u32), (b"IEND", 0)] {
            png.extend(len.to_be_bytes());
            png.extend(kind);
            png.extend((0..len).map(|i| (i % 251) as u8));
            png.extend([0; 4]);
        }
        s.on_packet(&packet("type=read:status=OK"));
        let mime = base64::encode(b"image/png");
        for chunk in png.chunks(4096) {
            let body = format!("type=read:status=DATA:mime={mime};{}", base64::encode(chunk));
            assert_eq!(s.on_packet(&packet(&body)), Step::Wait);
        }
        assert_eq!(s.on_packet(&packet("type=read:status=DONE")), Step::Image(png));

        let mut s = Session::default();
        let Step::Send(request) = offer(&mut s, "text/html text/plain image/png") else { panic!() };
        assert!(
            request.ends_with(&format!(";{}\x1b\\", base64::encode(b"text/plain"))),
            "{request:?}"
        );
    }

    #[test]
    fn the_primary_selection_is_asked_for_where_the_paste_came_from() {
        let mut s = Session::default();
        s.on_packet(&packet("type=read:status=OK:loc=primary:pw=eA=="));
        s.on_packet(&packet(&format!(
            "type=read:status=DATA:mime=Lg==;{}",
            base64::encode(b"text/plain")
        )));
        let Step::Send(request) = s.on_packet(&packet("type=read:status=DONE")) else { panic!() };
        assert!(
            request.starts_with("\x1b]5522;type=read:loc=primary:pw=eA==:name="),
            "{request:?}"
        );
    }

    #[test]
    fn refusals_and_unpastable_offers_say_so() {
        let mut s = Session::default();
        offer(&mut s, "image/png");
        assert_eq!(
            s.on_packet(&packet("type=read:status=EPERM")),
            Step::Failed("the terminal refused the paste".into())
        );
        // Nothing usable on offer.
        let mut s = Session::default();
        assert!(
            matches!(offer(&mut s, "text/uri-list"), Step::Failed(m) if m.contains("text/uri-list"))
        );
        // An empty offer is no paste at all.
        let mut s = Session::default();
        assert_eq!(offer(&mut s, ""), Step::Wait);
        // A new paste replaces a reply that never finished.
        let mut s = Session::default();
        offer(&mut s, "image/png");
        assert!(
            matches!(offer(&mut s, "text/plain"), Step::Send(r) if r.ends_with(&format!(";{}\x1b\\", base64::encode(b"text/plain"))))
        );
    }
}
