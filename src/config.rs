//! tmux's configuration file, for the parts wmux has an equivalent of.
//!
//! A server reads one file when it starts: `WMUX_CONFIG` (`wmux -f`), else
//! the first of `~/.wmux.conf`, `~/.tmux.conf` and
//! `~/.config/tmux/tmux.conf`, so a tmux user's file works as it is. It
//! holds tmux commands written as tmux writes them: `set -g prefix C-a`,
//! `bind | split-window -h`, `unbind %`, `source-file ~/.other.conf`. The
//! same commands also run from a key binding and from the command line,
//! which is how `source-file` reloads the file into a running server.
//!
//! What a binding does is a command line, run as a key binding's is; the UI
//! is told the tables whenever they change ([`described`]).

use crate::commands::{self, TmuxCommand};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::keys::{Key, KeyCode, Named, ALT, CTRL, SHIFT};

/// The environment variable naming the file, which `wmux -f` sets.
pub const CONFIG_ENV: &str = "WMUX_CONFIG";
/// The table a key after the prefix is looked up in.
pub const PREFIX_TABLE: &str = "prefix";
/// The table a key is looked up in before anything else (`bind -n`).
pub const ROOT_TABLE: &str = "root";
/// How deep `source-file` may nest, as a guard against a file sourcing itself.
const MOST_NESTED_SOURCES: usize = 10;

/// A key table: the keys bound, or unbound, in it, in the order they were.
#[derive(Debug, Default, Clone, PartialEq)]
struct Table {
    /// `unbind -a`: none of wmux's own bindings are left in it.
    cleared: bool,
    /// Each key once: its command, or none when it was unbound.
    keys: Vec<(Key, Option<String>)>,
}

/// Everything the files and the commands set.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Settings {
    prefix: Option<Key>,
    tables: BTreeMap<String, Table>,
    options: BTreeMap<String, String>,
}

static SETTINGS: Mutex<Option<Settings>> = Mutex::new(None);

/// Runs `command` against the server's settings when it is one of theirs
/// (set-option, bind-key, unbind-key, source-file); None when it is not.
pub fn run(command: &TmuxCommand) -> Option<Result<(), String>> {
    let mut settings = SETTINGS.lock().unwrap();
    settings
        .get_or_insert_with(Settings::default)
        .run(command, 0)
}

/// Reads the server's file, if there is one: the problems found, each with
/// where it is. A missing file is no problem; one `-f` names is.
pub fn load() -> Vec<String> {
    let Some((path, named)) = file() else {
        return Vec::new();
    };
    let mut settings = SETTINGS.lock().unwrap();
    let settings = settings.get_or_insert_with(Settings::default);
    match settings.source(&path, !named, 0) {
        Ok(problems) => problems,
        Err(problem) => vec![problem],
    }
}

/// The file to read, and whether it was named rather than found.
fn file() -> Option<(PathBuf, bool)> {
    if let Some(named) = std::env::var_os(CONFIG_ENV).filter(|v| !v.is_empty()) {
        return Some((PathBuf::from(named), true));
    }
    let home = home()?;
    [".wmux.conf", ".tmux.conf", ".config/tmux/tmux.conf"]
        .iter()
        .map(|name| home.join(name))
        .find(|path| path.is_file())
        .map(|path| (path, false))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// `~/x` as the path in the home directory.
fn expand(path: &str) -> PathBuf {
    match (
        path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")),
        home(),
    ) {
        (Some(rest), Some(home)) => home.join(rest),
        _ if path == "~" => home().unwrap_or_else(|| PathBuf::from(path)),
        _ => PathBuf::from(path),
    }
}

/// The settings for the UI, one line each, tab separated: the prefix
/// (`prefix`, key), each other option (`option`, name, value), a table
/// cleared (`cleared`, table), and each key of
/// each table (`bind`, table, key, command; no command when unbound). A
/// key is its modifier bits (as ShojiTty's: Shift 1, Alt 2, Ctrl 4), what
/// it is (`c:x` for a character, else its name: `Enter`, `F5`) and how tmux
/// writes it (`C-a`).
pub fn described() -> String {
    let settings = SETTINGS.lock().unwrap();
    settings
        .as_ref()
        .map(Settings::described)
        .unwrap_or_default()
}

impl Settings {
    fn described(&self) -> String {
        let mut lines = Vec::new();
        if let Some(prefix) = self.prefix {
            lines.push(format!("prefix\t{}", described_key(prefix)));
        }
        for (name, value) in &self.options {
            lines.push(format!("option\t{name}\t{value}"));
        }
        for (name, table) in &self.tables {
            if table.cleared {
                lines.push(format!("cleared\t{name}"));
            }
            for (key, command) in &table.keys {
                lines.push(format!(
                    "bind\t{name}\t{}\t{}",
                    described_key(*key),
                    command.as_deref().unwrap_or_default()
                ));
            }
        }
        lines.join("\n")
    }

    fn source(&mut self, path: &Path, quiet: bool, depth: usize) -> Result<Vec<String>, String> {
        if depth > MOST_NESTED_SOURCES {
            return Err(format!("{}: sourced too deep", path.display()));
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if quiet && e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut problems = Vec::new();
        for (line, words) in parse(&text) {
            if let Err(problem) = self.apply(&words, depth) {
                problems.push(format!("{}:{line}: {problem}", path.display()));
            }
        }
        Ok(problems)
    }

    fn apply(&mut self, words: &[String], depth: usize) -> Result<(), String> {
        if words.is_empty() {
            return Ok(());
        }
        let command = TmuxCommand::parse(words)?;
        match self.run(&command, depth) {
            Some(done) => done,
            None => Err(format!(
                "{} is not a command wmux runs from a file yet",
                command.spec().name
            )),
        }
    }

    /// Runs `command` when it is one of the settings', None when it is not.
    fn run(&mut self, command: &TmuxCommand, depth: usize) -> Option<Result<(), String>> {
        Some(match command {
            TmuxCommand::SetOption(set) => self.set(&set.option, set.value.as_deref(), set.unset),
            TmuxCommand::SetWindowOption(set) => {
                self.set(&set.option, set.value.as_deref(), set.unset)
            }
            TmuxCommand::BindKey(bind) => self.bind(bind),
            TmuxCommand::UnbindKey(unbind) => self.unbind(unbind),
            TmuxCommand::SourceFile(source) => {
                let mut problems = Vec::new();
                for path in &source.path {
                    match self.source(&expand(path), source.quiet, depth + 1) {
                        Ok(found) => problems.extend(found),
                        Err(problem) => problems.push(problem),
                    }
                }
                match problems.is_empty() {
                    true => Ok(()),
                    false => Err(problems.join("; ")),
                }
            }
            _ => return None,
        })
    }

    /// `set [-gsuwq] option [value]`. The prefix is applied; every other
    /// option is kept, so a tmux file sets what wmux has no use for yet
    /// without complaint.
    fn set(&mut self, option: &str, value: Option<&str>, unset: bool) -> Result<(), String> {
        match option {
            "prefix" if unset => self.prefix = None,
            "prefix" => {
                let value = value.ok_or("set prefix needs a key")?;
                self.prefix = Some(Key::parse(value)?);
            }
            _ if unset => {
                self.options.remove(option);
            }
            _ => {
                self.options
                    .insert(option.to_string(), value.unwrap_or_default().to_string());
            }
        }
        Ok(())
    }

    /// `bind [-nr] [-T table] [-N note] key command...`.
    fn bind(&mut self, bind: &commands::BindKey) -> Result<(), String> {
        let Some(command) = &bind.command else {
            return Err(format!("bind {} needs a command", bind.key));
        };
        let words: Vec<String> = std::iter::once(command.clone())
            .chain(bind.argument.iter().cloned())
            .collect();
        let key = Key::parse(&bind.key)?;
        self.bound(
            &table(bind.key_table.as_deref(), bind.root),
            key,
            Some(join(&words)),
        );
        Ok(())
    }

    /// `unbind [-anq] [-T table] key`.
    fn unbind(&mut self, unbind: &commands::UnbindKey) -> Result<(), String> {
        let table = table(unbind.key_table.as_deref(), unbind.root);
        if unbind.all {
            let table = self.tables.entry(table).or_default();
            table.cleared = true;
            table.keys.clear();
            return Ok(());
        }
        let key = unbind.key.as_deref().ok_or("unbind needs a key")?;
        let key = Key::parse(key)?;
        self.bound(&table, key, None);
        Ok(())
    }

    fn bound(&mut self, table: &str, key: Key, command: Option<String>) {
        let table = self.tables.entry(table.to_string()).or_default();
        table.keys.retain(|(known, _)| *known != key);
        table.keys.push((key, command));
    }
}

/// The table a binding command names: -T's, the root table for -n, else
/// the prefix table.
fn table(named: Option<&str>, root: bool) -> String {
    match (named, root) {
        (Some(table), _) => table.to_string(),
        (None, true) => ROOT_TABLE.to_string(),
        (None, false) => PREFIX_TABLE.to_string(),
    }
}

/// Words as one command line that [`crate::tmux::split_command`] splits back
/// into them; a `;` alone separates the commands of one binding.
pub fn join(words: &[String]) -> String {
    words
        .iter()
        .map(|word| {
            let plain = !word.is_empty()
                && !word.contains(|c: char| c.is_whitespace() || c == '\'' || c == '"');
            match (plain, word.contains('\'')) {
                (true, _) => word.clone(),
                (false, true) => format!("\"{word}\""),
                (false, false) => format!("'{word}'"),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A file's commands, each with the line it starts on, as tmux reads them:
/// words split at whitespace, `'...'` taken as it is, `"..."` and a bare
/// `\\` escaping the next character, `#` starting a comment, a `\\` at the
/// end of a line continuing it, and `;` ending a command. An escaped `\\;`
/// stays a word of its own: inside a `bind`, it separates the commands the
/// key runs.
pub fn parse(text: &str) -> Vec<(usize, Vec<String>)> {
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut line = 1;
    let mut starts = 1;
    let mut chars = text.chars().peekable();

    fn end_word(words: &mut Vec<String>, word: &mut String, in_word: &mut bool) {
        if *in_word {
            words.push(std::mem::take(word));
            *in_word = false;
        }
    }
    let mut end_command = |words: &mut Vec<String>, starts: usize| {
        if !words.is_empty() {
            commands.push((starts, std::mem::take(words)));
        }
    };

    while let Some(c) = chars.next() {
        match quote {
            Some('\'') if c == '\'' => quote = None,
            Some('"') if c == '"' => quote = None,
            Some('"') if c == '\\' => {
                if let Some(next) = chars.next() {
                    line += usize::from(next == '\n');
                    word.push(next);
                }
            }
            Some(_) => {
                line += usize::from(c == '\n');
                word.push(c);
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                '\\' => match chars.next() {
                    // A line continued: the break is no break.
                    Some('\n') => line += 1,
                    Some('\r') if chars.peek() == Some(&'\n') => {
                        chars.next();
                        line += 1;
                    }
                    Some(next) => {
                        word.push(next);
                        in_word = true;
                    }
                    None => {}
                },
                '#' if !in_word => {
                    while chars.peek().is_some_and(|&next| next != '\n') {
                        chars.next();
                    }
                }
                ';' => {
                    end_word(&mut words, &mut word, &mut in_word);
                    end_command(&mut words, starts);
                }
                '\n' => {
                    end_word(&mut words, &mut word, &mut in_word);
                    end_command(&mut words, starts);
                    line += 1;
                    starts = line;
                }
                c if c.is_whitespace() => end_word(&mut words, &mut word, &mut in_word),
                c => {
                    if !in_word && words.is_empty() {
                        starts = line;
                    }
                    word.push(c);
                    in_word = true;
                }
            },
        }
    }
    end_word(&mut words, &mut word, &mut in_word);
    end_command(&mut words, starts);
    commands
}

fn described_key(key: Key) -> String {
    let what = match key.code {
        KeyCode::Char(' ') => "Space".to_string(),
        KeyCode::Char(c) => format!("c:{c}"),
        KeyCode::Named(Named::F(n)) => format!("F{n}"),
        KeyCode::Named(named) => format!("{named:?}"),
    };
    format!("{}\t{what}\t{}", key.mods, tmux_name(key))
}

/// A key as tmux writes it: `C-a`, `M-Left`, `F5`, `|`.
pub fn tmux_name(key: Key) -> String {
    let mut name = String::new();
    for (bit, written) in [(CTRL, "C-"), (ALT, "M-"), (SHIFT, "S-")] {
        if key.mods & bit != 0 {
            name.push_str(written);
        }
    }
    match key.code {
        KeyCode::Char(' ') => name.push_str("Space"),
        KeyCode::Char(c) => name.push(c),
        KeyCode::Named(named) => name.push_str(&match named {
            Named::Enter => "Enter".to_string(),
            Named::Esc => "Escape".to_string(),
            Named::Tab => "Tab".to_string(),
            Named::Space => "Space".to_string(),
            Named::Backspace => "BSpace".to_string(),
            Named::PageUp => "PPage".to_string(),
            Named::PageDown => "NPage".to_string(),
            Named::Insert => "IC".to_string(),
            Named::Delete => "DC".to_string(),
            Named::F(n) => format!("F{n}"),
            other => format!("{other:?}"),
        }),
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(String::from).collect()
    }

    fn applied(text: &str) -> Settings {
        let mut settings = Settings::default();
        for (_, command) in parse(text) {
            settings.apply(&command, 0).expect("each command applies");
        }
        settings
    }

    #[test]
    fn a_file_is_its_commands_less_comments_with_continued_lines_joined() {
        const TEXT: &str =
            "# my tmux\nset -g prefix C-a # the screen key\n\nbind | \\\n  split-window -h\n";
        const SECOND_COMMAND_LINE: usize = 4;
        let commands = parse(TEXT);
        assert_eq!(
            commands,
            vec![
                (2, words("set -g prefix C-a")),
                (SECOND_COMMAND_LINE, words("bind | split-window -h")),
            ]
        );
    }

    #[test]
    fn quotes_and_escapes_keep_what_they_hold_in_one_word() {
        const TEXT: &str = r#"bind r source-file "~/my conf" \; display 'it is # done'"#;
        let commands = parse(TEXT);
        assert_eq!(commands.len(), 1);
        assert_eq!(
            commands[0].1,
            vec![
                "bind",
                "r",
                "source-file",
                "~/my conf",
                ";",
                "display",
                "it is # done"
            ]
        );
    }

    #[test]
    fn a_bare_semicolon_ends_a_command() {
        let commands = parse("unbind C-b; set -g prefix C-a");
        assert_eq!(
            commands.iter().map(|(_, c)| c.clone()).collect::<Vec<_>>(),
            vec![words("unbind C-b"), words("set -g prefix C-a")]
        );
    }

    #[test]
    fn the_prefix_and_bindings_are_described_for_the_ui() {
        const CTRL_BITS: u8 = 4;
        let settings = applied(
            "set -g prefix C-a\nbind | split-window -h\nunbind %\nbind -n M-z resize-pane -Z",
        );
        let described = settings.described();
        let lines: Vec<&str> = described.lines().collect();
        assert_eq!(lines[0], format!("prefix\t{CTRL_BITS}\tc:a\tC-a"));
        assert!(
            lines.contains(&"bind\tprefix\t0\tc:|\t|\tsplit-window -h"),
            "{described}"
        );
        assert!(lines.contains(&"bind\tprefix\t0\tc:%\t%\t"), "{described}");
        assert!(
            lines.contains(&"bind\troot\t2\tc:z\tM-z\tresize-pane -Z"),
            "{described}"
        );
    }

    #[test]
    fn options_are_described_for_the_ui() {
        let described = applied("set -g display-panes-time 4000").described();
        assert_eq!(described, "option\tdisplay-panes-time\t4000");
    }

    #[test]
    fn binding_a_key_again_replaces_it_and_unbind_all_clears_the_table() {
        let settings = applied("bind x kill-pane\nbind x split-window\nunbind -a -T root");
        let prefix = &settings.tables[PREFIX_TABLE];
        assert_eq!(
            prefix.keys,
            vec![(Key::parse("x").unwrap(), Some("split-window".to_string()))]
        );
        assert!(settings.tables[ROOT_TABLE].cleared);
    }

    #[test]
    fn a_binding_s_commands_come_back_as_one_command_line() {
        let settings = applied(r#"bind R source-file "~/my conf" \; next-window"#);
        let (_, command) = &settings.tables[PREFIX_TABLE].keys[0];
        assert_eq!(
            command.as_deref(),
            Some("source-file '~/my conf' ; next-window")
        );
        assert_eq!(
            crate::tmux::split_command(command.as_deref().unwrap()),
            vec!["source-file", "~/my conf", ";", "next-window"]
        );
    }

    #[test]
    fn options_wmux_does_not_use_are_kept_and_unknown_commands_are_reported() {
        let mut settings = applied("set -g mouse on\nset -g base-index 1");
        assert_eq!(
            settings.options.get("mouse").map(String::as_str),
            Some("on")
        );
        assert!(settings.apply(&words("new-session -d"), 0).is_err());
    }

    #[test]
    fn a_file_sources_another_and_a_missing_one_is_fine_when_quiet() {
        let directory =
            std::env::temp_dir().join(format!("wmux-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let other = directory.join("other.conf");
        std::fs::write(&other, "bind | split-window -h\n").unwrap();
        let main = directory.join("main.conf");
        std::fs::write(
            &main,
            format!(
                "source-file '{}'\nsource-file -q '{}'\n",
                other.display(),
                directory.join("missing.conf").display()
            ),
        )
        .unwrap();
        let mut settings = Settings::default();
        let problems = settings.source(&main, false, 0).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(settings.tables[PREFIX_TABLE].keys.len(), 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_file_that_sources_itself_stops() {
        let path =
            std::env::temp_dir().join(format!("wmux-config-loop-{}.conf", std::process::id()));
        std::fs::write(&path, format!("source-file '{}'\n", path.display())).unwrap();
        let problems = Settings::default().source(&path, false, 0).unwrap();
        assert!(
            problems.iter().any(|p| p.contains("too deep")),
            "{problems:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn keys_are_named_as_tmux_names_them() {
        for name in ["C-a", "M-Left", "F5", "|", "Space", "PPage"] {
            assert_eq!(tmux_name(Key::parse(name).unwrap()), name);
        }
    }
}
