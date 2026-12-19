//! Wire protocol for wmux.
//!
//! Every message is a length-prefixed frame:
//!
//! ```text
//! +--------+------------------+-----------------+
//! | tag u8 | payload_len u32  | payload         |
//! +--------+------------------+-----------------+
//!            little-endian       payload_len bytes
//! ```
//!
//! The framing is hand-rolled on purpose: it keeps the dependency surface
//! small and makes the byte layout obvious when debugging with a pipe sniffer.

use crate::keys::Key;
use crate::snapshot::Snapshot;
use std::io::{self, Read, Write};

/// Largest payload we will accept in a single frame. Guards against a
/// corrupt or hostile length prefix causing a huge allocation.
pub const MAX_PAYLOAD: usize = 4 * 1024 * 1024;

/// The protocol this wmux speaks, which a server reports for [`ClientMsg::Version`].
/// It goes up with any change to a message's encoding, so a client can tell
/// a request that failed because the running server is another wmux's.
/// Servers older than the number answer nothing and count as 0.
pub const PROTOCOL: u32 = 1;

mod tag {
    // client -> server
    pub const ATTACH: u8 = 0x01;
    pub const INPUT: u8 = 0x02;
    pub const RESIZE: u8 = 0x03;
    pub const DETACH: u8 = 0x04;
    pub const KILL: u8 = 0x05;
    pub const INFO: u8 = 0x06;
    pub const CAPTURE: u8 = 0x07;
    pub const DETACH_CLIENTS: u8 = 0x08;
    pub const KEYS: u8 = 0x09;
    pub const SNAPSHOT: u8 = 0x0a;
    pub const CLIENTS: u8 = 0x0b;
    pub const NEW_SESSION: u8 = 0x0c;
    pub const KILL_SERVER: u8 = 0x0d;
    pub const ADOPT_SESSION: u8 = 0x0e;
    pub const PANE: u8 = 0x0f;
    pub const TREE: u8 = 0x10;
    pub const NEW_WINDOW: u8 = 0x11;
    pub const SELECT_WINDOW: u8 = 0x12;
    pub const KILL_WINDOW: u8 = 0x13;
    pub const RENAME_WINDOW: u8 = 0x14;
    pub const SPLIT_WINDOW: u8 = 0x15;
    pub const SELECT_PANE: u8 = 0x16;
    pub const STEP_PANE: u8 = 0x17;
    pub const KILL_PANE: u8 = 0x18;
    pub const PANE_COMMAND: u8 = 0x19;
    pub const BUFFER: u8 = 0x1a;
    pub const WAIT_FOR: u8 = 0x1b;
    pub const VERSION: u8 = 0x1c;

    // server -> client
    pub const REPAINT: u8 = 0x81;
    pub const OUTPUT: u8 = 0x82;
    pub const EXITED: u8 = 0x83;
    pub const CAPTURE_REPLY: u8 = 0x85;
    pub const DETACHED: u8 = 0x86;
    pub const SNAPSHOT_REPLY: u8 = 0x87;
    pub const ERROR: u8 = 0x88;
    /// The original info reply. Only read, never written: a 0.5.x server that
    /// is still running sends it.
    pub const INFO_REPLY_V1: u8 = 0x84;
    /// V1 plus the exit status of a session kept after its program failed.
    pub const INFO_REPLY_V2: u8 = 0x89;
    pub const CLIENTS_REPLY: u8 = 0x8a;
    pub const DONE: u8 = 0x8b;
    /// V2 plus the ids of the session, its window and its pane.
    pub const INFO_REPLY_V3: u8 = 0x8c;
    pub const ADOPTED: u8 = 0x8d;
    pub const TREE_REPLY: u8 = 0x8e;
    pub const OPENED: u8 = 0x8f;
    pub const BUFFERS: u8 = 0x90;
    pub const VERSION_REPLY: u8 = 0x91;
}

/// A message sent from an attaching client to the session server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMsg {
    /// Attach to the session at the given terminal size.
    Attach { cols: u16, rows: u16 },
    /// Keyboard input destined for the pty.
    Input(Vec<u8>),
    /// The client's terminal changed size.
    Resize { cols: u16, rows: u16 },
    /// Detach this client, leaving the session running.
    Detach,
    /// Terminate the session and its child process.
    Kill,
    /// Request session metadata without attaching.
    Info,
    /// Request the rendered screen as plain text, without attaching.
    ///
    /// This is what makes a session usable from a program that has no console
    /// of its own: send input, then read back what the shell put on screen.
    Capture,
    /// Detach every attached client, from outside the session.
    ///
    /// The escape hatch for when the prefix key is unavailable: bound by the
    /// terminal emulator, remapped, or missing from the keyboard entirely.
    DetachClients,
    /// Named keypresses, delivered in whatever form the session's backend
    /// understands: VT sequences for a ConPTY, key records for a legacy
    /// console. See [`crate::keys`].
    Keys(Vec<Key>),
    /// Request the screen with attributes, plus up to `scrollback` rows of
    /// history above it.
    Snapshot { scrollback: u32 },
    /// Request the process ids of the attached clients.
    ///
    /// A session's own processes do not descend from the terminal showing it,
    /// so this is how a command run inside the session finds that terminal.
    Clients,
    /// Asks the server to start a session. Sent on the server's own pipe,
    /// not a session's; answered with `Done` or `Error`.
    NewSession(NewSession),
    /// Asks the server to end every session it holds, and with them itself.
    /// Sent on the server's own pipe.
    KillServer,
    /// Asks the server to host a console that Windows handed to the sender.
    /// Sent on the server's own pipe; answered with `Adopted` or `Error`.
    AdoptSession(Adoption),
    /// What follows on this connection is for the pane with this id, not for
    /// the one the session shows.
    Pane(u32),
    /// Request the session's windows and their panes.
    Tree,
    /// Asks a session for another window; answered with `Opened` or `Error`.
    NewWindow(NewWindow),
    /// Makes the window with this id the session's current one.
    SelectWindow(u32),
    /// Ends the window with this id, and its program.
    KillWindow(u32),
    /// Names the window with this id.
    RenameWindow { window: u32, name: String },
    /// Asks a session to divide a pane in two; answered with `Opened` or
    /// `Error`.
    SplitWindow(SplitWindow),
    /// Makes the pane with this id the active one of its window.
    SelectPane(u32),
    /// Makes active the pane a step from this one leads to.
    StepPane { pane: u32, step: PaneStep },
    /// Ends the pane with this id, and its program.
    KillPane(u32),
    /// Runs a tmux command for the pane with this id, as a key binding
    /// runs it for the active pane (`swap-pane -D`, `rotate-window`,
    /// `resize-pane -Z`); answered with `Done` or `Error`.
    PaneCommand { pane: u32, command: String },
    /// A tmux buffer command. The buffers are the server's, the same from
    /// every session.
    Buffer(BufferRequest),
    /// tmux's wait-for on a channel, a name scripts share through the
    /// server; answered with `Done` once it is done, or `Error`.
    WaitFor { channel: String, step: WaitStep },
    /// Asks for the protocol the server speaks; answered with `Version`.
    /// A server older than the question closes the connection instead.
    Version,
}

/// What a wait-for does with its channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitStep {
    /// Waits until the channel is signalled, or returns at once when it
    /// was signalled with no one waiting.
    Wait,
    /// -S: wakes everyone waiting.
    Signal,
    /// -L: waits until no one holds the channel's lock, then holds it.
    Lock,
    /// -U: lets the lock go.
    Unlock,
}

impl WaitStep {
    fn to_wire(self) -> u8 {
        match self {
            WaitStep::Wait => 0,
            WaitStep::Signal => 1,
            WaitStep::Lock => 2,
            WaitStep::Unlock => 3,
        }
    }

    fn from_wire(byte: u8) -> io::Result<Self> {
        match byte {
            0 => Ok(WaitStep::Wait),
            1 => Ok(WaitStep::Signal),
            2 => Ok(WaitStep::Lock),
            3 => Ok(WaitStep::Unlock),
            other => Err(bad(format!("unknown wait-for step {other}"))),
        }
    }
}

/// tmux's buffer commands, as the server carries them out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferRequest {
    /// set-buffer: `text` as a new buffer, or the named one; with `append`,
    /// added to its end. Answered with `Done` or `Error`.
    Set {
        name: Option<String>,
        text: String,
        append: bool,
    },
    /// show-buffer: answered with `Buffers` holding the one buffer, or `Error`.
    Show { name: Option<String> },
    /// list-buffers: answered with `Buffers`, the newest first.
    List,
    /// delete-buffer: answered with `Done` or `Error`.
    Delete { name: Option<String> },
    /// paste-buffer: the buffer into the pane's program, bracketed when it
    /// asked for that; with `delete`, the buffer goes after. Answered with
    /// `Done` or `Error`.
    Paste {
        pane: u32,
        name: Option<String>,
        delete: bool,
    },
}

impl BufferRequest {
    const SET: u8 = 0;
    const SHOW: u8 = 1;
    const LIST: u8 = 2;
    const DELETE: u8 = 3;
    const PASTE: u8 = 4;

    fn encode(&self) -> Vec<u8> {
        let put_name = |out: &mut Vec<u8>, name: &Option<String>| {
            out.push(u8::from(name.is_some()));
            put_text(out, name.as_deref().unwrap_or_default());
        };
        let mut out = Vec::new();
        match self {
            BufferRequest::Set { name, text, append } => {
                out.push(Self::SET);
                put_name(&mut out, name);
                put_text(&mut out, text);
                out.push(u8::from(*append));
            }
            BufferRequest::Show { name } => {
                out.push(Self::SHOW);
                put_name(&mut out, name);
            }
            BufferRequest::List => out.push(Self::LIST),
            BufferRequest::Delete { name } => {
                out.push(Self::DELETE);
                put_name(&mut out, name);
            }
            BufferRequest::Paste { pane, name, delete } => {
                out.push(Self::PASTE);
                put_name(&mut out, name);
                out.extend_from_slice(&pane.to_le_bytes());
                out.push(u8::from(*delete));
            }
        }
        out
    }

    fn decode(payload: &[u8]) -> io::Result<Self> {
        let mut fields = Fields(payload);
        let name = |fields: &mut Fields| -> io::Result<Option<String>> {
            let named = fields.flag()?;
            let name = fields.text()?;
            Ok(named.then_some(name))
        };
        match fields.bytes(1)?[0] {
            Self::SET => Ok(BufferRequest::Set {
                name: name(&mut fields)?,
                text: fields.text()?,
                append: fields.flag()?,
            }),
            Self::SHOW => Ok(BufferRequest::Show {
                name: name(&mut fields)?,
            }),
            Self::LIST => Ok(BufferRequest::List),
            Self::DELETE => Ok(BufferRequest::Delete {
                name: name(&mut fields)?,
            }),
            Self::PASTE => Ok(BufferRequest::Paste {
                name: name(&mut fields)?,
                pane: fields.u32()?,
                delete: fields.flag()?,
            }),
            other => Err(bad(format!("unknown buffer request {other}"))),
        }
    }
}

/// What a session needs to divide a pane in two.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplitWindow {
    /// The id of the pane to divide.
    pub pane: u32,
    /// The new pane goes beside it (`-h`), not below it.
    pub side_by_side: bool,
    /// The new pane goes to the left of it or above it (`-b`).
    pub before: bool,
    /// Make the new pane the active one.
    pub select: bool,
    /// The size of the new pane (`-l`); half of the divided one when `None`.
    pub size: Option<crate::layout::Size>,
    /// Empty for the directory the session was started in.
    pub directory: String,
    /// The program and its arguments; empty for the default shell.
    pub command: Vec<String>,
}

impl SplitWindow {
    /// How the size is told on the wire: none, cells, or a percentage.
    const NO_SIZE: u8 = 0;
    const CELLS: u8 = 1;
    const PERCENT: u8 = 2;

    fn encode(&self) -> Vec<u8> {
        use crate::layout::Size;
        let mut out = self.pane.to_le_bytes().to_vec();
        out.push(u8::from(self.side_by_side));
        out.push(u8::from(self.before));
        out.push(u8::from(self.select));
        let (kind, amount) = match self.size {
            None => (Self::NO_SIZE, 0),
            Some(Size::Cells(cells)) => (Self::CELLS, cells),
            Some(Size::Percent(percent)) => (Self::PERCENT, percent),
        };
        out.push(kind);
        out.extend_from_slice(&amount.to_le_bytes());
        put_text(&mut out, &self.directory);
        put_words(&mut out, &self.command);
        out
    }

    fn decode(payload: &[u8]) -> io::Result<SplitWindow> {
        use crate::layout::Size;
        let mut fields = Fields(payload);
        let pane = fields.u32()?;
        let side_by_side = fields.flag()?;
        let before = fields.flag()?;
        let select = fields.flag()?;
        let kind = fields.bytes(1)?[0];
        let amount = fields.u16()?;
        let size = match kind {
            Self::NO_SIZE => None,
            Self::CELLS => Some(Size::Cells(amount)),
            Self::PERCENT => Some(Size::Percent(amount)),
            other => return Err(bad(format!("unknown pane size kind {other}"))),
        };
        Ok(SplitWindow {
            pane,
            side_by_side,
            before,
            select,
            size,
            directory: fields.text()?,
            command: fields.words()?,
        })
    }
}

/// From one pane of a window to another: beside it, or by the order tmux
/// keeps them in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneStep {
    Left,
    Right,
    Up,
    Down,
    /// The pane that was active before.
    Last,
    Next,
    Previous,
}

impl PaneStep {
    const ALL: [PaneStep; 7] = [
        PaneStep::Left,
        PaneStep::Right,
        PaneStep::Up,
        PaneStep::Down,
        PaneStep::Last,
        PaneStep::Next,
        PaneStep::Previous,
    ];

    fn wire(self) -> u8 {
        PaneStep::ALL
            .iter()
            .position(|step| *step == self)
            .expect("every step is listed") as u8
    }

    fn from_wire(byte: u8) -> io::Result<PaneStep> {
        PaneStep::ALL
            .get(usize::from(byte))
            .copied()
            .ok_or_else(|| bad(format!("unknown pane step {byte}")))
    }
}

/// What a session needs to open another window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewWindow {
    /// Empty for a window named after its program.
    pub name: String,
    /// The index to give it; the lowest free one when `None`.
    pub index: Option<u32>,
    /// Make it the current window.
    pub select: bool,
    /// Empty for the directory the session was started in.
    pub directory: String,
    /// The program and its arguments; empty for the default shell.
    pub command: Vec<String>,
}

impl NewWindow {
    fn encode(&self) -> Vec<u8> {
        let mut out = vec![u8::from(self.select), u8::from(self.index.is_some())];
        out.extend_from_slice(&self.index.unwrap_or(0).to_le_bytes());
        put_text(&mut out, &self.name);
        put_text(&mut out, &self.directory);
        put_words(&mut out, &self.command);
        out
    }

    fn decode(payload: &[u8]) -> io::Result<NewWindow> {
        let mut fields = Fields(payload);
        let select = fields.flag()?;
        let indexed = fields.flag()?;
        let index = fields.u32()?;
        Ok(NewWindow {
            select,
            index: indexed.then_some(index),
            name: fields.text()?,
            directory: fields.text()?,
            command: fields.words()?,
        })
    }
}

/// A session's windows and their panes, as tmux's targets and formats see
/// them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    pub server_pid: u32,
    /// The session's id.
    pub session: u32,
    /// Attached clients.
    pub clients: u32,
    /// In index order.
    pub windows: Vec<WindowFacts>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowFacts {
    pub id: u32,
    pub index: u32,
    pub name: String,
    /// The window the session shows.
    pub current: bool,
    /// The window that was current before this one.
    pub last: bool,
    pub panes: Vec<PaneFacts>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaneFacts {
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
    /// The exit code of a program that ended in a pane that was kept.
    pub exited: Option<i32>,
    pub command: String,
    /// The pane of its window that takes the keys.
    pub active: bool,
    /// Where the pane is in its window. Zero from a server older than
    /// panes that share a window.
    pub left: u16,
    pub top: u16,
    /// The pane that was active before the active one. False from such a
    /// server.
    pub last: bool,
    /// The title the program gave itself; empty when it gave none or the
    /// server is older than titles.
    pub title: String,
}

impl WindowFacts {
    /// `(cols, rows)` of the window: as far as its panes reach.
    pub fn size(&self) -> (u16, u16) {
        let reach = |far: fn(&PaneFacts) -> u16| self.panes.iter().map(far).max().unwrap_or(0);
        (
            reach(|pane| pane.left + pane.cols),
            reach(|pane| pane.top + pane.rows),
        )
    }
}

impl Tree {
    /// The tree of a session that is one window with one pane, which is all
    /// a server from before windows can describe.
    pub fn of_one_pane(ids: Ids, clients: u32, name: String, pane: PaneFacts) -> Tree {
        Tree {
            server_pid: ids.server_pid,
            session: ids.session,
            clients,
            windows: vec![WindowFacts {
                id: ids.window,
                index: 0,
                name,
                current: true,
                last: false,
                panes: vec![pane],
            }],
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for value in [
            self.server_pid,
            self.session,
            self.clients,
            self.windows.len() as u32,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for window in &self.windows {
            out.extend_from_slice(&window.id.to_le_bytes());
            out.extend_from_slice(&window.index.to_le_bytes());
            out.push(u8::from(window.current));
            out.push(u8::from(window.last));
            put_text(&mut out, &window.name);
            out.extend_from_slice(&(window.panes.len() as u32).to_le_bytes());
            for pane in &window.panes {
                out.extend_from_slice(&pane.id.to_le_bytes());
                out.extend_from_slice(&pane.cols.to_le_bytes());
                out.extend_from_slice(&pane.rows.to_le_bytes());
                out.push(u8::from(pane.active));
                out.push(u8::from(pane.exited.is_some()));
                out.extend_from_slice(&pane.exited.unwrap_or(0).to_le_bytes());
                put_text(&mut out, &pane.command);
            }
        }
        // What a client from before panes shared a window does not read:
        // where each pane is, in the order above.
        for pane in self.windows.iter().flat_map(|window| &window.panes) {
            out.extend_from_slice(&pane.left.to_le_bytes());
            out.extend_from_slice(&pane.top.to_le_bytes());
            out.push(u8::from(pane.last));
        }
        // Nor does one from before titles: each pane's, in the same order.
        for pane in self.windows.iter().flat_map(|window| &window.panes) {
            put_text(&mut out, &pane.title);
        }
        out
    }

    fn decode(payload: &[u8]) -> io::Result<Tree> {
        let mut fields = Fields(payload);
        let mut tree = Tree {
            server_pid: fields.u32()?,
            session: fields.u32()?,
            clients: fields.u32()?,
            windows: Vec::new(),
        };
        for _ in 0..fields.u32()? {
            let mut window = WindowFacts {
                id: fields.u32()?,
                index: fields.u32()?,
                current: fields.flag()?,
                last: fields.flag()?,
                name: fields.text()?,
                panes: Vec::new(),
            };
            for _ in 0..fields.u32()? {
                let id = fields.u32()?;
                let cols = fields.u16()?;
                let rows = fields.u16()?;
                let active = fields.flag()?;
                let exited = fields.flag()?;
                let code = fields.u32()? as i32;
                window.panes.push(PaneFacts {
                    id,
                    cols,
                    rows,
                    exited: exited.then_some(code),
                    command: fields.text()?,
                    active,
                    left: 0,
                    top: 0,
                    last: false,
                    title: String::new(),
                });
            }
            tree.windows.push(window);
        }
        // A server from before panes shared a window sends nothing more.
        if !fields.0.is_empty() {
            for pane in tree.windows.iter_mut().flat_map(|w| &mut w.panes) {
                pane.left = fields.u16()?;
                pane.top = fields.u16()?;
                pane.last = fields.flag()?;
            }
        }
        // Nor does one from before titles.
        if !fields.0.is_empty() {
            for pane in tree.windows.iter_mut().flat_map(|w| &mut w.panes) {
                pane.title = fields.text()?;
            }
        }
        Ok(tree)
    }
}

/// A console handed over by Windows, passed on to the server. Each handle is
/// a value in the server's process: the sender duplicates its own into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adoption {
    /// The program's path, which names the session.
    pub image: String,
    /// The title the program was started with, if any.
    pub title: String,
    /// Written to: the program's input.
    pub input: u64,
    /// Read from: the program's output.
    pub output: u64,
    /// Written to: the console's resize requests.
    pub signal: u64,
    /// Held for as long as the console is wanted.
    pub reference: u64,
    /// The console host's process.
    pub server: u64,
    /// The program's process.
    pub client: u64,
}

impl Adoption {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for handle in [
            self.input,
            self.output,
            self.signal,
            self.reference,
            self.server,
            self.client,
        ] {
            out.extend_from_slice(&handle.to_le_bytes());
        }
        put_text(&mut out, &self.image);
        put_text(&mut out, &self.title);
        out
    }

    fn decode(payload: &[u8]) -> io::Result<Adoption> {
        let mut fields = Fields(payload);
        Ok(Adoption {
            input: fields.u64()?,
            output: fields.u64()?,
            signal: fields.u64()?,
            reference: fields.u64()?,
            server: fields.u64()?,
            client: fields.u64()?,
            image: fields.text()?,
            title: fields.text()?,
        })
    }
}

/// What a server needs to start a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSession {
    pub name: String,
    pub cols: u16,
    pub rows: u16,
    /// Keep the session after its program exits with a non-zero code.
    pub keep_failed: bool,
    /// The directory the program starts in: the client's, as the server has
    /// its own.
    pub directory: String,
    /// The program and its arguments.
    pub command: Vec<String>,
    /// Host the program in a hidden real console, with this many rows of
    /// scrollback, instead of a pseudoconsole.
    pub legacy: Option<u16>,
}

/// The server that holds a session and the ids it gave the session, its
/// window and its pane: tmux's `$1`, `@1` and `%1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ids {
    pub server_pid: u32,
    pub session: u32,
    pub window: u32,
    pub pane: u32,
}

impl Ids {
    /// The ids of a session that is alone in its process: a server of one,
    /// with no other session to tell it from.
    pub fn of_this_process() -> Ids {
        Ids {
            server_pid: std::process::id(),
            ..Ids::default()
        }
    }

    /// Bytes in an info reply.
    const WIRE_LEN: usize = 16;

    fn encode(&self, out: &mut Vec<u8>) {
        for value in [self.server_pid, self.session, self.window, self.pane] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }

    fn decode(bytes: &[u8]) -> io::Result<Ids> {
        let mut fields = Fields(bytes);
        Ok(Ids {
            server_pid: fields.u32()?,
            session: fields.u32()?,
            window: fields.u32()?,
            pane: fields.u32()?,
        })
    }
}

/// A message sent from the session server to an attached client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMsg {
    /// Full screen redraw, sent once immediately after a successful attach.
    Repaint(Vec<u8>),
    /// Live pty output.
    Output(Vec<u8>),
    /// The child process exited with this code. The session goes away, unless
    /// it keeps failed programs, in which case it stays to be inspected.
    Exited(i32),
    /// Reply to [`ClientMsg::Info`].
    InfoReply {
        cols: u16,
        rows: u16,
        clients: u32,
        /// The exit code of a program that has ended while its session was
        /// kept for inspection; `None` while it is still running.
        exited: Option<i32>,
        command: String,
        /// All zero from a server older than the ids.
        ids: Ids,
    },
    /// Reply to [`ClientMsg::Capture`]: the visible screen, newline separated,
    /// with escape sequences already resolved.
    CaptureReply(String),
    /// The server is detaching this client; the session keeps running.
    Detached,
    /// Reply to [`ClientMsg::Snapshot`].
    Snapshot(Snapshot),
    /// The request could not be carried out. Sent instead of the normal reply.
    Error(String),
    /// Reply to [`ClientMsg::Clients`]: one process id per attached client,
    /// in the order they attached.
    ClientsReply(Vec<u32>),
    /// The request was carried out and has nothing to say.
    Done,
    /// Reply to [`ClientMsg::Version`]: the server's [`PROTOCOL`].
    Version(u32),
    /// Reply to [`ClientMsg::AdoptSession`]: the name the session was given.
    Adopted(String),
    /// Reply to [`ClientMsg::Tree`].
    Tree(Tree),
    /// Reply to [`ClientMsg::NewWindow`]: the ids of the window and its pane.
    Opened { window: u32, pane: u32 },
    /// Reply to a [`BufferRequest`] that shows or lists: each buffer's name
    /// and text, the newest first.
    Buffers(Vec<(String, String)>),
}

fn write_frame<W: Write>(w: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    debug_assert!(payload.len() <= MAX_PAYLOAD);
    let mut header = [0u8; 5];
    header[0] = tag;
    header[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    w.write_all(&header)?;
    w.write_all(payload)?;
    w.flush()
}

fn read_frame<R: Read>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    r.read_exact(&mut header)?;
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame payload of {len} bytes exceeds the {MAX_PAYLOAD} byte limit"),
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((header[0], payload))
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn dims(payload: &[u8]) -> io::Result<(u16, u16)> {
    if payload.len() < 4 {
        return Err(bad("expected 4 bytes of terminal dimensions"));
    }
    let cols = u16::from_le_bytes([payload[0], payload[1]]);
    let rows = u16::from_le_bytes([payload[2], payload[3]]);
    Ok((cols, rows))
}

/// A string as a frame carries it among other fields: its length, then UTF-8.
fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

/// A list of strings: how many, then each.
fn put_words(out: &mut Vec<u8>, words: &[String]) {
    out.extend_from_slice(&(words.len() as u32).to_le_bytes());
    for word in words {
        put_text(out, word);
    }
}

/// Reads fields off the front of a payload.
struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn bytes(&mut self, count: usize) -> io::Result<&[u8]> {
        if self.0.len() < count {
            return Err(bad("truncated frame"));
        }
        let (head, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(head)
    }

    fn u16(&mut self) -> io::Result<u16> {
        let b = self.bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> io::Result<u32> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> io::Result<u64> {
        let b = self.bytes(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn text(&mut self) -> io::Result<String> {
        let len = self.u32()? as usize;
        Ok(String::from_utf8_lossy(self.bytes(len)?).into_owned())
    }

    fn flag(&mut self) -> io::Result<bool> {
        Ok(self.bytes(1)?[0] != 0)
    }

    fn words(&mut self) -> io::Result<Vec<String>> {
        let count = self.u32()?;
        (0..count).map(|_| self.text()).collect()
    }
}

impl NewSession {
    fn encode(&self) -> Vec<u8> {
        let mut out = dims_payload(self.cols, self.rows);
        out.push(u8::from(self.keep_failed));
        put_text(&mut out, &self.name);
        put_text(&mut out, &self.directory);
        out.extend_from_slice(&(self.command.len() as u32).to_le_bytes());
        for word in &self.command {
            put_text(&mut out, word);
        }
        out.push(u8::from(self.legacy.is_some()));
        out.extend_from_slice(&self.legacy.unwrap_or(0).to_le_bytes());
        out
    }

    fn decode(payload: &[u8]) -> io::Result<NewSession> {
        let mut fields = Fields(payload);
        let cols = fields.u16()?;
        let rows = fields.u16()?;
        let keep_failed = fields.bytes(1)?[0] != 0;
        let name = fields.text()?;
        let directory = fields.text()?;
        let words = fields.u32()?;
        let mut command = Vec::new();
        for _ in 0..words {
            command.push(fields.text()?);
        }
        // A client from before legacy sessions lived in the server sends
        // nothing more.
        let legacy = if fields.0.is_empty() {
            None
        } else {
            let asked = fields.bytes(1)?[0] != 0;
            let history = fields.u16()?;
            asked.then_some(history)
        };
        Ok(NewSession {
            name,
            cols,
            rows,
            keep_failed,
            directory,
            command,
            legacy,
        })
    }
}

fn dims_payload(cols: u16, rows: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(4);
    v.extend_from_slice(&cols.to_le_bytes());
    v.extend_from_slice(&rows.to_le_bytes());
    v
}

impl ClientMsg {
    pub fn write_to<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            ClientMsg::Attach { cols, rows } => {
                write_frame(w, tag::ATTACH, &dims_payload(*cols, *rows))
            }
            ClientMsg::Input(bytes) => write_frame(w, tag::INPUT, bytes),
            ClientMsg::Resize { cols, rows } => {
                write_frame(w, tag::RESIZE, &dims_payload(*cols, *rows))
            }
            ClientMsg::Detach => write_frame(w, tag::DETACH, &[]),
            ClientMsg::Kill => write_frame(w, tag::KILL, &[]),
            ClientMsg::Info => write_frame(w, tag::INFO, &[]),
            ClientMsg::Capture => write_frame(w, tag::CAPTURE, &[]),
            ClientMsg::DetachClients => write_frame(w, tag::DETACH_CLIENTS, &[]),
            ClientMsg::Keys(keys) => {
                let mut payload = Vec::with_capacity(keys.len() * Key::WIRE_LEN);
                for key in keys {
                    key.encode(&mut payload);
                }
                write_frame(w, tag::KEYS, &payload)
            }
            ClientMsg::Snapshot { scrollback } => {
                write_frame(w, tag::SNAPSHOT, &scrollback.to_le_bytes())
            }
            ClientMsg::Clients => write_frame(w, tag::CLIENTS, &[]),
            ClientMsg::NewSession(request) => write_frame(w, tag::NEW_SESSION, &request.encode()),
            ClientMsg::KillServer => write_frame(w, tag::KILL_SERVER, &[]),
            ClientMsg::AdoptSession(adoption) => {
                write_frame(w, tag::ADOPT_SESSION, &adoption.encode())
            }
            ClientMsg::Pane(id) => write_frame(w, tag::PANE, &id.to_le_bytes()),
            ClientMsg::Tree => write_frame(w, tag::TREE, &[]),
            ClientMsg::NewWindow(request) => write_frame(w, tag::NEW_WINDOW, &request.encode()),
            ClientMsg::SelectWindow(id) => write_frame(w, tag::SELECT_WINDOW, &id.to_le_bytes()),
            ClientMsg::KillWindow(id) => write_frame(w, tag::KILL_WINDOW, &id.to_le_bytes()),
            ClientMsg::RenameWindow { window, name } => {
                let mut payload = window.to_le_bytes().to_vec();
                put_text(&mut payload, name);
                write_frame(w, tag::RENAME_WINDOW, &payload)
            }
            ClientMsg::SplitWindow(request) => write_frame(w, tag::SPLIT_WINDOW, &request.encode()),
            ClientMsg::SelectPane(id) => write_frame(w, tag::SELECT_PANE, &id.to_le_bytes()),
            ClientMsg::StepPane { pane, step } => {
                let mut payload = pane.to_le_bytes().to_vec();
                payload.push(step.wire());
                write_frame(w, tag::STEP_PANE, &payload)
            }
            ClientMsg::KillPane(id) => write_frame(w, tag::KILL_PANE, &id.to_le_bytes()),
            ClientMsg::PaneCommand { pane, command } => {
                let mut payload = pane.to_le_bytes().to_vec();
                put_text(&mut payload, command);
                write_frame(w, tag::PANE_COMMAND, &payload)
            }
            ClientMsg::Buffer(request) => write_frame(w, tag::BUFFER, &request.encode()),
            ClientMsg::WaitFor { channel, step } => {
                let mut payload = vec![step.to_wire()];
                put_text(&mut payload, channel);
                write_frame(w, tag::WAIT_FOR, &payload)
            }
            ClientMsg::Version => write_frame(w, tag::VERSION, &[]),
        }
    }

    pub fn read_from<R: Read>(r: &mut R) -> io::Result<ClientMsg> {
        let (tag, payload) = read_frame(r)?;
        match tag {
            tag::ATTACH => {
                let (cols, rows) = dims(&payload)?;
                Ok(ClientMsg::Attach { cols, rows })
            }
            tag::INPUT => Ok(ClientMsg::Input(payload)),
            tag::RESIZE => {
                let (cols, rows) = dims(&payload)?;
                Ok(ClientMsg::Resize { cols, rows })
            }
            tag::DETACH => Ok(ClientMsg::Detach),
            tag::KILL => Ok(ClientMsg::Kill),
            tag::INFO => Ok(ClientMsg::Info),
            tag::CAPTURE => Ok(ClientMsg::Capture),
            tag::DETACH_CLIENTS => Ok(ClientMsg::DetachClients),
            tag::KEYS => {
                if payload.len() % Key::WIRE_LEN != 0 {
                    return Err(bad("keys payload is not a whole number of keys"));
                }
                payload
                    .chunks_exact(Key::WIRE_LEN)
                    .map(|c| Key::decode(c).ok_or_else(|| bad("malformed key")))
                    .collect::<io::Result<Vec<_>>>()
                    .map(ClientMsg::Keys)
            }
            tag::SNAPSHOT => {
                if payload.len() < 4 {
                    return Err(bad("expected 4 bytes of scrollback"));
                }
                Ok(ClientMsg::Snapshot {
                    scrollback: u32::from_le_bytes([
                        payload[0], payload[1], payload[2], payload[3],
                    ]),
                })
            }
            tag::CLIENTS => Ok(ClientMsg::Clients),
            tag::NEW_SESSION => NewSession::decode(&payload).map(ClientMsg::NewSession),
            tag::KILL_SERVER => Ok(ClientMsg::KillServer),
            tag::ADOPT_SESSION => Adoption::decode(&payload).map(ClientMsg::AdoptSession),
            tag::PANE => Fields(&payload).u32().map(ClientMsg::Pane),
            tag::TREE => Ok(ClientMsg::Tree),
            tag::NEW_WINDOW => NewWindow::decode(&payload).map(ClientMsg::NewWindow),
            tag::SELECT_WINDOW => Fields(&payload).u32().map(ClientMsg::SelectWindow),
            tag::KILL_WINDOW => Fields(&payload).u32().map(ClientMsg::KillWindow),
            tag::RENAME_WINDOW => {
                let mut fields = Fields(&payload);
                Ok(ClientMsg::RenameWindow {
                    window: fields.u32()?,
                    name: fields.text()?,
                })
            }
            tag::SPLIT_WINDOW => SplitWindow::decode(&payload).map(ClientMsg::SplitWindow),
            tag::SELECT_PANE => Fields(&payload).u32().map(ClientMsg::SelectPane),
            tag::STEP_PANE => {
                let mut fields = Fields(&payload);
                Ok(ClientMsg::StepPane {
                    pane: fields.u32()?,
                    step: PaneStep::from_wire(fields.bytes(1)?[0])?,
                })
            }
            tag::KILL_PANE => Fields(&payload).u32().map(ClientMsg::KillPane),
            tag::PANE_COMMAND => {
                let mut fields = Fields(&payload);
                Ok(ClientMsg::PaneCommand {
                    pane: fields.u32()?,
                    command: fields.text()?,
                })
            }
            tag::BUFFER => BufferRequest::decode(&payload).map(ClientMsg::Buffer),
            tag::WAIT_FOR => {
                let mut fields = Fields(&payload);
                Ok(ClientMsg::WaitFor {
                    step: WaitStep::from_wire(fields.bytes(1)?[0])?,
                    channel: fields.text()?,
                })
            }
            tag::VERSION => Ok(ClientMsg::Version),
            other => Err(bad(format!("unknown client frame tag 0x{other:02x}"))),
        }
    }
}

impl ServerMsg {
    pub fn write_to<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            ServerMsg::Repaint(bytes) => write_frame(w, tag::REPAINT, bytes),
            ServerMsg::Output(bytes) => write_frame(w, tag::OUTPUT, bytes),
            ServerMsg::Exited(code) => write_frame(w, tag::EXITED, &code.to_le_bytes()),
            ServerMsg::InfoReply {
                cols,
                rows,
                clients,
                exited,
                command,
                ids,
            } => {
                let mut payload = dims_payload(*cols, *rows);
                payload.extend_from_slice(&clients.to_le_bytes());
                payload.push(u8::from(exited.is_some()));
                payload.extend_from_slice(&exited.unwrap_or(0).to_le_bytes());
                ids.encode(&mut payload);
                payload.extend_from_slice(command.as_bytes());
                write_frame(w, tag::INFO_REPLY_V3, &payload)
            }
            ServerMsg::Done => write_frame(w, tag::DONE, &[]),
            ServerMsg::Adopted(name) => write_frame(w, tag::ADOPTED, name.as_bytes()),
            ServerMsg::Tree(tree) => write_frame(w, tag::TREE_REPLY, &tree.encode()),
            ServerMsg::Opened { window, pane } => {
                let mut payload = window.to_le_bytes().to_vec();
                payload.extend_from_slice(&pane.to_le_bytes());
                write_frame(w, tag::OPENED, &payload)
            }
            ServerMsg::Buffers(buffers) => {
                let mut payload = (buffers.len() as u32).to_le_bytes().to_vec();
                for (name, text) in buffers {
                    put_text(&mut payload, name);
                    put_text(&mut payload, text);
                }
                write_frame(w, tag::BUFFERS, &payload)
            }
            ServerMsg::CaptureReply(text) => write_frame(w, tag::CAPTURE_REPLY, text.as_bytes()),
            ServerMsg::Detached => write_frame(w, tag::DETACHED, &[]),
            ServerMsg::Snapshot(snap) => write_frame(w, tag::SNAPSHOT_REPLY, &snap.encode()),
            ServerMsg::Error(msg) => write_frame(w, tag::ERROR, msg.as_bytes()),
            ServerMsg::ClientsReply(pids) => {
                let mut payload = Vec::with_capacity(pids.len() * 4);
                for pid in pids {
                    payload.extend_from_slice(&pid.to_le_bytes());
                }
                write_frame(w, tag::CLIENTS_REPLY, &payload)
            }
            ServerMsg::Version(protocol) => {
                write_frame(w, tag::VERSION_REPLY, &protocol.to_le_bytes())
            }
        }
    }

    pub fn read_from<R: Read>(r: &mut R) -> io::Result<ServerMsg> {
        let (tag, payload) = read_frame(r)?;
        match tag {
            tag::REPAINT => Ok(ServerMsg::Repaint(payload)),
            tag::OUTPUT => Ok(ServerMsg::Output(payload)),
            tag::EXITED => {
                if payload.len() < 4 {
                    return Err(bad("expected 4 bytes of exit code"));
                }
                Ok(ServerMsg::Exited(i32::from_le_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ])))
            }
            tag::INFO_REPLY_V1 | tag::INFO_REPLY_V2 | tag::INFO_REPLY_V3 => {
                // Bytes before the command: up to the client count, and with
                // the exit status after it.
                const V1: usize = 8;
                const V2: usize = 13;
                let header = match tag {
                    tag::INFO_REPLY_V1 => V1,
                    tag::INFO_REPLY_V2 => V2,
                    _ => V2 + Ids::WIRE_LEN,
                };
                if payload.len() < header {
                    return Err(bad("truncated info reply"));
                }
                let (cols, rows) = dims(&payload)?;
                let clients = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let exited = (tag != tag::INFO_REPLY_V1 && payload[8] != 0).then(|| {
                    i32::from_le_bytes([payload[9], payload[10], payload[11], payload[12]])
                });
                let ids = if tag == tag::INFO_REPLY_V3 {
                    Ids::decode(&payload[V2..header])?
                } else {
                    Ids::default()
                };
                let command = String::from_utf8_lossy(&payload[header..]).into_owned();
                Ok(ServerMsg::InfoReply {
                    cols,
                    rows,
                    clients,
                    exited,
                    command,
                    ids,
                })
            }
            tag::DONE => Ok(ServerMsg::Done),
            tag::TREE_REPLY => Tree::decode(&payload).map(ServerMsg::Tree),
            tag::OPENED => {
                let mut fields = Fields(&payload);
                Ok(ServerMsg::Opened {
                    window: fields.u32()?,
                    pane: fields.u32()?,
                })
            }
            tag::BUFFERS => {
                let mut fields = Fields(&payload);
                let count = fields.u32()?;
                (0..count)
                    .map(|_| Ok((fields.text()?, fields.text()?)))
                    .collect::<io::Result<_>>()
                    .map(ServerMsg::Buffers)
            }
            tag::ADOPTED => Ok(ServerMsg::Adopted(
                String::from_utf8_lossy(&payload).into_owned(),
            )),
            tag::CAPTURE_REPLY => Ok(ServerMsg::CaptureReply(
                String::from_utf8_lossy(&payload).into_owned(),
            )),
            tag::DETACHED => Ok(ServerMsg::Detached),
            tag::SNAPSHOT_REPLY => Snapshot::decode(&payload)
                .map(ServerMsg::Snapshot)
                .ok_or_else(|| bad("malformed snapshot")),
            tag::ERROR => Ok(ServerMsg::Error(
                String::from_utf8_lossy(&payload).into_owned(),
            )),
            tag::CLIENTS_REPLY => {
                if payload.len() % 4 != 0 {
                    return Err(bad("clients payload is not a whole number of process ids"));
                }
                Ok(ServerMsg::ClientsReply(
                    payload
                        .chunks_exact(4)
                        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .collect(),
                ))
            }
            tag::VERSION_REPLY => Fields(&payload).u32().map(ServerMsg::Version),
            other => Err(bad(format!("unknown server frame tag 0x{other:02x}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn roundtrip_client(msg: ClientMsg) {
        let mut buf = Vec::new();
        msg.write_to(&mut buf).unwrap();
        let mut cursor = Cursor::new(buf);
        assert_eq!(ClientMsg::read_from(&mut cursor).unwrap(), msg);
    }

    fn roundtrip_server(msg: ServerMsg) {
        let mut buf = Vec::new();
        msg.write_to(&mut buf).unwrap();
        let mut cursor = Cursor::new(buf);
        assert_eq!(ServerMsg::read_from(&mut cursor).unwrap(), msg);
    }

    #[test]
    fn client_messages_roundtrip() {
        roundtrip_client(ClientMsg::Attach {
            cols: 120,
            rows: 30,
        });
        roundtrip_client(ClientMsg::Input(b"pwsh -NoLogo\r".to_vec()));
        roundtrip_client(ClientMsg::Resize { cols: 80, rows: 24 });
        roundtrip_client(ClientMsg::Detach);
        roundtrip_client(ClientMsg::Kill);
        roundtrip_client(ClientMsg::Info);
        roundtrip_client(ClientMsg::Capture);
        roundtrip_client(ClientMsg::Keys(vec![
            Key::parse("F1").unwrap(),
            Key::parse("Alt-F10").unwrap(),
            Key::char('q'),
        ]));
        roundtrip_client(ClientMsg::Snapshot { scrollback: 500 });
        roundtrip_client(ClientMsg::Clients);
        roundtrip_client(ClientMsg::NewSession(NewSession {
            name: "build".into(),
            cols: 200,
            rows: 60,
            keep_failed: true,
            directory: r"X:\source\naïve".into(),
            command: vec!["pwsh.exe".into(), "-NoLogo".into(), String::new()],
            legacy: Some(500),
        }));
        roundtrip_client(ClientMsg::KillServer);
        roundtrip_client(ClientMsg::AdoptSession(Adoption {
            image: r"C:\Windows\System32\cmd.exe".into(),
            title: "Command Prompt".into(),
            input: 0x1a4,
            output: 0x1a8,
            signal: 0x1ac,
            reference: 0x1b0,
            server: 0x1b4,
            client: u64::MAX,
        }));
        roundtrip_client(ClientMsg::Pane(7));
        roundtrip_client(ClientMsg::Tree);
        roundtrip_client(ClientMsg::NewWindow(NewWindow {
            name: "logs".into(),
            index: Some(3),
            select: true,
            directory: r"X:\source".into(),
            command: vec!["cmd.exe".into(), "/k".into()],
        }));
        roundtrip_client(ClientMsg::NewWindow(NewWindow::default()));
        roundtrip_client(ClientMsg::SelectWindow(4));
        roundtrip_client(ClientMsg::KillWindow(4));
        roundtrip_client(ClientMsg::RenameWindow {
            window: 4,
            name: "naïve".into(),
        });
        roundtrip_client(ClientMsg::SplitWindow(SplitWindow {
            pane: 7,
            side_by_side: true,
            before: true,
            select: false,
            size: Some(crate::layout::Size::Percent(30)),
            directory: r"X:\source".into(),
            command: vec!["cmd.exe".into(), "/k".into()],
        }));
        roundtrip_client(ClientMsg::SplitWindow(SplitWindow::default()));
        roundtrip_client(ClientMsg::SelectPane(7));
        for step in PaneStep::ALL {
            roundtrip_client(ClientMsg::StepPane { pane: 7, step });
        }
        roundtrip_client(ClientMsg::KillPane(7));
        roundtrip_client(ClientMsg::PaneCommand {
            pane: 7,
            command: "swap-pane -D".into(),
        });
    }

    /// A 0.12 server's tree ends with the last pane's command.
    #[test]
    fn a_tree_from_before_panes_shared_a_window_still_decodes() {
        let pane = PaneFacts {
            id: 8,
            cols: 120,
            rows: 30,
            exited: None,
            command: "pwsh.exe".into(),
            active: true,
            left: 41,
            top: 13,
            last: true,
            title: TITLE.into(),
        };
        let tree = Tree::of_one_pane(Ids::default(), 1, "pwsh".into(), pane.clone());
        let whole = tree.encode();
        let places = 5;
        let older = Tree::decode(&whole[..whole.len() - TITLE_FIELD - places]).unwrap();
        let at_the_corner = PaneFacts {
            left: 0,
            top: 0,
            last: false,
            title: String::new(),
            ..pane
        };
        assert_eq!(older.windows[0].panes, [at_the_corner]);
    }

    const TITLE: &str = "C:\\src";
    /// The title on the wire: its length, then its bytes.
    const TITLE_FIELD: usize = 4 + TITLE.len();

    /// A 0.15 server's tree ends with where the panes are.
    #[test]
    fn a_tree_from_before_titles_still_decodes() {
        let pane = PaneFacts {
            id: 8,
            command: "pwsh.exe".into(),
            left: 41,
            title: TITLE.into(),
            ..PaneFacts::default()
        };
        let tree = Tree::of_one_pane(Ids::default(), 1, "pwsh".into(), pane.clone());
        let whole = tree.encode();
        let older = Tree::decode(&whole[..whole.len() - TITLE_FIELD]).unwrap();
        let untitled = PaneFacts {
            title: String::new(),
            ..pane
        };
        assert_eq!(older.windows[0].panes, [untitled]);
    }

    #[test]
    fn a_tree_of_windows_and_panes_roundtrips() {
        let exit_code = -3;
        roundtrip_server(ServerMsg::Tree(Tree {
            server_pid: 4120,
            session: 2,
            clients: 1,
            windows: vec![
                WindowFacts {
                    id: 5,
                    index: 0,
                    name: "pwsh".into(),
                    current: false,
                    last: true,
                    panes: vec![PaneFacts {
                        id: 8,
                        cols: 120,
                        rows: 30,
                        exited: Some(exit_code),
                        command: "pwsh.exe -NoLogo".into(),
                        active: true,
                        left: 0,
                        top: 0,
                        last: false,
                        title: String::new(),
                    }],
                },
                WindowFacts {
                    id: 6,
                    index: 3,
                    name: "logs".into(),
                    current: true,
                    last: false,
                    panes: vec![PaneFacts {
                        id: 9,
                        cols: 80,
                        rows: 24,
                        exited: None,
                        command: "cmd.exe".into(),
                        active: false,
                        left: 41,
                        top: 13,
                        last: true,
                        title: TITLE.into(),
                    }],
                },
            ],
        }));
        roundtrip_server(ServerMsg::Opened { window: 6, pane: 9 });
        roundtrip_server(ServerMsg::Buffers(vec![
            ("buffer1".into(), "two\nlines".into()),
            ("mine".into(), String::new()),
        ]));
    }

    #[test]
    fn wait_for_roundtrips() {
        for step in [
            WaitStep::Wait,
            WaitStep::Signal,
            WaitStep::Lock,
            WaitStep::Unlock,
        ] {
            let request = ClientMsg::WaitFor {
                channel: "build-done".into(),
                step,
            };
            let mut wire = Vec::new();
            request.write_to(&mut wire).unwrap();
            assert_eq!(ClientMsg::read_from(&mut wire.as_slice()).unwrap(), request);
        }
    }

    #[test]
    fn buffer_requests_roundtrip() {
        for request in [
            BufferRequest::Set {
                name: Some("mine".into()),
                text: "text".into(),
                append: true,
            },
            BufferRequest::Set {
                name: None,
                text: "text".into(),
                append: false,
            },
            BufferRequest::Show { name: None },
            BufferRequest::List,
            BufferRequest::Delete {
                name: Some("buffer0".into()),
            },
            BufferRequest::Paste {
                pane: 7,
                name: None,
                delete: true,
            },
        ] {
            let mut wire = Vec::new();
            ClientMsg::Buffer(request.clone())
                .write_to(&mut wire)
                .unwrap();
            assert_eq!(
                ClientMsg::read_from(&mut wire.as_slice()).unwrap(),
                ClientMsg::Buffer(request)
            );
        }
    }

    #[test]
    fn a_new_session_request_cut_short_is_rejected() {
        let mut whole = Vec::new();
        ClientMsg::NewSession(NewSession {
            name: "build".into(),
            cols: 80,
            rows: 24,
            keep_failed: false,
            directory: "X:\\".into(),
            command: vec!["cmd.exe".into()],
            legacy: None,
        })
        .write_to(&mut whole)
        .unwrap();
        let frame_header = 5;
        let payload = &whole[frame_header..whole.len() - 1];
        let mut cut = Vec::new();
        write_frame(&mut cut, tag::NEW_SESSION, payload).unwrap();

        let err = ClientMsg::read_from(&mut Cursor::new(cut)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn server_messages_roundtrip() {
        roundtrip_server(ServerMsg::Repaint(b"\x1b[2J\x1b[H".to_vec()));
        roundtrip_server(ServerMsg::Output(vec![0u8, 1, 2, 255]));
        roundtrip_server(ServerMsg::Exited(-1));
        roundtrip_server(ServerMsg::ClientsReply(vec![4120, 0, u32::MAX]));
        roundtrip_server(ServerMsg::InfoReply {
            cols: 100,
            rows: 40,
            clients: 2,
            exited: None,
            command: "pwsh.exe".into(),
            ids: Ids {
                server_pid: 4120,
                session: 3,
                window: 7,
                pane: 12,
            },
        });
        roundtrip_server(ServerMsg::Done);
        roundtrip_server(ServerMsg::Adopted("cmd-4120".into()));
        roundtrip_server(ServerMsg::InfoReply {
            cols: 80,
            rows: 25,
            clients: 0,
            exited: Some(-1073741510),
            command: "[default-host] cmd.exe /c exit 3".into(),
            ids: Ids::default(),
        });
        roundtrip_server(ServerMsg::CaptureReply("PS X:\\> echo hi\nhi\n".into()));
        roundtrip_server(ServerMsg::Snapshot(Snapshot::blank(4, 2)));
        roundtrip_server(ServerMsg::Error("not supported".into()));
    }

    #[test]
    fn a_keys_payload_with_a_partial_key_is_rejected() {
        let mut buf = Vec::new();
        write_frame(&mut buf, tag::KEYS, &[1, 101, 0, 0, 0]).unwrap();
        let err = ClientMsg::read_from(&mut Cursor::new(buf)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// A 0.5.x server answers `Info` with the original frame, which has no
    /// exit status. A newer `wmux ls` must still read it.
    #[test]
    fn an_info_reply_from_an_older_server_still_decodes() {
        let cols: u16 = 120;
        let rows: u16 = 30;
        let clients: u32 = 1;
        let command = "pwsh.exe";
        let mut payload = dims_payload(cols, rows);
        payload.extend_from_slice(&clients.to_le_bytes());
        payload.extend_from_slice(command.as_bytes());
        let mut buf = Vec::new();
        write_frame(&mut buf, tag::INFO_REPLY_V1, &payload).unwrap();

        let msg = ServerMsg::read_from(&mut Cursor::new(buf)).unwrap();
        assert_eq!(
            msg,
            ServerMsg::InfoReply {
                cols,
                rows,
                clients,
                exited: None,
                command: command.into(),
                ids: Ids::default(),
            }
        );
    }

    #[test]
    fn capture_reply_survives_non_ascii() {
        roundtrip_server(ServerMsg::CaptureReply("naïve — ✓ 日本語".into()));
    }

    #[test]
    fn empty_input_payload_roundtrips() {
        roundtrip_client(ClientMsg::Input(Vec::new()));
    }

    #[test]
    fn several_frames_stream_back_to_back() {
        let mut buf = Vec::new();
        ClientMsg::Input(b"a".to_vec()).write_to(&mut buf).unwrap();
        ClientMsg::Resize { cols: 1, rows: 2 }
            .write_to(&mut buf)
            .unwrap();
        ClientMsg::Detach.write_to(&mut buf).unwrap();

        let mut cursor = Cursor::new(buf);
        assert_eq!(
            ClientMsg::read_from(&mut cursor).unwrap(),
            ClientMsg::Input(b"a".to_vec())
        );
        assert_eq!(
            ClientMsg::read_from(&mut cursor).unwrap(),
            ClientMsg::Resize { cols: 1, rows: 2 }
        );
        assert_eq!(
            ClientMsg::read_from(&mut cursor).unwrap(),
            ClientMsg::Detach
        );
    }

    #[test]
    fn the_protocol_question_and_its_answer_round_trip() {
        let mut buf = Vec::new();
        ClientMsg::Version.write_to(&mut buf).unwrap();
        ServerMsg::Version(PROTOCOL).write_to(&mut buf).unwrap();
        let mut cursor = Cursor::new(buf);
        assert_eq!(
            ClientMsg::read_from(&mut cursor).unwrap(),
            ClientMsg::Version
        );
        assert_eq!(
            ServerMsg::read_from(&mut cursor).unwrap(),
            ServerMsg::Version(PROTOCOL)
        );
    }

    #[test]
    fn unknown_tag_is_rejected() {
        let mut buf = Vec::new();
        write_frame(&mut buf, 0x7f, b"nonsense").unwrap();
        let err = ClientMsg::read_from(&mut Cursor::new(buf)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn oversized_length_prefix_is_rejected_without_allocating() {
        let mut buf = vec![tag::INPUT];
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        let err = ClientMsg::read_from(&mut Cursor::new(buf)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn truncated_frame_is_an_error() {
        let mut buf = Vec::new();
        ClientMsg::Input(b"hello".to_vec())
            .write_to(&mut buf)
            .unwrap();
        buf.truncate(buf.len() - 2);
        assert!(ClientMsg::read_from(&mut Cursor::new(buf)).is_err());
    }
}
