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
//! Text then takes the same way a bracketed paste always has. An image goes
//! on the clipboard of the machine ttree runs on ([`put_image`]), and the
//! pane is sent Ctrl+V, so a program there such as Claude Code pastes it as
//! if it had been copied on that machine.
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

/// Reassembles OSC 5522 packets from the keypresses crossterm made of them.
#[derive(Default)]
pub struct Assembler {
    /// The keys taken since `Alt+]`, handed back if they turn out to be
    /// typing rather than a packet.
    held: Vec<Event>,
    /// Their characters, `5522;...` once it is a packet.
    body: String,
    capturing: bool,
}

impl Assembler {
    /// Whether keys are being held. The input thread waits for more only so
    /// long while it is, then gives them back with [`Assembler::flush`], so
    /// an Alt+`]` typed by hand is never stuck.
    pub fn capturing(&self) -> bool {
        self.capturing
    }

    /// Take one event; return what goes on to the loop, in order.
    pub fn feed(&mut self, event: Event) -> Vec<Event> {
        if !self.capturing {
            if is_key(&event, KeyCode::Char(']'), KeyModifiers::ALT) {
                self.capturing = true;
                self.held.push(event);
                return Vec::new();
            }
            return vec![event];
        }
        let terminator = is_key(&event, KeyCode::Char('\\'), KeyModifiers::ALT)
            || is_key(&event, KeyCode::Char('g'), KeyModifiers::CONTROL);
        if terminator && self.body.starts_with(PREFIX) {
            let body = std::mem::take(&mut self.body);
            self.held.clear();
            self.capturing = false;
            return vec![Event::Paste(format!("{MARK}{}", &body[PREFIX.len()..]))];
        }
        if let Some(c) = plain_char(&event) {
            self.body.push(c);
            self.held.push(event);
            let packet_so_far = if self.body.len() < PREFIX.len() {
                PREFIX.starts_with(self.body.as_str())
            } else {
                self.body.starts_with(PREFIX)
            };
            if packet_so_far && self.body.len() <= MAX_BODY {
                return Vec::new();
            }
            return self.flush();
        }
        // Anything else ends the run: it was typing after all. The event
        // itself may start a run of its own.
        let mut out = self.flush();
        out.extend(self.feed(event));
        out
    }

    /// Give back whatever is held, as it arrived.
    pub fn flush(&mut self) -> Vec<Event> {
        self.capturing = false;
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
                    Step::Image(data)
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

/// Put a PNG on the clipboard of the machine ttree runs on, for the program
/// in the pane to paste. `wl-copy` on Wayland, `xclip` on X11, `pbcopy`
/// cannot take an image, so macOS is not covered.
///
/// Over SSH the session has no `WAYLAND_DISPLAY`, so the first socket in the
/// runtime directory is used, which is the desktop session's: the clipboard
/// the program in the pane reads from. Both tools stay behind to serve the
/// clipboard, which is why their output goes nowhere and nothing waits for
/// them beyond taking the data.
pub fn put_image(png: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut wayland = std::env::var_os("WAYLAND_DISPLAY");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).or_else(|| {
        let uid = std::fs::metadata("/proc/self").ok().map(|m| {
            use std::os::unix::fs::MetadataExt;
            m.uid()
        })?;
        Some(std::path::PathBuf::from(format!("/run/user/{uid}")))
    });
    if wayland.is_none() {
        wayland = runtime.as_ref().and_then(|dir| {
            let mut sockets: Vec<String> = std::fs::read_dir(dir)
                .ok()?
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
                .collect();
            sockets.sort();
            sockets.into_iter().next().map(Into::into)
        });
    }
    let mut tries: Vec<Command> = Vec::new();
    if let Some(display) = &wayland {
        let mut c = Command::new("wl-copy");
        c.args(["--type", "image/png"]).env("WAYLAND_DISPLAY", display);
        if let Some(dir) = &runtime {
            c.env("XDG_RUNTIME_DIR", dir);
        }
        tries.push(c);
    }
    if std::env::var_os("DISPLAY").is_some() {
        let mut c = Command::new("xclip");
        c.args(["-selection", "clipboard", "-t", "image/png", "-i"]);
        tries.push(c);
    }
    if tries.is_empty() {
        return Err("no clipboard here to paste an image into (needs Wayland or X11)".into());
    }
    let mut last = String::new();
    for mut command in tries {
        let name = command.get_program().to_string_lossy().into_owned();
        let child =
            command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                last = format!("{name}: {e}");
                continue;
            }
        };
        let wrote = child.stdin.take().map(|mut stdin| stdin.write_all(png));
        // Both fork a server and exit once they hold the data.
        match (wrote, child.wait()) {
            (Some(Ok(())), Ok(status)) if status.success() => return Ok(()),
            (_, Ok(status)) => last = format!("{name} failed ({status})"),
            (_, Err(e)) => last = format!("{name}: {e}"),
        }
    }
    Err(last)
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
        assert!(!a.capturing());
        // A lone Alt+] is held only until flushed.
        let mut a = Assembler::default();
        assert!(a.feed(key(KeyCode::Char(']'), KeyModifiers::ALT)).is_empty());
        assert!(a.capturing());
        assert_eq!(a.flush(), vec![key(KeyCode::Char(']'), KeyModifiers::ALT)]);
    }

    /// Run by hand on a Linux desktop, over SSH as well:
    /// `cargo test -p ttree-tile --lib put_image_reaches_this_desktops_clipboard -- --ignored`.
    /// Replaces the clipboard with a 1x1 PNG.
    #[test]
    #[ignore = "writes the desktop clipboard"]
    fn put_image_reaches_this_desktops_clipboard() {
        // A 1x1 PNG.
        let png = base64::decode(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
        )
        .unwrap();
        put_image(&png).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| {
            format!(
                "/run/user/{}",
                std::fs::metadata("/proc/self")
                    .map(|m| {
                        use std::os::unix::fs::MetadataExt;
                        m.uid()
                    })
                    .unwrap()
            )
        });
        let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-1".into());
        let back = std::process::Command::new("wl-paste")
            .args(["--type", "image/png"])
            .env("XDG_RUNTIME_DIR", runtime)
            .env("WAYLAND_DISPLAY", display)
            .output()
            .unwrap();
        assert_eq!(back.stdout, png);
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
        let png = (0..10_000u32).map(|i| (i % 251) as u8).collect::<Vec<_>>();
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
