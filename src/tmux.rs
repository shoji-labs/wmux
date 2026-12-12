//! tmux's command vocabulary, for the parts wmux has an equivalent of.
//!
//! Programs written for tmux call it by its command names (`new-session`,
//! `send-keys`, `capture-pane`). wmux answers to those names so they work on
//! Windows unchanged. This module holds the translation that is more than a
//! rename; it adds no terminal UI of its own.

use crate::keys::Key;
use crate::session;

/// Rows of history `capture-pane -S -` asks for: all a ConPTY session keeps.
pub const FULL_HISTORY_ROWS: u32 = 10_000;

/// The session a tmux target names. A target may go on to a window and a
/// pane (`build:0.1`); wmux has one of each, so only the session matters.
pub fn session_of_target(target: &str) -> &str {
    let session = target
        .split_once(':')
        .map_or(target, |(session, _)| session);
    session.trim_start_matches(['=', '$'])
}

/// Splits the single command string tmux takes into a program and its
/// arguments. tmux hands the string to a shell; this honours the quoting a
/// caller would use for that: single quotes, double quotes, and whitespace.
pub fn split_command(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            None => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// The keypresses `send-keys` arguments stand for.
///
/// As in tmux, an argument that names a key is that key and anything else is
/// typed as text. tmux's key names are case sensitive and capitalised, so
/// `End` is the End key while `end` is three letters; `literal` (`-l`) types
/// every argument as text.
pub fn keys_from_arguments(arguments: &[String], literal: bool) -> Vec<Key> {
    let mut keys = Vec::new();
    for argument in arguments {
        match named_key(argument).filter(|_| !literal) {
            Some(key) => keys.push(key),
            None => keys.extend(Key::from_text(argument)),
        }
    }
    keys
}

fn named_key(argument: &str) -> Option<Key> {
    let has_modifier = ["C-", "M-", "S-"]
        .iter()
        .any(|prefix| argument.len() > prefix.len() && argument.starts_with(prefix));
    let capitalised = argument
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase());
    // One character is itself, whatever its case.
    if argument.chars().count() < 2 || !(has_modifier || capitalised) {
        return None;
    }
    Key::parse(argument).ok()
}

/// Rows of scrollback for `capture-pane -S <start>`. tmux counts history
/// lines as negative numbers from the top of the screen, and `-` is the start
/// of the history.
pub fn scrollback_rows(start: &str) -> Result<u32, String> {
    if start == "-" {
        return Ok(FULL_HISTORY_ROWS);
    }
    let line: i64 = start
        .parse()
        .map_err(|_| format!("-S takes a line number or '-', not {start:?}"))?;
    Ok(u32::try_from(-line.min(0)).unwrap_or(FULL_HISTORY_ROWS))
}

/// Expands the session name in a `display-message` format: `#S` and
/// `#{session_name}`. Other formats describe windows and panes wmux does not
/// have, and are left as they are.
pub fn expand_format(format: &str, session_name: &str) -> String {
    format
        .replace("#{session_name}", session_name)
        .replace("#S", session_name)
}

/// What a program inside a session reads to learn it runs under tmux:
/// `TMUX` is `socket,server pid,session id`, `TMUX_PANE` the pane id. The
/// socket is the session's pipe, and there is one pane.
pub fn session_environment(name: &str) -> Vec<(&'static str, String)> {
    let Ok(pipe) = session::pipe_path(name) else {
        return Vec::new();
    };
    vec![
        ("TMUX", format!("{pipe},{},0", std::process::id())),
        ("TMUX_PANE", "%0".to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::{KeyCode, Named, CTRL};

    fn arguments(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn a_target_names_its_session_whatever_follows_the_colon() {
        assert_eq!(session_of_target("build"), "build");
        assert_eq!(session_of_target("build:0.1"), "build");
        assert_eq!(session_of_target("=build:"), "build");
    }

    #[test]
    fn a_command_string_splits_on_whitespace_outside_quotes() {
        assert_eq!(
            split_command("pwsh -NoExit  -Command 'Get-Date -Format o'"),
            arguments(&["pwsh", "-NoExit", "-Command", "Get-Date -Format o"])
        );
        assert_eq!(
            split_command(r#""C:\Program Files\x.exe" --flag """#),
            arguments(&[r"C:\Program Files\x.exe", "--flag", ""])
        );
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn send_keys_presses_named_keys_and_types_the_rest() {
        let keys = keys_from_arguments(&arguments(&["ls", "Enter", "C-c"]), false);
        assert_eq!(keys.len(), 4);
        assert_eq!(keys[0], Key::char('l'));
        assert_eq!(keys[1], Key::char('s'));
        assert_eq!(keys[2], Key::named(Named::Enter));
        assert_eq!(
            keys[3],
            Key {
                code: KeyCode::Char('c'),
                mods: CTRL
            }
        );
    }

    #[test]
    fn a_lower_case_word_is_text_even_when_it_spells_a_key() {
        let keys = keys_from_arguments(&arguments(&["end"]), false);
        assert_eq!(keys, Key::from_text("end"));
    }

    #[test]
    fn literal_send_keys_types_key_names_as_text() {
        let keys = keys_from_arguments(&arguments(&["Enter"]), true);
        assert_eq!(keys, Key::from_text("Enter"));
    }

    #[test]
    fn capture_start_lines_count_history_as_negative() {
        assert_eq!(scrollback_rows("-200"), Ok(200));
        assert_eq!(scrollback_rows("0"), Ok(0));
        assert_eq!(scrollback_rows("5"), Ok(0));
        assert_eq!(scrollback_rows("-"), Ok(FULL_HISTORY_ROWS));
        assert!(scrollback_rows("top").is_err());
    }

    #[test]
    fn a_format_expands_the_session_name_only() {
        assert_eq!(expand_format("#S", "build"), "build");
        assert_eq!(expand_format("[#{session_name}] #W", "build"), "[build] #W");
    }
}
