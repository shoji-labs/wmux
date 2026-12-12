//! tmux's format language: the `#{...}` strings `display-message`,
//! `list-sessions -F` and the other listing commands expand.
//!
//! Covered: variables (`#{session_name}`), their one-letter aliases (`#S`),
//! `##` and `#,`, conditionals (`#{?cond,yes,no}`), comparisons and logic
//! (`#{==:a,b}`, `#{||:a,b}`, `#{!:a}`), pattern matches (`#{m:pat,text}`),
//! and the string modifiers `=N`, `b`, `d`, `l`, `n`, `pN`, `E` and
//! `s/from/to/`. A variable nothing defines expands to nothing, as in tmux.

use std::collections::BTreeMap;

/// The values a format can name.
pub type Variables = BTreeMap<String, String>;

/// tmux's one-letter aliases (FORMATS in tmux(1)).
const ALIASES: [(char, &str); 9] = [
    ('S', "session_name"),
    ('W', "window_name"),
    ('I', "window_index"),
    ('P', "pane_index"),
    ('D', "pane_id"),
    ('F', "window_flags"),
    ('T', "pane_title"),
    ('H', "host"),
    ('h', "host_short"),
];

/// Expands `format` with `variables`.
pub fn expand(format: &str, variables: &Variables) -> String {
    let chars: Vec<char> = format.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '#' || i + 1 == chars.len() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let next = chars[i + 1];
        if next == '{' {
            if let Some(end) = closing_brace(&chars, i + 2) {
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str(&expression(&inner, variables));
                i = end + 1;
                continue;
            }
            // No closing brace: the text is kept as it is.
            out.push('#');
            i += 1;
        } else if next == '#' || next == ',' {
            out.push(next);
            i += 2;
        } else if let Some((_, name)) = ALIASES.iter().find(|(alias, _)| *alias == next) {
            out.push_str(variables.get(*name).map_or("", String::as_str));
            i += 2;
        } else {
            out.push('#');
            i += 1;
        }
    }
    out
}

/// Whether a format's result counts as true: anything but nothing and `0`.
pub fn is_true(value: &str) -> bool {
    !value.is_empty() && value != "0"
}

/// The index of the `}` that closes a `#{` whose content starts at `from`.
fn closing_brace(chars: &[char], from: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = from;
    while i < chars.len() {
        match chars[i] {
            '#' if chars.get(i + 1) == Some(&'{') => {
                depth += 1;
                i += 1;
            }
            '}' if depth == 0 => return Some(i),
            '}' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    None
}

/// The content of one `#{...}`.
fn expression(inner: &str, variables: &Variables) -> String {
    if let Some(rest) = inner.strip_prefix('?') {
        let parts = arguments(rest);
        let condition = parts.first().map_or("", String::as_str);
        let chosen = if is_true(&value_of(condition, variables)) {
            parts.get(1)
        } else {
            parts.get(2)
        };
        return chosen.map_or_else(String::new, |text| expand(text, variables));
    }
    match modifiers(inner) {
        Some((list, rest)) => list.iter().rev().fold(None, |value: Option<String>, m| {
            Some(apply(m, value.as_deref(), rest, variables))
        }),
        None => None,
    }
    .unwrap_or_else(|| value_of(inner, variables))
}

/// What a name or a nested format stands for.
fn value_of(text: &str, variables: &Variables) -> String {
    if text.contains("#{") || text.contains('#') {
        expand(text, variables)
    } else {
        variables.get(text).cloned().unwrap_or_default()
    }
}

/// Splits `a,b,c` at the commas that are not inside a nested `#{}` and not
/// written `#,`.
fn arguments(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut parts = vec![String::new()];
    let mut depth = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '#' if chars.get(i + 1) == Some(&'{') => {
                depth += 1;
                parts.last_mut().unwrap().push_str("#{");
                i += 2;
                continue;
            }
            '#' if chars.get(i + 1) == Some(&',') => {
                // Kept escaped: the part is expanded later, which unescapes it.
                parts.last_mut().unwrap().push_str("#,");
                i += 2;
                continue;
            }
            '}' if depth > 0 => depth -= 1,
            ',' if depth == 0 => {
                parts.push(String::new());
                i += 1;
                continue;
            }
            _ => {}
        }
        parts.last_mut().unwrap().push(c);
        i += 1;
    }
    parts
}

/// The modifiers before the first `:` of an expression, and what follows it;
/// `None` when the expression has none (a plain variable name).
fn modifiers(inner: &str) -> Option<(Vec<String>, &str)> {
    let mut list = Vec::new();
    let mut rest = inner;
    loop {
        let (modifier, after) = if rest.starts_with("s/") {
            // s/from/to/ may hold any character, a colon included.
            let mut slashes = rest.match_indices('/').map(|(at, _)| at);
            let end = slashes.nth(2)?;
            (&rest[..=end], &rest[end + 1..])
        } else {
            let end = rest.find([':', ';'])?;
            (&rest[..end], &rest[end..])
        };
        if !is_modifier(modifier) {
            return None;
        }
        list.push(modifier.to_string());
        match after.chars().next() {
            Some(':') => return Some((list, &after[1..])),
            Some(';') => rest = &after[1..],
            _ => return None,
        }
    }
}

fn is_modifier(text: &str) -> bool {
    let number = |digits: &str| {
        let digits = digits.strip_prefix('-').unwrap_or(digits);
        !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
    };
    matches!(
        text,
        "==" | "!="
            | "<"
            | ">"
            | "<="
            | ">="
            | "||"
            | "&&"
            | "!"
            | "b"
            | "d"
            | "l"
            | "n"
            | "E"
            | "m"
    ) || text.strip_prefix('=').is_some_and(number)
        || text.strip_prefix('p').is_some_and(number)
        || text.starts_with("s/")
}

/// One modifier. `value` is the result of the modifiers to its right, if any;
/// otherwise the modifier reads `rest` itself.
fn apply(modifier: &str, value: Option<&str>, rest: &str, variables: &Variables) -> String {
    let flag = |b: bool| if b { "1" } else { "0" }.to_string();
    let pair = || {
        let parts = arguments(rest);
        let part = |n: usize| {
            parts
                .get(n)
                .map_or_else(String::new, |p| expand(p, variables))
        };
        (part(0), part(1))
    };
    let text = || value.map_or_else(|| value_of(rest, variables), str::to_string);
    match modifier {
        "==" => flag(pair().0 == pair().1),
        "!=" => flag(pair().0 != pair().1),
        "<" => flag(pair().0 < pair().1),
        ">" => flag(pair().0 > pair().1),
        "<=" => flag(pair().0 <= pair().1),
        ">=" => flag(pair().0 >= pair().1),
        "||" => flag(is_true(&pair().0) || is_true(&pair().1)),
        "&&" => flag(is_true(&pair().0) && is_true(&pair().1)),
        "!" => flag(!is_true(&text())),
        "m" => flag(matches(&pair().0, &pair().1)),
        "l" => rest.to_string(),
        "E" => expand(&text(), variables),
        "n" => text().chars().count().to_string(),
        "b" => {
            let text = text();
            text.rsplit(['/', '\\']).next().unwrap_or("").to_string()
        }
        "d" => {
            let text = text();
            match text.rfind(['/', '\\']) {
                Some(at) => text[..at].to_string(),
                None => ".".to_string(),
            }
        }
        _ if modifier.starts_with("s/") => {
            let mut parts = modifier[2..].split('/');
            let (from, to) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            if from.is_empty() {
                text()
            } else {
                text().replace(from, to)
            }
        }
        _ if modifier.starts_with('=') => {
            let limit: i64 = modifier[1..].parse().unwrap_or(0);
            let chars: Vec<char> = text().chars().collect();
            let keep = (limit.unsigned_abs() as usize).min(chars.len());
            if limit < 0 {
                chars[chars.len() - keep..].iter().collect()
            } else {
                chars[..keep].iter().collect()
            }
        }
        _ => {
            // pN pads on the right to N columns, p-N on the left.
            let width: i64 = modifier[1..].parse().unwrap_or(0);
            let text = text();
            let padding =
                " ".repeat((width.unsigned_abs() as usize).saturating_sub(text.chars().count()));
            if width < 0 {
                padding + &text
            } else {
                text + &padding
            }
        }
    }
}

/// Shell pattern matching, as tmux's `m` modifier and its targets use:
/// `*` is any run of characters, `?` any one, `[abc]` and `[a-z]` one of a set.
pub fn matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    matches_from(&pattern, &text)
}

fn matches_from(pattern: &[char], text: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('*', rest)) => (0..=text.len()).any(|skip| matches_from(rest, &text[skip..])),
        Some(('?', rest)) => !text.is_empty() && matches_from(rest, &text[1..]),
        Some(('[', rest)) => match (rest.iter().position(|c| *c == ']'), text.split_first()) {
            (Some(end), Some((c, tail))) => {
                in_set(&rest[..end], *c) && matches_from(&rest[end + 1..], tail)
            }
            // An unclosed bracket is an ordinary character.
            (None, Some((c, tail))) => *c == '[' && matches_from(rest, tail),
            (_, None) => false,
        },
        Some((p, rest)) => text.first() == Some(p) && matches_from(rest, &text[1..]),
    }
}

fn in_set(set: &[char], c: char) -> bool {
    let (negated, set) = match set.split_first() {
        Some(('!' | '^', rest)) => (true, rest),
        _ => (false, set),
    };
    let mut found = false;
    let mut i = 0;
    while i < set.len() {
        if i + 2 < set.len() && set[i + 1] == '-' {
            found |= set[i] <= c && c <= set[i + 2];
            i += 3;
        } else {
            found |= set[i] == c;
            i += 1;
        }
    }
    found != negated
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "build";
    const PANE_ID: &str = "%3";
    const PATH: &str = "C:/src/wmux";

    fn variables() -> Variables {
        [
            ("session_name", SESSION),
            ("pane_id", PANE_ID),
            ("pane_active", "1"),
            ("pane_dead", "0"),
            ("pane_current_path", PATH),
            ("empty", ""),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
    }

    fn expanded(format: &str) -> String {
        expand(format, &variables())
    }

    #[test]
    fn a_variable_and_its_alias_expand_to_its_value() {
        assert_eq!(expanded("#{session_name}"), SESSION);
        assert_eq!(expanded("[#S] #D"), format!("[{SESSION}] {PANE_ID}"));
    }

    #[test]
    fn an_unknown_variable_is_nothing_and_other_text_is_kept() {
        assert_eq!(expanded("a#{nothing_here}b"), "ab");
        assert_eq!(expanded("100% #x ## #"), "100% #x # #");
        assert_eq!(expanded("#{unclosed"), "#{unclosed");
    }

    #[test]
    fn a_conditional_picks_by_its_variable() {
        assert_eq!(expanded("#{?pane_active,active,idle}"), "active");
        assert_eq!(expanded("#{?pane_dead,dead,alive}"), "alive");
        assert_eq!(expanded("#{?empty,yes,no}"), "no");
        assert_eq!(expanded("#{?pane_dead,dead}"), "");
    }

    #[test]
    fn a_conditional_nests_and_keeps_escaped_commas() {
        assert_eq!(
            expanded("#{?pane_active,#{?pane_dead,x,#{session_name}#, live},no}"),
            format!("{SESSION}, live")
        );
    }

    #[test]
    fn comparisons_and_logic_give_one_or_zero() {
        assert_eq!(expanded("#{==:#{session_name},build}"), "1");
        assert_eq!(expanded("#{!=:#{session_name},build}"), "0");
        assert_eq!(expanded("#{||:#{pane_dead},#{pane_active}}"), "1");
        assert_eq!(expanded("#{&&:#{pane_dead},#{pane_active}}"), "0");
        assert_eq!(expanded("#{!:pane_dead}"), "1");
        assert_eq!(expanded("#{?#{==:#{pane_id},%3},mine,other}"), "mine");
    }

    #[test]
    fn string_modifiers_cut_measure_and_pad() {
        assert_eq!(expanded("#{=3:session_name}"), "bui");
        assert_eq!(expanded("#{=-2:session_name}"), "ld");
        assert_eq!(expanded("#{n:session_name}"), "5");
        assert_eq!(expanded("#{p8:session_name}|"), "build   |");
        assert_eq!(expanded("#{p-8:session_name}|"), "   build|");
        assert_eq!(expanded("#{b:pane_current_path}"), "wmux");
        assert_eq!(expanded("#{d:pane_current_path}"), "C:/src");
        assert_eq!(expanded("#{l:#{session_name}}"), "#{session_name}");
        assert_eq!(expanded("#{s/src/code/:pane_current_path}"), "C:/code/wmux");
        assert_eq!(expanded("#{=1;b:pane_current_path}"), "w");
    }

    #[test]
    fn a_pattern_matches_the_whole_text() {
        assert_eq!(expanded("#{m:bu*,#{session_name}}"), "1");
        assert_eq!(expanded("#{m:bu,#{session_name}}"), "0");
        assert!(matches("b?il[a-e]", SESSION));
        assert!(!matches("b[!u]ild", SESSION));
        assert!(matches("*", ""));
    }
}
