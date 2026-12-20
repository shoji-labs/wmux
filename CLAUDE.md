# wmux — Claude Code Directives

Terminal session persistence for Windows, written in Rust. A detached server
process owns a ConPTY; clients attach and detach over a named pipe.

## Scope

**wmux is to be tmux for Windows** (decided 2026-12-12; it started as
`dtach`, session persistence only). It ships with a `tmux` alias, so a
command, target, format or key binding behaves as tmux's does wherever
Windows allows; a difference from tmux is a bug unless this file says why.

**Console UI output and input go through ShojiTty** (decided 2026-12-13).
Whatever draws on, or reads from, the attached terminal (panes, borders, the
status line, mouse and keys, focus) is ShojiTty's: its controls, its UI
thread, its input parser, hosted in `wmux-panes.dll`. Rust keeps the
sessions, the ConPTYs, the pipes and the tmux commands. Each pane's screen
and history are ShojiTty's too (`RelayedProgram.Model`): ShojiTty draws a
reattaching client from it, scrolls it with the wheel and selects in it,
and `capture` reads it through the library's exports. wmux has no
terminal model of its own. Do not write a renderer, a control
or an input decoder in Rust; when ShojiTty lacks one, add it to ShojiTty
and release it. The same holds in `panes/`: behaviour (placing children,
dragging a border, selecting text) is a ShojiTty control's, and wmux gives
it only tmux's look through a template. The window is a tree of
`SplitContainer`s built from the server's layout cells; a dragged border
comes back as `resize-cell <cell> <size>`. The window and the status line
under it are the screen's `Content`: a `Grid` of `*` and one row without
borders, so ShojiTty places both and keeps them the terminal's size. wmux
sets no element's `Bounds`.

Where it stands: one server process (`wmux server`, the `Hub` in
`src/server.rs`) holds every ConPTY session and gives each session, window
and pane its id. A session holds windows (`new-window`, `select-window`,
`kill-window`, the prefix keys `c` `n` `p` `l` `0`-`9`) and a window holds
panes (`split-window`, `select-pane`, `kill-pane`, the prefix keys `%` `"`
`o` `;` and the arrows), laid out as tmux lays them out (`src/layout.rs`).
Every attached terminal is drawn and read by one headless ShojiTty
application inside the server (`wmux-panes.dll`, loaded by
`src/server_ui.rs`): the panes, the lines between them, the status line, the
prefix keys and the mouse. The client only carries bytes: the terminal it
runs in is read and written by ShojiTty's `ConsoleRelay`, loaded from the
same library (`src/client_ui.rs`). tmux's command names, targets and formats work against that
(`src/tmux.rs`, `src/target.rs`, `src/format.rs`). A default-terminal handoff
reaches the server too:
the `com-server` process Windows starts duplicates the console's handles into
the server, asks it to adopt them and exits; it hosts the program itself only
when the server cannot be reached. `--legacy` sessions are in the server as
well: a process can be attached to one console only, so the `console-host`
process inside each hidden console reads and drives it for the server, over a
pipe (`src/legacy.rs`).

The keys after the prefix are one table of ShojiTty `RoutedCommand`s
(`Bindings` in `panes/ServerUi.cs`), labelled as VTree's commands are
(`&Create window`, `{Space} Next layout`): the key handler runs the binding
whose command takes the key, and the menu Ctrl-B opens by the cursor (what
tmux does not have) is drawn from the same table, keys that come in a set
(Alt-1 to Alt-5, the arrows) as one entry that expands. Esc is that table's
Close command. Never compare a key or a byte by hand in `panes/`; add a
binding. A right click opens tmux's pane menu (`RelayedProgram.MenuItems`),
after ShojiTty's Paste when the clipboard holds text.

The configuration file (`src/config.rs`) is read once, when the UI starts:
tmux's `set`, `bind`, `unbind` and `source-file`, which also run as
commands (`pane_command`, the CLI). The server keeps the tables and tells
the UI them whole (`wmux_ui_keys_bound`, `panes/KeyTables.cs`); `Bindings`
puts the user's prefix-table keys first and leaves out wmux's binding of
any key the user bound or unbound, and a root-table key (`bind -n`) runs
before the prefix is looked for. A command line of several commands
separated by `;` runs each in turn.

`prefix x` and `prefix &` ask before they kill, as tmux's `confirm-before`
does, in a `ContextMenu` by the cursor (Yes, No); `confirm-before` and
`send-prefix` in a binding are the UI's, every other command the server's.

`prefix q` (`display-panes`) puts a ShojiTty `Badge` over each pane for
`display-panes-time`; the next key is the UI's: a number focuses its pane
as a click does (so the keys after it are already that pane's), any other
key puts the numbers away. Options reach the UI as `option` lines.

`prefix [` (`copy-mode`) is ShojiTty's `RelayedProgram.CopyMode`: the keys
are its `CopyModeCommands`, the copy goes to the terminal's clipboard
(OSC 52).

Paste buffers are the server's, as tmux's are (src/buffers.rs, one list
for every session, at most tmux's buffer-limit of 50 automatic ones). A
copy in a pane (ShojiTty's `RelayedProgram.Copied`) reaches the server
through the UI's `Copied` callback; every change is posted back to the
UI (`wmux_ui_buffers`) for the `prefix =` menu. `paste-buffer`, from a
key or the command line, runs in the server and has the UI paste
(`wmux_ui_paste`, ShojiTty's `RelayedProgram.Paste(text)`, which brackets
it when the program asked for that).

`run-shell` and `if-shell` run their shell commands through
`launch::shell_command` (the default shell: `-Command` for PowerShell,
`/c` for cmd, `-c` for sh). From the command line they run in the client,
with formats expanded for the target, and run tmux commands as `wmux`
child processes. A key binding's run in the server, with no console and no
output shown yet (tmux shows it in the pane), and its formats not expanded.

Where it is going, in order: the status line and the options a `.tmux.conf` sets
beyond the prefix, at which point every window is drawn.

Differences from tmux that are deliberate:

- A window of one pane is not drawn by wmux; see above. It ends with the
  status line.
- The server moves to the user's profile directory when it starts. A Windows
  process keeps its current directory from being removed or renamed.
- A session's pipe, not only the server's, is a way in: each session listens
  on `wmux.<sid>[.<socket>].<name>` and discovery is a listing of the pipe
  directory. The server's own pipe (`wmux-server.<sid>.<socket>`) takes what
  concerns no one session: `new-session` and `kill-server`.

## Commands

```powershell
cargo fmt --all -- --check              # CI enforces this
cargo clippy --all-targets -- -D warnings
cargo test --lib --bins                 # fast, no processes spawned
cargo test --test e2e --test adopt -- --test-threads=2   # spawns real servers + pwsh
cargo build --release
```

Rust is installed per-user and may not be on `PATH` in a fresh shell. Use
`Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'` if `cargo` is not found.

**Kill leftover servers before rebuilding.** A running server holds
`target\debug\wmux.exe` open and the build fails with `Access is denied`:

```powershell
Get-Process wmux -ErrorAction SilentlyContinue | Stop-Process -Force
```

## Architecture

| File | Responsibility |
|---|---|
| `src/protocol.rs` | Length-prefixed frame codec. Hand-rolled; no serde. |
| `src/windows/`, `src/unix/` | What each system does its own way, as `crate::platform`: `console`, `library` (loading the panes library), `pipe` (named pipes / Unix sockets), `process` (the detached server, the default shell, the log directory), `user`, `legacy`. A module of one name in each; Windows alone has `handoff` and `default_host`. Shared code holds no platform logic. |
| `src/session.rs` | Name validation, pipe paths, discovery, user SID. |
| `src/server.rs` | The server (`Hub`: sessions, ids, its own pipe) and the session host: `Backend::Pty` (ConPTY; its screen is the UI's) or `Backend::Legacy`, client fanout. |
| `src/windows/handoff.rs` | Default-terminal handoff: hand-rolled COM local server for `ITerminalHandoff3`, relay for `--visible`. |
| `src/windows/default_host.rs` | `wmux default-host`: per-user registry for the delegation pair, COM classes and proxy. |
| `src/windows/legacy.rs` | `--legacy` backend: hidden real conhost; the `console-host` inside it sizes it, starts the program and answers the server's requests (`ReadConsoleOutput` / `WriteConsoleInput`) over a pipe. |
| `src/layout.rs` | tmux's layout cells: how a window is divided among its panes and the pane beside another. |
| `src/server_ui.rs` | Loads `wmux-panes.dll`; the calls into the UI and the `Server` callbacks it makes back. |
| `panes/` | `wmux-panes.dll`: the server's ShojiTty application (NuGet `ShojiTty.*`), compiled ahead of time with C exports. One view per attached client: panes, borders, status line, prefix keys. Also the attach client's terminal (`ClientExports.cs`: ShojiTty's `ConsoleRelay`). `build.rs` publishes it beside the exe. |
| `src/keys.rs` | Key names (`F1`, `Alt-F10`, `C-x`) to xterm VT bytes or console key records. |
| `src/snapshot.rs` | Screen + per-cell console attributes + scrollback; wire codec and JSON. |
| `src/format.rs` | tmux's format language (`#{...}`): variables, conditionals, comparisons, modifiers. |
| `src/target.rs` | tmux's targets (`session:window.pane`, `=name`, patterns, ids), resolved against the running sessions. |
| `src/commands.spec` | Every tmux command (92, seeded from tmux's `cmd_entry` tables): name, alias, description, flags, arguments, in tmux's usage syntax. The single source for a command's words. |
| `src/commands.rs` | What `build/commands.rs` generates from the spec (a struct per command, `TmuxCommand`, the `Handler` trait with a method per command that refuses it as unsupported) and the tmux argument parser they share. |
| `src/tmux.rs` | The rest of tmux's vocabulary: command strings, `send-keys` arguments, the format variables of a session. |
| `src/client.rs` | The client's requests; `attach` carries bytes between the session's pipe and the terminal relay. |
| `src/client_ui.rs` | Loads the attach client's terminal relay from `wmux-panes.dll` (ShojiTty's `ConsoleRelay`: console modes, VT input, size, alternate screen, clipboard answers) and gives it the session as a `Peer`. |
| `src/run.rs` | PowerShell command execution with structured results. |
| `src/console.rs` | The console's size, getting a console, keeping std handles from children. No reading or writing it: that is the relay's. |
| `src/exec.rs` | `execute`: runs a tmux command for a `Context` (socket, session, pane, directory, the wmux executable, `Cancel`) and sends its results to an `Output`. Shared by the executable and the in-process library (`docs/in-process.md`); it never prints, exits, changes the directory, sets an environment variable or reads stdin. |
| `ffi/` | `wmuxcore`, its own crate (as `tmux/`): `exec::execute` behind a C ABI for a host that loads a library (`include/wmuxcore.h`). Every export under `catch_unwind`; a new command never changes the ABI. Checked with `--manifest-path ffi/Cargo.toml --target-dir target`. |
| `src/main.rs` | CLI only: clap, and `Terminal`, the `Output` that prints and attaches. Keep logic in the library. |

### Adding a tmux command

A command's flags and arguments are written once, in `src/commands.spec`;
nothing else parses its words. To support one:

1. Check its entry in the spec. Name a flag for wmux's code (`-p print`) or
   an argument (`shell-command=condition`), and add ` -- ` docs: `--help`
   prints them.
2. Override its method in the `Handler` impls: `Binding` in
   `src/server.rs` (key bindings, and a command the command line hands to
   the server) and `CommandLine` in `src/main.rs`. A command that acts in
   a session usually needs only `Binding`: the command line forwards its
   words (`CommandLine::to_server`).
3. Do not add a clap variant for it: `Command::Tmux` takes every command
   clap does not know.

Every tmux command wmux runs is read by the spec. clap keeps only wmux's
own commands (`new`, `attach`, `ls`, `kill`, `detach`, `send`, `capture`,
`key`, `keys`, `resize`, `run`, `default-host`, `server`), which may take
options tmux's commands do not (`new --legacy`, `capture --wait-for`); the
tmux names (`new-session`, `kill-session`, ...) are the spec's and take only
tmux's flags. The configuration file's commands (set-option, bind-key,
unbind-key, source-file) are `config::run`'s, for a file, a binding and the
command line alike. A generated struct's `to_words()` gives the command back
as words, which is how the command line forwards one to the server.

The crate is deliberately split into a lib and a thin bin so integration tests
can drive the protocol without a console.

A client can connect, write and close before the server reaches
`ConnectNamedPipe`, which then fails with `ERROR_NO_DATA`. The listener
serves that connection: what was written is still readable, and discarding
it lost a `kill` sent the moment a session appeared.

A session that ends inside the server must leave nothing behind
(`Session::leave`): its listener closed, its pseudoconsole released, its
connections hung up. A pipe name stays listed while any handle to it is open,
and before the server existed the process exit did all of this.

## Panes

**A pane's screen lives on the UI thread.** The UI posts each chunk of
output to the pane's `RelayedProgram`, which keeps the screen and history
and draws it. `capture` and a kept session's last screen are read with
`wmux_ui_pane_text`, `wmux_ui_pane_snapshot` and `wmux_ui_pane_screen`,
which wait (up to 5 s) for the UI thread. Never call them while holding a
lock that a UI callback takes (a session's, a pane's): the UI thread could
be waiting on it, and the read would time out. The title comes the other
way, pushed by the UI (`pane_titled`), so `list-panes` never waits.

**Layout stays in Rust; drawing is the UI's.** tmux's layout is session
state that `list-panes` needs with no client attached. Rust sends each
window's pane rectangles (`ui.window`); the UI draws the panes, the lines
between and the status line.

**Leaving a client ends its input, it does not close the view.** Input sent
just before a detach still reaches the pane; the view closes itself once
that input has drained.

**`wmux -L name command`, never `wmux command -L name`.** After the command,
`-L` is the command's own (`select-pane -L`), as in tmux.

**The main thread's stack is 8 MB** (`build.rs`, `/STACK`). clap builds
every subcommand in one frame; unoptimised, that passed the default megabyte
when the pane commands were added, and every command died with a stack
overflow before parsing.

**Building `wmux-panes.dll` needs the .NET 10 SDK and the MSVC linker.**
`build.rs` runs `dotnet publish` (NativeAOT) and copies the DLL beside the
exe; without the SDK it warns and goes on, and `WMUX_REQUIRE_PANES=1` (CI)
makes that an error. Visual Studio's `vcvarsall.bat` may call `vswhere.exe`
by bare name, and `dotnet` removes the current directory from the search, so
`build.rs` puts the installer's directory on `PATH` and keeps no build node
(`-nr:false`), which would hold the environment of an earlier build.

## Win32 gotchas that cost real debugging time

These are load-bearing. Do not "simplify" them away.

**Never probe a pipe path with filesystem APIs.** `Path::exists()`,
`Test-Path`, `GetFileAttributes` — all of these open a *client connection* to
the named pipe, which consumes the instance the server is waiting on and leaves
`ConnectNamedPipe` returning `ERROR_NO_DATA` forever. `session_exists` uses a
`read_dir` over `\\.\pipe\` instead, which has no side effect. `PipeListener::accept`
also replaces a poisoned instance on failure, because antivirus and directory
tools do this to us uninvited.

**Never call `DisconnectNamedPipe` on close.** It discards data the peer has
not read yet, which silently loses the final `Exited` frame every time a
session ends. Just `CloseHandle`; buffered bytes stay readable and the peer
gets a clean `ERROR_BROKEN_PIPE` after draining them.

**Pipes must be opened with `FILE_FLAG_OVERLAPPED`.** A synchronous handle
serialises all I/O through the file object lock, so the reader thread's
blocking `ReadFile` would stall the writer thread and deadlock the session.
Each `PipeConn` owns a separate event for the read and write directions.

**The server must be spawned `DETACHED_PROCESS`.** That is what makes it
survive its launching window: with no console, the `CTRL_CLOSE_EVENT` conhost
sends when the window closes never reaches it. `CREATE_BREAKAWAY_FROM_JOB` is
also attempted so it escapes an SSH session's job object; when breakaway is
refused we warn on stderr rather than silently downgrading.

**A job object does not hold a packaged program's children.** pwsh from
the Microsoft Store (the `WindowsApps` alias `pwsh.exe` resolves to) starts
what it runs outside the job its parent put it in, so cancelling
`run-shell` ended the job and the grandchild ran on. `process::Tree::kill`
also ends the shell's descendants found by parent id (a snapshot taken
before anything ends). CI's runners have no Store pwsh, so only a local run
catches this.

**ShojiTty's `ScreenModel` takes `(rows, columns)`, ConPTY's `PtySize` is a
struct.** Easy to transpose. The wire protocol carries `(cols, rows)`.

**`capture --wait-for` matches the echoed command, not just its output.** The
screen holds both. Waiting on a literal that appears in the text you sent
returns immediately, before the command has run. Wait on a sentinel the shell
constructs at runtime — `("DONE"+"MARK"+...)` — so the needle cannot appear in
the echo. Prefer `run`, which sidesteps the problem entirely.

**Never route a result over the terminal.** The screen is wrapped to the
terminal width, loses whatever scrolled away, flattens the object pipeline to
text, and interleaves the echo with the output. `run` writes the payload to a
temp file and touches a separate completion marker; wmux polls for the marker
so it can never read a half-flushed payload. Keep that ordering — the marker is
written *after* the payload, and there is a test asserting it.

**Console input is not a byte stream — decode it before matching keys.**
Windows Terminal negotiates **win32-input-mode**, so a keystroke arrives as
`ESC [ Vk ; Sc ; Uc ; Kd ; Cs ; Rc _` rather than as a plain byte. Ctrl-B is
`ESC[66;48;2;1;40;1_`, never a bare `0x02`. Anything scanning the raw stream
for a control byte finds nothing and forwards the whole sequence to the
session, where the shell acts on it. The server's ShojiTty UI decodes the
client's bytes into keys; never match keys on the raw stream.

**Key *releases* arrive between the prefix and the key it modifies.** Ctrl-B
produces a key-down and a key-up, and releasing Ctrl produces another event,
all before `d` is pressed. A binding resolved on the next event of any kind
is cancelled by the release and can never detach.

**A ConPTY does not negotiate win32-input-mode, so nested-session tests cannot
catch this class of bug.** They still cover byte plumbing, but key encoding
must be tested against captured real-terminal sequences.

**Console input is read with `ReadFile`, never `ReadConsoleW`.** The legacy
path (`std::io::stdin()` in Rust) does not deliver
`ENABLE_VIRTUAL_TERMINAL_INPUT` bytes: the Ctrl-B prefix fell straight through
to the session, PSReadLine treated it as backward-char, and detaching was
impossible. ShojiTty's `ConsoleRelay` reads the console handle with `ReadFile`,
the documented path for VT input; wmux reads no console itself.
`ctrl_b_then_d_is_intercepted_by_the_client_not_the_session` guards this.

**A session's ConPTY is a real console, so wmux can test its own client.**
Attach to session B from inside session A and drive it with `send`. ConPTY
converts the injected bytes into key records and the client reads them back
through the full translation path, so this exercises key handling rather than
just the byte plumbing. This is the only way to test `attach` without a TTY.

**When testing nested sessions, never synchronise on `"PS "`.** The outer
session's own prompt matches it, so the test races ahead of the attach. Mark
the inner session with a runtime-built string and wait for *that*.

**Broadcast must never write to a pipe from the pty pump thread.** A client
that stops reading fills the 64 KB pipe buffer and the blocking write freezes
output for every client. Each client owns a bounded queue drained by its own
writer thread, and one that fills its queue is dropped.

**`wmux new` looks like it hangs from a test harness.** The detached server
outlives the command, so a harness that waits on the whole process tree blocks
until timeout. Not a bug: invoke via `Start-Process -PassThru
-RedirectStandardOutput` and it returns in milliseconds.

**`run` delivers one line of keystrokes.** A newline would submit the command
early, so the wrapper must stay single-line and `run` rejects a multi-line
command. Paths interpolated into it go through `ps_single_quote`, which doubles
`'` — PowerShell single-quoted literals have no other escape, and backslashes
are *not* escapes.

## Legacy console gotchas

**Some programs cannot run under ConPTY at all.** A pseudoconsole has no real
window, so a program that calls `GetConsoleWindow()` to size itself (ZTreeWin:
"cannot get window handle") draws nothing and waits forever. No resize or key
fixes that; it needs a real conhost. That is what `--legacy` is for.

**The console must be sized before the program starts.** Legacy programs often
read the size once at startup (`ZTW /AUTO`). The server cannot size a console
it does not have yet, so it launches `wmux console-host` (hidden `SW_HIDE`,
`CREATE_NEW_CONSOLE`), which sizes its own console and only then runs the
program. A `CREATE_SUSPENDED` child does not work: its console is attached
during the child's own startup, so nothing can size it before then.

**Clamp to `GetLargestConsoleWindowSize`.** The window cannot exceed what the
monitor and font allow: 200x60 became 200x49 on a 1080p screen.
`SetConsoleWindowInfo` fails outright otherwise. The host clamps;
`wmux resize` reports the size the console actually ended up at.

**Reopen `CONOUT$` for every read.** A program may switch screen buffers with
`SetConsoleActiveScreenBuffer` at any time, and a handle opened earlier keeps
pointing at the old one.

**`SW_HIDE` is not enough: put the console on a private desktop.** `SW_HIDE`
sets only the window's *initial* state. A legacy program can show its own
console window at any time (ZTreeWin's eXecute does), and once it appears on
the user's desktop it steals focus and their keystrokes. The server creates a
desktop `wmux-legacy-<server pid>-<serial>` in `WinSta0` and starts the
console host there (`STARTUPINFO.lpDesktop`). Nobody switches to it, so nothing
can ever show on the user's screen. Console I/O is not tied to desktops, so
capture and `WriteConsoleInput` work unchanged. Verified by enumerating the
console window: absent from `Default`, present on the private desktop, before
and after eXecute.
**Pace injected keys.** Write one key's down/up pair, then poll
`GetNumberOfConsoleInputEvents` until the program has drained it (1 s cap).
Full-screen programs flush the input buffer when a dialog opens, so a burst of
keys loses everything after the one that opened it.

**The host's Ctrl-C handler must be a routine, not `SetConsoleCtrlHandler(NULL,
TRUE)`.** The NULL form is inherited, and would stop Ctrl-C reaching the
program.

## Default-terminal handoff gotchas

**wmux is only the terminal half.** Inbox conhost hands a new console to the
`DelegationConsole` over `IConsoleHandoff`; that has to be OpenConsole, a full
console server wmux will not reimplement. OpenConsole then calls wmux's
`ITerminalHandoff3`. The interface definitions live in microsoft/terminal at
`src/host/proxy/*.idl`.

**Never ship or copy OpenConsole; use the installed Windows Terminal's.**
They are not our binaries. `enable` finds the package by family name
(`GetPackagesByPackageFamily`, what `Get-AppxPackage` uses), Preview first,
and sets `DelegationConsole` to that package's OpenConsole CLSID (Preview
`{06EC847C-…}`, stable `{2EACA947-…}`). The package's manifest already
registers OpenConsole and the proxy that marshals the handoff interfaces in
the packaged COM catalog, which unpackaged processes (inbox conhost, wmux)
see, so wmux registers only its own class.

**Only release builds answer to the released class** (`{01A200F4-…}`).
`WMUX_RELEASE_BUILD`, set by the release workflow, selects it in `build.rs`;
every other build (`cargo build`, tests) uses `{ED06AC38-…}`. A development
build's `default-host enable`, or a `com-server` it runs, so never takes the
installed release's console windows. The same switch picks the server: a
release build uses the default one, every other build a server named
`development` (`session::BUILD_SOCKET`), so local builds and their tests
never see the installed release's sessions. `-L` or `WMUX_SOCKET` still
names any server, `-L default` included.

**In `ITerminalHandoff3`, `in` and `out` are `[out]`.** The terminal creates
the pipes and returns OpenConsole's ends; COM closes ours after duplicating
them, so give up ownership. The other handles are `[in]` and COM closes them
when the call returns, so duplicate before keeping them.

**Resizing is a packet on the signal pipe:** three little-endian u16s,
`8, cols, rows`, the same thing `ResizePseudoConsole` writes.

**Close the reference handle after the program exits.** Holding it keeps the
console alive, so OpenConsole never flushes the last output or closes the pipe,
and a kept session would show a stale screen.

**`wmux com-server` must never get a console.** COM starts it with no parent
console, so a plain console exe gets a fresh one, and with wmux as the
default terminal that console is handed off to wmux, which cannot answer
because it is still starting: every console program hangs. The manifest in
`build.rs` sets `consoleAllocationPolicy=detached` (24H2+, so `enable`
refuses older builds). Under that policy even `CREATE_NEW_CONSOLE` gives the
child no console (the spec draft said otherwise; the shipped build does not),
so `main` calls `console::ensure_console()` (`AllocConsoleWithOptions`,
default mode) for every command except `server` and `com-server`.

**`REGCLS_SINGLEUSE`, one process per handoff.** That matches
one-server-per-session; the server never has to multiplex consoles.

**`--visible` must never use a plain new console to reach another terminal.**
The viewer is `wmux attach` in a new console, which itself goes through the
handoff and comes back to wmux; wmux relays a handoff whose client is
`wmux.exe` instead of wrapping it. Without that rule a viewer would open a
session that opens a viewer, forever.

**Register the exe that ran `enable`,** unless it is winget's copy, in which
case register winget's link: the versioned package directory changes on every
upgrade. A source build must not silently register an older installed wmux.

## Other gotchas

**pwsh prints no colour when `NO_COLOR` is set**, and some environments set it
(Claude Code does). The e2e helper removes it from the server's environment;
any colour test that spawns pwsh itself must do the same.

**In PowerShell, setting a field of a nested struct mutates a copy.**
`$rec.Key.bKeyDown = 1` on an `INPUT_RECORD` silently does nothing. Build
Win32 structs in C# (`Add-Type`) when prototyping from PowerShell.

## Testing

Unit tests live beside the code. The end-to-end tests in `tests/e2e.rs` spawn
real server processes, real ConPTYs, and real `pwsh` instances, then assert on
the *rendered* screen rather than the raw byte stream — ConPTY interleaves
cursor movement with echoed characters, so substring-matching raw output is
unreliable.

Any change to attach, detach, or the repaint path needs an e2e test. That is
the behaviour the tool exists for.

## Branch and PR policy (release-please)

**Never commit directly to `main`.** This repo uses release-please to bump
`Cargo.toml`'s version and generate `CHANGELOG.md` from merged PR titles.

1. `git checkout -b <type>/<slug>`
2. Commit, then `gh pr create --base main --title "<type>: <description>"`
3. Squash-merge; GitHub uses the PR title as the commit subject.
4. Release-please opens a release PR and keeps it up to date as changes
   merge. Merging it tags and publishes.

### The release PR is merged by hand

**Never merge the release PR automatically, and never enable auto-merge on
it** (decided 2026-12-13). Each release opens a winget pull request that
closes the one before it, and winget takes hours to validate one: with a
release per merged change, none stayed open long enough to be validated.
The maintainer merges the release PR when a batch of changes is worth a
winget update; ask before merging it.

`release.yml` needs the **`RELEASE_PLEASE_TOKEN` secret**, a PAT (fine-grained:
Contents and Pull requests read/write on this repo; or classic `public_repo`).
Events made with `GITHUB_TOKEN` never trigger workflows, so without a PAT CI
never runs on the release PR and merging it never triggers the tag/publish run.

PR titles must follow [Conventional Commits](https://www.conventionalcommits.org/):

| Type | Bump |
|---|---|
| `feat` | minor (pre-1.0: minor, via `bump-minor-pre-major`) |
| `fix`, `perf`, `refactor` | patch |
| `feat!` / `BREAKING CHANGE:` footer | major |
| `docs`, `chore`, `ci`, `test`, `build` | none |

Imperative mood, under 72 characters. A title that does not match the grammar
is silently ignored by release-please.

## Release and winget

`.github/workflows/release.yml` runs release-please, builds `x64` and `arm64`
zips, attaches them to the GitHub release, and submits a winget manifest update.

**A release is the latest only once winget has validated it:**

1. release-please creates the release as a **draft** (`"draft": true` and
   `"force-tag-creation": true` in `release-please-config.json`, so the tag
   exists for the build). The build attaches the zips to the draft.
2. The `winget` job publishes it as a **prerelease, not latest**, opens the
   winget PR, and `scripts/Register-WingetPullRequest.ps1` puts the PR link at
   the top of the notes (`<!-- winget: pending <url> -->` plus a readable line).
   It also closes this package's older open winget PRs as superseded and marks
   their releases so; one version waits on winget at a time.
3. `.github/workflows/winget-status.yml` runs hourly and
   `scripts/Sync-WingetPullRequest.ps1` follows each waiting PR: the
   `Validation-Completed` label makes the release the latest (`validated`),
   the merge records `published`, a close without merge records `closed`.

It cannot wait as a true draft: winget validation downloads the zips from the
release's tag URL, which is 404 for everyone while the release is a draft.
Without `WINGET_TOKEN` the job publishes the draft as the latest directly.
Run the status sync by hand with `gh workflow run winget-status.yml`.

Publishing uses [WinGet Releaser](https://github.com/vedantmgoyal9/winget-releaser),
the community-standard action that generates most winget-pkgs PRs. It handles
forking, branching, the manifest edit, and the upstream PR.

**It can only *update* an existing package.** At least one version must already
be in `microsoft/winget-pkgs`, so the first submission is manual:

```powershell
winget install Microsoft.WingetCreate
wingetcreate new https://github.com/shoji-labs/wmux/releases/download/v0.3.1/wmux-0.3.1-x64.zip
```

Identifier is `HomeOps.wmux`. wmux ships a **portable zip**, so the manifest is
`InstallerType: zip` with `NestedInstallerType: portable` and a
`PortableCommandAlias` of `wmux`. The zip also holds `tmux.exe`, a small
program (`tmux/`, its own crate) that starts the `wmux.exe` beside it with
the same arguments and returns its exit code; a file, not only an alias,
because a `PortableCommandAlias` is lost when winget cannot make links and
adds the package directory to `PATH` instead. It is listed as a second
nested file with the alias `tmux`. WinGet Releaser copies the previous version's
`NestedInstallerFiles`, which named only `wmux.exe`, so the release job runs
`scripts/Set-WingetCommandAlias.ps1` after it: that commits the full list to
the pull request's branch. Both exes must exit 0 when run with no arguments,
because winget's validator runs every listed file that way.

Two settings that are easy to get wrong:

- **`installers-regex` must be widened.** The action defaults to
  `.(exe|msi|msix|appx)(bundle){0,1}$`, which never matches a zip, so the job
  silently finds no installers. wmux sets `'\.zip$'`.
- **`token` must be a *classic* PAT with `public_repo`.** Fine-grained tokens
  do not work — see winget-releaser issue #172. Set it as the `WINGET_TOKEN`
  secret; the job skips with a warning when it is absent so a release never
  fails just because publishing is not configured.

**`WINGET_FORK_USER` is required** (repository *variable*, currently
`ocalvo`). winget-releaser does not fall back to the token owner: when it is
unset the action receives an empty string and fails with "Could not resolve to
a Repository with the name '/winget-pkgs'". Releases up to 0.4.0 hit this.

**The fork sync needs the `workflow` scope.** The action merges upstream into
`ocalvo/winget-pkgs` first, and upstream changes its own workflow files, so a
PAT without `workflow` fails with "Status 422: refusing to allow a Personal
Access Token to create or update workflow". Either give `WINGET_TOKEN` the
`workflow` scope, or sync the fork by hand before re-running the job:
`gh repo sync ocalvo/winget-pkgs --source microsoft/winget-pkgs --branch master`.

**Signing is not required by winget**, and unsigned portable packages are
accepted. It does matter for the install experience: unsigned binaries trigger
SmartScreen, and machines with Smart App Control enforced will refuse to run
them outright.

## Code signing

The release workflow signs `wmux.exe` with **Azure Artifact Signing** (renamed
from Trusted Signing in January 2026) using `Azure/artifact-signing-action@v2`.

The step is skipped unless all four secrets are present, so a release never
fails because signing is unconfigured:

| Name | Kind | Example |
|---|---|---|
| `AZURE_SIGNING_TENANT_ID` | secret | Entra tenant (directory) ID |
| `AZURE_SIGNING_CLIENT_ID` | secret | App registration client ID |
| `AZURE_SIGNING_CLIENT_SECRET` | secret | App registration secret |
| `AZURE_SIGNING_ACCOUNT_NAME` | secret | Signing account name |
| `AZURE_SIGNING_ENDPOINT` | variable | `https://eus.codesigning.azure.net/` |
| `AZURE_SIGNING_PROFILE_NAME` | variable | Certificate profile name |

The endpoint is **region specific** and must match the region the signing
account was created in, or signing fails with an unhelpful error.

**Sign the exe, not the zip.** The signature has to travel with the binary the
user actually runs; signing the archive leaves the extracted executable
unsigned and still untrusted. The workflow signs before `Compress-Archive` and
then asserts `Get-AuthenticodeSignature` returns `Valid`, failing the release
rather than publishing something silently unsigned.

**Signing does not clear an existing Defender `!ml` detection.** It builds
SmartScreen reputation going forward. A live false positive still needs a
report at https://www.microsoft.com/en-us/wdsi/filesubmission.

Individual developers are eligible for Artifact Signing; the old requirement
for three years of company trading history was dropped. Identity validation
needs a government photo ID and a matching selfie.

## macOS and Linux

wmux builds and runs its server on macOS and Linux (started 2026-12-17,
branch `feat/unix-support`). Sessions, `ls`, `send-keys`, `capture-pane`,
`kill-*` and `attach` work on a Mac. `attach` uses ShojiTty's
`ConsoleRelay`, on Unix since ShojiTty 0.24.0. ShojiTty has no
Windows-only API: what wmux needs from the terminal is added there for
every system, never worked around in wmux.

**Never assume Windows.** A default, a path, a help text or a guard such
as `OperatingSystem.IsWindows()` that holds only there is a bug.

- **Layout.** Platform code lives in `src/windows/` and `src/unix/`,
  as `crate::platform`; never inline in shared code.
- **Transport.** `unix/pipe.rs` gives named pipes' API over Unix domain
  sockets in `$TMUX_TMPDIR` (or `/tmp`) `/wmux-<uid>/`, a directory only
  the user can enter; a name owned by another user is refused. The uid
  plays the SID's part in every name. Not `$TMPDIR`: on macOS it is too
  long for the 104 bytes a socket address holds.
- **A socket's file outlives its server**, where a pipe goes with its
  last handle. Discovery (`platform::user::answers`) counts a name only when a
  connection to it succeeds, and `bind` takes over a name nobody answers
  on. Connecting is harmless here: the Windows rule against probing a
  pipe does not apply to a socket.
- **The server is started with `setsid`**, as tmux's is: no controlling
  terminal, so closing the terminal sends it no `SIGHUP`.
- **The default shell is tmux's**: `WMUX_SHELL`, `SHELL`, `/bin/sh`.
  The log (`WMUX_LOG`) is `~/Library/Logs/wmux` on macOS,
  `/wmux` on Linux. `run` types PowerShell, so it needs
  pwsh in the pane; when it times out in a pane started with another
  shell, its error says so (`run::started_without_powershell`).
- **Releases** attach `wmux-<ver>-{macos,linux}-{x64,arm64}.tar.gz`:
  `wmux` and the panes library, no `tmux` program (these systems have
  tmux's own). Intel macOS is cross-compiled on the Apple Silicon runner;
  each Linux architecture builds on its own runner (NativeAOT needs the
  target's system libraries). CI builds all four.
- **`--legacy` and the default-terminal handoff are Windows-only.**
  `unix/legacy.rs` stands in for `windows/legacy.rs`: its `Legacy` has no
  values, so the server's `Backend::Legacy` arms compile and never run.
- **`build.rs` publishes `wmux-panes.dylib` / `.so`** with NativeAOT for
  `osx-*` / `linux-*`; `unix/library.rs` loads it with `dlopen`.

**pwsh's prompt is not readiness on Unix.** Keys that arrive before
PSReadLine puts the terminal in raw mode have their Enter turned into a
line feed (`ICRNL`), which PSReadLine takes as a second line of the same
command: it never runs. Windows queues keys as records, so it never shows
there. The e2e tests wait with `wait_for_pwsh`, which runs a probe. The
e2e tests' idle program is `IDLE` (`cmd.exe` / `sh`); never write
`cmd.exe` or cmd syntax into a test that is not Windows-only.

Test on the Mac with `ssh mac` (its login shell is pwsh): copy the tree to
`/tmp/wmux-unix` and build with `CARGO_TARGET_DIR=/tmp/wmux-target`. Copy
with `tar` over ssh, not `scp`: Windows scp fails on OneDrive's reparse
points and leaves directories unwritable. Run the tests with
`$env:SHELL="/bin/zsh"`: CI's runners have bash or zsh, and a pwsh
`SHELL` hides a test that runs PowerShell through the default shell
(`run-shell`, `if-shell`); write those with `echo`, which every shell has.

## ARM64

Releases ship `wmux-<ver>-x64.zip` and `wmux-<ver>-arm64.zip`. Both are built
on the x64 runner: ARM64 is a cross-compile to `aarch64-pc-windows-msvc`, and
the hosted Visual Studio already has the ARM64 MSVC tools. The build job reads
each exe's PE `Machine` field (`0x8664` / `0xAA64`) and fails rather than ship
an x64 binary in the arm64 zip. The `x64` / `arm64` suffix in the zip name is
what winget-releaser uses to label each installer's architecture.

CI's `Build and test (ARM64)` job runs the unit and e2e suites natively on a
`windows-11-arm` runner, since a cross-compile proves only that it builds.

Locally: `rustup target add aarch64-pc-windows-msvc`, then
`cargo build --release --target aarch64-pc-windows-msvc`. It needs the VS
"MSVC ARM64 build tools" component; Visual Studio Enterprise has it by default.

---
*Last garbage-collected: 2026-08-02*
