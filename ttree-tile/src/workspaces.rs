//! Workspaces: the tmux sessions ttree-tile tiles.
//!
//! A session becomes a workspace the first time ttree-tile sets it up, which
//! tags it with a tmux user option ([`MARKER`]). Listing workspaces is then one
//! `list-sessions` that reads the tag, rather than a guess from session names
//! or from which layout files happen to exist.
//!
//! Everything here apart from [`list`] is pure, so the list's order, what `1`
//! to `9` pick, what `m` accepts as a destination and when switching is refused
//! are all unit tested without tmux.

use ttree_core::tmux_socket::{self, TmuxSocket};

/// The session option that marks a workspace.
pub const MARKER: &str = "@ttree_tile_workspace";

/// One workspace on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub windows: usize,
}

const FIELD: char = '\u{001f}';

/// Arguments for the one tmux invocation that lists every session with its
/// marker.
pub fn list_args() -> Vec<String> {
    vec![
        "list-sessions".into(),
        "-F".into(),
        format!("#{{session_id}}{FIELD}#{{session_name}}{FIELD}#{{session_windows}}{FIELD}#{{{MARKER}}}"),
    ]
}

/// The workspaces in what [`list_args`] prints, sorted by name: the order the
/// list shows and the number keys count in, which must not change just because
/// tmux numbered sessions in the order they happened to be made.
pub fn parse(text: &str) -> Vec<Workspace> {
    let mut list: Vec<Workspace> = text
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.trim_end_matches('\r').split(FIELD).collect();
            let [id, name, windows, marker] = parts[..] else { return None };
            (id.starts_with('$') && marker == "1").then(|| Workspace {
                id: id.to_string(),
                name: name.to_string(),
                windows: windows.parse().unwrap_or(0),
            })
        })
        .collect();
    list.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    list
}

/// Every workspace on the server, in name order. Empty when tmux cannot be
/// asked, which to the caller is the same as there being none.
pub async fn list(socket: &TmuxSocket) -> Vec<Workspace> {
    let args = list_args();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    tmux_socket::run(socket, &args).await.map(|text| parse(&text)).unwrap_or_default()
}

/// The `n`th workspace, counting from 1 as the keys and the list do.
pub fn nth(list: &[Workspace], n: usize) -> Option<&Workspace> {
    list.get(n.checked_sub(1)?)
}

/// Where `m` sends panes: a workspace named exactly what was typed, or else
/// the one at that number. `Err` is the note saying why there is none.
///
/// The name is tried first because it cannot be ambiguous: someone who called
/// a workspace `2` and typed `2` meant that one.
pub fn resolve_target<'a>(input: &str, list: &'a [Workspace]) -> Result<&'a Workspace, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("no workspace given".into());
    }
    if let Some(found) = list.iter().find(|w| w.name == input) {
        return Ok(found);
    }
    match input.parse::<usize>() {
        Ok(n) => nth(list, n).ok_or_else(|| format!("no workspace {n}; W lists them")),
        Err(_) => Err(format!("no workspace named {input}; W lists them")),
    }
}

/// Why switching from `current` to `target` must not happen, if it must not.
///
/// `followers` counts the instances following this one, which would be left
/// watching a workspace nobody holds; `own_session` is the session ttree-tile
/// itself runs in, when it runs inside tmux on this server.
pub fn switch_refusal(
    current: &str,
    target: &str,
    followers: usize,
    own_session: Option<&str>,
) -> Option<String> {
    if target == current {
        return Some(format!("already on {target}"));
    }
    // Tiling it would tile the window ttree-tile is drawn in, which importing
    // refuses for the same reason.
    if own_session == Some(target) {
        return Some(format!(
            "not switching to {target}: {}",
            crate::tmux_tile::OWN_WINDOW_REFUSAL
        ));
    }
    // A follower renders what the authority holds and cannot follow it
    // elsewhere, so switching would strand it on a workspace nobody holds.
    if followers > 0 {
        return Some("another instance is watching this workspace".into());
    }
    None
}

/// The note when another instance already holds the workspace.
pub fn held_elsewhere(name: &str) -> String {
    format!("{name} is open in another terminal")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text() -> String {
        [
            format!("$0{FIELD}work{FIELD}3{FIELD}1"),
            format!("$1{FIELD}scratch{FIELD}1{FIELD}"),
            format!("$2{FIELD}alpha{FIELD}2{FIELD}1"),
            format!("$4{FIELD}zeta{FIELD}1{FIELD}1"),
        ]
        .join("\n")
    }

    fn names(list: &[Workspace]) -> Vec<&str> {
        list.iter().map(|w| w.name.as_str()).collect()
    }

    #[test]
    fn only_marked_sessions_are_workspaces_and_they_come_in_name_order() {
        let list = parse(&text());
        assert_eq!(names(&list), vec!["alpha", "work", "zeta"]);
        assert_eq!(list[1], Workspace { id: "$0".into(), name: "work".into(), windows: 3 });
        // Noise, and a line cut short, are not workspaces.
        assert!(parse("\nnonsense\n$9\u{1f}half").is_empty());
    }

    #[test]
    fn the_list_is_one_tmux_call_reading_the_marker() {
        let args = list_args();
        assert_eq!(args[0], "list-sessions");
        assert!(args.iter().any(|a| a.contains("#{@ttree_tile_workspace}")), "{args:?}");
        assert!(args.iter().any(|a| a.contains("#{session_windows}")), "{args:?}");
    }

    #[test]
    fn number_keys_count_from_one_in_list_order() {
        let list = parse(&text());
        assert_eq!(nth(&list, 1).map(|w| w.name.as_str()), Some("alpha"));
        assert_eq!(nth(&list, 3).map(|w| w.name.as_str()), Some("zeta"));
        assert_eq!(nth(&list, 0), None);
        assert_eq!(nth(&list, 4), None);
        assert_eq!(nth(&[], 1), None);
    }

    #[test]
    fn a_send_target_is_a_name_or_a_number_from_the_list() {
        let mut list = parse(&text());
        assert_eq!(resolve_target("work", &list).map(|w| w.id.as_str()), Ok("$0"));
        assert_eq!(resolve_target(" 3 ", &list).map(|w| w.name.as_str()), Ok("zeta"));
        let none = resolve_target("7", &list).unwrap_err();
        assert!(none.contains("no workspace 7"), "{none}");
        let unknown = resolve_target("elsewhere", &list).unwrap_err();
        assert!(unknown.contains("elsewhere") && unknown.contains('W'), "{unknown}");
        assert!(resolve_target("  ", &list).is_err());
        // A plain session is not a workspace, even by its exact name.
        assert!(resolve_target("scratch", &list).is_err());
        // A workspace called "2" is found by its name before the number is read.
        list.push(Workspace { id: "$7".into(), name: "2".into(), windows: 1 });
        assert_eq!(resolve_target("2", &list).map(|w| w.id.as_str()), Ok("$7"));
    }

    #[test]
    fn switching_is_refused_onto_itself_with_followers_or_into_its_own_session() {
        assert_eq!(switch_refusal("work", "alpha", 0, None), None);
        assert_eq!(switch_refusal("work", "alpha", 0, Some("main")), None);
        let same = switch_refusal("work", "work", 0, None).unwrap();
        assert!(same.contains("already") && same.contains("work"), "{same}");
        let watched = switch_refusal("work", "alpha", 2, None).unwrap();
        assert!(watched.contains("another instance is watching this workspace"), "{watched}");
        let own = switch_refusal("work", "main", 0, Some("main")).unwrap();
        assert!(own.contains("main") && own.contains("ttree is running in it"), "{own}");
        assert_eq!(held_elsewhere("alpha"), "alpha is open in another terminal");
    }
}
