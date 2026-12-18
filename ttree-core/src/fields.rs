//! Splitting tmux output that ttree asked for with U+001F between fields.
//!
//! tmux up to 3.6 escapes control characters in what it prints, so the
//! separator comes back as the four characters `\037`; 3.7 and later pass the
//! byte through. Every parser splits on both, so one format string works on the
//! tmux Debian and Ubuntu ship as well as on a current one.

/// The field separator ttree puts in its `-F` formats.
pub const FIELD: char = '\u{001f}';

/// How tmux before 3.7 prints [`FIELD`].
const ESCAPED: &str = "\\037";

/// Split one line of tmux output at every separator, in either spelling.
pub fn split(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut rest = line;
    while let Some(at) = rest.find([FIELD, '\\']) {
        let here = line.len() - rest.len() + at;
        let len = if rest[at..].starts_with(FIELD) {
            FIELD.len_utf8()
        } else if rest[at..].starts_with(ESCAPED) {
            ESCAPED.len()
        } else {
            // A backslash that is not the separator: keep it in the field.
            rest = &rest[at + 1..];
            continue;
        };
        parts.push(&line[start..here]);
        start = here + len;
        rest = &line[start..];
    }
    parts.push(&line[start..]);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_raw_separator_splits() {
        assert_eq!(split("@0\u{1f}%0\u{1f}zsh"), vec!["@0", "%0", "zsh"]);
    }

    #[test]
    fn the_escaped_separator_from_older_tmux_splits_the_same() {
        assert_eq!(split("@0\\037%0\\037zsh"), vec!["@0", "%0", "zsh"]);
    }

    #[test]
    fn empty_fields_and_multibyte_text_survive() {
        assert_eq!(split("$1\u{1f}\u{1f}é名"), vec!["$1", "", "é名"]);
        assert_eq!(split("no separator"), vec!["no separator"]);
    }
}
