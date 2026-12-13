//! tmux's targets: the `-t` argument that names a session, a window in it
//! and a pane in that (`build:0.1`, `=build`, `%3`, `:{last}`).
//!
//! A part that is left out means the current one: the session the command
//! runs inside, that session's current window, that window's active pane.
//! An id (`$1`, `@1`, `%1`) finds what it names wherever the command runs.

use crate::format;
use crate::protocol::{PaneFacts, Tree, WindowFacts};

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
    /// The id of the pane the command runs inside, if any.
    fn current_pane(&self) -> Option<u32>;
    /// A session's windows and panes.
    fn tree(&self, session: &str) -> Option<Tree>;
}

/// What a target names: a session, a window of it and a pane of that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub session: String,
    pub tree: Tree,
    /// Positions in `tree.windows` and in that window's `panes`.
    window: usize,
    pane: usize,
}

impl Place {
    pub fn window(&self) -> &WindowFacts {
        &self.tree.windows[self.window]
    }

    pub fn pane(&self) -> &PaneFacts {
        &self.window().panes[self.pane]
    }

    /// The pane at `pane` of the window at `window` of `tree`.
    pub fn at(session: String, tree: Tree, window: usize, pane: usize) -> Place {
        Place {
            session,
            tree,
            window,
            pane,
        }
    }

    /// The position of the pane in its window, which is its index.
    pub fn pane_index(&self) -> usize {
        self.pane
    }

    /// The same window, at another of its panes.
    pub fn at_pane(&self, position: usize) -> Place {
        Place {
            pane: position,
            ..self.clone()
        }
    }

    /// The same session, at another of its windows and that window's active
    /// pane.
    pub fn at_window(&self, position: usize) -> Place {
        Place {
            window: position,
            pane: active_pane(&self.tree.windows[position]),
            ..self.clone()
        }
    }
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

/// What `text` names. Errors read as tmux's do.
pub fn resolve(text: &str, kind: Kind, sessions: &dyn Sessions) -> Result<Place, String> {
    let target = Target::parse(text, kind);
    // tmux tries a lone word as a session when it is no window or pane.
    let lone_word = !text.is_empty() && target.session.is_none() && !text.contains([':', '.']);
    let as_session = |error: String| {
        if !lone_word {
            return Err(error);
        }
        let session = find_session(text, sessions).map_err(|_| error)?;
        place_in(session, &Target::default(), sessions)
    };
    match session_of(&target, sessions) {
        Ok(session) => place_in(session, &target, sessions).or_else(as_session),
        Err(error) => as_session(error),
    }
}

/// Where `new-window -t` puts a window: the session, and the index when the
/// target gives one. The index names a place, not a window that exists.
pub fn resolve_new_window(
    text: &str,
    sessions: &dyn Sessions,
) -> Result<(String, Option<u32>), String> {
    let target = Target::parse(text, Kind::Window);
    let Some(spec) = &target.window else {
        return session_of(&target, sessions).map(|session| (session, None));
    };
    match spec.parse() {
        Ok(index) => session_of(&target, sessions).map(|session| (session, Some(index))),
        // A lone word that is no index is a session's name.
        Err(_) if !text.contains(':') => {
            find_session(text, sessions).map(|session| (session, None))
        }
        Err(_) => Err(format!("can't find window: {spec}")),
    }
}

/// The session a target is in: the one it names, else the one that holds the
/// window or pane it names by id, else the current one.
fn session_of(target: &Target, sessions: &dyn Sessions) -> Result<String, String> {
    if let Some(spec) = &target.session {
        return find_session(spec, sessions);
    }
    match id_holder(target, sessions) {
        Some(session) => Ok(session),
        None => current_session(sessions),
    }
}

/// The window and pane of `session` that `target` names.
fn place_in(session: String, target: &Target, sessions: &dyn Sessions) -> Result<Place, String> {
    let tree = sessions
        .tree(&session)
        .filter(|tree| !tree.windows.is_empty())
        .ok_or_else(|| format!("can't find session: {session}"))?;
    // The pane the command runs inside, when it is one of this session's.
    let here = sessions
        .current_pane()
        .filter(|_| sessions.current().as_deref() == Some(session.as_str()))
        .and_then(|id| locate_pane(&tree, id));
    let pane_id = target
        .pane
        .as_deref()
        .and_then(|spec| id_number(spec, PANE_SIGIL));

    let window = match (&target.window, pane_id) {
        (Some(spec), _) => {
            let from = here.map_or_else(|| current_window(&tree), |(window, _)| window);
            find_window(spec, &tree, from).ok_or_else(|| format!("can't find window: {spec}"))?
        }
        // A pane's id says which window it is in.
        (None, Some(id)) => locate_pane(&tree, id)
            .map(|(window, _)| window)
            .ok_or_else(|| format!("can't find pane: %{id}"))?,
        (None, None) => here.map_or_else(|| current_window(&tree), |(window, _)| window),
    };
    let facts = &tree.windows[window];
    let pane = match &target.pane {
        Some(spec) => find_pane(spec, facts).ok_or_else(|| format!("can't find pane: {spec}"))?,
        None => match here {
            Some((here_window, here_pane)) if here_window == window => here_pane,
            _ => active_pane(facts),
        },
    };
    Ok(Place {
        session,
        tree,
        window,
        pane,
    })
}

/// The number in an id, when `spec` is one of the kind `sigil` starts.
fn id_number(spec: &str, sigil: char) -> Option<u32> {
    spec.strip_prefix(sigil)?.parse().ok()
}

/// The positions of the window and pane with this pane id.
fn locate_pane(tree: &Tree, id: u32) -> Option<(usize, usize)> {
    tree.windows.iter().enumerate().find_map(|(at, window)| {
        let pane = window.panes.iter().position(|pane| pane.id == id)?;
        Some((at, pane))
    })
}

fn current_window(tree: &Tree) -> usize {
    tree.windows
        .iter()
        .position(|window| window.current)
        .unwrap_or(0)
}

fn active_pane(window: &WindowFacts) -> usize {
    window
        .panes
        .iter()
        .position(|pane| pane.active)
        .unwrap_or(0)
}

/// The session whose tree fits. Sessions that live in processes of their own
/// all count from zero, so when several fit, the one the command runs inside
/// is meant.
fn session_with(sessions: &dyn Sessions, fits: &dyn Fn(&Tree) -> bool) -> Option<String> {
    let mut holders: Vec<String> = sessions
        .names()
        .into_iter()
        .filter(|name| sessions.tree(name).is_some_and(|tree| fits(&tree)))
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
        return session_with(sessions, &|tree| locate_pane(tree, pane).is_some());
    }
    let window = id_number(target.window.as_deref()?, WINDOW_SIGIL)?;
    session_with(sessions, &|tree| {
        tree.windows.iter().any(|listed| listed.id == window)
    })
}

/// A session by what tmux accepts for one: its id, `=name` for exactly that
/// name, else the name, the start of a name, or a pattern, when only one
/// fits.
fn find_session(spec: &str, sessions: &dyn Sessions) -> Result<String, String> {
    let missing = || format!("can't find session: {spec}");
    let names = sessions.names();
    if let Some(id) = id_number(spec, SESSION_SIGIL) {
        return session_with(sessions, &|tree| tree.session == id).ok_or_else(missing);
    }
    if let Some(exact) = spec.strip_prefix('=') {
        return names.into_iter().find(|n| n == exact).ok_or_else(missing);
    }
    if names.iter().any(|n| n == spec) {
        return Ok(spec.to_string());
    }
    only(names.iter(), &|name| name.starts_with(spec))
        .or_else(|| only(names.iter(), &|name| format::matches(spec, name)))
        .cloned()
        .ok_or_else(missing)
}

/// The one item that fits, when exactly one does.
fn only<'a, T>(items: impl Iterator<Item = &'a T>, fits: &dyn Fn(&T) -> bool) -> Option<&'a T> {
    let mut found = items.filter(|item| fits(item));
    match (found.next(), found.next()) {
        (Some(item), None) => Some(item),
        _ => None,
    }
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

/// The position of the window a window part names, tried in tmux's order:
/// its id, a word for a place (`^`, `$`, `!`), a step from the window at
/// `from` (`+`, `-2`), its index, then its name, the start of its name, or a
/// pattern for it.
fn find_window(spec: &str, tree: &Tree, from: usize) -> Option<usize> {
    let windows = &tree.windows;
    if let Some(id) = id_number(spec, WINDOW_SIGIL) {
        return windows.iter().position(|window| window.id == id);
    }
    match spec {
        "^" | "{start}" => return Some(0),
        "$" | "{end}" => return Some(windows.len() - 1),
        "!" | "{last}" => return windows.iter().position(|window| window.last),
        "{next}" => return Some(stepped(from, 1, windows.len())),
        "{previous}" => return Some(stepped(from, -1, windows.len())),
        _ => {}
    }
    if let Some(step) = window_step(spec) {
        return Some(stepped(from, step, windows.len()));
    }
    if let Ok(index) = spec.parse::<u32>() {
        if let Some(at) = windows.iter().position(|window| window.index == index) {
            return Some(at);
        }
    }
    let named = |fits: &dyn Fn(&WindowFacts) -> bool| {
        let found = only(windows.iter(), fits)?;
        windows.iter().position(|window| window.id == found.id)
    };
    match spec.strip_prefix('=') {
        Some(exact) => named(&|window| window.name == exact),
        None => named(&|window| window.name == spec)
            .or_else(|| named(&|window| window.name.starts_with(spec)))
            .or_else(|| named(&|window| format::matches(spec, &window.name))),
    }
}

/// How many windows `+`, `-`, `+2` or `-3` steps, forward or back.
fn window_step(spec: &str) -> Option<i64> {
    let (sign, count) = match (spec.strip_prefix('+'), spec.strip_prefix('-')) {
        (Some(count), _) => (1, count),
        (_, Some(count)) => (-1, count),
        _ => return None,
    };
    if count.is_empty() {
        return Some(sign);
    }
    count.parse::<i64>().ok().map(|count| sign * count)
}

/// The position `step` windows from `from`, going round at either end.
fn stepped(from: usize, step: i64, count: usize) -> usize {
    (from as i64 + step).rem_euclid(count as i64) as usize
}

/// The position of the pane a pane part names, tried in tmux's order: its
/// id, a word for a place (`!`, `{top-left}`), a step from the active pane
/// (`+`, `-2`), then its index.
fn find_pane(spec: &str, window: &WindowFacts) -> Option<usize> {
    let panes = &window.panes;
    if let Some(id) = id_number(spec, PANE_SIGIL) {
        return panes.iter().position(|pane| pane.id == id);
    }
    let active = active_pane(window);
    let (cols, rows) = window.size();
    let (right, bottom) = (cols.saturating_sub(1), rows.saturating_sub(1));
    let at = |x: u16, y: u16| pane_at(window, x, y);
    match spec {
        "!" | "{last}" => return panes.iter().position(|pane| pane.last),
        "{active}" => return Some(active),
        "{next}" => return Some(stepped(active, 1, panes.len())),
        "{previous}" => return Some(stepped(active, -1, panes.len())),
        "{top}" => return at(cols / 2, 0),
        "{bottom}" => return at(cols / 2, bottom),
        "{left}" => return at(0, rows / 2),
        "{right}" => return at(right, rows / 2),
        "{top-left}" => return at(0, 0),
        "{top-right}" => return at(right, 0),
        "{bottom-left}" => return at(0, bottom),
        "{bottom-right}" => return at(right, bottom),
        _ => {}
    }
    if let Some(step) = window_step(spec) {
        return Some(stepped(active, step, panes.len()));
    }
    let index: usize = spec.parse().ok()?;
    (index < panes.len()).then_some(index)
}

/// The position of the pane that holds a cell of the window. As in tmux,
/// the line after a pane counts as the pane's.
fn pane_at(window: &WindowFacts, x: u16, y: u16) -> Option<usize> {
    window.panes.iter().position(|pane| {
        x >= pane.left && x <= pane.left + pane.cols && y >= pane.top && y <= pane.top + pane.rows
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = "build";
    const BUILD_TOOLS: &str = "build-tools";
    const DOCS: &str = "docs";
    const SHELL: &str = "pwsh";
    const LOGS: &str = "logs";
    const EDITOR: &str = "editor";

    /// Three sessions. `build` and `build-tools` hold one window; `docs`
    /// holds three, at indexes 0, 1 and 4, the middle one current and the
    /// first one last. Session `n` (from 0) has window ids from `10 * n`
    /// and pane ids from `100 * n`.
    struct Running {
        current: Option<&'static str>,
        current_pane: Option<u32>,
    }

    const NAMES: [&str; 3] = [BUILD, BUILD_TOOLS, DOCS];
    const DOCS_NUMBER: u32 = 2;
    const DOCS_WINDOWS: [(u32, &str); 3] = [(0, SHELL), (1, LOGS), (4, EDITOR)];
    const DOCS_CURRENT: usize = 1;
    const DOCS_LAST: usize = 0;

    fn window(number: u32, at: usize, index: u32, name: &str) -> WindowFacts {
        WindowFacts {
            id: 10 * number + at as u32,
            index,
            name: name.to_string(),
            current: false,
            last: false,
            panes: vec![PaneFacts {
                id: 100 * number + at as u32,
                active: true,
                cols: 80,
                rows: 24,
                ..PaneFacts::default()
            }],
        }
    }

    impl Sessions for Running {
        fn names(&self) -> Vec<String> {
            NAMES.iter().map(|n| n.to_string()).collect()
        }
        fn current(&self) -> Option<String> {
            self.current.map(str::to_string)
        }
        fn current_pane(&self) -> Option<u32> {
            self.current_pane
        }
        fn tree(&self, session: &str) -> Option<Tree> {
            let number = NAMES.iter().position(|n| *n == session)? as u32;
            let mut windows = if number == DOCS_NUMBER {
                DOCS_WINDOWS
                    .iter()
                    .enumerate()
                    .map(|(at, (index, name))| window(number, at, *index, name))
                    .collect()
            } else {
                vec![window(number, 0, 0, SHELL)]
            };
            let current = if number == DOCS_NUMBER {
                windows[DOCS_LAST].last = true;
                DOCS_CURRENT
            } else {
                0
            };
            windows[current].current = true;
            Some(Tree {
                server_pid: 0,
                session: number,
                clients: 0,
                windows,
            })
        }
    }

    fn outside() -> Running {
        Running {
            current: None,
            current_pane: None,
        }
    }

    fn inside(session: &'static str) -> Running {
        Running {
            current: Some(session),
            current_pane: None,
        }
    }

    /// What a target names, as `session:window index.pane id`.
    fn named(target: &str, kind: Kind, running: &Running) -> Result<String, String> {
        resolve(target, kind, running).map(|place| {
            format!(
                "{}:{}.%{}",
                place.session,
                place.window().index,
                place.pane().id
            )
        })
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
        let session = |target: &str| resolve(target, Kind::Session, &running).map(|p| p.session);
        assert_eq!(session(BUILD), Ok(BUILD.into()));
        assert_eq!(session("=build"), Ok(BUILD.into()));
        assert_eq!(session("do"), Ok(DOCS.into()));
        assert_eq!(session("*tools"), Ok(BUILD_TOOLS.into()));
        assert_eq!(
            named("build:0.0", Kind::Pane, &running),
            Ok("build:0.%0".into())
        );
    }

    #[test]
    fn a_start_or_pattern_that_fits_two_sessions_finds_none() {
        let running = outside();
        assert_eq!(
            named("bui", Kind::Session, &running),
            Err("can't find session: bui".into())
        );
        assert_eq!(
            named("=bui", Kind::Session, &running),
            Err("can't find session: =bui".into())
        );
    }

    #[test]
    fn a_session_alone_means_its_current_window_and_active_pane() {
        assert_eq!(
            named(DOCS, Kind::Session, &outside()),
            Ok("docs:1.%201".into())
        );
        assert_eq!(
            named("", Kind::Pane, &inside(DOCS)),
            Ok("docs:1.%201".into())
        );
    }

    #[test]
    fn a_window_is_found_by_index_id_place_step_and_name() {
        let running = inside(DOCS);
        for (target, index) in [
            ("docs:4", 4),
            ("docs:@22", 4),
            (":^", 0),
            (":{start}", 0),
            (":$", 4),
            (":{end}", 4),
            (":!", 0),
            (":{last}", 0),
            (":+", 4),
            (":{next}", 4),
            (":-", 0),
            (":+2", 0),
            (":-2", 4),
            ("docs:logs", 1),
            ("docs:=editor", 4),
            ("docs:ed", 4),
            ("docs:*gs", 1),
            ("@20", 0),
        ] {
            assert_eq!(
                resolve(target, Kind::Window, &running).map(|place| place.window().index),
                Ok(index),
                "{target}"
            );
        }
    }

    #[test]
    fn a_command_inside_a_pane_means_that_panes_window() {
        let in_editor = Running {
            current: Some(DOCS),
            current_pane: Some(202),
        };
        assert_eq!(named("", Kind::Pane, &in_editor), Ok("docs:4.%202".into()));
        // A step is taken from there, not from the window the session shows.
        assert_eq!(
            named(":-", Kind::Window, &in_editor),
            Ok("docs:1.%201".into())
        );
        // The pane is of no account in another session.
        assert_eq!(
            named("build:", Kind::Pane, &in_editor),
            Ok("build:0.%0".into())
        );
    }

    #[test]
    fn a_pane_is_found_by_index_id_and_position() {
        let running = inside(DOCS);
        for target in ["docs:1.0", ":1.%201", "%201", "$2:1", ".{top}", "1.0", "0"] {
            assert_eq!(
                named(target, Kind::Pane, &running),
                Ok("docs:1.%201".into()),
                "{target}"
            );
        }
    }

    /// A window of 80 by 24 split in two side by side, the right half split
    /// again one above the other: panes 0, 1 and 2, the last one active and
    /// the first one active before it.
    #[test]
    fn a_pane_among_several_is_found_by_where_it_is() {
        let pane = |left: u16, top: u16, cols: u16, rows: u16| PaneFacts {
            left,
            top,
            cols,
            rows,
            ..PaneFacts::default()
        };
        let mut split = window(0, 0, 0, SHELL);
        split.panes = vec![
            PaneFacts {
                last: true,
                ..pane(0, 0, 40, 24)
            },
            pane(41, 0, 39, 12),
            PaneFacts {
                active: true,
                ..pane(41, 13, 39, 11)
            },
        ];
        for (spec, position) in [
            ("{top-left}", 0),
            ("{left}", 0),
            ("{top-right}", 1),
            ("{bottom-right}", 2),
            ("{right}", 1),
            ("!", 0),
            ("{active}", 2),
            ("+", 0),
            ("-", 1),
            ("{previous}", 1),
            ("2", 2),
        ] {
            assert_eq!(find_pane(spec, &split), Some(position), "{spec}");
        }
        assert_eq!(find_pane("3", &split), None);
        assert_eq!(find_pane("{marked}", &split), None);
    }

    #[test]
    fn a_window_or_pane_the_session_lacks_is_refused() {
        let running = inside(DOCS);
        for (target, error) in [
            ("docs:2", "can't find window: 2"),
            ("docs:0.1", "can't find pane: 1"),
            ("%7", "can't find pane: %7"),
            ("docs:@0", "can't find window: @0"),
            ("docs:1.%200", "can't find pane: %200"),
            ("build:!", "can't find window: !"),
        ] {
            assert_eq!(
                named(target, Kind::Pane, &running),
                Err(error.into()),
                "{target}"
            );
        }
    }

    #[test]
    fn an_id_finds_its_session_from_anywhere() {
        for running in [outside(), inside(DOCS)] {
            assert_eq!(
                named("%100", Kind::Pane, &running),
                Ok("build-tools:0.%100".into())
            );
            assert_eq!(named("@0", Kind::Window, &running), Ok("build:0.%0".into()));
            assert_eq!(
                named("$2", Kind::Session, &running),
                Ok("docs:1.%201".into())
            );
            assert_eq!(
                named("%202", Kind::Pane, &running),
                Ok("docs:4.%202".into())
            );
        }
        assert_eq!(
            named("$9", Kind::Session, &outside()),
            Err("can't find session: $9".into())
        );
    }

    #[test]
    fn a_lone_word_that_is_no_pane_is_tried_as_a_session() {
        assert_eq!(
            named(BUILD, Kind::Pane, &inside(DOCS)),
            Ok("build:0.%0".into())
        );
        assert_eq!(
            named(BUILD, Kind::Pane, &outside()),
            Ok("build:0.%0".into())
        );
    }

    #[test]
    fn no_session_part_means_the_current_session_or_the_only_one() {
        assert_eq!(
            named(":0", Kind::Window, &inside(DOCS)),
            Ok("docs:0.%200".into())
        );
        assert!(named(":0", Kind::Window, &outside())
            .unwrap_err()
            .contains("name one with -t"));
        assert!(named("", Kind::Pane, &outside())
            .unwrap_err()
            .contains("name one with -t"));
    }

    #[test]
    fn a_new_window_goes_to_a_session_and_maybe_an_index() {
        let running = inside(DOCS);
        assert_eq!(
            resolve_new_window("", &running),
            Ok((DOCS.to_string(), None))
        );
        assert_eq!(
            resolve_new_window("build:", &running),
            Ok((BUILD.to_string(), None))
        );
        assert_eq!(
            resolve_new_window("build:7", &running),
            Ok((BUILD.to_string(), Some(7)))
        );
        assert_eq!(
            resolve_new_window("7", &running),
            Ok((DOCS.to_string(), Some(7)))
        );
        assert_eq!(
            resolve_new_window("build-t", &outside()),
            Ok((BUILD_TOOLS.to_string(), None))
        );
        assert_eq!(
            resolve_new_window("docs:logs", &running),
            Err("can't find window: logs".into())
        );
    }
}
