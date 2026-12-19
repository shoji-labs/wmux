//! Generates src/commands.rs's tmux commands from src/commands.spec: a
//! struct for each command's flags and arguments, its parser, the enum of
//! them all and the handler trait with a method for each. See the spec's
//! header for its grammar.

use std::fmt::Write as _;

/// A flag of a command.
struct Flag {
    letter: char,
    /// The value it takes: none, one (<value>), any number (<value>...) or
    /// one that may be left out ([value]).
    value: Value,
    /// tmux's name for its value.
    name: Option<String>,
    /// wmux's name for the field, when tmux's value name would not do.
    field: Option<String>,
    doc: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Value {
    None,
    Required,
    Repeated,
    Optional,
}

/// An argument after the flags.
struct Argument {
    /// tmux's name for it, as the usage shows it.
    name: String,
    /// wmux's name for it, when tmux's would not do (word=field).
    field: Option<String>,
    required: bool,
    variadic: bool,
}

struct Command {
    name: String,
    alias: Option<String>,
    description: String,
    flags: Vec<Flag>,
    arguments: Vec<Argument>,
    /// The arguments as the usage shows them, wmux's field names left out.
    usage: String,
    arguments_doc: String,
}

/// Parses the spec, or says which line is wrong.
fn parse(spec: &str) -> Result<Vec<Command>, String> {
    let mut commands: Vec<Command> = Vec::new();
    for (number, line) in spec.lines().enumerate() {
        let wrong = |why: &str| format!("commands.spec:{}: {why}: {line}", number + 1);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let (text, doc) = match line.split_once(" -- ") {
            Some((text, doc)) => (text.trim(), doc.trim().to_string()),
            None => (line.trim(), String::new()),
        };
        if !line.starts_with(char::is_whitespace) {
            let (names, description) = text
                .split_once(':')
                .ok_or_else(|| wrong("no ':' after the name"))?;
            let (name, alias) = match names.split_once(" (") {
                Some((name, alias)) => (name, Some(alias.trim_end_matches(')').to_string())),
                None => (names, None),
            };
            commands.push(Command {
                name: name.trim().to_string(),
                alias,
                description: description.trim().to_string(),
                flags: Vec::new(),
                arguments: Vec::new(),
                usage: String::new(),
                arguments_doc: String::new(),
            });
            continue;
        }
        let command = commands
            .last_mut()
            .ok_or_else(|| wrong("an item before any command"))?;
        if let Some(flag) = text.strip_prefix('-') {
            let mut chars = flag.chars();
            let letter = chars
                .next()
                .filter(char::is_ascii_alphanumeric)
                .ok_or_else(|| wrong("no flag letter"))?;
            let rest = chars.as_str().trim();
            // <value>, <value>... or [value], then wmux's name for the field;
            // a flag with no value may have the name alone.
            let (value, name, field) = if rest.is_empty() {
                (Value::None, None, None)
            } else if let Some(inner) = rest.strip_prefix('<') {
                let (inner, after) = inner.split_once('>').ok_or_else(|| wrong("no closing >"))?;
                let (repeated, after) = match after.strip_prefix("...") {
                    Some(after) => (true, after),
                    None => (false, after),
                };
                let value = if repeated {
                    Value::Repeated
                } else {
                    Value::Required
                };
                (
                    value,
                    Some(inner.to_string()),
                    Some(after.trim().to_string()).filter(|f| !f.is_empty()),
                )
            } else if let Some(inner) = rest.strip_prefix('[') {
                let (inner, after) = inner.split_once(']').ok_or_else(|| wrong("no closing ]"))?;
                (
                    Value::Optional,
                    Some(inner.to_string()),
                    Some(after.trim().to_string()).filter(|f| !f.is_empty()),
                )
            } else {
                (Value::None, None, Some(rest.to_string()))
            };
            if command.flags.iter().any(|known| known.letter == letter) {
                return Err(wrong("the flag is given twice"));
            }
            command.flags.push(Flag {
                letter,
                value,
                name,
                field,
                doc,
            });
            continue;
        }
        if !command.usage.is_empty() {
            return Err(wrong("a second line of arguments"));
        }
        command.arguments = arguments(text).map_err(|why| wrong(&why))?;
        command.usage = text
            .split_whitespace()
            .map(|word| {
                word.split_once('=').map_or(word.to_string(), |(name, _)| {
                    let closing = word.chars().rev().take_while(|c| *c == ']').count();
                    format!("{name}{}", "]".repeat(closing))
                })
            })
            .collect::<Vec<_>>()
            .join(" ");
        command.arguments_doc = doc;
    }
    Ok(commands)
}

/// The arguments of a usage line: a word outside brackets is required, one
/// inside is optional, and one followed by ... (inside its group or after
/// it) takes every word left.
fn arguments(text: &str) -> Result<Vec<Argument>, String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    for c in text.chars() {
        if c == '[' || c == ']' || c.is_whitespace() {
            if !word.is_empty() {
                tokens.push(std::mem::take(&mut word));
            }
            if !c.is_whitespace() {
                tokens.push(c.to_string());
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        tokens.push(word);
    }
    let mut arguments: Vec<Argument> = Vec::new();
    let mut depth = 0_usize;
    for (at, token) in tokens.iter().enumerate() {
        match token.as_str() {
            "[" => depth += 1,
            "]" => depth = depth.checked_sub(1).ok_or("an unmatched ]")?,
            "..." => {}
            word => {
                let variadic = tokens[at + 1..]
                    .iter()
                    .find(|next| *next != "]")
                    .is_some_and(|next| next == "...");
                if arguments.last().is_some_and(|last| last.variadic) {
                    return Err("an argument after one that takes the rest".into());
                }
                let (name, field) = match word.split_once('=') {
                    Some((name, field)) => (name.to_string(), Some(field.to_string())),
                    None => (word.to_string(), None),
                };
                arguments.push(Argument {
                    name,
                    field,
                    required: depth == 0,
                    variadic,
                });
            }
        }
    }
    if depth != 0 {
        return Err("an unmatched [".into());
    }
    Ok(arguments)
}

const KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn", "for",
    "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
    "self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where",
    "while", "async", "await", "dyn",
];

/// A Rust name for a tmux word: target-pane is target_pane, user|group is
/// user_or_group, a keyword gets a trailing _.
fn snake(word: &str) -> String {
    let mut name = word
        .replace('|', "_or_")
        .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, '_');
    }
    if KEYWORDS.contains(&name.as_str()) {
        name.push('_');
    }
    name
}

fn pascal(name: &str) -> String {
    name.split('-')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or(String::new(), |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}

fn quoted(text: &str) -> String {
    format!("{text:?}")
}

/// The field each flag and argument fills, unique within the command.
fn fields(command: &Command) -> (Vec<String>, Vec<String>) {
    let mut taken: Vec<String> = Vec::new();
    let mut unique = |wanted: String, letter: Option<char>| {
        let mut name = wanted.clone();
        if taken.contains(&name) {
            name = match letter {
                Some(letter) if letter.is_ascii_uppercase() => {
                    format!("{wanted}_upper_{}", letter.to_ascii_lowercase())
                }
                Some(letter) => format!("{wanted}_{letter}"),
                None => format!("{wanted}_argument"),
            };
        }
        let mut count = 2;
        while taken.contains(&name) {
            name = format!("{wanted}_{count}");
            count += 1;
        }
        taken.push(name.clone());
        name
    };
    let flags = command
        .flags
        .iter()
        .map(|flag| match (&flag.field, &flag.name) {
            (Some(field), _) => unique(snake(field), Some(flag.letter)),
            (None, Some(name)) => unique(snake(name), Some(flag.letter)),
            (None, _) if flag.letter.is_ascii_uppercase() => unique(
                format!("flag_upper_{}", flag.letter.to_ascii_lowercase()),
                None,
            ),
            (None, _) => unique(format!("flag_{}", flag.letter), None),
        })
        .collect();
    let arguments = command
        .arguments
        .iter()
        .map(|argument| {
            unique(
                snake(argument.field.as_deref().unwrap_or(&argument.name)),
                None,
            )
        })
        .collect();
    (flags, arguments)
}

fn doc_lines(out: &mut String, indent: &str, text: &str) {
    for line in text.lines() {
        if line.is_empty() {
            let _ = writeln!(out, "{indent}///");
        } else {
            let _ = writeln!(out, "{indent}/// {line}");
        }
    }
}

/// The Rust source for the commands.
fn generate(commands: &[Command]) -> String {
    let mut out =
        String::from("// Generated by build/commands.rs from src/commands.spec. Do not edit.\n\n");
    for command in commands {
        let type_name = pascal(&command.name);
        let (flag_fields, argument_fields) = fields(command);
        let min = command
            .arguments
            .iter()
            .filter(|argument| argument.required)
            .count();
        let max = match command.arguments.iter().any(|argument| argument.variadic) {
            true => "None".to_string(),
            false => format!("Some({})", command.arguments.len()),
        };
        doc_lines(
            &mut out,
            "",
            &format!(
                "{}\n\n`{} {}`",
                command.description,
                command.name,
                usage_of(command)
            ),
        );
        out.push_str("#[derive(Debug, Clone, Default, PartialEq, Eq)]\n");
        let _ = writeln!(out, "pub struct {type_name} {{");
        for (flag, field) in command.flags.iter().zip(&flag_fields) {
            let shown = match (flag.value, &flag.name) {
                (Value::None, _) => format!("-{}", flag.letter),
                (Value::Required, Some(name)) => format!("-{} {name}", flag.letter),
                (Value::Repeated, Some(name)) => {
                    format!("-{} {name}, any number of times", flag.letter)
                }
                (Value::Optional, Some(name)) => format!(
                    "-{} [{name}]: None without the flag, Some(None) without its value",
                    flag.letter
                ),
                _ => format!("-{}", flag.letter),
            };
            let doc = if flag.doc.is_empty() {
                shown.clone()
            } else {
                format!("{shown}: {}", flag.doc)
            };
            doc_lines(&mut out, "    ", &doc);
            let kind = match flag.value {
                Value::None => "bool",
                Value::Required => "Option<String>",
                Value::Repeated => "Vec<String>",
                Value::Optional => "Option<Option<String>>",
            };
            let _ = writeln!(out, "    pub {field}: {kind},");
        }
        for (argument, field) in command.arguments.iter().zip(&argument_fields) {
            let shown = match (argument.required, argument.variadic) {
                (_, true) => format!("{}: any number", argument.name),
                (true, _) => argument.name.clone(),
                (false, _) => format!("{}: may be left out", argument.name),
            };
            doc_lines(&mut out, "    ", &shown);
            let kind = match (argument.required, argument.variadic) {
                (_, true) => "Vec<String>",
                (true, _) => "String",
                (false, _) => "Option<String>",
            };
            let _ = writeln!(out, "    pub {field}: {kind},");
        }
        out.push_str("}\n\n");

        let _ = writeln!(out, "impl {type_name} {{");
        out.push_str("    /// What the spec says of the command.\n");
        let _ = writeln!(out, "    pub const SPEC: Spec = Spec {{");
        let _ = writeln!(out, "        name: {},", quoted(&command.name));
        let _ = writeln!(
            out,
            "        alias: {},",
            command
                .alias
                .as_deref()
                .map_or("None".to_string(), |alias| format!(
                    "Some({})",
                    quoted(alias)
                ))
        );
        let _ = writeln!(
            out,
            "        description: {},",
            quoted(&command.description)
        );
        out.push_str("        flags: &[\n");
        for flag in &command.flags {
            let value = match flag.value {
                Value::None => "None",
                Value::Required => "Required",
                Value::Repeated => "Repeated",
                Value::Optional => "Optional",
            };
            let name = match flag.value {
                Value::None => "None".to_string(),
                _ => format!("Some({})", quoted(flag.name.as_deref().unwrap_or("value"))),
            };
            let _ = writeln!(out, "            Flag {{ letter: {:?}, value: FlagValue::{value}, name: {name}, doc: {} }},", flag.letter, quoted(&flag.doc));
        }
        out.push_str("        ],\n");
        let _ = writeln!(out, "        arguments: {},", quoted(&command.usage));
        let _ = writeln!(
            out,
            "        arguments_doc: {},",
            quoted(&command.arguments_doc)
        );
        let _ = writeln!(out, "        min: {min},");
        let _ = writeln!(out, "        max: {max},");
        out.push_str("    };\n\n");
        let _ = writeln!(out, "    /// The command from its words after its name.");
        out.push_str("    pub fn parse(words: &[String]) -> Result<Self, String> {\n");
        out.push_str("        Ok(Self::from_parsed(parse_words(&Self::SPEC, words)?))\n    }\n\n");
        out.push_str("    #[allow(unused_variables, clippy::needless_pass_by_value)]\n");
        out.push_str("    fn from_parsed(parsed: Parsed) -> Self {\n        Self {\n");
        for (flag, field) in command.flags.iter().zip(&flag_fields) {
            let read = match flag.value {
                Value::None => format!("parsed.has({:?})", flag.letter),
                Value::Required => format!("parsed.value({:?})", flag.letter),
                Value::Repeated => format!("parsed.values({:?})", flag.letter),
                Value::Optional => format!("parsed.optional({:?})", flag.letter),
            };
            let _ = writeln!(out, "            {field}: {read},");
        }
        for (at, (argument, field)) in command.arguments.iter().zip(&argument_fields).enumerate() {
            let read = match (argument.required, argument.variadic) {
                (_, true) => format!("parsed.rest({at})"),
                (true, _) => format!("parsed.argument({at}).unwrap_or_default()"),
                (false, _) => format!("parsed.argument({at})"),
            };
            let _ = writeln!(out, "            {field}: {read},");
        }
        out.push_str("        }\n    }\n\n");
        out.push_str("    /// The command as words, as [`TmuxCommand::parse`] reads them back.\n");
        out.push_str("    pub fn to_words(&self) -> Vec<String> {\n");
        if command.flags.is_empty() && command.arguments.is_empty() {
            let _ = writeln!(
                out,
                "        vec![{}.to_string()]\n    }}\n}}\n",
                quoted(&command.name)
            );
            continue;
        }
        let _ = writeln!(
            out,
            "        let mut words = vec![{}.to_string()];",
            quoted(&command.name)
        );
        for (flag, field) in command.flags.iter().zip(&flag_fields) {
            let letter = format!("\"-{}\".to_string()", flag.letter);
            let _ = match flag.value {
                Value::None => writeln!(out, "        if self.{field} {{\n            words.push({letter});\n        }}"),
                Value::Required => writeln!(out, "        if let Some(value) = &self.{field} {{\n            words.extend([{letter}, value.clone()]);\n        }}"),
                Value::Repeated => writeln!(out, "        for value in &self.{field} {{\n            words.extend([{letter}, value.clone()]);\n        }}"),
                Value::Optional => writeln!(out, "        if let Some(value) = &self.{field} {{\n            words.push({letter});\n            words.extend(value.clone());\n        }}"),
            };
        }
        if command.arguments.is_empty() {
            out.push_str("        words\n    }\n}\n\n");
            continue;
        }
        let parts: Vec<String> = command
            .arguments
            .iter()
            .zip(&argument_fields)
            .map(
                |(argument, field)| match (argument.required, argument.variadic) {
                    (_, true) => format!("self.{field}.iter().cloned()"),
                    (true, _) => format!("std::iter::once(self.{field}.clone())"),
                    (false, _) => format!("self.{field}.clone().into_iter()"),
                },
            )
            .collect();
        let (first, rest) = parts.split_first().expect("a command with arguments");
        // .chain takes an Option as it is; only the first needs .into_iter().
        let chained: String = rest
            .iter()
            .map(|part| format!(".chain({})", part.trim_end_matches(".into_iter()")))
            .collect();
        let _ = writeln!(
            out,
            "        let arguments: Vec<String> = {first}{chained}.collect();"
        );
        out.push_str("        if arguments.first().is_some_and(|first| first.starts_with('-')) {\n            words.push(\"--\".to_string());\n        }\n");
        out.push_str("        words.extend(arguments);\n        words\n    }\n}\n\n");
    }

    out.push_str("/// Every command the spec names, in its order.\n");
    out.push_str("pub static SPECS: &[&Spec] = &[\n");
    for command in commands {
        let _ = writeln!(out, "    &{}::SPEC,", pascal(&command.name));
    }
    out.push_str("];\n\n");

    out.push_str("/// A tmux command with its flags and arguments.\n");
    out.push_str("#[derive(Debug, Clone, PartialEq, Eq)]\npub enum TmuxCommand {\n");
    for command in commands {
        let _ = writeln!(out, "    /// {}", command.description);
        let _ = writeln!(out, "    {0}({0}),", pascal(&command.name));
    }
    out.push_str("}\n\n");

    out.push_str("impl TmuxCommand {\n");
    out.push_str("    /// The command a line's words name, its name, alias or a prefix only it\n    /// has, as tmux finds it; parsed.\n");
    out.push_str("    pub fn parse(words: &[String]) -> Result<Self, String> {\n");
    out.push_str("        let (name, rest) = words.split_first().ok_or(\"no command\")?;\n");
    out.push_str("        match find(name)?.name {\n");
    for command in commands {
        let _ = writeln!(
            out,
            "            {:?} => {}::parse(rest).map(TmuxCommand::{1}),",
            command.name,
            pascal(&command.name)
        );
    }
    out.push_str(
        "            other => Err(format!(\"unknown command: {other}\")),\n        }\n    }\n\n",
    );
    out.push_str("    /// What the spec says of the command.\n    pub fn spec(&self) -> &'static Spec {\n        match self {\n");
    for command in commands {
        let _ = writeln!(
            out,
            "            TmuxCommand::{0}(_) => &{0}::SPEC,",
            pascal(&command.name)
        );
    }
    out.push_str("        }\n    }\n}\n\n");

    out.push_str("/// Runs tmux commands: a method for each, which refuses it as unsupported\n/// until an implementation overrides it.\npub trait Handler {\n");
    for command in commands {
        let _ = writeln!(out, "    /// {}: {}", command.name, command.description);
        let _ = writeln!(
            out,
            "    fn {}(&self, command: {}) -> Handled {{",
            snake(&command.name),
            pascal(&command.name)
        );
        out.push_str("        let _ = command;\n");
        let _ = writeln!(
            out,
            "        Err(CommandError::Unsupported({:?}))\n    }}\n",
            command.name
        );
    }
    out.push_str("    /// Runs a command by the method for it.\n    fn handle(&self, command: TmuxCommand) -> Handled {\n        match command {\n");
    for command in commands {
        let _ = writeln!(
            out,
            "            TmuxCommand::{}(command) => self.{}(command),",
            pascal(&command.name),
            snake(&command.name)
        );
    }
    out.push_str("        }\n    }\n}\n");
    out
}

/// The usage line, as tmux prints it.
fn usage_of(command: &Command) -> String {
    let bools: String = command
        .flags
        .iter()
        .filter(|flag| flag.value == Value::None)
        .map(|flag| flag.letter)
        .collect();
    let mut parts = Vec::new();
    if !bools.is_empty() {
        parts.push(format!("[-{bools}]"));
    }
    for flag in &command.flags {
        let name = flag.name.as_deref().unwrap_or("value");
        match flag.value {
            Value::None => {}
            Value::Optional => parts.push(format!("[-{} [{name}]]", flag.letter)),
            _ => parts.push(format!("[-{} {name}]", flag.letter)),
        }
    }
    if !command.usage.is_empty() {
        parts.push(command.usage.clone());
    }
    parts.join(" ")
}

/// Reads `spec` and writes the Rust source for its commands to `out`.
pub fn write(spec: &std::path::Path, out: &std::path::Path) -> Result<(), String> {
    let text = std::fs::read_to_string(spec).map_err(|e| format!("{}: {e}", spec.display()))?;
    let commands = parse(&text)?;
    let mut names = std::collections::HashSet::new();
    for command in &commands {
        if !names.insert(command.name.as_str())
            || command
                .alias
                .as_deref()
                .is_some_and(|alias| !names.insert(alias))
        {
            return Err(format!("commands.spec: {} is named twice", command.name));
        }
    }
    std::fs::write(out, generate(&commands)).map_err(|e| format!("{}: {e}", out.display()))
}
