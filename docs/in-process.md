# Running wmux's commands in process

wmux's tmux commands can run inside another program, PowerShell first: a
cmdlet calls a native library instead of starting `wmux.exe` and reading its
output back. This page is the design; the pieces land one PR at a time (see
[Order](#order)).

## What runs where

```text
commands.spec ──build/commands.rs──┬─> Rust: each command's struct, parse, to_words, Handler
                                   └─> C#:   each supported command's cmdlet (declarations only)

wmux crate (rlib) ── exec::execute(words, &Context, &mut dyn Output), attach streams
   ├── wmux.exe     links it; prints what Output receives, attaches, exits
   └── wmuxcore     (cdylib, crate ffi/) wraps it in a C ABI
         └── ShojiLabs.Wmux (NuGet, built by an MSBuild project)
               cmdlets + TmuxCmdlet base class + attributes + typed results
               the wmux:\ provider (sessions > windows > panes)
               WmuxAttachment (a session's terminal stream, for a ShojiTty control)
               wmux, the server and its UI library, for every runtime
               ├── PwrTmux   installs wmux and tmux; exports the cmdlets and the drive
               └── VTree     browses wmux:\; attaches in a ShojiTty view and detaches back to the tree
```

- **Only the client side runs in process.** Sessions live in the wmux server
  and must outlive whoever started them. `new-session` still starts
  `wmux server` from the `wmux` executable, which the package ships beside
  the library.
- **The package is how wmux ships everywhere.** winget covers Windows only;
  the package carries `wmux`, the server's UI library and `wmuxcore` for
  every runtime, and PwrTmux puts `wmux` and `tmux` on PATH. Where another
  wmux runs the same socket (a winget install), the protocol check turns the
  clash into an error that says so, and PwrTmux warns at import when a
  different `wmux` comes first on PATH.
- **Attaching in process is a stream, not the executable's terminal relay.**
  `execute` cannot attach: in process, `attach-session`, and `new-session`
  without `-d`, fail with an error naming the command to run. A host with a
  UI of its own attaches through the streaming calls instead
  ([below](#attaching-in-process)): VTree runs ShojiTty as a managed library
  inside PowerShell already, so a session shows in a ShojiTty terminal
  control in VTree's window, and detaching returns to the tree. The server's
  NativeAOT UI library never loads inside PowerShell.
- **The executable does not load the library.** It links the same Rust code;
  parity comes from both calling `exec::execute`. Rust has no stable ABI
  between a program and a Rust DLL, and a DLL loaded from beside an
  executable is a pattern antivirus heuristics flag.
- **The library is its own crate** (`ffi/`, a Cargo workspace member), so
  `wmuxcore.dll` never collides with `wmux.exe`'s `wmux.pdb`.

## The library entry point (`src/exec.rs`)

```rust
pub struct Context {
    pub socket: Option<String>,   // -L; None: the build's default
    pub session: Option<String>,  // the session a command with no -t acts on
    pub pane: Option<u32>,        // the pane it runs in
    pub directory: PathBuf,       // where new programs start: the caller's location
    pub program: PathBuf,         // the wmux executable that starts servers
    pub cancel: Cancel,
}

pub trait Output {
    fn text(&mut self, text: &str);                          // show-buffer, capture-pane, list-commands
    fn row(&mut self, format: &str, variables: &Variables);  // one listed session, window, pane, buffer
    fn attach(&mut self, session: &str) -> Result<()>;       // only the executable can
    fn input(&mut self) -> Result<String>;                   // load-buffer -
}

pub fn execute(words: &[String], context: &Context, output: &mut dyn Output) -> Handled;
```

The context reaches the requests explicitly: `Context::client()` is a
`client::Client` (a `session::Server`, the session and pane, the `Cancel`),
and every request is one of its methods. Nothing below `execute` reads the
environment; `Client::from_environment()` is what the executable uses.

`execute` never prints, exits, changes the current directory, sets an
environment variable or reads stdin: inside PowerShell each of those belongs
to the whole process. What it needs from the process comes in `Context`
(`Context::from_process()` builds it for the executable); what it produces
goes to `Output`. A listing gives `row` the format and the variables: the
executable prints the expanded format; the library hands over the variables,
which become objects.

`run-shell -C` and `if-shell` run their tmux commands through `execute`
again, with the target's session and pane in the context, instead of starting
`current_exe()` (inside PowerShell, that is pwsh).

## Protocol version

`protocol::PROTOCOL` goes up with any change to a message's encoding, and a
server answers `ClientMsg::Version` with it (an older server closes the
connection, and counts as 0). A mismatch does not refuse a request: wmux
already reads older servers' replies so that running sessions survive an
upgrade. When a request fails, the client asks the server's protocol and,
if it differs, says so: "the running wmux server speaks protocol 0 and this
wmux 1: `wmux kill-server` restarts it, ending its sessions". A server of
the same wmux costs nothing extra. `client::server_protocol` is what
`wmuxcore` reports, so a host can check before it relies on the server.

## Cancellation

`Cancel` is shared with whoever may cancel: the C ABI's `wmux_call_cancel`,
a cmdlet's `StopProcessing`, a `CancellationToken`. Cancelling:

- interrupts a blocking pipe or socket read (`CancelIoEx` on Windows,
  `shutdown` on Unix): `wait-for`, waiting for a session to start;
- kills a foreground child (`run-shell`, `if-shell`), whose output is the
  command's output rather than the console's;
- stops before the next command of a `;` list.

A cancelled call returns `CommandError::Cancelled`.

## The C ABI (`ffi/`)

Narrow on purpose: a new command changes the spec, never the ABI.

```c
uint32_t    wmux_abi_version(void);
const char* wmux_version(void);            // wmux::VERSION
uint32_t    wmux_protocol_version(void);
WmuxCall*   wmux_call_new(void);
void        wmux_call_cancel(WmuxCall*);   // from any thread
void        wmux_call_free(WmuxCall*);
int32_t     wmux_execute(WmuxCall*, const WmuxContext*,
                         const WmuxString* words, size_t count,
                         const WmuxSink* sink, void* state);
```

### Attaching in process

```c
WmuxAttach* wmux_attach_open(const WmuxContext*, WmuxString target,
                             uint16_t cols, uint16_t rows,
                             const WmuxAttachSink* sink, void* state);
int32_t     wmux_attach_input(const WmuxAttach*, const uint8_t*, size_t);
int32_t     wmux_attach_resize(const WmuxAttach*, uint16_t cols, uint16_t rows);
void        wmux_attach_detach(WmuxAttach*);   // the session keeps running
```

The client's attach protocol without the terminal (`client::Attachment`):
the session's UI draws, the host shows the bytes and sends the keys.
`WmuxAttachSink` has two callbacks, called on a thread of the attachment's:
`output` (the whole screen first, then what changes) and `ended`, once:
detached, exited with a code, or refused with a reason. `wmux_attach_open`
returns null when it cannot attach, after `ended` has said why.
`wmux_attach_detach` frees the attachment and returns once no callback will
come, so a host never calls it from one, and calls it after a session ended
too. In C#, `WmuxAttachment` wraps it for a ShojiTty terminal control; the
control lives in ShojiTty, so wmux's own client and VTree draw a session
with the same code.

Strings are UTF-8 with a length. `WmuxContext` holds the socket, session,
pane (negative: none), directory and wmux program; an empty string is not
given. `WmuxSink` holds the `text`, `row` (the line its format makes, and
the variables as names and values) and `error` callbacks, any of which may
be null; `error` comes once, before a call that did not finish returns.
`ffi/include/wmuxcore.h` declares it all for C, and `ffi/tests/abi.rs`
calls the exports the way a host does. The result is 0 done, 1 failed,
2 unsupported, 3 cancelled, 4 panicked. Every export runs under
`catch_unwind`: a Rust panic must not take PowerShell down.

## The C# package (`dotnet/`)

`build/commands.rs` emits C# as well as Rust: `cargo run -p wmux-codegen --
csharp <out>`, run by an incremental MSBuild target (inputs: the spec and the
generator; output: `Commands.g.cs` in the intermediate directory). The
generated classes are declarations; the behaviour lives in a hand-written base
class that reads the attributes.

```csharp
[Cmdlet(VerbsCommon.Split, "TmuxWindow"), OutputType(typeof(TmuxPane))]
[TmuxCommand("split-window", Alias = "splitw")]
public sealed partial class SplitTmuxWindowCommand : TmuxCmdlet
{
    [Parameter, TmuxFlag('h')] public SwitchParameter Horizontal { get; set; }
    [Parameter, TmuxFlag('l')] public string? Size { get; set; }
    [Parameter(ValueFromPipelineByPropertyName = true), TmuxFlag('t'), Alias("PaneId")]
    public string? Target { get; set; }
    [Parameter(Position = 0, ValueFromRemainingArguments = true), TmuxArgument("shell-command")]
    public string[]? Command { get; set; }
}
```

- **`TmuxCmdlet`** builds the words from the attributes (read once per type),
  calls `wmux_execute` with a context taken from the runspace (`$PWD`, `-L`,
  `WMUX_SESSION`, `TMUX_PANE`), writes rows as the command's output type and
  text as strings, turns failures into `ErrorRecord`s, and cancels from
  `StopProcessing`. `WmuxClient.ExecuteAsync(words, CancellationToken)` is
  the same call for C# callers.
- **Version check** at first use: the library's `wmux_abi_version` must be
  the one the assembly was built for (`[assembly: WmuxAbi(n)]`).
- **Names:** each spec entry gets a `cmdlet:` line, because tmux names do not
  map to PowerShell's approved verbs mechanically (`list-panes` is
  `Get-TmuxPane`, `kill-pane` is `Remove-TmuxPane`). Only commands wmux
  runs get a cmdlet; the spec marks them `supported`. Each cmdlet also has
  its tmux name as an alias (`list-panes`, `split-window`).
- **Results:** `TmuxSession`, `TmuxWindow`, `TmuxPane` and `TmuxBuffer`, built
  from a row's variables, carry the ids the next cmdlet binds by property
  name (`Get-TmuxPane | Remove-TmuxPane`). The spec's `output:` line names
  the type. The format variables and the types' properties come from one
  table, so they cannot drift.
- **The `wmux:\` drive:** a navigation provider in the same assembly.
  Sessions hold windows, windows hold panes, each item the same object the
  cmdlets return; `Remove-Item` kills and `Rename-Item` renames. VTree
  browses it like any drive, with a viewer entry that attaches.
- **Packaging:** `dotnet pack` on the SDK-style project, no nuspec. The
  project packs `wmuxcore` and the `wmux` executable of each runtime CI built
  under `runtimes/<rid>/native/` (win-x64, win-arm64, linux-x64, linux-arm64,
  osx-arm64, osx-x64). It targets net10.0, PowerShell 7.6's runtime, with
  `System.Management.Automation` as a private reference; versions live in
  `Directory.Packages.props`.
- **Loading:** Windows locks a loaded DLL, and every PowerShell that used a
  cmdlet holds `wmuxcore`. PwrTmux loads it from a folder named by its
  version, so an update installs beside the copy in use instead of failing.

## Order

1. `exec::execute`, `Context` and `Output`; the executable calls it (#117).
2. The protocol version request and check.
3. Cancellation, and the context passed to `client` explicitly.
4. `ffi/`: `wmuxcore` with `execute`, tested through the C interface on all
   three systems.
5. Streaming attach in `wmuxcore`.
6. The spec's `cmdlet:`, `output:` and `supported` entries, the variables
   table, and the C# emitter.
7. `ShojiLabs.Wmux`: cmdlets, the `wmux:\` provider, `WmuxAttachment`, the
   server and its UI library for every runtime; CI packs and publishes it.
8. PwrTmux uses it, and installs `wmux` and `tmux`.
9. VTree: the `wmux:\` viewer entry, and attaching in a ShojiTty view.
