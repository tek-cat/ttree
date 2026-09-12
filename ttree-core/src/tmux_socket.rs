//! Which tmux server a ttree binary talks to.
//!
//! The tiling manager deliberately shares the user's ambient socket (see the
//! "Isolation" section of
//! `docs/superpowers/specs/2026-09-12-i3-tiling-design.md`): staying on the
//! same server is what keeps `move-window` available for importing
//! already-running work into the tree. `-L`/`-S` are the escape hatch for full
//! isolation, and they are also how the test suite stays off the user's real
//! server.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TmuxSocket {
    /// No `-L`/`-S`: whatever server `tmux` would pick on its own, which is the
    /// one the user's existing sessions live on.
    #[default]
    Ambient,
    /// `tmux -L <name>`.
    Name(String),
    /// `tmux -S <path>`.
    Path(PathBuf),
}

impl TmuxSocket {
    /// Build from the two mutually exclusive CLI flags. `-S` wins if both are
    /// somehow given, matching tmux's own last-one-wins leniency rather than
    /// erroring out on a harmless over-specification.
    pub fn from_flags(name: Option<String>, path: Option<PathBuf>) -> Self {
        match (name, path) {
            (_, Some(p)) => TmuxSocket::Path(p),
            (Some(n), None) => TmuxSocket::Name(n),
            (None, None) => TmuxSocket::Ambient,
        }
    }

    /// The leading arguments every `tmux` invocation for this server needs.
    pub fn args(&self) -> Vec<OsString> {
        match self {
            TmuxSocket::Ambient => Vec::new(),
            TmuxSocket::Name(n) => vec!["-L".into(), n.into()],
            TmuxSocket::Path(p) => vec!["-S".into(), p.clone().into_os_string()],
        }
    }

    /// A `tokio` command with the socket flags already applied.
    pub fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("tmux");
        cmd.args(self.args());
        cmd
    }

    /// A blocking command with the socket flags already applied, for the
    /// panic/exit paths that cannot await.
    pub fn std_command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new("tmux");
        cmd.args(self.args());
        cmd
    }

    /// A filename-safe tag for this server, so two ttree-tile instances on two
    /// different tmux servers get two different control sockets and layout
    /// files instead of fighting over one.
    pub fn slug(&self) -> String {
        match self {
            TmuxSocket::Ambient => "default".to_string(),
            TmuxSocket::Name(n) => format!("L-{}", sanitize(n)),
            TmuxSocket::Path(p) => format!("S-{}", sanitize(&p.to_string_lossy())),
        }
    }
}

/// Collapse anything that isn't safe in a filename to `-`, so a socket path
/// like `/tmp/foo/bar` can name a file without creating directories.
fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(
            |c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' },
        )
        .collect();
    cleaned.trim_matches('-').to_string()
}

/// Convenience for callers that just want to run one tmux command and read its
/// stdout, with the socket flags applied. `Err` on a non-zero exit, carrying
/// stderr, because the tiling engine needs to know *why* tmux refused.
pub async fn run(socket: &TmuxSocket, args: &[&str]) -> anyhow::Result<String> {
    let out = socket.command().args(args).output().await?;
    if !out.status.success() {
        anyhow::bail!(
            "tmux {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string())
}

/// Whether a tmux server is reachable on this socket at all.
pub async fn server_running(socket: &TmuxSocket) -> bool {
    socket
        .command()
        .args(["list-sessions", "-F", "#{session_id}"])
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Where a path-form socket points, for error messages.
pub fn describe(socket: &TmuxSocket) -> String {
    match socket {
        TmuxSocket::Ambient => "the default tmux server".to_string(),
        TmuxSocket::Name(n) => format!("tmux server -L {n}"),
        TmuxSocket::Path(p) => format!("tmux server -S {}", Path::new(p).display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambient_adds_no_arguments() {
        assert!(TmuxSocket::Ambient.args().is_empty());
    }

    #[test]
    fn named_and_path_sockets_pass_their_flags() {
        assert_eq!(TmuxSocket::Name("tile".into()).args(), vec!["-L", "tile"]);
        assert_eq!(
            TmuxSocket::Path(PathBuf::from("/tmp/s.sock")).args(),
            vec!["-S", "/tmp/s.sock"]
        );
    }

    #[test]
    fn path_flag_wins_over_name() {
        let s = TmuxSocket::from_flags(Some("a".into()), Some(PathBuf::from("/tmp/b")));
        assert_eq!(s, TmuxSocket::Path(PathBuf::from("/tmp/b")));
        assert_eq!(TmuxSocket::from_flags(None, None), TmuxSocket::Ambient);
    }

    #[test]
    fn slugs_are_filename_safe_and_distinct() {
        assert_eq!(TmuxSocket::Ambient.slug(), "default");
        assert_eq!(TmuxSocket::Name("my tile".into()).slug(), "L-my-tile");
        assert_eq!(TmuxSocket::Path(PathBuf::from("/tmp/a/b.sock")).slug(), "S-tmp-a-b.sock");
        assert_ne!(TmuxSocket::Name("a".into()).slug(), TmuxSocket::Name("b".into()).slug());
    }
}
