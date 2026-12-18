//! tmux's command vocabulary, for the parts wmux has an equivalent of.
//!
//! Programs written for tmux call it by its command names (`new-session`,
//! `send-keys`, `capture-pane`). wmux answers to those names so they work on
//! Windows unchanged. This module holds the translation that is more than a
//! rename; it adds no terminal UI of its own.

use crate::format::Variables;
use crate::keys::Key;
use crate::protocol::Ids;
use crate::target::Place;

/// Rows of history `capture-pane -S -` asks for: all a ConPTY session keeps.
pub const FULL_HISTORY_ROWS: u32 = 10_000;

/// tmux's default line for each window `list-windows` prints, less the
/// layout, which wmux does not have.
pub const LIST_WINDOWS_FORMAT: &str = "#{window_index}: #{window_name}#{window_raw_flags} \
     (#{window_panes} panes) [#{window_width}x#{window_height}] \
     #{window_id}#{?window_active, (active),}";

/// What `new-window -P` prints unless told otherwise, as in tmux.
pub const NEW_WINDOW_FORMAT: &str = "#{session_name}:#{window_index}.#{pane_index}";

/// tmux's default line for each pane `list-panes` prints, less the history
/// counts, which wmux does not keep.
pub const LIST_PANES_FORMAT: &str = "#{pane_index}: [#{pane_width}x#{pane_height}] \
     #{pane_id}#{?pane_active, (active),}#{?pane_dead, (dead),}";

/// The format variables of a pane, of its window and of its session.
pub fn variables(place: &Place) -> Variables {
    let flag = |b: bool| if b { "1" } else { "0" }.to_string();
    let (tree, window, pane) = (&place.tree, place.window(), place.pane());
    // tmux marks the current window `*` and the one before it `-`.
    let window_flags = match (window.current, window.last) {
        (true, _) => "*",
        (false, true) => "-",
        (false, false) => "",
    };
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    let host_short = host.split('.').next().unwrap_or_default().to_string();
    let (window_cols, window_rows) = window.size();
    let (right, bottom) = (
        (pane.left + pane.cols).saturating_sub(1),
        (pane.top + pane.rows).saturating_sub(1),
    );
    let values = [
        ("pid", tree.server_pid.to_string()),
        ("session_name", place.session.clone()),
        ("session_id", format!("${}", tree.session)),
        ("session_windows", tree.windows.len().to_string()),
        ("session_attached", tree.clients.to_string()),
        ("session_many_attached", flag(tree.clients > 1)),
        ("window_index", window.index.to_string()),
        ("window_id", format!("@{}", window.id)),
        ("window_name", window.name.clone()),
        ("window_active", flag(window.current)),
        ("window_last_flag", flag(window.last)),
        ("window_panes", window.panes.len().to_string()),
        ("window_flags", window_flags.to_string()),
        ("window_raw_flags", window_flags.to_string()),
        ("window_width", window_cols.to_string()),
        ("window_height", window_rows.to_string()),
        ("pane_index", place.pane_index().to_string()),
        ("pane_id", format!("%{}", pane.id)),
        ("pane_active", flag(pane.active)),
        ("pane_last", flag(pane.last)),
        ("pane_left", pane.left.to_string()),
        ("pane_top", pane.top.to_string()),
        ("pane_right", right.to_string()),
        ("pane_bottom", bottom.to_string()),
        ("pane_at_left", flag(pane.left == 0)),
        ("pane_at_top", flag(pane.top == 0)),
        ("pane_at_right", flag(right + 1 == window_cols)),
        ("pane_at_bottom", flag(bottom + 1 == window_rows)),
        ("pane_width", pane.cols.to_string()),
        ("pane_height", pane.rows.to_string()),
        ("pane_dead", flag(pane.exited.is_some())),
        (
            "pane_dead_status",
            pane.exited.map(|code| code.to_string()).unwrap_or_default(),
        ),
        ("pane_current_command", window_name(&pane.command)),
        ("pane_start_command", pane.command.clone()),
        // tmux starts a pane's title as the host's name.
        (
            "pane_title",
            if pane.title.is_empty() {
                host.clone()
            } else {
                pane.title.clone()
            },
        ),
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

/// run-shell's and if-shell's flags, and the arguments after them.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ShellFlags {
    /// -b: in the background, not waited for.
    pub background: bool,
    /// -C (run-shell): a tmux command, not a shell command.
    pub tmux_command: bool,
    /// -F (if-shell): the condition is a format, true unless empty or 0.
    pub format: bool,
    pub arguments: Vec<String>,
}

/// Reads run-shell's or if-shell's words after the command's name; -t, -c
/// and -d take a value, which wmux leaves (the pane is the binding's).
pub fn shell_flags(words: &[&str]) -> Result<ShellFlags, String> {
    let mut flags = ShellFlags::default();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match *word {
            "-b" => flags.background = true,
            "-C" => flags.tmux_command = true,
            "-F" => flags.format = true,
            "-E" => {}
            "-t" | "-c" | "-d" => {
                words.next();
            }
            "--" => {
                flags
                    .arguments
                    .extend(words.by_ref().map(|w| w.to_string()));
            }
            flag if flag.starts_with('-') && flag.len() > 1 && flags.arguments.is_empty() => {
                return Err(format!("unknown flag {flag}"));
            }
            argument => flags.arguments.push(argument.to_string()),
        }
    }
    Ok(flags)
}

/// wait-for's words after its name: what it does, and the channel.
pub fn wait_for_words(words: &[&str]) -> Result<(crate::protocol::WaitStep, String), String> {
    use crate::protocol::WaitStep;
    let (step, channel) = match words {
        ["-S", channel] => (WaitStep::Signal, channel),
        ["-L", channel] => (WaitStep::Lock, channel),
        ["-U", channel] => (WaitStep::Unlock, channel),
        [channel] if !channel.starts_with('-') => (WaitStep::Wait, channel),
        _ => return Err("wait-for takes one of -S, -L or -U, and a channel".into()),
    };
    Ok((step, channel.to_string()))
}

/// display-message's words after its name.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DisplayWords {
    /// -p: print it rather than show it on the status line.
    pub print: bool,
    /// -d: how long the status line shows it; 0 for display-time.
    pub milliseconds: u32,
    /// The message, a format; tmux's default when none.
    pub message: Option<String>,
}

/// display-message's flags and message. -t (the pane is the binding's or
/// the command line's) takes its target; -c, -I and -v are not supported.
pub fn display_words(words: &[&str]) -> Result<DisplayWords, String> {
    let mut display = DisplayWords::default();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match *word {
            "-p" => display.print = true,
            "-d" => {
                let given = words.next().ok_or("-d needs a time in milliseconds")?;
                display.milliseconds = given
                    .parse()
                    .map_err(|_| format!("-d {given}: not a time"))?;
            }
            "-t" => {
                words.next();
            }
            "--" => {
                display.message = words.next().map(|word| word.to_string());
                break;
            }
            flag if flag.starts_with('-') && flag.len() > 1 && display.message.is_none() => {
                return Err(format!("display-message: unknown flag {flag}"));
            }
            message => display.message = Some(message.to_string()),
        }
    }
    Ok(display)
}

/// paste-buffer's flags in a key binding: the buffer -b names, and whether
/// -d deletes it after. -p, -r and -t (the binding's pane is the active one)
/// are taken and left; -s takes its separator.
pub fn paste_buffer_flags(flags: &[&str]) -> Result<(Option<String>, bool), String> {
    let (mut name, mut delete) = (None, false);
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        match *flag {
            "-b" => name = Some(flags.next().ok_or("-b needs a buffer name")?.to_string()),
            "-d" => delete = true,
            "-p" | "-r" => {}
            "-s" | "-t" => {
                flags.next();
            }
            other => return Err(format!("paste-buffer: unknown flag {other}")),
        }
    }
    Ok((name, delete))
}

/// What a program inside a session reads to learn it runs under tmux:
/// `TMUX` is `socket,server pid,session id`, `TMUX_PANE` the pane id, and
/// `TERM_PROGRAM` and `TERM_PROGRAM_VERSION` name the multiplexer, as tmux
/// sets them. The socket is the pipe of the server that holds the session.
pub fn session_environment(socket: &str, ids: Ids) -> Vec<(&'static str, String)> {
    vec![
        (
            "TMUX",
            format!("{socket},{},{}", ids.server_pid, ids.session),
        ),
        ("TMUX_PANE", format!("%{}", ids.pane)),
        ("TERM_PROGRAM", "tmux".to_string()),
        ("TERM_PROGRAM_VERSION", crate::VERSION.to_string()),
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
    fn display_message_takes_print_a_time_a_target_and_its_message() {
        let (message, time) = ("#S: #{pane_id}", 2000);
        let time_word = time.to_string();
        let display = display_words(&["-p", "-t", "work:1", "-d", &time_word, message]).unwrap();
        assert_eq!(
            display,
            DisplayWords {
                print: true,
                milliseconds: time,
                message: Some(message.to_string()),
            }
        );
        let flag_like = "-not-a-flag";
        assert_eq!(
            display_words(&["--", flag_like])
                .unwrap()
                .message
                .as_deref(),
            Some(flag_like)
        );
        assert_eq!(display_words(&[]).unwrap(), DisplayWords::default());
        assert!(display_words(&["-z"]).is_err());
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
    fn a_panes_variables_describe_it_its_window_and_its_session() {
        use crate::protocol::{PaneFacts, Tree, WindowFacts};
        let exit_code = 3;
        let window = |id: u32, index: u32, name: &str, current: bool| WindowFacts {
            id,
            index,
            name: name.to_string(),
            current,
            last: !current,
            panes: vec![PaneFacts {
                id: id + 3,
                cols: 120,
                rows: 30,
                exited: Some(exit_code),
                command: "pwsh.exe -NoLogo".to_string(),
                active: true,
                ..PaneFacts::default()
            }],
        };
        let tree = Tree {
            server_pid: 4120,
            session: 3,
            clients: 2,
            windows: vec![window(4, 0, "logs", false), window(5, 2, "pwsh", true)],
        };
        let current = Place::at("build".to_string(), tree, 1, 0);
        let variables_of =
            |place: &Place, format: &str| crate::format::expand(format, &variables(place));
        let expanded = |format: &str| variables_of(&current, format);

        assert_eq!(expanded("#S:#I.#P #D #{session_id}"), "build:2.0 %8 $3");
        assert_eq!(expanded("#{session_windows} #{pid}"), "2 4120");
        assert_eq!(
            expanded(LIST_WINDOWS_FORMAT),
            "2: pwsh* (1 panes) [120x30] @5 (active)"
        );
        assert_eq!(
            variables_of(&current.at_window(0), LIST_WINDOWS_FORMAT),
            "0: logs- (1 panes) [120x30] @4"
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
    fn shell_flags_come_before_the_commands() {
        let (condition, then, otherwise) = ("exit 0", "split-window -h", "kill-pane");
        assert_eq!(
            shell_flags(&["-b", "-t", "%1", condition, then, otherwise]),
            Ok(ShellFlags {
                background: true,
                arguments: vec![condition.into(), then.into(), otherwise.into()],
                ..Default::default()
            })
        );
        assert_eq!(
            shell_flags(&["-F", "#{pane_dead}", then]).map(|f| f.format),
            Ok(true)
        );
        assert!(shell_flags(&["-x", then]).is_err());
    }

    #[test]
    fn paste_buffer_takes_its_buffer_and_whether_to_delete_it() {
        let named = "mine";
        assert_eq!(paste_buffer_flags(&[]), Ok((None, false)));
        assert_eq!(
            paste_buffer_flags(&["-p", "-b", named, "-d", "-t", "%1"]),
            Ok((Some(named.to_string()), true))
        );
        assert!(paste_buffer_flags(&["-x"]).is_err());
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
                ("TMUX_PANE", "%8".to_string()),
                ("TERM_PROGRAM", "tmux".to_string()),
                ("TERM_PROGRAM_VERSION", crate::VERSION.to_string()),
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
