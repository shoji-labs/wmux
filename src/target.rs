//! tmux's targets: the `-t` argument that names a session, a window in it
//! and a pane in that (`build:0.1`, `=build`, `%3`, `:{last}`).
//!
//! A session holds one window with one pane today, so the window and pane
//! parts are checked rather than followed: a target that names a window or a
//! pane the session does not have is refused the way tmux refuses it. An id
//! (`$1`, `@1`, `%1`) finds its session wherever the command runs.

use crate::format;
use crate::protocol::Ids;

/// The index of a session's only window, and of that window's only pane.
pub const ONLY_INDEX: &str = "0";

/// What starts the id of a session, of a window and of a pane.
const SESSION_SIGIL: char = '$';
const WINDOW_SIGIL: char = '@';
const PANE_SIGIL: char = '%';

/// What a command's target has to name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Session,
    Window,
    Pane,
}

/// The parts of a target as written. An absent part means "the current one".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Target {
    pub session: Option<String>,
    pub window: Option<String>,
    pub pane: Option<String>,
}

/// What a resolver needs to know about the running sessions.
pub trait Sessions {
    /// Every session's name.
    fn names(&self) -> Vec<String>;
    /// The session the command runs inside, if any.
    fn current(&self) -> Option<String>;
    /// The name of a session's window.
    fn window_name(&self, session: &str) -> Option<String>;
    /// The ids of a session, its window and its pane.
    fn ids(&self, session: &str) -> Option<Ids>;
}

impl Target {
    /// Splits a target into its parts. A word with no `:` or `.` is the part
    /// `kind` asks for, as in tmux; an id names its own kind whatever is asked.
    pub fn parse(text: &str, kind: Kind) -> Target {
        let part = |s: &str| (!s.is_empty()).then(|| s.to_string());
        if let Some((session, rest)) = text.split_once(':') {
            let (window, pane) = match rest.split_once('.') {
                Some((window, pane)) => (part(window), part(pane)),
                None => (part(rest), None),
            };
            return Target {
                session: part(session),
                window,
                pane,
            };
        }
        match text.chars().next() {
            Some('$') => {
                return Target {
                    session: part(text),
                    ..Target::default()
                }
            }
            Some('@') => {
                return Target {
                    window: part(text),
                    ..Target::default()
                }
            }
            Some('%') => {
                return Target {
                    pane: part(text),
                    ..Target::default()
                }
            }
            _ => {}
        }
        if let (Kind::Pane, Some((window, pane))) = (kind, text.split_once('.')) {
            return Target {
                session: None,
                window: part(window),
                pane: part(pane),
            };
        }
        match kind {
            Kind::Session => Target {
                session: part(text),
                ..Target::default()
            },
            Kind::Window => Target {
                window: part(text),
                ..Target::default()
            },
            Kind::Pane => Target {
                pane: part(text),
                ..Target::default()
            },
        }
    }
}

/// The name of the session `text` names. Errors read as tmux's do.
pub fn resolve(text: &str, kind: Kind, sessions: &dyn Sessions) -> Result<String, String> {
    let target = Target::parse(text, kind);
    let explicit = target.session.is_some();
    let session = match &target.session {
        Some(spec) => find_session(spec, sessions)?,
        None => match id_holder(&target, sessions).map_or_else(|| current_session(sessions), Ok) {
            Ok(session) => session,
            // tmux tries a lone word as a session when it is no window or pane.
            Err(_) if !text.contains([':', '.']) => return find_session(text, sessions),
            Err(e) => return Err(e),
        },
    };
    let window_fits = target
        .window
        .as_deref()
        .map_or(true, |spec| is_only_window(spec, &session, sessions));
    let pane_fits = target
        .pane
        .as_deref()
        .map_or(true, |spec| is_only_pane(spec, &session, sessions));
    if window_fits && pane_fits {
        return Ok(session);
    }
    // A lone word that is no window or pane of the current session may still
    // be a session's name.
    if !explicit && !text.contains([':', '.']) {
        if let Ok(session) = find_session(text, sessions) {
            return Ok(session);
        }
    }
    Err(if window_fits {
        format!("can't find pane: {}", target.pane.unwrap_or_default())
    } else {
        format!("can't find window: {}", target.window.unwrap_or_default())
    })
}

/// The number in an id, when `spec` is one of the kind `sigil` starts.
fn id_number(spec: &str, sigil: char) -> Option<u32> {
    spec.strip_prefix(sigil)?.parse().ok()
}

/// The session whose ids fit. Sessions that live in processes of their own
/// all count from zero, so when several fit, the one the command runs inside
/// is meant.
fn session_with(sessions: &dyn Sessions, fits: &dyn Fn(&Ids) -> bool) -> Option<String> {
    let mut holders: Vec<String> = sessions
        .names()
        .into_iter()
        .filter(|name| sessions.ids(name).is_some_and(|ids| fits(&ids)))
        .collect();
    match sessions.current() {
        Some(current) if holders.contains(&current) => Some(current),
        _ if holders.is_empty() => None,
        _ => Some(holders.remove(0)),
    }
}

/// The session that holds the pane or window a target names by id, when it
/// names no session.
fn id_holder(target: &Target, sessions: &dyn Sessions) -> Option<String> {
    if let Some(pane) = target
        .pane
        .as_deref()
        .and_then(|s| id_number(s, PANE_SIGIL))
    {
        return session_with(sessions, &|ids| ids.pane == pane);
    }
    let window = id_number(target.window.as_deref()?, WINDOW_SIGIL)?;
    session_with(sessions, &|ids| ids.window == window)
}

/// A session by what tmux accepts for one: its id, `=name` for exactly that
/// name, else the name, the start of a name, or a pattern, when only one
/// fits.
fn find_session(spec: &str, sessions: &dyn Sessions) -> Result<String, String> {
    let missing = || format!("can't find session: {spec}");
    let names = sessions.names();
    if let Some(id) = id_number(spec, SESSION_SIGIL) {
        return session_with(sessions, &|ids| ids.session == id).ok_or_else(missing);
    }
    if let Some(exact) = spec.strip_prefix('=') {
        return names.into_iter().find(|n| n == exact).ok_or_else(missing);
    }
    if names.iter().any(|n| n == spec) {
        return Ok(spec.to_string());
    }
    let only = |fits: &dyn Fn(&str) -> bool| {
        let mut found = names.iter().filter(|n| fits(n));
        match (found.next(), found.next()) {
            (Some(name), None) => Some(name.clone()),
            _ => None,
        }
    };
    only(&|name| name.starts_with(spec))
        .or_else(|| only(&|name| format::matches(spec, name)))
        .ok_or_else(missing)
}

/// The session a target with no session part means: the one the command runs
/// inside, else the only one running.
fn current_session(sessions: &dyn Sessions) -> Result<String, String> {
    if let Some(current) = sessions.current() {
        return Ok(current);
    }
    let mut names = sessions.names();
    match names.len() {
        0 => Err("no sessions are running; start one with `wmux new`".to_string()),
        1 => Ok(names.remove(0)),
        n => Err(format!(
            "{n} sessions are running; name one with -t: {}",
            names.join(", ")
        )),
    }
}

/// Whether a window part names the session's one window: its index or id, a
/// relative word (with one window, first, last, next and previous are all
/// it), or its name, the start of its name, or a pattern for it.
fn is_only_window(spec: &str, session: &str, sessions: &dyn Sessions) -> bool {
    const RELATIVE: [&str; 10] = [
        "^",
        "$",
        "!",
        "+",
        "-",
        "{start}",
        "{end}",
        "{last}",
        "{next}",
        "{previous}",
    ];
    if let Some(id) = id_number(spec, WINDOW_SIGIL) {
        return sessions.ids(session).is_some_and(|ids| ids.window == id);
    }
    if spec == ONLY_INDEX || RELATIVE.contains(&spec) {
        return true;
    }
    let Some(name) = sessions.window_name(session) else {
        return false;
    };
    match spec.strip_prefix('=') {
        Some(exact) => name == exact,
        None => name.starts_with(spec) || format::matches(spec, &name),
    }
}

/// Whether a pane part names the window's one pane: its index or id, or a
/// word for a position, all of which are that pane when there is only one.
fn is_only_pane(spec: &str, session: &str, sessions: &dyn Sessions) -> bool {
    const POSITIONS: [&str; 16] = [
        "!",
        "+",
        "-",
        "{last}",
        "{next}",
        "{previous}",
        "{top}",
        "{bottom}",
        "{left}",
        "{right}",
        "{top-left}",
        "{top-right}",
        "{bottom-left}",
        "{bottom-right}",
        "{active}",
        "{marked}",
    ];
    if let Some(id) = id_number(spec, PANE_SIGIL) {
        return sessions.ids(session).is_some_and(|ids| ids.pane == id);
    }
    spec == ONLY_INDEX || POSITIONS.contains(&spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = "build";
    const BUILD_TOOLS: &str = "build-tools";
    const DOCS: &str = "docs";
    const WINDOW: &str = "pwsh";

    struct Running {
        names: Vec<&'static str>,
        current: Option<&'static str>,
    }

    impl Sessions for Running {
        fn names(&self) -> Vec<String> {
            self.names.iter().map(|n| n.to_string()).collect()
        }
        fn current(&self) -> Option<String> {
            self.current.map(str::to_string)
        }
        fn window_name(&self, _session: &str) -> Option<String> {
            Some(WINDOW.to_string())
        }
        fn ids(&self, session: &str) -> Option<Ids> {
            let id = self.names.iter().position(|n| *n == session)? as u32;
            Some(Ids {
                server_pid: 0,
                session: id,
                window: id,
                pane: id,
            })
        }
    }

    fn outside() -> Running {
        Running {
            names: vec![BUILD, BUILD_TOOLS, DOCS],
            current: None,
        }
    }

    fn inside(session: &'static str) -> Running {
        Running {
            current: Some(session),
            ..outside()
        }
    }

    #[test]
    fn a_target_splits_into_session_window_and_pane() {
        assert_eq!(
            Target::parse("build:0.1", Kind::Pane),
            Target {
                session: Some("build".into()),
                window: Some("0".into()),
                pane: Some("1".into())
            }
        );
        assert_eq!(
            Target::parse(":{last}", Kind::Pane),
            Target {
                window: Some("{last}".into()),
                ..Target::default()
            }
        );
        assert_eq!(
            Target::parse("%3", Kind::Session),
            Target {
                pane: Some("%3".into()),
                ..Target::default()
            }
        );
        assert_eq!(
            Target::parse("1.2", Kind::Pane),
            Target {
                window: Some("1".into()),
                pane: Some("2".into()),
                ..Target::default()
            }
        );
    }

    #[test]
    fn a_session_is_found_by_name_exact_name_start_and_pattern() {
        let running = outside();
        assert_eq!(resolve(BUILD, Kind::Session, &running), Ok(BUILD.into()));
        assert_eq!(resolve("=build", Kind::Session, &running), Ok(BUILD.into()));
        assert_eq!(resolve("do", Kind::Session, &running), Ok(DOCS.into()));
        assert_eq!(
            resolve("*tools", Kind::Session, &running),
            Ok(BUILD_TOOLS.into())
        );
        assert_eq!(resolve("build:0.0", Kind::Pane, &running), Ok(BUILD.into()));
    }

    #[test]
    fn a_start_or_pattern_that_fits_two_sessions_finds_none() {
        let running = outside();
        assert_eq!(
            resolve("bui", Kind::Session, &running),
            Err("can't find session: bui".into())
        );
        assert_eq!(
            resolve("=bui", Kind::Session, &running),
            Err("can't find session: =bui".into())
        );
    }

    #[test]
    fn the_only_window_and_pane_are_named_many_ways() {
        let running = inside(DOCS);
        for target in [
            "docs:0",
            "docs:@2",
            "docs:pwsh",
            "docs:pw",
            "docs:{last}.0",
            ":.%2",
            "%2",
            "$2:",
            "0",
            ".{top}",
        ] {
            assert_eq!(
                resolve(target, Kind::Pane, &running),
                Ok(DOCS.into()),
                "{target}"
            );
        }
    }

    #[test]
    fn a_window_or_pane_the_session_lacks_is_refused() {
        let running = inside(DOCS);
        assert_eq!(
            resolve("docs:1", Kind::Pane, &running),
            Err("can't find window: 1".into())
        );
        assert_eq!(
            resolve("docs:0.1", Kind::Pane, &running),
            Err("can't find pane: 1".into())
        );
        assert_eq!(
            resolve("%7", Kind::Pane, &running),
            Err("can't find pane: %7".into())
        );
        assert_eq!(
            resolve("docs:@0", Kind::Pane, &running),
            Err("can't find window: @0".into())
        );
    }

    #[test]
    fn an_id_finds_its_session_from_anywhere() {
        for running in [outside(), inside(DOCS)] {
            assert_eq!(resolve("%1", Kind::Pane, &running), Ok(BUILD_TOOLS.into()));
            assert_eq!(resolve("@0", Kind::Window, &running), Ok(BUILD.into()));
            assert_eq!(resolve("$2", Kind::Session, &running), Ok(DOCS.into()));
        }
        assert_eq!(
            resolve("$9", Kind::Session, &outside()),
            Err("can't find session: $9".into())
        );
    }

    #[test]
    fn a_lone_word_that_is_no_pane_is_tried_as_a_session() {
        assert_eq!(resolve(BUILD, Kind::Pane, &inside(DOCS)), Ok(BUILD.into()));
        assert_eq!(resolve(BUILD, Kind::Pane, &outside()), Ok(BUILD.into()));
    }

    #[test]
    fn no_session_part_means_the_current_session_or_the_only_one() {
        assert_eq!(resolve(":0", Kind::Window, &inside(DOCS)), Ok(DOCS.into()));
        let alone = Running {
            names: vec![DOCS],
            current: None,
        };
        assert_eq!(resolve(":0", Kind::Window, &alone), Ok(DOCS.into()));
        assert!(resolve(":0", Kind::Window, &outside())
            .unwrap_err()
            .contains("name one with -t"));
    }
}
