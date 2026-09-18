//! What a command typed at `:` would destroy, before it runs.
//!
//! The prompt runs whatever tmux would run, and some of that ends processes
//! the user is in the middle of: `kill-session` with no target kills the
//! workspace and every pane in it, and `kill-server` kills every other session
//! on the server too, which is the user's own work, not ttree-tile's.
//!
//! So a typed command is classified first and the destructive ones are asked
//! about, the way `x` asks before closing a pane. Asked, not refused: this is
//! tmux's prompt, and a prompt that will not run tmux's commands is a lie. The
//! question names what would go, because "are you sure?" is not information.
//!
//! Matching a command is the whole difficulty. tmux resolves a name from its
//! full spelling, from an alias (`killp`), or from any unambiguous prefix
//! (`kill-ses`), so a guard that compared full names would be walked straight
//! past by three spellings of the same thing. Every prefix of a guarded name
//! counts here, which over-matches (`k` is a prefix of all four `kill-*`) in
//! the only direction that is safe: the cost of over-matching is one keypress,
//! and the cost of under-matching is somebody's build.
//!
//! What this cannot see, by construction, is a kill reached indirectly:
//! `run-shell "tmux kill-server"`, `confirm-before kill-session`, `if-shell`,
//! or a `source-file` whose file holds any of them. Only the first word of
//! each command is classified. Guarding those would mean interpreting tmux's
//! command language rather than reading it, and the accident this exists to
//! catch (typing `kill-session` at a prompt meant for `new-window`) is not
//! reached by writing `run-shell` first.

/// A command worth asking about, and what it would take with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Danger {
    /// The question to put in the bar, naming what would be destroyed.
    pub question: String,
}

/// The commands that end something that was running. Each is its tmux name,
/// its aliases, and whether a bare `-t` target is what it acts on.
const GUARDED: &[(&str, &[&str])] = &[
    ("kill-server", &[]),
    ("kill-session", &[]),
    ("kill-window", &["killw"]),
    ("kill-pane", &["killp"]),
    ("respawn-window", &["respawnw"]),
    ("respawn-pane", &["respawnp"]),
    ("unlink-window", &["unlinkw"]),
];

/// Whether `word` is how tmux would spell `name`: the name itself, one of its
/// aliases, or a prefix of it, which tmux accepts when it is unambiguous.
fn names(word: &str, name: &str, aliases: &[&str]) -> bool {
    if word.is_empty() {
        return false;
    }
    word == name || aliases.contains(&word) || name.starts_with(word)
}

/// Split a command line the way tmux does: on `;` outside quotes, with a
/// backslash escaping what follows it.
///
/// `new-window ; kill-session` is two commands, and a guard reading only the
/// first word of the line would wave the second one through.
fn commands(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => {
                current.push(ch);
                escaped = true;
            }
            '\'' | '"' => {
                current.push(ch);
                match quote {
                    Some(open) if open == ch => quote = None,
                    Some(_) => {}
                    None => quote = Some(ch),
                }
            }
            ';' if quote.is_none() => {
                out.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    out.push(current);
    out.into_iter().filter(|c| !c.trim().is_empty()).collect()
}

/// Split one command into words, keeping quoted runs whole and dropping the
/// quotes, so `-t "my session"` is one target and a `kill-session` inside a
/// quoted argument is an argument, not a command.
fn words(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;
    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' | '"' => {
                started = true;
                match quote {
                    Some(open) if open == ch => quote = None,
                    Some(_) => current.push(ch),
                    None => quote = Some(ch),
                }
            }
            c if c.is_whitespace() && quote.is_none() => {
                if started || !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            _ => {
                started = true;
                current.push(ch);
            }
        }
    }
    if started || !current.is_empty() {
        out.push(current);
    }
    out
}

/// The value of a flag, whether written `-t name` or `-tname`.
fn flag_value(words: &[String], flag: char) -> Option<String> {
    let mut i = 1;
    while i < words.len() {
        let word = &words[i];
        if let Some(rest) = word.strip_prefix('-') {
            if let Some(pos) = rest.find(flag) {
                let attached = &rest[pos + flag.len_utf8()..];
                if !attached.is_empty() {
                    return Some(attached.to_string());
                }
                return words.get(i + 1).cloned();
            }
        }
        i += 1;
    }
    None
}

/// Whether a short flag was given, including bundled in with others (`-ka`).
fn has_flag(words: &[String], flag: char) -> bool {
    words.iter().skip(1).any(|word| match word.strip_prefix('-') {
        // `--` and long flags are not what tmux takes, but a value that
        // happens to start with `-` should not be read as flags either.
        Some(rest) => !rest.starts_with('-') && rest.contains(flag),
        None => false,
    })
}

/// Whether a target names the workspace ttree-tile is tiling.
///
/// tmux targets can carry a window or pane (`work:1.0`), so the session is
/// what is in front of the first `:`.
fn is_own_session(target: &str, session: &str) -> bool {
    let named = target.split(':').next().unwrap_or(target);
    !named.is_empty() && (named == session || named == format!("={session}"))
}

/// What running `line` would destroy, if anything. `session` is the workspace
/// being tiled and `panes` how many panes are in it, so the question can say
/// what goes rather than asking whether the user is sure.
pub fn danger(line: &str, session: &str, panes: usize) -> Option<Danger> {
    commands(line).iter().find_map(|command| one(command, session, panes))
}

fn one(command: &str, session: &str, panes: usize) -> Option<Danger> {
    let words = words(command);
    let name = words.first()?.as_str();
    let guarded = GUARDED.iter().find(|(full, aliases)| names(name, full, aliases))?;
    let target = flag_value(&words, 't');
    let all = has_flag(&words, 'a');
    let here = format!("this workspace ({session}) and the {panes} panes in it");

    let question = match guarded.0 {
        "kill-server" => {
            "kill-server ends every tmux session on this server, yours included, not just \
             this workspace. Run it?"
                .to_string()
        }
        "kill-session" => match (&target, all) {
            (_, true) => "That ends every session on this server but one, yours included. \
                          Run it?"
                .to_string(),
            (None, false) => format!("kill-session with no target ends {here}. Run it?"),
            (Some(t), false) if is_own_session(t, session) => {
                format!("That ends {here}. Run it?")
            }
            (Some(t), false) => {
                format!("That ends the session {t} and everything running in it. Run it?")
            }
        },
        "kill-window" | "kill-pane" => {
            let what = if guarded.0 == "kill-window" { "window" } else { "pane" };
            match (&target, all) {
                (_, true) => {
                    format!("That closes every {what} but one, and the processes in them. Run it?")
                }
                (None, false) => format!(
                    "{} with no target closes the current {what} of {session}, and what is \
                     running in it. Run it?",
                    guarded.0
                ),
                (Some(t), false) => {
                    format!("That closes {t} and what is running in it. Run it?")
                }
            }
        }
        // `-k` kills a window that is linked nowhere else; without it tmux
        // refuses rather than leaving it homeless, so nothing is lost.
        "unlink-window" if has_flag(&words, 'k') => {
            let which = target.clone().unwrap_or_else(|| "the current window".to_string());
            format!("That closes {which} and what is running in it. Run it?")
        }
        // Only `-k` kills what is running; without it tmux refuses a pane that
        // still has a process, so there is nothing to warn about.
        "respawn-window" | "respawn-pane" if has_flag(&words, 'k') => {
            let what = if guarded.0 == "respawn-window" { "window" } else { "pane" };
            let which = target.clone().unwrap_or_else(|| format!("the current {what}"));
            format!("That kills what is running in {which} and starts it again. Run it?")
        }
        _ => return None,
    };
    Some(Danger { question })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(line: &str) -> Option<String> {
        danger(line, "ttree-tile", 4).map(|d| d.question)
    }

    #[test]
    fn the_commands_that_end_things_are_asked_about() {
        assert!(ask("kill-server").unwrap().contains("every tmux session on this server"));
        assert!(ask("kill-session").unwrap().contains("this workspace (ttree-tile)"));
        assert!(ask("kill-session").unwrap().contains("4 panes"));
        assert!(ask("kill-window").unwrap().contains("running in it"));
        assert!(ask("kill-pane").unwrap().contains("running in it"));
    }

    #[test]
    fn everything_else_runs_without_a_question() {
        for safe in [
            "new-window",
            "display-message -p 42",
            "list-sessions",
            "set-option -g status off",
            "rename-window hello",
            "respawn-pane",
            "",
            "   ",
        ] {
            assert_eq!(ask(safe), None, "{safe} was guarded");
        }
    }

    #[test]
    fn a_spelling_tmux_accepts_is_a_spelling_this_catches() {
        // tmux resolves an alias and any unambiguous prefix, so a guard on the
        // full name only would be walked past by two spellings out of three.
        assert!(ask("killp").is_some(), "the alias");
        assert!(ask("killw -a").is_some(), "the alias with a flag");
        assert!(ask("kill-ses").is_some(), "a prefix");
        assert!(ask("kill-serv").is_some(), "a prefix");
        assert!(ask("kill").is_some(), "a prefix of all of them");
    }

    #[test]
    fn a_second_command_on_the_line_is_read_too() {
        // `;` chains commands in tmux, so reading the first word of the line
        // would wave the dangerous half of this through.
        assert!(ask("new-window ; kill-session").is_some());
        assert!(ask("display-message hi; killp").is_some());
        // Quoted or escaped, it is an argument rather than a second command.
        assert_eq!(ask("display-message 'kill-session; now'"), None);
        assert_eq!(ask("rename-window kill-server"), None);
        assert_eq!(ask("display-message \"; kill-server\""), None);
    }

    #[test]
    fn a_target_says_what_would_go() {
        // Another session is named as itself; this workspace is named as what
        // it is, since that is the one the user is looking at.
        assert!(ask("kill-session -t build").unwrap().contains("the session build"));
        assert!(ask("kill-session -t ttree-tile").unwrap().contains("this workspace"));
        assert!(ask("kill-session -tttree-tile").unwrap().contains("this workspace"));
        // A target can carry a window or a pane; the session is in front of `:`.
        assert!(ask("kill-session -t ttree-tile:2").unwrap().contains("this workspace"));
        assert!(ask("kill-session -t '=ttree-tile'").unwrap().contains("this workspace"));
        // `-a` is the one that reaches sessions nobody named.
        assert!(ask("kill-session -a").unwrap().contains("every session on this server but one"));
        assert!(ask("kill-window -a").unwrap().contains("every window but one"));
    }

    #[test]
    fn unlink_window_is_only_dangerous_with_k() {
        // Without `-k` tmux refuses to leave a window linked nowhere, so
        // nothing is lost; with it, the window and its process go.
        assert_eq!(ask("unlink-window"), None);
        assert!(ask("unlink-window -k").unwrap().contains("the current window"));
        assert!(ask("unlinkw -k -t @4").unwrap().contains("@4"));
    }

    #[test]
    fn respawn_is_only_dangerous_with_k() {
        // Without `-k` tmux refuses a pane that still has a process in it, so
        // there is nothing to lose and nothing to ask about.
        assert_eq!(ask("respawn-window"), None);
        assert!(ask("respawn-window -k").unwrap().contains("kills what is running"));
        assert!(ask("respawn-pane -k -t %3").unwrap().contains("%3"));
        assert!(ask("respawnp -k").is_some());
    }

    #[test]
    fn a_quoted_target_holding_spaces_is_one_target() {
        let question = ask("kill-session -t \"my work\"").unwrap();
        assert!(question.contains("the session my work"), "{question}");
    }
}
