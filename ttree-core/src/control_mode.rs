//! tmux control mode (`tmux -C`): one client that streams the output of every
//! pane in every window of a session at once.
//!
//! That fan-out is the whole reason the tiling manager is possible: a normal
//! tmux client shows one window at a time, but a control client receives
//! `%output` for panes in windows nobody is looking at, which is what lets
//! ttree-tile composite many tmux windows onto one screen. See
//! `docs/superpowers/specs/2026-09-12-i3-tiling-design.md`.
//!
//! Two properties of the protocol shape this module:
//!
//! - It is a **byte** protocol, not a text one. tmux escapes only bytes below
//!   `0x20` and the backslash itself (as `\ooo` octal); everything else,
//!   including UTF-8 continuation bytes, passes through raw. Decoding lines as
//!   `String` would corrupt any non-UTF-8 or split-sequence output, so lines
//!   are read and parsed as `[u8]` throughout.
//! - Every command gets a `%begin`/`%end` (or `%error`) block tagged with a
//!   command number, and tmux answers in the order it was asked. Replies are
//!   therefore matched FIFO against a queue of waiters rather than by parsing
//!   the number back out.
//!
//! One wrinkle makes that FIFO matching subtle: **attaching is itself a
//! command**, so tmux sends an unsolicited `%begin`/`%end` pair before any
//! command of ours. Letting that block pop the first waiter shifts every reply
//! by one, which shows up as `new-window` returning what `list-windows` was
//! asked for. [`ControlClient::attach`] therefore does not return until that
//! first block has gone by, so no waiter can ever be queued in front of it.

use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::tmux_socket::TmuxSocket;

/// Everything ttree-tile reacts to. Variants the tiling engine does not need
/// are kept as [`Notification::Other`] rather than dropped, so a future
/// milestone can handle one without touching the parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notification {
    /// Pane output. `pane` is a tmux pane id (`%0`), not a window id: the
    /// engine keeps a pane-to-leaf map because of this.
    Output {
        pane: String,
        data: Vec<u8>,
    },
    LayoutChange {
        window: String,
        layout: String,
        visible_layout: String,
        flags: String,
    },
    WindowAdd {
        window: String,
    },
    WindowClose {
        window: String,
    },
    WindowRenamed {
        window: String,
        name: String,
    },
    WindowPaneChanged {
        window: String,
        pane: String,
    },
    SessionChanged {
        session: String,
        name: String,
    },
    SessionWindowChanged {
        session: String,
        window: String,
    },
    SessionsChanged,
    UnlinkedWindowClose {
        window: String,
    },
    /// Flow control kicked in for a pane (`refresh-client -f pause-after=N`).
    Pause {
        pane: String,
    },
    Continue {
        pane: String,
    },
    /// The control client is going away; the tiling view shows a reconnect
    /// banner when it sees this.
    Exit {
        reason: Option<String>,
    },
    Other {
        kind: String,
        rest: String,
    },
}

/// One line of the control stream, classified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlLine {
    Begin(u64),
    End(u64),
    Error(u64),
    Notification(Notification),
    /// A reply line inside a `%begin`/`%end` block, or any line that isn't a
    /// recognizable notification.
    Data(Vec<u8>),
}

/// The result of one command sent to the control client.
#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub lines: Vec<Vec<u8>>,
    /// tmux answered `%error` instead of `%end`.
    pub error: bool,
}

impl Reply {
    /// The reply as text, newline-joined. Control-mode replies to the commands
    /// ttree-tile sends (`list-windows -F`, `new-window -P`) are always plain
    /// ASCII, so lossy decoding here cannot mangle anything that matters.
    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(|l| String::from_utf8_lossy(l).to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// First line, trimmed: the shape every `-P -F '#{...}'` reply has.
    pub fn first_line(&self) -> String {
        self.lines
            .first()
            .map(|l| String::from_utf8_lossy(l).trim().to_string())
            .unwrap_or_default()
    }
}

/// Where pane output goes. Implemented by the tiling engine, which feeds bytes
/// straight into the matching leaf's VT parser.
///
/// This is a trait rather than another channel on purpose: at the throughput
/// measured for a few busy panes (~25 MB/s, ~99k `%output` lines/s), pushing
/// every chunk through an unbounded channel would mean a per-chunk allocation
/// and unbounded memory growth whenever the renderer falls behind. Writing
/// into the parser from the reader task keeps the cost flat and lets the
/// renderer coalesce by reading the parser's screen whenever it happens to
/// draw.
pub trait OutputSink: Send + Sync + 'static {
    fn output(&self, pane: &str, data: &[u8]);
    /// Flow control: tmux paused a pane because the client fell behind. The
    /// engine decides whether to resume it.
    fn paused(&self, _pane: &str) {}
}

/// A no-op sink, for tests that only care about notifications.
pub struct NullSink;
impl OutputSink for NullSink {
    fn output(&self, _pane: &str, _data: &[u8]) {}
}

struct Job {
    cmd: String,
    reply: Option<oneshot::Sender<Reply>>,
}

/// A live `tmux -C` client.
pub struct ControlClient {
    cmd_tx: mpsc::UnboundedSender<Job>,
}

impl ControlClient {
    /// Attach to an existing session in control mode.
    ///
    /// `TMUX`/`TMUX_PANE` are cleared so this works when ttree-tile is itself
    /// running inside tmux, the same precaution ttree's preview takes.
    pub async fn attach(
        socket: &TmuxSocket,
        session: &str,
        sink: Arc<dyn OutputSink>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Notification>)> {
        let mut child = socket
            .command()
            .args(["-C", "attach-session", "-t", session])
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning tmux -C attach-session -t {session}"))?;

        let mut stdin = child.stdin.take().context("control client stdin")?;
        let stdout = child.stdout.take().context("control client stdout")?;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Job>();
        let (note_tx, note_rx) = mpsc::unbounded_channel::<Notification>();
        let (ready_tx, ready_rx) = oneshot::channel::<()>();

        // One task owns both directions. Writing and reading in the same
        // `select!` is what makes the FIFO reply queue safe without a mutex:
        // a command is queued and written in the same step, so no reply can
        // arrive before its waiter is in the queue.
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).split(b'\n');
            let mut pending: VecDeque<Option<oneshot::Sender<Reply>>> = VecDeque::new();
            let mut block: Option<Reply> = None;
            // Held until tmux has acknowledged the attach, so the block that
            // acknowledgement comes in cannot be mistaken for a reply.
            let mut ready = Some(ready_tx);
            loop {
                tokio::select! {
                    job = cmd_rx.recv() => {
                        let Some(job) = job else { break };
                        let mut line = job.cmd;
                        line.push('\n');
                        if stdin.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = stdin.flush().await;
                        pending.push_back(job.reply);
                    }
                    line = lines.next_segment() => {
                        let Ok(Some(mut raw)) = line else { break };
                        // `split` keeps no terminator, but tmux's control
                        // stream is CRLF on some paths.
                        if raw.last() == Some(&b'\r') {
                            raw.pop();
                        }
                        match parse_line(&raw) {
                            ControlLine::Begin(_) => block = Some(Reply::default()),
                            ref line @ (ControlLine::End(_) | ControlLine::Error(_)) => {
                                let mut reply = block.take().unwrap_or_default();
                                reply.error = matches!(line, ControlLine::Error(_));
                                if let Some(ready) = ready.take() {
                                    // The attach acknowledgement: not ours.
                                    let _ = ready.send(());
                                } else if let Some(Some(waiter)) = pending.pop_front() {
                                    let _ = waiter.send(reply);
                                }
                            }
                            ControlLine::Notification(Notification::Output { pane, data }) => {
                                sink.output(&pane, &data);
                            }
                            ControlLine::Notification(Notification::Pause { pane }) => {
                                sink.paused(&pane);
                                let _ = note_tx.send(Notification::Pause { pane });
                            }
                            ControlLine::Notification(n) => {
                                let exiting = matches!(n, Notification::Exit { .. });
                                let _ = note_tx.send(n);
                                if exiting {
                                    break;
                                }
                            }
                            ControlLine::Data(d) => {
                                if let Some(b) = block.as_mut() {
                                    b.lines.push(d);
                                }
                            }
                        }
                    }
                }
            }
            // Tell the engine the stream is gone, so it can show the reconnect
            // banner even when tmux died without sending %exit.
            let _ = note_tx.send(Notification::Exit { reason: None });
            let _ = child.start_kill();
        });

        // Wait for the attach to be acknowledged. A tmux that somehow sends no
        // such block still starts after the timeout rather than hanging: the
        // worst case is one shifted reply, not a dead process.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx).await;

        Ok((ControlClient { cmd_tx }, note_rx))
    }

    /// Queue a command, ignoring its reply. Used for the hot path
    /// (`resize-window`, `send-keys`) where the reply carries nothing.
    pub fn send(&self, cmd: impl Into<String>) -> Result<()> {
        self.cmd_tx
            .send(Job { cmd: cmd.into(), reply: None })
            .map_err(|_| anyhow::anyhow!("control client is gone"))
    }

    /// Run a command and wait for its `%begin`/`%end` block.
    pub async fn command(&self, cmd: impl Into<String>) -> Result<Reply> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Job { cmd: cmd.into(), reply: Some(tx) })
            .map_err(|_| anyhow::anyhow!("control client is gone"))?;
        rx.await.map_err(|_| anyhow::anyhow!("control client closed before replying"))
    }

    /// Whether the reader task is still running.
    pub fn is_alive(&self) -> bool {
        !self.cmd_tx.is_closed()
    }
}

/// Classify one line of the control stream. Pure, so the whole protocol is
/// unit tested against captured fixture lines with no tmux involved.
pub fn parse_line(line: &[u8]) -> ControlLine {
    if !line.starts_with(b"%") {
        return ControlLine::Data(line.to_vec());
    }
    let (kind, rest) = split_once(line, b' ');
    let kind_str = String::from_utf8_lossy(kind).to_string();
    let rest = rest.unwrap_or(b"");

    // `%output` is the only variant where the payload is bytes rather than
    // text, and the only one on the hot path, so it is matched first.
    if kind_str == "%output" {
        let (pane, data) = split_once(rest, b' ');
        return ControlLine::Notification(Notification::Output {
            pane: String::from_utf8_lossy(pane).to_string(),
            data: decode_escapes(data.unwrap_or(b"")),
        });
    }
    // `%extended-output %pane age : data` replaces %output once a client has
    // asked for output ages. Same payload, two extra fields.
    if kind_str == "%extended-output" {
        let (pane, r1) = split_once(rest, b' ');
        let (_age, r2) = split_once(r1.unwrap_or(b""), b' ');
        // Everything after the ": " marker is the payload.
        let data = match r2 {
            Some(r) if r.starts_with(b": ") => &r[2..],
            Some(r) if r.starts_with(b":") => &r[1..],
            other => other.unwrap_or(b""),
        };
        return ControlLine::Notification(Notification::Output {
            pane: String::from_utf8_lossy(pane).to_string(),
            data: decode_escapes(data),
        });
    }

    let rest_str = String::from_utf8_lossy(rest).to_string();
    let mut fields = rest_str.split_whitespace();
    match kind_str.as_str() {
        "%begin" => number_at(&rest_str, 1)
            .map(ControlLine::Begin)
            .unwrap_or(ControlLine::Data(line.to_vec())),
        "%end" => number_at(&rest_str, 1)
            .map(ControlLine::End)
            .unwrap_or(ControlLine::Data(line.to_vec())),
        "%error" => number_at(&rest_str, 1)
            .map(ControlLine::Error)
            .unwrap_or(ControlLine::Data(line.to_vec())),
        "%exit" => ControlLine::Notification(Notification::Exit {
            reason: if rest_str.trim().is_empty() {
                None
            } else {
                Some(rest_str.trim().to_string())
            },
        }),
        "%layout-change" => {
            let window = fields.next().unwrap_or_default().to_string();
            let layout = fields.next().unwrap_or_default().to_string();
            let visible_layout = fields.next().unwrap_or_default().to_string();
            let flags = fields.next().unwrap_or_default().to_string();
            ControlLine::Notification(Notification::LayoutChange {
                window,
                layout,
                visible_layout,
                flags,
            })
        }
        "%window-add" => ControlLine::Notification(Notification::WindowAdd {
            window: fields.next().unwrap_or_default().to_string(),
        }),
        "%window-close" | "%unlinked-window-close" => {
            let window = fields.next().unwrap_or_default().to_string();
            ControlLine::Notification(if kind_str == "%window-close" {
                Notification::WindowClose { window }
            } else {
                Notification::UnlinkedWindowClose { window }
            })
        }
        "%window-renamed" | "%unlinked-window-renamed" => {
            let window = fields.next().unwrap_or_default().to_string();
            // A window name can contain spaces, so it is the remainder, not a field.
            let name = rest_str.split_once(' ').map(|(_, n)| n.to_string()).unwrap_or_default();
            ControlLine::Notification(Notification::WindowRenamed { window, name })
        }
        "%window-pane-changed" => ControlLine::Notification(Notification::WindowPaneChanged {
            window: fields.next().unwrap_or_default().to_string(),
            pane: fields.next().unwrap_or_default().to_string(),
        }),
        "%session-changed" => {
            let session = fields.next().unwrap_or_default().to_string();
            let name = rest_str.split_once(' ').map(|(_, n)| n.to_string()).unwrap_or_default();
            ControlLine::Notification(Notification::SessionChanged { session, name })
        }
        "%session-window-changed" => {
            ControlLine::Notification(Notification::SessionWindowChanged {
                session: fields.next().unwrap_or_default().to_string(),
                window: fields.next().unwrap_or_default().to_string(),
            })
        }
        "%sessions-changed" => ControlLine::Notification(Notification::SessionsChanged),
        "%pause" => ControlLine::Notification(Notification::Pause {
            pane: fields.next().unwrap_or_default().to_string(),
        }),
        "%continue" => ControlLine::Notification(Notification::Continue {
            pane: fields.next().unwrap_or_default().to_string(),
        }),
        _ => ControlLine::Notification(Notification::Other { kind: kind_str, rest: rest_str }),
    }
}

/// Undo tmux's control-mode escaping: bytes below `0x20` and `\` itself arrive
/// as a backslash plus exactly three octal digits. A backslash that isn't
/// followed by three octal digits is passed through literally rather than
/// dropped, so a malformed line degrades into visible garbage instead of
/// silently swallowing output.
pub fn decode_escapes(data: &[u8]) -> Vec<u8> {
    if !data.contains(&b'\\') {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\\' && i + 3 < data.len() {
            let digits = &data[i + 1..i + 4];
            if digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                let v = (digits[0] - b'0') as u32 * 64
                    + (digits[1] - b'0') as u32 * 8
                    + (digits[2] - b'0') as u32;
                if v <= 0xff {
                    out.push(v as u8);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

/// Split at the first occurrence of `sep`, keeping the remainder as bytes.
fn split_once(data: &[u8], sep: u8) -> (&[u8], Option<&[u8]>) {
    match data.iter().position(|b| *b == sep) {
        Some(i) => (&data[..i], Some(&data[i + 1..])),
        None => (data, None),
    }
}

/// The nth whitespace-separated field of `s`, parsed as a command number.
fn number_at(s: &str, n: usize) -> Option<u64> {
    s.split_whitespace().nth(n)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(line: &str) -> Notification {
        match parse_line(line.as_bytes()) {
            ControlLine::Notification(n) => n,
            other => panic!("expected a notification, got {other:?}"),
        }
    }

    #[test]
    fn output_decodes_octal_escapes_to_bytes() {
        // Captured from tmux 3.7c: CRLF arrives as \015\012.
        let n = note("%output %0 hello\\015\\012");
        assert_eq!(n, Notification::Output { pane: "%0".into(), data: b"hello\r\n".to_vec() });
    }

    #[test]
    fn output_passes_high_bytes_through_raw() {
        // tmux escapes only bytes < 0x20 and the backslash, so UTF-8
        // continuation bytes arrive untouched: decoding as String would
        // corrupt them.
        let mut line = b"%output %1 X".to_vec();
        line.extend_from_slice(&[0xc3, 0xa9]); // e-acute
        line.extend_from_slice(b"\\134"); // an escaped backslash
        line.push(0x7f); // DEL is >= 0x20, so it is not escaped
        let ControlLine::Notification(Notification::Output { pane, data }) = parse_line(&line)
        else {
            panic!("expected output");
        };
        assert_eq!(pane, "%1");
        assert_eq!(data, vec![b'X', 0xc3, 0xa9, b'\\', 0x7f]);
    }

    #[test]
    fn output_keeps_spaces_and_empty_payloads() {
        let n = note("%output %2 a b  c");
        assert_eq!(n, Notification::Output { pane: "%2".into(), data: b"a b  c".to_vec() });
        let n = note("%output %2 ");
        assert_eq!(n, Notification::Output { pane: "%2".into(), data: Vec::new() });
    }

    #[test]
    fn a_lone_backslash_is_not_swallowed() {
        assert_eq!(decode_escapes(b"a\\b"), b"a\\b".to_vec());
        assert_eq!(decode_escapes(b"tail\\01"), b"tail\\01".to_vec());
        assert_eq!(decode_escapes(b"\\400"), b"\\400".to_vec()); // out of byte range
        assert_eq!(decode_escapes(b"\\000x"), vec![0u8, b'x']);
    }

    #[test]
    fn extended_output_carries_the_same_payload() {
        let n = note("%extended-output %3 12345 : hi\\015");
        assert_eq!(n, Notification::Output { pane: "%3".into(), data: b"hi\r".to_vec() });
    }

    #[test]
    fn command_blocks_are_recognized_with_their_numbers() {
        // Captured shapes: %begin <ts> <number> <flags>.
        assert_eq!(parse_line(b"%begin 1789234663 347 0"), ControlLine::Begin(347));
        assert_eq!(parse_line(b"%end 1789234663 347 0"), ControlLine::End(347));
        assert_eq!(parse_line(b"%error 1789234663 352 1"), ControlLine::Error(352));
        assert_eq!(parse_line(b"@0"), ControlLine::Data(b"@0".to_vec()));
    }

    #[test]
    fn window_and_session_notifications_parse() {
        assert_eq!(note("%window-add @7"), Notification::WindowAdd { window: "@7".into() });
        assert_eq!(note("%window-close @7"), Notification::WindowClose { window: "@7".into() });
        assert_eq!(
            note("%window-renamed @7 my window name"),
            Notification::WindowRenamed { window: "@7".into(), name: "my window name".into() }
        );
        assert_eq!(
            note("%window-pane-changed @7 %12"),
            Notification::WindowPaneChanged { window: "@7".into(), pane: "%12".into() }
        );
        assert_eq!(
            note("%session-changed $0 tile"),
            Notification::SessionChanged { session: "$0".into(), name: "tile".into() }
        );
        assert_eq!(note("%sessions-changed"), Notification::SessionsChanged);
    }

    #[test]
    fn layout_change_keeps_all_four_fields() {
        assert_eq!(
            note("%layout-change @1 b25d,80x24,0,0,1 b25d,80x24,0,0,1 *"),
            Notification::LayoutChange {
                window: "@1".into(),
                layout: "b25d,80x24,0,0,1".into(),
                visible_layout: "b25d,80x24,0,0,1".into(),
                flags: "*".into(),
            }
        );
    }

    #[test]
    fn exit_reports_its_reason_when_there_is_one() {
        assert_eq!(note("%exit"), Notification::Exit { reason: None });
        assert_eq!(
            note("%exit server exited"),
            Notification::Exit { reason: Some("server exited".into()) }
        );
    }

    #[test]
    fn flow_control_notifications_parse() {
        assert_eq!(note("%pause %4"), Notification::Pause { pane: "%4".into() });
        assert_eq!(note("%continue %4"), Notification::Continue { pane: "%4".into() });
    }

    #[test]
    fn unknown_notifications_are_kept_not_dropped() {
        assert_eq!(
            note("%paste-buffer-changed buffer0"),
            Notification::Other { kind: "%paste-buffer-changed".into(), rest: "buffer0".into() }
        );
    }

    #[test]
    fn replies_render_their_lines() {
        let r = Reply { lines: vec![b"@0".to_vec(), b"@1".to_vec()], error: false };
        assert_eq!(r.text(), "@0\n@1");
        assert_eq!(r.first_line(), "@0");
        assert_eq!(Reply::default().first_line(), "");
    }
}
