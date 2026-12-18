# wmux

Terminal session persistence for Windows, macOS and Linux. Start a session,
detach, close the window, reattach later — the shell and everything running
in it keep going.

```powershell
wmux new -s build          # create a session and attach
# ... start a long build ...
# press Ctrl-B then d       -> detached, build keeps running
wmux ls                    # see it running
wmux attach build          # pick up exactly where you left off
```

## Why this exists

Windows has never had a terminal multiplexer, for a reason that stopped being
true in 2018. The classic console was not a byte stream — programs poked
characters into a screen buffer through the Console API, so there was no stream
for a multiplexer to sit in the middle of. **ConPTY** (Windows 10 1809) changed
that, and everything wmux needs has been shipping since.

wmux uses it directly:

```
  wmux new ──spawns──> wmux server        (DETACHED_PROCESS: no console at all)
                            │
                            ├── ConPTY ──────> pwsh.exe
                            ├── wmux-panes.dll (ShojiTty: each pane's screen, drawing, keys)
                            └── named pipe ──< wmux attach   (any terminal)
```

The server holds no console, so when you close the window that started it, the
`CTRL_CLOSE_EVENT` conhost sends to that console never reaches the server. That
is the entire trick.

## wmux and tmux on Windows

tmux is a Unix program. On Windows it runs in WSL, or on a POSIX layer such
as MSYS2 or Cygwin, and the Windows programs in its panes are reached through
that layer. wmux is native:

| | wmux | tmux in WSL | tmux in MSYS2 / Cygwin |
|---|---|---|---|
| A pane runs a Windows program in | its own ConPTY, as Windows Terminal does | a Linux pty, through WSL interop | the POSIX layer's pty, ConPTY in recent versions |
| Programs that refuse a pseudoconsole (ZTreeWin) | `--legacy`: a real, hidden console | no | no |
| Sessions outlive | the window and the SSH connection | the window, until WSL shuts down | the window |
| Install | `winget install HomeOps.wmux` | a Linux distribution | MSYS2 or Cygwin |
| Programs that call it `tmux` | `tmux.exe` ships beside `wmux.exe` | yes | yes |
| Commands as PowerShell objects | `wmux run` | no | no |
| The terminal Windows opens a console in | `wmux default-host` | no | no |
| Screen as JSON with colours | `capture --format json` | no | no |
| What the key after the prefix does | a menu by the cursor, as you type, your own bindings first | `Ctrl-B ?`: a list of every binding | the same |
| Your `.tmux.conf` | read as it is: prefix, `bind`, `unbind`, `source-file` | yes | yes |

What wmux does not have yet, and is next: the options beyond the prefix and `display-panes-time` (`status-*`,
`base-index`), which a `.tmux.conf` may set but wmux does not apply yet.
The mouse already selects, copies, pastes, scrolls back and drags borders.

### Speed

`examples/console_io_bench.rs` measures it the way a person at the terminal
feels it. It is the terminal: it runs the client in a pseudoconsole of its
own, types into it and times what comes back, with the same program in the
session each time, run directly, in wmux, and in tmux 3.4 in WSL.

```powershell
cargo build --release
cargo run --release --example console_io_bench -- --keys 300 --burst-lines 50000
```

On a 120x40 terminal, release builds, three runs (2026-12-17):

| | Attach | A key back on screen, median | 95th percentile | 5 MB of output |
|---|---|---|---|---|
| The program, no multiplexer | 12-14 ms | 6.2-6.5 ms | 8 ms | 19-26 MB/s |
| wmux | 30-36 ms | 7.0-7.1 ms | 24 ms | 22-24 MB/s |
| tmux in WSL, a Windows program | 84-90 ms | 6.6 ms | 23 ms | 17-18 MB/s |
| tmux in WSL, a Linux program | 105-112 ms | 6.2-6.5 ms | 8 ms | 19-21 MB/s |

wmux attaches about three times faster than tmux, and a burst of output gets
through a quarter faster: like tmux, it draws what scrolls past within a
frame from its copy of the screen, once a frame, rather than line by line. A
keystroke comes back within half a millisecond of tmux's. The slow 5% of
keystrokes take about 23 ms whenever the program is a Windows one, in tmux
too: that is the pseudoconsole's, not the multiplexer's.

## Install

```powershell
winget install HomeOps.wmux
```

Native builds exist for x64 and ARM64 Windows; winget picks the right one.
They are also attached to each [GitHub release](https://github.com/shoji-labs/wmux/releases)
as `wmux-<version>-x64.zip` and `wmux-<version>-arm64.zip`.

### macOS and Linux

Each [GitHub release](https://github.com/shoji-labs/wmux/releases) has
`wmux-<version>-macos-arm64.tar.gz`, `-macos-x64`, `-linux-x64` and
`-linux-arm64`: `wmux` and the library that draws its panes
(`wmux-panes.dylib` or `.so`), which must stay beside it.

```sh
tar -xzf wmux-<version>-macos-arm64.tar.gz
sudo mv wmux-<version>-macos-arm64 /opt/wmux && sudo ln -s /opt/wmux/wmux /usr/local/bin/wmux
# macOS: the builds are not notarised, so clear the download's quarantine
xattr -dr com.apple.quarantine /opt/wmux
```

The Linux builds need glibc 2.39 or later (Ubuntu 24.04, Debian 13,
Fedora 40). A session runs `$SHELL`, as tmux's do; `wmux run` needs
PowerShell in the session (`wmux new -s ps pwsh`). `--legacy` and
`default-host` are Windows' alone.

### From source

Rust 1.77+ and the .NET 10 SDK, which compiles the panes library:

```powershell
cargo build --release
# ARM64 from an x64 machine (needs the VS "MSVC ARM64 build tools"):
rustup target add aarch64-pc-windows-msvc
cargo build --release --target aarch64-pc-windows-msvc
```

## Usage

| Command | What it does |
|---|---|
| `wmux new` | Create a session (auto-named) and attach |
| `wmux new -s NAME` | Create a named session and attach |
| `wmux new -d -s NAME` | Create it but stay detached (a 200x60 screen unless `-x`/`-y` say otherwise) |
| `wmux new -s NAME -x 132 -y 43` | Create it at an explicit size |
| `wmux new -s NAME -- pwsh -NoProfile` | Run a specific program |
| `wmux new -d -s NAME --legacy -- prog.exe` | Host a classic console program in a real, hidden console |
| `wmux ls` | List running sessions |
| `wmux attach [NAME]` | Attach; NAME is optional if only one exists |
| `wmux run -t NAME <cmd>` | Run a PowerShell command, get its result as CLIXML/JSON/text |
| `wmux send -t NAME <text>` | Type raw keystrokes into a session without attaching |
| `wmux key -t NAME F1 Alt-F10 Down` | Press named keys without attaching |
| `wmux capture -t NAME` | Print the session's visible screen as plain text |
| `wmux capture -t NAME --format json -S 500` | The screen with per-cell colours, plus scrollback |
| `wmux resize -t NAME -x 160 -y 50` | Resize a session without attaching |
| `wmux kill NAME` | Terminate a session and its child |

### Keys

tmux bindings, so muscle memory carries over. And what tmux does not have:
after `Ctrl-B`, a menu opens by the cursor listing what the next key does,
each command's key marked in its name (`Create window`, `Space Next
layout`), those that would do nothing here dimmed. Press the key as usual,
or click the entry; keys that come in a set (`Alt-1` to `Alt-5`, the
arrows) are one entry that opens to list them. `Esc` puts the menu away.

| Keys | Action |
|---|---|
| `Ctrl-B` `d` | Detach |
| `Ctrl-B` `Ctrl-B` | Send a literal Ctrl-B to the session |
| `Ctrl-B` `c` | Open a new window |
| `Ctrl-B` `n` / `p` | Next / previous window |
| `Ctrl-B` `l` | The window that was current before |
| `Ctrl-B` `0`–`9` | The window with that index |
| `Ctrl-B` `%` / `"` | Split the pane: a new one beside it / below it |
| `Ctrl-B` `o` / `;` | The next pane / the pane that was active before |
| `Ctrl-B` `[` | Copy mode: arrows or `hjkl`, `w`/`b`/`e` by words, `PgUp`/`PgDn`, `g`/`G`, `0`/`$`; `/` and `?` search down and up, `n`/`N` again; `Space` or `v` selects, `r` a rectangle; `Enter` or `y` copies to the clipboard; `q` or `Esc` leaves |
| `Ctrl-B` `]` | Paste the text copied last (copy mode or a mouse selection) into the pane |
| `Ctrl-B` `=` | Choose one of the last 50 copies from a menu and paste it |
| `Ctrl-B` `q` | Number the panes; a number makes its pane active (`display-panes`) |
| `Ctrl-B` arrow | The pane in that direction |
| `Ctrl-B` `Ctrl`-arrow / `Alt`-arrow | Resize the pane by 1 / 5 cells |
| `Ctrl-B` `z` | Zoom: the pane has the whole window, until `z` again or another pane is chosen (`Z` on the status line) |
| `Ctrl-B` `{` / `}` | Swap the pane with the one before / after it |
| `Ctrl-B` `Ctrl-O` / `Alt-O` | Rotate the window's panes one place up / down |
| `Ctrl-B` `Space` | Lay the panes out as the next preset layout |
| `Ctrl-B` `Alt-1` ... `Alt-5` | even-horizontal, even-vertical, main-horizontal, main-vertical, tiled |
| `Ctrl-B` `x` / `&` | Kill the pane / the window, after asking: `y`, or `n` and `Esc` to keep it |

The mouse works as in tmux with `mouse on`: a click makes a pane active or,
on the status line, a window current; dragging a border resizes; the wheel
scrolls back through the pane's history (`[rows back/history]` at its top
right); dragging selects text and copies it. The right button opens tmux's pane
menu (split, swap, zoom, next layout, kill), with Paste first when the
clipboard holds text.

Or, without touching the keyboard at all:

```powershell
wmux detach          # from inside the session
wmux detach build    # from any other terminal
```

PSReadLine binds `Ctrl-B` to backward-char, which is the same tradeoff tmux
users already live with. To rebind, as in tmux:

```tmux
# ~/.tmux.conf, or ~/.wmux.conf to keep wmux's apart
set -g prefix C-a
unbind C-b
bind C-a send-prefix
bind | split-window -h
bind - split-window -v
bind -n M-z resize-pane -Z          # Alt-Z alone, no prefix
bind r source-file ~/.tmux.conf     # reload
```

### Configuration

A server reads one file when it starts, as tmux's does: `wmux -f FILE` (or
`WMUX_CONFIG`), else the first of `~/.wmux.conf`, `~/.tmux.conf` and
`~/.config/tmux/tmux.conf`. It is written as tmux's is (comments, quotes,
`\\` at the end of a line, `\\;` between the commands of one binding) and
holds tmux's commands:

| Command | Effect |
|---|---|
| `set -g prefix KEY` | The prefix key: `C-a`, `C-Space`, `M-a`, `F12` |
| `bind [-n] [-T table] KEY COMMAND` | The key after the prefix, or on its own with `-n`, runs the command; it replaces wmux's binding of the key |
| `unbind [-a] [-n] KEY` | The key no longer does anything; `-a` unbinds every key of the table |
| `source-file [-q] FILE` | Reads another file, or the same one again into a running server |
| `bind x confirm-before -p "kill-pane #P? (y/n)" kill-pane` | A binding that asks first, in a menu by the cursor |
| `set -g display-panes-time MS` | How long `Ctrl-B q` shows the pane numbers (1000) |
| `set -g status off` | No status line; the window takes its row |
| `set -g status-position top` | The status line at the top |
| `set -g status-left '[#S] '`, `set -g status-right '#{=21:pane_title} %H:%M'` | The status line's ends, with tmux's formats and `strftime` codes, cut to `status-left-length` (10) and `status-right-length` (40); `#[...]` style markers are left out for now |
| `set -g message-style "fg=white,bg=red"`, `set -g display-time 2000` | The colours of a message on the status line (`display-message`, `run-shell` in a binding), and how long it stays |
| `set -g status-style "fg=white,bg=colour235,bold"` | The status line's colours, as tmux writes them (`status-bg` and `status-fg` too): names, `brightred`, `colour123`, `#1e90ff` |
| `set -g OPTION VALUE` | Any other option: kept, not applied yet, and no complaint |

Your bindings come first in the `Ctrl-B` menu, with the command they run.
The same commands run from the command line against the running server
(`wmux bind-key | split-window -h`, `wmux source-file ~/.tmux.conf`) and
from a binding. A line wmux cannot run is logged (`WMUX_LOG`) and the rest
of the file still applies. `WMUX_PREFIX` (`^A`) still sets the prefix
when no file does.

### Named keys

`wmux send` types text; `wmux key` presses keys that text cannot express:

```powershell
wmux key -t ztw F1            # function keys F1-F24
wmux key -t ztw Alt-F10 C-x   # modifiers: Ctrl-/C-, Alt-/M-, Shift-/S-
wmux key -t ztw Down Down PgDn Home Enter Esc Tab BSpace Ins Del
wmux key -t ztw q             # a single character is pressed literally
```

A ConPTY session receives the xterm escape sequence for each key; a
`--legacy` session receives a real key record (see below). Either way the
command returns once the session has consumed the keys.

### tmux command names

Programs written for tmux call it by its command names. wmux answers to the
ones it has an equivalent of, and ships as `tmux.exe` beside `wmux.exe`, so
such a program needs nothing more. `wmux list-commands` lists tmux's commands, and
`wmux <command> --help` describes one; a command wmux does not run yet says so.

```powershell
tmux new-session -d -s build 'pwsh -NoLogo'
tmux send-keys -t build 'cargo build' Enter
tmux capture-pane -p -t build
tmux has-session -t build
tmux kill-session -t build
```

| tmux | wmux |
|---|---|
| `new-session` | `new` (also takes `-c <directory>`) |
| `list-sessions [-F]` | `ls` |
| `list-windows [-t] [-a] [-F]` | the session's windows |
| `list-panes [-t] [-a] [-s] [-F]` | the window's panes |
| `attach-session -t` | `attach` |
| `kill-session -t` | `kill` |
| `kill-server` | ends every session and the server |
| `-L <name>` | a server of that name, with sessions of its own |
| `detach-client -s` | `detach` |
| `has-session -t` | exit code 0 when the session is running |
| `send-keys -t [-l]` | key names are pressed, anything else is typed |
| `capture-pane -p -t [-e] [-S]` | `capture` |
| `display-message [-p] [-d ms] [-t] <format>` | shows the format, expanded, on the status line of the session's clients for `display-time` (750 ms) or `-d`; prints it with `-p`, or when no client is attached |
| `new-window [-t] [-n] [-d] [-c] [-P] [-F]` | another window in the session |
| `select-window -t` | makes a window the current one |
| `next-window`, `previous-window`, `last-window` | step through the session's windows |
| `kill-window [-t]` | ends a window; the session ends with its last |
| `rename-window [-t] <name>` | names a window |
| `split-window [-h] [-v] [-b] [-d] [-l] [-c] [-t] [-P] [-F]` | divides a pane in two |
| `select-pane [-t] [-L] [-R] [-U] [-D] [-l]`, `last-pane` | makes a pane the active one |
| `kill-pane [-t]` | ends a pane; the window ends with its last |
| `resize-pane [-t] -L/-R/-U/-D [N]`, `resize-pane -Z` | moves the pane's border, or zooms the pane |
| `swap-pane [-t] [-U] [-D]` | trades the pane's place with the one before or after it |
| `rotate-window [-t] [-U] [-D]` | moves every pane of the window one place |
| `select-layout [-t] [-n] [-p] [layout]`, `next-layout`, `previous-layout` | lays the panes out as one of tmux's five presets |
| `set-buffer [-b] [-a] <data>` | sets a paste buffer: a new one (`buffer0`, `buffer1`, ...) or the one `-b` names |
| `show-buffer [-b]`, `save-buffer [-a] [-b] <path or ->` | prints a buffer, or writes it to a file |
| `load-buffer [-b] <path or ->` | sets a buffer from a file or standard input |
| `list-buffers [-F]` | the buffers, the newest first (`#{buffer_name}`, `#{buffer_size}`, `#{buffer_sample}`) |
| `delete-buffer [-b]` | deletes the newest buffer, or the one `-b` names |
| `run-shell [-b] [-C] [-t] <command>` | runs a command in the default shell (`WMUX_SHELL`, else PowerShell on Windows and `SHELL` elsewhere) with its `#{...}` formats expanded for the pane, and prints its output; `-C` runs a tmux command instead. In a key binding, the last line it writes shows on the status line |
| `if-shell [-F] [-t] <condition> <command> [<command>]` | runs the first tmux command when the condition succeeds (with `-F`, when the format is not empty or 0), the other when it fails |
| `wait-for [-S] [-L] [-U] <channel>` | waits until another command signals the channel (`-S`); `-L` and `-U` take and let go of its lock. A signal no one waited for wakes the next wait at once |
| `paste-buffer [-t] [-b] [-d]` | pastes a buffer into a pane, bracketed when its program asked for that; `-d` deletes it after |

A session sets `TMUX`, `TMUX_PANE`, `TERM_PROGRAM=tmux` and
`TERM_PROGRAM_VERSION` for the program it runs, as tmux does, which is how
tools decide they are inside tmux.

**One server** holds every session, as in tmux. The first `new` starts it and
it ends with its last session. It gives each session, window and pane an id
(`$1`, `@1`, `%1`) that no other has for as long as the server runs, and
`TMUX_PANE` is the pane's. A program gets the server's environment, which is
that of the shell that started the first session, and starts in the directory
of the command that asked for it. Programs hosted as the default terminal
are sessions of the same server, and so are `--legacy` sessions.

**Targets** (`-t`) are tmux's: `build`, `=build` for exactly that name, the
start of a name or a pattern (`bu*`) when only one session fits, and
`session:window.pane`. A window is named by its index, its name, the start
of its name or a pattern, its id, or a place: `^` and `$` for the first and
last, `!` for the one that was current before, `+` and `-` for the next and
previous. A pane is named by its index, its id, or a place: `!` for the one
that was active before, `+` and `-`, `{top-left}`, `{right}` and the like. A
part left out means the
current one, so `build:` is the current window of `build` and `:2` is window
2 of the session the command runs in; a window that is not there is refused
with tmux's own message, `can't find window: 7`. An id finds what it names
from anywhere: `-t %3` is the pane `%3`, whatever session holds it.

**Formats** are tmux's too: variables (`#{session_name}`, `#{window_name}`,
`#{pane_id}`, `#{pane_width}`, `#{pane_dead}` and their short forms `#S`,
`#W`, `#D`), conditionals (`#{?pane_dead,dead,alive}`), comparisons
(`#{==:#{pane_id},%0}`), patterns (`#{m:bu*,#S}`) and the string modifiers
`=N`, `b`, `d`, `l`, `n`, `pN`, `E` and `s/from/to/`.

```powershell
tmux display-message -p -t build '#{pane_id} #{pane_width}x#{pane_height}'
tmux list-panes -a -F '#{session_name}:#{window_index}.#{pane_index} #{pane_id}'
```

**Windows** are tmux's: a session holds several, each running a program of
its own, and an attached terminal shows the current one. `new-window` opens
one in the session the command runs in (or `-t`), at the lowest free index,
and makes it current unless `-d` is given. A window goes when its program
ends, and the session goes with its last window.

**Panes** are tmux's: `split-window` divides a pane in two, side by side
(`-h`) or one above the other, and starts a program in the new part; the
sizes are the ones tmux gives them. An attached terminal shows every pane of
the current window, with tmux's lines between them and the active pane's in
green, and what is typed goes to the active pane. Under them is tmux's status
line: the session, its windows, the active pane's title and the clock. A pane goes when its
program ends and leaves its space to the pane before it. The drawing is done
by `wmux-panes.dll`, which ships beside `wmux.exe`; without it a window has
one pane. A `--legacy` window cannot be split.

### Legacy console sessions

Some programs cannot run under a pseudoconsole. They were written against the
classic console API, and typically ask for their console window with
`GetConsoleWindow()`; a ConPTY has no real window, so they fail or draw nothing.
ZTreeWin is one, reporting "cannot get window handle".

`--legacy` gives such a program a real conhost, created with its window
hidden. wmux reads the screen straight from the console buffer and injects
input as key records, so everything the program does with the classic API
works exactly as it would on a desktop:

```powershell
wmux new -d -s ztw --legacy -- ZTW64.EXE /AUTO X:\src
wmux capture -t ztw --wait-for COMMANDS
wmux key -t ztw Down Down F1
wmux capture -t ztw --format json      # characters and colours
```

The console is sized *before* the program starts, since many legacy programs
read the size once at startup. A console window cannot be larger than the
monitor and font allow, so a requested size is clamped to that limit. Killing
the session kills the program's whole process tree. `wmux attach` is not
supported for legacy sessions yet.

### Colours and scrollback

`capture --format json` returns each row twice: as text, and as one console
attribute per cell, two hex digits each (background then foreground, in the
classic console palette). `1E` is bright yellow on blue; `70` is black on grey.

```json
{"cols":200,"rows":49,"history":0,"cursor":{"x":0,"y":48},
 "lines":[" X:\\src  ...", ...], "attrs":["1E1E1E...", ...]}
```

To *look* at a session instead, `--format ansi` redraws it in colour. It
starts with `CSI 8;rows;cols t` to ask the terminal for the session's size
(conhost honours it; Windows Terminal ignores it, so widen the window first):

```powershell
wmux capture -t ztw --format ansi | Write-Host
wmux capture -t ztw --format ansi > ztw.ans    # Get-Content -Raw ztw.ans | Write-Host
```

ConPTY sessions are mapped to the same 16 colours from the terminal model,
with 256-colour and RGB values rounded to the nearest. `-S N` prepends up to
`N` rows of scrollback; `history` says how many of the rows are scrollback.

### wmux as the default terminal

```powershell
wmux default-host enable            # console programs run invisibly in wmux sessions
wmux default-host enable --visible  # ...and are also shown in a window
wmux default-host status
wmux default-host disable           # put the previous default back
```

Once enabled, every console program started *without* a console (Start menu,
Explorer, Win+R, a shortcut) gets a wmux session named after it, such as
`cmd-4120`. Programs started from an existing terminal are not affected.

```text
> wmux ls
cmd-4120    120x30  detached   [default-host] C:\Windows\System32\cmd.exe
build-9932  120x30  exited 1   [default-host] build.cmd
```

A program that exits with code 0 disappears with its session. One that fails
stays in `wmux ls` as `exited N`, so `wmux attach build-9932` from any console
shows its last screen and exit code. `wmux kill` removes it.

`--visible` makes wmux a proxy: the program still runs in a wmux session, and
wmux opens a viewer on it through the terminal that was the default before
(or Windows Terminal Preview, then Windows Terminal, then a plain console
window). Closing that window leaves the session running.

This is the same setting as Settings › For developers › Terminal, which lists
only packaged apps, so wmux writes it directly; while enabled, Settings may show
the choice as unrecognised. It needs Windows 11 24H2 or later, and Windows
Terminal or Windows Terminal Preview installed (Preview is preferred): their OpenConsole is the console half
of the handoff, and wmux uses the installed copy rather than shipping its own.
Everything is registered under `HKCU`, so no administrator rights are needed.

### Environment

| Variable | Effect |
|---|---|
| `WMUX_PREFIX` | Prefix key, e.g. `^A`. Defaults to `^B`. A file's `set -g prefix` wins. |
| `WMUX_CONFIG` | The configuration file a server reads, as `-f` names it. |
| `WMUX_SHELL` | Program `wmux new` runs. On Windows it defaults to `pwsh.exe`, then `powershell.exe`; tmux's `SHELL` is not read there, since it usually names bash. On macOS and Linux it defaults to `SHELL`, then `/bin/sh`, as tmux's does. |
| `TMUX`, `TMUX_PANE`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION` | Set *inside* a session, with tmux's names and formats. |
| `WMUX_LOG` | Set to anything to log to `wmux.log` in `%LOCALAPPDATA%\wmux` (Windows), `~/Library/Logs/wmux` (macOS) or `$XDG_STATE_HOME/wmux` (Linux, else `~/.local/state/wmux`). |
| `WMUX_SESSION` | Set *inside* a session to its name. |
| `WMUX_SOCKET` | The server to use, as `-L` names it. Defaults to `default`. |

## Over SSH

The case nothing else covers. `sshd` on Windows creates a ConPTY per session,
so a dropped connection kills whatever was running. With wmux:

```powershell
ssh you@windows-box
wmux new -s build
# start the build, press Ctrl-B d, close the laptop
# later, from anywhere:
ssh you@windows-box
wmux attach build
```

wmux spawns its server with `CREATE_BREAKAWAY_FROM_JOB` so it escapes any job
object the SSH session is holding. If breakaway is refused it says so on stderr
rather than silently leaving you with a session that will die.

## Scripting: a shell that remembers

None of `run`, `send`, or `capture` needs a console, so a script — or an AI
agent, or anything else without a terminal — can drive a session and keep shell
state between invocations that would otherwise each start cold:

```powershell
wmux new -d -s work pwsh.exe -NoLogo -NoProfile

# expensive work happens once, and the result stays in the session
wmux run -t work -- '$inv = Get-ChildItem C:\big -Recurse -File | Select FullName, Length'

# ...later, from a completely separate process
wmux run -t work --format json -- '$inv | Measure-Object Length -Sum'
```

The payoff is that the dataset never crosses the process boundary. Only the
answer you asked for does.

None of these register as an attached client, so `wmux ls` still reports the
session as `detached` while a script is driving it, and several callers can use
one session concurrently.

### Why `run` does not use the screen

`capture` scrapes the rendered terminal, which is the wrong tool for getting a
*value* out of PowerShell. The screen is wrapped to the terminal width, drops
anything that scrolled away, flattens the object pipeline to whatever
`Out-String` produced, and interleaves your echoed command with its own output.

So `run` routes the payload around the terminal entirely. It types a wrapper
that serialises the pipeline to a temp file and then touches a completion
marker; wmux polls for the marker and reads the payload off disk. The terminal
only ever carries the *command*.

That means no wrapping, no size limit, and real types:

```powershell
wmux run -t work --format clixml -- 'Get-Process pwsh' > procs.xml
$procs = Import-Clixml procs.xml     # real objects, not text
```

Every result is wrapped in an envelope so failures are data rather than a
parsing problem:

```json
{"Success":true,"Error":null,"ExitCode":null,"Output":[{"Name":"main.rs","Length":12795}]}
```

A command that throws comes back with `"Success":false` and the message in
`Error`, and the session stays usable.

`run` is the one PowerShell-specific part of wmux. Sessions running anything
else still work with `send` and `capture`.

### `capture --wait-for` matches the echo too

Only relevant if you use `capture` directly. A terminal echoes what you type,
so `--wait-for 'count='` matches the moment the command is echoed, before it
has produced anything. Wait on a sentinel the shell builds at runtime:

```powershell
wmux send -t work -- 'Write-Output ("DONE"+"MARK"+" rows=$($data.Count)")'
wmux capture -t work --wait-for 'DONEMARK '
```

The echo shows `("DONE"+"MARK"+...)`; only the output contains `DONEMARK `.
`run` does not have this problem, which is the main reason to prefer it.

## How reattach works

ConPTY only ever hands out a *stream*. Once bytes have gone past, there is no
API to ask Windows what the screen currently looks like — which is exactly what
a client attaching ten minutes later needs.

So the server replays everything the pty emits into a terminal model per pane
and keeps it current: ShojiTty's, in the server's UI (`wmux-panes.dll`), which
also keeps each pane's history. On attach the UI draws the client's terminal
from those models, and `capture` reads them. This is the same reason tmux
contains a terminal emulator.

## Security

Each session is a named pipe at `\\.\pipe\wmux.<your-SID>.<name>`, created with
an explicit DACL granting access to SYSTEM, Administrators, and you — nobody
else. The first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE` so a
squatter holding the name causes a hard failure instead of silently intercepting
keystrokes. Clients connect with `SECURITY_IDENTIFICATION` so a compromised
server cannot impersonate the attaching user.

## Development

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test                        # unit tests
cargo test --test e2e             # spawns real servers, ConPTYs, and shells
```

`cargo build` also builds `wmux-panes.dll` from `panes/`, which needs the
.NET 10 SDK. Without it the build warns and wmux has one pane to a window.

The end-to-end tests drive the wire protocol directly rather than going through
`wmux attach`, because attaching needs a real console and CI does not have one.
Everything below the console layer is exercised for real.

## License

MIT
