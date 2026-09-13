//! What a pane is running, read from `/proc`.
//!
//! tmux reports a pane's foreground program only by name
//! (`#{pane_current_command}`). Bringing a pane back after tmux itself went away
//! needs the full argv, so the arguments can be passed on to a restore rule.
//! That is read once per pane when the layout is about to be saved, from files
//! the kernel already keeps: no process is started and nothing polls.
//!
//! Linux only. Elsewhere this reports nothing and panes come back as shells in
//! their directories.

/// The argv of the foreground process group leader on the terminal of the
/// pane whose first process is `pane_pid`.
pub fn foreground_argv(pane_pid: u32) -> Option<Vec<String>> {
    #[cfg(target_os = "linux")]
    {
        if pane_pid == 0 {
            return None;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pane_pid}/stat")).ok()?;
        let group = tpgid(&stat)?;
        let cmdline = std::fs::read(format!("/proc/{group}/cmdline")).ok()?;
        let argv = split_cmdline(&cmdline);
        (!argv.is_empty()).then_some(argv)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pane_pid;
        None
    }
}

/// Whether a pane's shell is sitting at its prompt: nothing else holds the
/// terminal's foreground.
pub fn is_idle(pane_pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        pane_pid != 0
            && std::fs::read_to_string(format!("/proc/{pane_pid}/stat"))
                .ok()
                .and_then(|stat| tpgid(&stat))
                == Some(pane_pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pane_pid;
        false
    }
}

/// The terminal's foreground process group, from a `/proc/<pid>/stat` line.
///
/// The command name is in parentheses and may itself contain spaces or
/// parentheses, so fields are counted from the last `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn tpgid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // state, ppid, pgrp, session, tty_nr, tpgid
    let tpgid: i64 = rest.split_whitespace().nth(5)?.parse().ok()?;
    (tpgid > 0).then_some(tpgid as u32)
}

/// `/proc/<pid>/cmdline` is the argv joined by NUL bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn split_cmdline(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_foreground_group_is_read_past_the_command_name() {
        let stat = "1234 (zsh) S 1 1234 1234 34817 5678 4194304 3 0 0 0";
        assert_eq!(tpgid(stat), Some(5678));
        // A command name with spaces and a closing parenthesis in it.
        let odd = "99 (my (odd) prog) R 1 99 99 34817 4321 0";
        assert_eq!(tpgid(odd), Some(4321));
        // No controlling terminal.
        assert_eq!(tpgid("7 (daemon) S 1 7 7 0 -1 0"), None);
        assert_eq!(tpgid("garbage"), None);
    }

    #[test]
    fn a_cmdline_splits_into_its_arguments() {
        assert_eq!(split_cmdline(b"claude\0--continue\0"), vec!["claude", "--continue"]);
        assert_eq!(split_cmdline(b"nvim\0my file.txt\0"), vec!["nvim", "my file.txt"]);
        assert!(split_cmdline(b"").is_empty());
    }

    #[test]
    fn no_pane_process_means_nothing_to_report() {
        assert_eq!(foreground_argv(0), None);
        assert!(!is_idle(0));
    }
}
