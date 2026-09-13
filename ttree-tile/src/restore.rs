//! Restore rules: what a pane's program comes back as when its tmux window
//! is gone and the saved layout respawns it.
//!
//! Nothing is replayed from the layout file on its own. The file records where
//! each pane was and what it was running, but only a rule the user wrote in
//! `~/.config/ttree/tile.toml` turns that into a command, so a saved
//! `rm -rf build` or `git push` never runs again, and a tampered layout file
//! cannot start anything. A pane with no matching rule comes back as a shell in
//! its old directory.
//!
//! ```toml
//! [[restore]]
//! program = "claude"
//! run = "claude --continue"
//!
//! [[restore]]
//! program = "nvim"
//! run = "nvim {args}"
//! ```
//!
//! `program` matches the saved argv's program name. `run` is `sh` code;
//! `{args}` becomes the saved arguments, each shell-quoted. When the program
//! exits the pane drops to the user's shell instead of closing. Every pane
//! started by ttree-tile also gets `TTREE_TILE_PANE`, a stable id, so a rule
//! can hand it to a script that looks up exactly which session to resume.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct Config {
    #[serde(default)]
    restore: Vec<Rule>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Rule {
    pub program: String,
    pub run: String,
}

/// The environment variable carrying a pane's stable id.
pub const PANE_ENV: &str = "TTREE_TILE_PANE";

pub fn config_path() -> Option<PathBuf> {
    Some(ttree_core::config::config_dir()?.join("tile.toml"))
}

/// Read the rules. No file means no rules.
///
/// A file other users can write is refused outright: its rules decide what
/// runs in this user's panes.
pub fn load(path: &Path) -> Result<Vec<Rule>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(path)?.mode();
        if mode & 0o022 != 0 {
            anyhow::bail!("{} is writable by other users", path.display());
        }
    }
    let config: Config =
        toml::from_str(&text).with_context(|| format!("{} is not valid", path.display()))?;
    Ok(config.restore.into_iter().filter(|r| !r.program.is_empty() && !r.run.is_empty()).collect())
}

/// The command a saved argv comes back as, if a rule claims it: `sh -c`, run
/// directly by tmux, so the user's own shell's syntax never matters.
///
/// `set -m` runs the program as the terminal's foreground job, as a shell the
/// user typed into would. Without job control it stays in `sh`'s process group,
/// so tmux names the window `sh` and the next capture records the wrapper
/// instead of the program, which a second restart would then fail to match.
pub fn command_for(rules: &[Rule], argv: &[String]) -> Option<Vec<String>> {
    let first = argv.first()?;
    // A login shell's argv[0] starts with `-`.
    let name = first.rsplit('/').next().unwrap_or(first).trim_start_matches('-');
    let rule = rules.iter().find(|r| r.program == name)?;
    let args: Vec<String> = argv[1..].iter().map(|a| sh_quote(a)).collect();
    let run = rule.run.replace("{args}", &args.join(" "));
    Some(vec!["sh".into(), "-c".into(), format!("set -m; {run}; exec \"${{SHELL:-sh}}\"")])
}

fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@,+%".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A new stable pane id: 16 hex digits.
pub fn new_key() -> String {
    use std::io::Read;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 8];
    let random = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if random.is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mixed = nanos
            ^ (u64::from(std::process::id()) << 32)
            ^ COUNTER.fetch_add(1, Ordering::Relaxed).rotate_left(17);
        bytes = mixed.to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(program: &str, run: &str) -> Rule {
        Rule { program: program.into(), run: run.into() }
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn a_rule_matches_on_the_program_name_and_drops_to_a_shell_after() {
        let rules = vec![rule("claude", "claude --continue")];
        let got = command_for(&rules, &argv(&["/home/u/.local/bin/claude", "--model", "opus"]));
        let script = "set -m; claude --continue; exec \"${SHELL:-sh}\"";
        assert_eq!(got, Some(argv(&["sh", "-c", script])));
    }

    #[test]
    fn saved_arguments_are_quoted_where_the_rule_asks_for_them() {
        let rules = vec![rule("nvim", "nvim {args}")];
        let got = command_for(&rules, &argv(&["nvim", "my file.txt", "it's", "plain.rs"]));
        let script = &got.unwrap()[2];
        let want = "set -m; nvim 'my file.txt' 'it'\\''s' plain.rs; exec \"${SHELL:-sh}\"";
        assert_eq!(script, want);
    }

    #[test]
    fn without_a_rule_nothing_is_run() {
        let rules = vec![rule("claude", "claude --continue")];
        assert_eq!(command_for(&rules, &argv(&["rm", "-rf", "build"])), None);
        assert_eq!(command_for(&rules, &[]), None);
        assert_eq!(command_for(&[], &argv(&["claude"])), None);
        // A login shell is matched by its name without the dash.
        let shells = vec![rule("zsh", "zsh")];
        assert!(command_for(&shells, &argv(&["-zsh"])).is_some());
    }

    #[test]
    fn rules_load_from_toml_and_a_missing_file_means_none() {
        let dir = std::env::temp_dir().join(format!("ttree-restore-{}", new_key()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tile.toml");
        assert!(load(&path).unwrap().is_empty());

        std::fs::write(
            &path,
            "[[restore]]\nprogram = \"claude\"\nrun = \"claude --continue\"\n\n\
             [[restore]]\nprogram = \"\"\nrun = \"ignored\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(load(&path).unwrap(), vec![rule("claude", "claude --continue")]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
            let err = load(&path).unwrap_err().to_string();
            assert!(err.contains("writable by other users"), "{err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pane_keys_are_distinct_hex() {
        let (a, b) = (new_key(), new_key());
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
