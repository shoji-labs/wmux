//! tmux's command vocabulary, for the parts wmux has an equivalent of.
//!
//! Programs written for tmux call it by its command names (`new-session`,
//! `send-keys`, `capture-pane`). wmux answers to those names so they work on
//! Windows unchanged. This module holds the translation that is more than a
//! rename; it adds no terminal UI of its own.

use crate::format::Variables;
use crate::keys::Key;
use crate::protocol::Ids;
use crate::target;

/// Rows of history `capture-pane -S -` asks for: all a ConPTY session keeps.
pub const FULL_HISTORY_ROWS: u32 = 10_000;

/// tmux's default line for each window `list-windows` prints, less the
/// layout, which wmux does not have.
pub const LIST_WINDOWS_FORMAT: &str = "#{window_index}: #{window_name}#{window_raw_flags} \
     (#{window_panes} panes) [#{window_width}x#{window_height}] \
     #{window_id}#{?window_active, (active),}";

/// tmux's default line for each pane `list-panes` prints, less the history
/// counts, which wmux does not keep.
pub const LIST_PANES_FORMAT: &str = "#{pane_index}: [#{pane_width}x#{pane_height}] \
     #{pane_id}#{?pane_active, (active),}#{?pane_dead, (dead),}";

/// What a format can say about a session, its window and its pane.
pub struct SessionFacts<'a> {
    pub name: &'a str,
    pub cols: u16,
    pub rows: u16,
    pub clients: u32,
    /// The exit code of a program that ended in a session that was kept.
    pub exited: Option<i32>,
    pub command: &'a str,
    pub ids: Ids,
}

/// The format variables of a session: one window, one pane.
pub fn variables(facts: &SessionFacts) -> Variables {
    let flag = |b: bool| if b { "1" } else { "0" }.to_string();
    let window_name = window_name(facts.command);
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    let host_short = host.split('.').next().unwrap_or_default().to_string();
    let values: [(&str, String); 28] = [
        ("pid", facts.ids.server_pid.to_string()),
        ("session_name", facts.name.to_string()),
        ("session_id", format!("${}", facts.ids.session)),
        ("session_windows", "1".to_string()),
        ("session_attached", facts.clients.to_string()),
        ("session_many_attached", flag(facts.clients > 1)),
        ("window_index", target::ONLY_INDEX.to_string()),
        ("window_id", format!("@{}", facts.ids.window)),
        ("window_name", window_name.clone()),
        ("window_active", flag(true)),
        ("window_panes", "1".to_string()),
        ("window_flags", "*".to_string()),
        ("window_raw_flags", "*".to_string()),
        ("window_width", facts.cols.to_string()),
        ("window_height", facts.rows.to_string()),
        ("pane_index", target::ONLY_INDEX.to_string()),
        ("pane_id", format!("%{}", facts.ids.pane)),
        ("pane_active", flag(true)),
        ("pane_width", facts.cols.to_string()),
        ("pane_height", facts.rows.to_string()),
        ("pane_dead", flag(facts.exited.is_some())),
        (
            "pane_dead_status",
            facts
                .exited
                .map(|code| code.to_string())
                .unwrap_or_default(),
        ),
        ("pane_current_command", window_name),
        ("pane_start_command", facts.command.to_string()),
        ("pane_title", host.clone()),
        ("history_limit", FULL_HISTORY_ROWS.to_string()),
        ("host", host),
        ("host_short", host_short),
    ];
    values
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
}

/// A window is named after the program it runs, as in tmux: the program's
/// file name without its directory or `.exe`. `command` is the session's
/// command line, after any `[legacy]` or `[default-host]` mark.
pub fn window_name(command: &str) -> String {
    const EXECUTABLE: &str = ".exe";
    let command = match command.split_once("] ") {
        Some((mark, rest)) if mark.starts_with('[') => rest,
        _ => command,
    };
    // A path may hold spaces; the program ends at its extension when it has one.
    let program = match command.to_ascii_lowercase().find(EXECUTABLE) {
        Some(at) => &command[..at],
        None => command.split_whitespace().next().unwrap_or(""),
    };
    program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .trim_matches('"')
        .to_string()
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

/// What a program inside a session reads to learn it runs under tmux:
/// `TMUX` is `socket,server pid,session id`, `TMUX_PANE` the pane id. The
/// socket is the pipe of the server that holds the session.
pub fn session_environment(socket: &str, ids: Ids) -> Vec<(&'static str, String)> {
    vec![
        (
            "TMUX",
            format!("{socket},{},{}", ids.server_pid, ids.session),
        ),
        ("TMUX_PANE", format!("%{}", ids.pane)),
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
    fn a_window_is_named_after_its_program() {
        assert_eq!(window_name("pwsh.exe -NoLogo"), "pwsh");
        assert_eq!(
            window_name(r"C:\Program Files\PowerShell\7\pwsh.exe -NoLogo"),
            "pwsh"
        );
        assert_eq!(window_name(r"[legacy] C:\ZTree\ZTW.EXE /AUTO"), "ZTW");
        assert_eq!(window_name("cmd /c build"), "cmd");
    }

    #[test]
    fn a_sessions_variables_describe_its_one_window_and_pane() {
        let exit_code = 3;
        let facts = SessionFacts {
            name: "build",
            cols: 120,
            rows: 30,
            clients: 2,
            exited: Some(exit_code),
            command: "pwsh.exe -NoLogo",
            ids: Ids {
                server_pid: 4120,
                session: 3,
                window: 5,
                pane: 8,
            },
        };
        let variables = variables(&facts);
        let expanded = |format: &str| crate::format::expand(format, &variables);

        assert_eq!(expanded("#S:#I.#P #D #{session_id}"), "build:0.0 %8 $3");
        assert_eq!(
            expanded(LIST_WINDOWS_FORMAT),
            "0: pwsh* (1 panes) [120x30] @5 (active)"
        );
        assert_eq!(
            expanded(LIST_PANES_FORMAT),
            "0: [120x30] %8 (active) (dead)"
        );
        assert_eq!(
            expanded("#{session_attached} #{session_many_attached} #{pane_dead_status}"),
            format!("2 1 {exit_code}")
        );
    }

    #[test]
    fn a_program_is_told_its_server_session_and_pane() {
        let ids = Ids {
            server_pid: 4120,
            session: 3,
            window: 5,
            pane: 8,
        };
        let socket = r"\\.\pipe\wmux-server.S-1-5-18.default";
        assert_eq!(
            session_environment(socket, ids),
            vec![
                ("TMUX", format!("{socket},4120,3")),
                ("TMUX_PANE", "%8".to_string())
            ]
        );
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
}
