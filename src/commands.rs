//! tmux's commands, as src/commands.spec describes them. build.rs generates
//! a struct for each command (its flags and arguments, named), the
//! [`TmuxCommand`] enum of them all and the [`Handler`] trait with a method for
//! each; this module holds what they share: the spec's types and tmux's way
//! of reading a command's words. The command line, key bindings and
//! configuration files all parse a command here, so a flag is added once.

/// What the spec says of a command.
#[derive(Debug)]
pub struct Spec {
    pub name: &'static str,
    pub alias: Option<&'static str>,
    pub description: &'static str,
    pub flags: &'static [Flag],
    /// The arguments as tmux's usage shows them.
    pub arguments: &'static str,
    pub arguments_doc: &'static str,
    /// How many arguments it needs, and takes at most (None: any number).
    pub min: usize,
    pub max: Option<usize>,
}

/// A flag of a command.
#[derive(Debug)]
pub struct Flag {
    pub letter: char,
    pub value: FlagValue,
    /// tmux's name for its value.
    pub name: Option<&'static str>,
    pub doc: &'static str,
}

/// The value a flag takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagValue {
    None,
    Required,
    /// Given any number of times, as new-session's -e.
    Repeated,
    /// May be left out, as resize-pane's -D.
    Optional,
}

impl Spec {
    /// The usage line, as tmux prints it.
    pub fn usage(&self) -> String {
        let bools: String = self
            .flags
            .iter()
            .filter(|flag| flag.value == FlagValue::None)
            .map(|flag| flag.letter)
            .collect();
        let mut parts = vec![self.name.to_string()];
        if !bools.is_empty() {
            parts.push(format!("[-{bools}]"));
        }
        for flag in self.flags {
            let name = flag.name.unwrap_or("value");
            match flag.value {
                FlagValue::None => {}
                FlagValue::Optional => parts.push(format!("[-{} [{name}]]", flag.letter)),
                FlagValue::Required | FlagValue::Repeated => {
                    parts.push(format!("[-{} {name}]", flag.letter));
                }
            }
        }
        if !self.arguments.is_empty() {
            parts.push(self.arguments.to_string());
        }
        parts.join(" ")
    }

    /// The usage with the alias, as tmux's list-commands prints it.
    pub fn usage_with_alias(&self) -> String {
        let usage = self.usage();
        match self.alias {
            Some(alias) => usage.replacen(self.name, &format!("{} ({alias})", self.name), 1),
            None => usage,
        }
    }

    /// What `--help` prints: the description, the usage and what the spec
    /// says of each flag and the arguments.
    pub fn help(&self) -> String {
        let mut help = format!(
            "{}

usage: {}
",
            self.description,
            self.usage_with_alias()
        );
        let described: Vec<_> = self
            .flags
            .iter()
            .filter(|flag| !flag.doc.is_empty())
            .collect();
        if !described.is_empty() || !self.arguments_doc.is_empty() {
            help.push('\n');
        }
        for flag in described {
            let value = flag
                .name
                .filter(|_| flag.value != FlagValue::None)
                .map_or(String::new(), |name| format!(" {name}"));
            help.push_str(&format!("  -{}{value}\n      {}\n", flag.letter, flag.doc));
        }
        if !self.arguments_doc.is_empty() {
            help.push_str(&format!(
                "  {}\n      {}\n",
                self.arguments, self.arguments_doc
            ));
        }
        help
    }

    fn flag(&self, letter: char) -> Option<&Flag> {
        self.flags.iter().find(|flag| flag.letter == letter)
    }
}

/// Why a command did not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    /// wmux does not run this command, or not from here.
    Unsupported(&'static str),
    /// It ran and failed, or its words were wrong.
    Failed(String),
    /// Its caller cancelled it.
    Cancelled,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandError::Unsupported(name) => write!(f, "wmux does not support {name} yet"),
            CommandError::Failed(why) => f.write_str(why),
            CommandError::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl From<String> for CommandError {
    fn from(why: String) -> Self {
        CommandError::Failed(why)
    }
}

/// What a handler's method returns.
pub type Handled = Result<(), CommandError>;

/// A command's words read as tmux reads them: its flags, then its arguments.
#[derive(Debug, Default)]
pub struct Parsed {
    flags: Vec<(char, Option<String>)>,
    arguments: Vec<String>,
}

impl Parsed {
    fn has(&self, letter: char) -> bool {
        self.flags.iter().any(|(given, _)| *given == letter)
    }

    /// The flag's value, the last when it was given more than once.
    fn value(&self, letter: char) -> Option<String> {
        self.flags
            .iter()
            .rev()
            .find(|(given, _)| *given == letter)
            .and_then(|(_, value)| value.clone())
    }

    fn values(&self, letter: char) -> Vec<String> {
        self.flags
            .iter()
            .filter(|(given, _)| *given == letter)
            .filter_map(|(_, value)| value.clone())
            .collect()
    }

    fn optional(&self, letter: char) -> Option<Option<String>> {
        self.flags
            .iter()
            .rev()
            .find(|(given, _)| *given == letter)
            .map(|(_, value)| value.clone())
    }

    fn argument(&self, at: usize) -> Option<String> {
        self.arguments.get(at).cloned()
    }

    fn rest(&self, from: usize) -> Vec<String> {
        self.arguments.get(from..).unwrap_or_default().to_vec()
    }
}

/// A command's words after its name, read as tmux reads them: flags first,
/// several in one word (-dP) and a value joined to its flag (-t1) or in the
/// next word; -- or the first word not starting with - ends them, and a lone
/// - is an argument.
pub fn parse_words(spec: &Spec, words: &[String]) -> Result<Parsed, String> {
    let wrong = |why: String| format!("{why}\nusage: {}", spec.usage());
    let mut parsed = Parsed::default();
    let mut at = 0;
    while let Some(word) = words.get(at) {
        let Some(letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty()) else {
            break;
        };
        at += 1;
        if letters == "-" {
            break;
        }
        let mut letters = letters.chars();
        while let Some(letter) = letters.next() {
            let flag = spec
                .flag(letter)
                .ok_or_else(|| wrong(format!("unknown flag -{letter}")))?;
            if flag.value == FlagValue::None {
                parsed.flags.push((letter, None));
                continue;
            }
            let joined = letters.as_str();
            let value = if !joined.is_empty() {
                Some(joined.to_string())
            } else {
                match words.get(at) {
                    // tmux leaves out an optional value that looks like a flag.
                    Some(next)
                        if flag.value == FlagValue::Optional
                            && next.starts_with('-')
                            && next[1..]
                                .starts_with(|c: char| c == '-' || c.is_ascii_alphabetic()) =>
                    {
                        None
                    }
                    Some(next) => {
                        at += 1;
                        Some(next.clone())
                    }
                    None if flag.value == FlagValue::Optional => None,
                    None => return Err(wrong(format!("-{letter} expects an argument"))),
                }
            };
            parsed.flags.push((letter, value));
            break;
        }
    }
    parsed.arguments = words[at..].to_vec();
    let count = parsed.arguments.len();
    if count < spec.min {
        return Err(wrong(format!(
            "too few arguments (need at least {})",
            spec.min
        )));
    }
    if spec.max.is_some_and(|max| count > max) {
        return Err(wrong(format!(
            "too many arguments (need at most {})",
            spec.max.unwrap_or_default()
        )));
    }
    Ok(parsed)
}

/// The spec of the command a word names: its name, its alias or a prefix
/// of only one name, as tmux finds a command.
pub fn find(word: &str) -> Result<&'static Spec, String> {
    if let Some(spec) = SPECS
        .iter()
        .find(|spec| spec.name == word || spec.alias == Some(word))
    {
        return Ok(spec);
    }
    let mut matching = SPECS.iter().filter(|spec| spec.name.starts_with(word));
    match (matching.next(), matching.next()) {
        (Some(spec), None) => Ok(spec),
        (Some(_), Some(_)) => Err(format!("ambiguous command: {word}")),
        _ => Err(format!("unknown command: {word}")),
    }
}

// Generated code: one shape for every command, not the tidiest for each.
#[allow(clippy::doc_markdown, clippy::iter_cloned_collect, non_snake_case)]
mod generated {
    use super::{find, parse_words, CommandError, Flag, FlagValue, Handled, Parsed, Spec};
    include!(concat!(env!("OUT_DIR"), "/commands.rs"));
}

pub use generated::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn flags_cluster_join_their_values_and_end_at_the_first_argument() {
        let (time, target, message) = ("2000", "work:1", "#S");
        let display =
            DisplayMessage::parse(&words(&format!("-pd{time} -t {target} {message}"))).unwrap();
        assert!(display.print);
        assert_eq!(display.delay.as_deref(), Some(time));
        assert_eq!(display.target_pane.as_deref(), Some(target));
        assert_eq!(display.message.as_deref(), Some(message));

        let flag_like = "-not-a-flag";
        let after_dashes = DisplayMessage::parse(&words(&format!("-- {flag_like}"))).unwrap();
        assert_eq!(after_dashes.message.as_deref(), Some(flag_like));
    }

    #[test]
    fn a_wrong_command_says_why_and_shows_its_usage() {
        let unknown = DisplayMessage::parse(&words("-z")).unwrap_err();
        assert!(unknown.starts_with("unknown flag -z"), "{unknown}");
        assert!(unknown.contains("usage: display-message ["), "{unknown}");
        assert!(DisplayMessage::parse(&words("-t"))
            .unwrap_err()
            .starts_with("-t expects an argument"));
        assert!(WaitFor::parse(&[])
            .unwrap_err()
            .starts_with("too few arguments"));
        assert!(WaitFor::parse(&words("one two"))
            .unwrap_err()
            .starts_with("too many arguments"));
    }

    #[test]
    fn arguments_fill_required_optional_then_the_rest() {
        let (condition, then, otherwise) = ("true", "new-window", "kill-pane");
        let shell = IfShell::parse(&words(&format!("{condition} {then} {otherwise}"))).unwrap();
        assert_eq!(
            (shell.condition.as_str(), shell.then.as_str()),
            (condition, then)
        );
        assert_eq!(shell.otherwise.as_deref(), Some(otherwise));

        let program = ["pwsh", "-NoLogo"];
        let split = SplitWindow::parse(&words(&format!("-h {}", program.join(" ")))).unwrap();
        assert!(split.horizontal);
        assert_eq!(split.shell_command.as_deref(), Some(program[0]));
        assert_eq!(split.argument, program[1..]);
    }

    #[test]
    fn repeated_and_optional_values_keep_what_was_given() {
        let environment = ["A=1", "B=2"];
        let session = NewSession::parse(&words(&format!(
            "-e {} -e {}",
            environment[0], environment[1]
        )))
        .unwrap();
        assert_eq!(session.environment, environment);

        let lines = "5";
        assert_eq!(
            ResizePane::parse(&words(&format!("-D {lines}")))
                .unwrap()
                .down,
            Some(Some(lines.to_string()))
        );
        assert_eq!(ResizePane::parse(&words("-D -Z")).unwrap().down, Some(None));
        assert_eq!(ResizePane::parse(&[]).unwrap().down, None);
    }

    #[test]
    fn a_command_is_found_by_its_name_its_alias_or_a_prefix_of_one_name() {
        assert_eq!(find("display-message").unwrap().name, "display-message");
        assert_eq!(find("display").unwrap().name, "display-message");
        assert_eq!(find("display-mes").unwrap().name, "display-message");
        assert!(find("display-m").unwrap_err().starts_with("ambiguous"));
        assert!(find("frobnicate").unwrap_err().starts_with("unknown"));
        let parsed = TmuxCommand::parse(&words("if -F 1 a b")).unwrap();
        assert_eq!(parsed.spec().name, "if-shell");
    }

    #[test]
    fn the_spec_has_every_tmux_command_once() {
        const TMUX_COMMANDS: usize = 92;
        assert_eq!(SPECS.len(), TMUX_COMMANDS);
        for spec in SPECS {
            assert_eq!(find(spec.name).unwrap().name, spec.name);
        }
    }

    #[test]
    fn a_command_s_words_parse_back_to_it() {
        let lines = [
            "split-window -h -l 30% -t %3 pwsh -NoLogo",
            "resize-pane -D -Z",
            "resize-pane -U 4",
            "new-session -d -e A=1 -e B=2 -s work",
            "display-message -- -dashed",
            "if-shell -F '#{pane_dead}' kill-pane",
        ];
        for line in lines {
            let parsed = TmuxCommand::parse(&crate::tmux::split_command(line)).unwrap();
            let words = match &parsed {
                TmuxCommand::SplitWindow(command) => command.to_words(),
                TmuxCommand::ResizePane(command) => command.to_words(),
                TmuxCommand::NewSession(command) => command.to_words(),
                TmuxCommand::DisplayMessage(command) => command.to_words(),
                TmuxCommand::IfShell(command) => command.to_words(),
                other => panic!("not in the list: {other:?}"),
            };
            assert_eq!(TmuxCommand::parse(&words).unwrap(), parsed, "{line}");
        }
    }

    struct Refusing;
    impl Handler for Refusing {}

    #[test]
    fn a_command_without_an_implementation_is_refused_as_unsupported() {
        let command = TmuxCommand::parse(&words("lock-server")).unwrap();
        assert_eq!(
            Refusing.handle(command),
            Err(CommandError::Unsupported("lock-server"))
        );
    }
}
