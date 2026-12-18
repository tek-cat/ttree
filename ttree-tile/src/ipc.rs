//! ttree-tile's own socket: one authority, any number of clients.
//!
//! A tmux window has exactly one size at a time, so two ttree-tile processes
//! both computing layouts and both calling `resize-window` would fight. The fix
//! in the spec is this second socket, separate from the tmux control
//! connection: the first instance for a session becomes the server and holds
//! the only control connection, and every later instance connects as a client.
//!
//! A client renders the shared tree **at its own terminal size** (it recomputes
//! rects from the shared weights) and sends its input and mutation requests
//! back here. Content still has one real size, whichever the focused client
//! asked for, which is the honest limit the spec calls out rather than a bug to
//! chase.
//!
//! ## Framing
//!
//! Two frame kinds over one stream: JSON for control messages, and a compact
//! binary frame for pane output. Output gets its own encoding because a busy
//! pane can push tens of megabytes a second and JSON-encoding that would cost
//! more than the tiling does.
//!
//! ```text
//! [kind: u8][len: u32 LE][payload: len bytes]
//! kind 1 = JSON control message
//! kind 2 = output: [pane_len: u8][pane][data...]
//! ```

use anyhow::{Context, Result};
use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::engine::Action;
use crate::sidebar;
use crate::tree::Tree;

/// Control messages from the server to a client.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ToClient {
    /// The whole tree.
    ///
    /// Structural changes send a fresh snapshot rather than a diff. Mutations
    /// are user-paced and a tree is a few kilobytes, so a snapshot costs
    /// nothing measurable and cannot desynchronize, which a hand-rolled diff
    /// format could. The stream that genuinely needs to be incremental is pane
    /// output, and that has its own frame kind.
    Snapshot {
        session: String,
        tree: Box<Tree>,
        /// The content size each pane actually has, as the authority set it.
        ///
        /// A client lays the tree out at its own terminal size, but a pane's
        /// bytes were generated for one real width: reflowing them to the
        /// client's own rect would scramble them. The client therefore keeps
        /// its parsers at these sizes and lets the content sit inside its own
        /// frame, which is the honest limit the spec describes.
        sizes: Vec<(String, PaneSize)>,
        /// The authority's sidebar, so a follower that has just joined opens
        /// the way the instance it follows looks. Only the first snapshot's
        /// is used; after that each instance's sidebar is its own.
        #[serde(default)]
        sidebar: Option<sidebar::Prefs>,
    },
    /// A full repaint for one pane, used when a client fell far enough behind
    /// that dropping bytes would have corrupted its screen.
    Resync {
        pane: String,
        screen: Vec<u8>,
        rows: u16,
        cols: u16,
    },
    /// A pane went away.
    PaneGone {
        pane: String,
    },
    Message(String),
    /// The server is shutting down; the client should exit rather than hang.
    Bye,
}

/// One pane's real content size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSize {
    pub rows: u16,
    pub cols: u16,
}

/// Control messages from a client to the server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ToServer {
    /// Sent once on connect: the client's terminal size.
    Hello { cols: u16, rows: u16 },
    /// The client's terminal was resized.
    Resized { cols: u16, rows: u16 },
    /// Please apply this. The server is the only thing that may touch tmux.
    Do(Action),
    /// The client is going away.
    Bye,
}

/// One decoded frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Json(Vec<u8>),
    Output { pane: String, data: Vec<u8> },
}

pub const KIND_JSON: u8 = 1;
pub const KIND_OUTPUT: u8 = 2;

/// Refuse absurd frames rather than allocating whatever a peer claims.
pub const MAX_FRAME: usize = 8 * 1024 * 1024;

pub fn encode_json<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(msg).context("encoding a control message")?;
    Ok(frame(KIND_JSON, &body))
}

pub fn encode_output(pane: &str, data: &[u8]) -> Vec<u8> {
    let pane_bytes = pane.as_bytes();
    let pane_len = pane_bytes.len().min(255) as u8;
    let mut body = Vec::with_capacity(1 + pane_len as usize + data.len());
    body.push(pane_len);
    body.extend_from_slice(&pane_bytes[..pane_len as usize]);
    body.extend_from_slice(data);
    frame(KIND_OUTPUT, &body)
}

fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(kind);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Pull one frame off the front of a buffer.
///
/// `Ok(None)` means "not enough bytes yet", which is the normal case on a
/// stream socket and not an error.
pub fn decode(buf: &mut Vec<u8>) -> Result<Option<Frame>> {
    if buf.len() < 5 {
        return Ok(None);
    }
    let kind = buf[0];
    let len = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if len > MAX_FRAME {
        anyhow::bail!("frame of {len} bytes is over the limit");
    }
    if buf.len() < 5 + len {
        return Ok(None);
    }
    let body: Vec<u8> = buf[5..5 + len].to_vec();
    buf.drain(..5 + len);
    match kind {
        KIND_JSON => Ok(Some(Frame::Json(body))),
        KIND_OUTPUT => {
            if body.is_empty() {
                anyhow::bail!("output frame with no pane");
            }
            let pane_len = body[0] as usize;
            if body.len() < 1 + pane_len {
                anyhow::bail!("output frame shorter than its pane id");
            }
            let pane = String::from_utf8_lossy(&body[1..1 + pane_len]).to_string();
            Ok(Some(Frame::Output { pane, data: body[1 + pane_len..].to_vec() }))
        }
        other => anyhow::bail!("unknown frame kind {other}"),
    }
}

/// Where the coordination socket for a session lives.
pub fn socket_path(session: &str, socket_slug: &str) -> Option<PathBuf> {
    Some(socket_path_in(&ttree_core::config::config_dir()?, session, socket_slug))
}

/// A socket path can be at most 103 bytes on macOS (107 on Linux). Past this,
/// the readable name gives way to a hash of it.
const MAX_SOCKET_PATH: usize = 100;

/// [`socket_path`] inside a given directory. The name is readable when it
/// fits, and a hash of that name when the whole path would be too long to
/// bind, which every instance computes the same way.
pub fn socket_path_in(dir: &std::path::Path, session: &str, socket_slug: &str) -> PathBuf {
    let name = if socket_slug == "default" {
        format!("tile-{}.sock", sanitize(session))
    } else {
        format!("tile-{}-{}.sock", sanitize(socket_slug), sanitize(session))
    };
    let path = dir.join(&name);
    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        return path;
    }
    let hashed = dir.join(format!("tile-{:016x}.sock", fnv1a(name.as_bytes())));
    if hashed.as_os_str().len() <= MAX_SOCKET_PATH {
        return hashed;
    }
    // The directory alone is too deep (macOS's per-user temp folders are):
    // a private directory under /tmp, keyed by the full path so different
    // config directories never share a socket.
    let key = fnv1a(path.as_os_str().as_encoded_bytes());
    short_socket_dir().join(format!("tile-{key:016x}.sock"))
}

/// `/tmp/ttree-<uid>`: where a socket goes when its own path is too long.
/// [`bind`] creates it readable by its owner only, and refuses one somebody
/// else owns.
fn short_socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/ttree-{}", current_uid()))
}

fn current_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: getuid takes no arguments, cannot fail and touches no memory.
    unsafe { getuid() }
}

/// FNV-1a, 64-bit: stable across builds and Rust versions, unlike std's
/// hasher, so two ttree builds still agree on a socket's name.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect()
}

/// A request that arrived from a client.
#[derive(Clone, Debug)]
pub enum ClientRequest {
    Connected { id: u64, area: Rect },
    Action { id: u64, action: Action },
    Resized { id: u64, area: Rect },
    Disconnected { id: u64 },
}

/// A stale socket file from a process that is gone.
///
/// Checked by trying to connect: a socket nobody is listening on means the
/// previous server died without cleaning up, and the file has to go before this
/// process can bind. Doing it the other way round (removing first, connecting
/// second) would let a second instance steal a live server's socket.
pub async fn claim_or_connect(path: &Path) -> Result<Role> {
    match tokio::net::UnixStream::connect(path).await {
        Ok(stream) => Ok(Role::Client(stream)),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            let _ = std::fs::remove_file(path);
            bind(path).map(Role::Server)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bind(path).map(Role::Server),
        Err(e) => Err(e).with_context(|| format!("connecting to {}", path.display())),
    }
}

fn bind(path: &Path) -> Result<tokio::net::UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        if dir == short_socket_dir() {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::metadata(dir)?;
            if meta.uid() != current_uid() {
                anyhow::bail!("{} belongs to another user", dir.display());
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    tokio::net::UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))
}

pub enum Role {
    /// Nothing was listening: this process is the authority.
    Server(tokio::net::UnixListener),
    /// Somebody else is already the authority for this session.
    Client(tokio::net::UnixStream),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Layout, Leaf};

    #[test]
    fn a_json_frame_round_trips() {
        let msg = ToServer::Hello { cols: 120, rows: 40 };
        let mut buf = encode_json(&msg).unwrap();
        let frame = decode(&mut buf).unwrap().unwrap();
        assert!(buf.is_empty(), "the frame should have been consumed");
        let Frame::Json(body) = frame else { panic!("expected json") };
        let back: ToServer = serde_json::from_slice(&body).unwrap();
        assert!(matches!(back, ToServer::Hello { cols: 120, rows: 40 }));
    }

    #[test]
    fn an_output_frame_carries_arbitrary_bytes() {
        // Output is not text: it has to survive invalid UTF-8 and NUL bytes.
        let data = vec![0x1b, b'[', b'A', 0x00, 0xff, 0xfe, b'x'];
        let mut buf = encode_output("%12", &data);
        let frame = decode(&mut buf).unwrap().unwrap();
        assert_eq!(frame, Frame::Output { pane: "%12".into(), data });
    }

    #[test]
    fn frames_can_be_split_at_any_byte_boundary() {
        // A stream socket hands over whatever arrived; every prefix has to be
        // treated as "not yet" rather than as a malformed frame.
        let mut stream = encode_output("%1", b"hello");
        stream.extend(encode_json(&ToServer::Bye).unwrap());
        for split in 1..stream.len() {
            let mut buf = stream[..split].to_vec();
            let mut got = Vec::new();
            while let Some(frame) = decode(&mut buf).unwrap() {
                got.push(frame);
            }
            buf.extend_from_slice(&stream[split..]);
            while let Some(frame) = decode(&mut buf).unwrap() {
                got.push(frame);
            }
            assert_eq!(got.len(), 2, "split at {split} lost a frame");
            assert_eq!(got[0], Frame::Output { pane: "%1".into(), data: b"hello".to_vec() });
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn several_frames_arriving_together_all_decode() {
        let mut buf = Vec::new();
        for i in 0..5 {
            buf.extend(encode_output(&format!("%{i}"), format!("line {i}").as_bytes()));
        }
        let mut panes = Vec::new();
        while let Some(Frame::Output { pane, .. }) = decode(&mut buf).unwrap() {
            panes.push(pane);
        }
        assert_eq!(panes, vec!["%0", "%1", "%2", "%3", "%4"]);
    }

    #[test]
    fn an_empty_payload_is_legal() {
        let mut buf = encode_output("%1", b"");
        assert_eq!(
            decode(&mut buf).unwrap().unwrap(),
            Frame::Output { pane: "%1".into(), data: vec![] }
        );
    }

    #[test]
    fn a_nonsense_frame_is_rejected_not_trusted() {
        // An oversized length must not become an allocation.
        let mut buf = vec![KIND_OUTPUT];
        buf.extend_from_slice(&(u32::MAX).to_le_bytes());
        assert!(decode(&mut buf).is_err());

        let mut buf = vec![99u8, 1, 0, 0, 0, b'x'];
        assert!(decode(&mut buf).is_err());

        // An output frame claiming a longer pane id than it carries.
        let mut buf = vec![KIND_OUTPUT, 2, 0, 0, 0, 40, b'%'];
        assert!(decode(&mut buf).is_err());
    }

    #[test]
    fn a_tree_snapshot_survives_the_wire() {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("one"));
        let b = tree.split(a, Layout::SplitV, Leaf::new("@2", "%2").with_title("two")).unwrap();
        tree.set_split(tree.root, 0, 0.35);
        tree.focus(b);

        let msg = ToClient::Snapshot {
            session: "tile".into(),
            tree: Box::new(tree.clone()),
            sizes: vec![("%1".to_string(), PaneSize { rows: 10, cols: 80 })],
            sidebar: Some(sidebar::Prefs {
                view: sidebar::View::Sessions,
                collapsed: ["$1".to_string()].into(),
                browse: Some("@7".into()),
                ..sidebar::Prefs::default()
            }),
        };
        let mut buf = encode_json(&msg).unwrap();
        let Frame::Json(body) = decode(&mut buf).unwrap().unwrap() else { panic!() };
        let ToClient::Snapshot { tree: back, session, sizes, sidebar: prefs } =
            serde_json::from_slice(&body).unwrap()
        else {
            panic!("expected a snapshot")
        };
        assert_eq!(session, "tile");
        assert_eq!(sizes, vec![("%1".to_string(), PaneSize { rows: 10, cols: 80 })]);
        let prefs = prefs.expect("the authority's sidebar came along");
        assert_eq!(prefs.view, sidebar::View::Sessions);
        assert_eq!(prefs.browse.as_deref(), Some("@7"));
        assert!(prefs.collapsed.contains("$1"));
        // A snapshot without one, from an authority that never sent it, is
        // still a snapshot.
        let bare = serde_json::json!({ "Snapshot": {
            "session": "tile", "tree": serde_json::to_value(&back).unwrap(), "sizes": [] } });
        let old: ToClient = serde_json::from_value(bare).unwrap();
        assert!(matches!(old, ToClient::Snapshot { sidebar: None, .. }));
        // The client can lay the same tree out at a completely different size,
        // which is the whole point of sending weights rather than rects.
        let mine = back.layout(Rect::new(0, 0, 60, 20));
        let leaves = back.leaves();
        assert_eq!(leaves.len(), 2);
        assert_eq!(mine[leaves[0]].height, 7);
        assert_eq!(mine[leaves[1]].height, 13);
        assert_eq!(
            back.focused_leaf().and_then(|id| back.leaf(id)).map(|l| l.title.clone()),
            Some("two".to_string())
        );
    }

    #[test]
    fn actions_survive_the_wire_with_their_node_ids() {
        let (tree, a) = Tree::with_leaf(Leaf::new("@1", "%1"));
        let msg = ToServer::Do(Action::FocusNode(a));
        let mut buf = encode_json(&msg).unwrap();
        let Frame::Json(body) = decode(&mut buf).unwrap().unwrap() else { panic!() };
        let back: ToServer = serde_json::from_slice(&body).unwrap();
        match back {
            ToServer::Do(Action::FocusNode(id)) => {
                assert_eq!(id, a);
                assert!(tree.leaf(id).is_some(), "the id still addresses the same leaf");
            }
            other => panic!("expected a focus action, got {other:?}"),
        }
    }

    #[test]
    fn a_socket_path_too_long_to_bind_is_shortened_the_same_way_every_time() {
        let dir = std::path::Path::new("/Users/someone/Library/Application Support/com.tek.ttree");
        let long =
            socket_path_in(dir, "a-fairly-long-session-name", "L-ttree-tile-e2e-2912-syncupdate-0");
        assert!(long.as_os_str().len() <= MAX_SOCKET_PATH, "{}", long.display());
        assert_eq!(
            long,
            socket_path_in(dir, "a-fairly-long-session-name", "L-ttree-tile-e2e-2912-syncupdate-0")
        );
        assert_ne!(
            long,
            socket_path_in(
                dir,
                "another-fairly-long-session",
                "L-ttree-tile-e2e-2912-syncupdate-0"
            )
        );
        let short = socket_path_in(std::path::Path::new("/h/.config/ttree"), "work", "default");
        assert!(short.ends_with("tile-work.sock"));

        // Too deep for even a hashed name: a private directory under /tmp.
        let deep = std::path::Path::new(
            "/var/folders/td/609dj45d7gl546wl1mn7dsbh0000gn/T/ttree-tile-e2e-cfg-2848/ttree",
        );
        let moved = socket_path_in(deep, "e2e", "L-ttree-tile-e2e-2848-syncupdate-0");
        assert!(moved.starts_with(short_socket_dir()), "{}", moved.display());
        assert!(moved.as_os_str().len() <= MAX_SOCKET_PATH);
        assert_ne!(moved, socket_path_in(deep, "other", "L-ttree-tile-e2e-2848-syncupdate-0"));
    }

    #[test]
    fn socket_paths_separate_sessions_and_servers() {
        if let (Some(a), Some(b)) = (socket_path("work", "default"), socket_path("play", "default"))
        {
            assert_ne!(a, b);
            assert!(a.to_string_lossy().ends_with("tile-work.sock"));
        }
        if let (Some(a), Some(b)) = (socket_path("w", "default"), socket_path("w", "L-test")) {
            assert_ne!(a, b);
        }
    }

    #[tokio::test]
    async fn a_stale_socket_file_is_reclaimed() {
        let dir = std::env::temp_dir().join(format!("ttree-tile-ipc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stale.sock");
        let _ = std::fs::remove_file(&path);

        // Nothing there: we become the server.
        let role = claim_or_connect(&path).await.unwrap();
        assert!(matches!(role, Role::Server(_)));

        // A live listener: the next process becomes a client.
        let role2 = claim_or_connect(&path).await.unwrap();
        assert!(matches!(role2, Role::Client(_)));

        // Drop the listener, leaving the file behind, and the next process
        // should take it over rather than refuse to start.
        drop(role);
        drop(role2);
        assert!(path.exists(), "the socket file outlives the listener");
        let role3 = claim_or_connect(&path).await.unwrap();
        assert!(matches!(role3, Role::Server(_)), "a stale socket must be reclaimed");

        drop(role3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
