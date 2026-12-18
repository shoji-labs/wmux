# The tmux commands, one entry each: wmux's single source for their names,
# flags and arguments. build.rs generates a struct, a parser and a handler
# method for each (src/commands.rs), which the command line, key bindings
# and configuration files share.
#
# Seeded from the cmd_entry tables in tmux's sources (tmux/tmux master,
# 40b9239). The grammar is tmux's own usage syntax:
#
#   name (alias): description
#       -x                  a flag
#       -x field            a flag, named for wmux's code
#       -x <value>          a flag with a value
#       -x <value> field    a flag with a value, its field named for wmux's code
#       -x <value>...       a flag given any number of times
#       -x [value]          a flag whose value may be left out
#       first [second [rest ...]]
#                           the arguments: required, [optional], ... for any number
#
# Any line may end with " -- " and a description. Lines starting with # are comments.

attach-session (attach): Attach to an existing session.
    -c <working-directory>
    -d
    -E
    -f <flags>
    -r
    -t <target-session>
    -x

bind-key (bind): Bind a key to one or more commands.
    -N <note>
    -n root
    -r repeat
    -T <key-table>
    key [command [argument ...]]

break-pane (breakp): Move a pane into its own window or make it floating.
    -a
    -b
    -d
    -F <format>
    -n <window-name>
    -P
    -s <src-pane>
    -t <dst-window>
    -W
    -X <x-position>
    -x <width>
    -Y <y-position>
    -y <height>

capture-pane (capturep): Capture pane content.
    -a
    -b <buffer-name>
    -C
    -E <end-line>
    -e escapes
    -F
    -H
    -I
    -J join
    -L
    -M
    -N
    -P
    -p print
    -q
    -R
    -S <start-line>
    -T
    -t <target-pane>

choose-buffer: Choose a paste buffer interactively.
    -F <format>
    -f <filter>
    -K <key-format>
    -k
    -N
    -O <sort-order>
    -r
    -t <target-pane>
    -y
    -Z
    [template]

choose-client: Choose a client interactively.
    -F <format>
    -f <filter>
    -h
    -i
    -K <key-format>
    -k
    -N
    -O <sort-order>
    -r
    -t <target-pane>
    -y
    -Z
    [template]

choose-tree: Browse sessions and windows interactively.
    -F <format>
    -f <filter>
    -G
    -h
    -i
    -K <key-format>
    -k
    -N
    -O <sort-order>
    -r
    -s
    -t <target-pane>
    -w
    -y
    -Z
    [template]

clear-history (clearhist): Clear a pane's history.
    -H
    -l [lines]
    -t <target-pane>

clear-prompt-history (clearphist): Clear interactive prompt history.
    -T <prompt-type>

clock-mode: Show a large clock in a pane.
    -t <target-pane>

command-prompt: Open an interactive command prompt.
    -1
    -b
    -C
    -e
    -F
    -I <inputs>
    -i
    -k
    -l
    -N
    -P
    -p <prompts>
    -T <prompt-type>
    -t <target-client>
    [template]

confirm-before (confirm): Ask for confirmation before a command.
    -b
    -c <confirm-key>
    -p <prompt>
    -t <target-client>
    -y
    command

copy-mode: Enter copy mode.
    -d
    -e
    -H
    -k
    -M
    -q
    -S
    -s <src-pane>
    -t <target-pane>
    -u

customize-mode: Browse and edit options and key bindings.
    -F <format>
    -f <filter>
    -k
    -N
    -t <target-pane>
    -y
    -Z

delete-buffer (deleteb): Delete a paste buffer.
    -b <buffer-name>

detach-client (detach): Detach one or more clients.
    -a
    -E <shell-command>
    -P
    -s <target-session>
    -t <target-client>

display-menu (menu): Display an interactive menu.
    -b <border-lines>
    -C <starting-choice>
    -c <target-client>
    -H <selected-style>
    -M
    -O
    -S <border-style>
    -s <style>
    -T <title>
    -t <target-pane>
    -x <position>
    -y <position>
    name [key] [command] ...

display-message (display): Display a message or expand formats.
    -a
    -C
    -c <target-client>
    -d <delay> -- How long the status line shows it, in milliseconds; display-time by default.
    -F <format>
    -I
    -j
    -l
    -N
    -p print -- Print it instead of showing it on the status line.
    -t <target-pane>
    -v
    [message] -- The message, a format; #S by default.

display-panes (displayp): Display pane numbers.
    -d <duration>
    -k
    -N
    -P
    -s <source-window>
    -t <target-pane>
    -Z
    [template]

display-popup (popup): Create a floating pane (compatibility command).
    -B
    -b <border-lines>
    -C
    -c <target-client>
    -d <start-directory>
    -E
    -e <environment>...
    -h <height>
    -k
    -S <border-style>
    -s <style>
    -T <title>
    -t <target-pane>
    -w <width>
    -x <position>
    -y <position>
    [shell-command [argument ...]]

find-window (findw): Find windows by content or name.
    -C
    -i
    -N
    -r
    -T
    -t <target-pane>
    -Z
    match-string

has-session (has): Check whether a session exists.
    -t <target-session>

if-shell (if): Run a command conditionally.
    -b background
    -F format -- The condition is a format: true unless it expands to nothing or 0.
    -t <target-pane>
    shell-command=condition command=then [command=otherwise]

join-pane (joinp): Move a pane into another window.
    -A
    -b
    -d
    -f
    -h
    -l <size>
    -p <value>
    -s <src-pane>
    -t <dst-pane>
    -v
    -W
    -X <x-position>
    -x <width>
    -Y <y-position>
    -y <height>

kill-pane (killp): Destroy one or more panes.
    -a all
    -f <filter>
    -t <target-pane>

kill-server: Stop the tmux server.

kill-session: Destroy one or more sessions.
    -a
    -C
    -f <filter>
    -g
    -t <target-session>

kill-window (killw): Destroy one or more windows.
    -a all
    -f <filter>
    -t <target-window>

last-pane (lastp): Select the previously active pane.
    -d
    -e
    -t <target-window>
    -Z

last-window (last): Select the previously active window.
    -t <target-session>

link-window (linkw): Link a window into another session.
    -a
    -b
    -d
    -k
    -s <src-window>
    -t <dst-window>

list-buffers (lsb): List paste buffers.
    -F <format>
    -f <filter>
    -O <order>
    -r

list-clients (lsc): List connected clients.
    -F <format>
    -f <filter>
    -O <order>
    -r
    -t <target-session>

list-commands (lscm): List commands or show command syntax.
    -F <format>
    -h
    [command]

list-keys (lsk): List key bindings.
    -1
    -a
    -F <format>
    -N
    -O <order>
    -P <prefix-string>
    -r
    -T <key-table>
    [key]

list-panes (lsp): List panes and their state.
    -a all
    -F <format>
    -f <filter>
    -O <order>
    -r
    -s session
    -t <target-window>

list-sessions (ls): List sessions and their state.
    -F <format>
    -f <filter>
    -O <order>
    -r

list-windows (lsw): List windows and their state.
    -a all
    -F <format>
    -f <filter>
    -O <order>
    -r
    -t <target-session>

load-buffer (loadb): Load a file into a paste buffer.
    -b <buffer-name>
    -t <target-client>
    -w
    path

lock-client (lockc): Lock a client.
    -t <target-client>

lock-server (lock): Lock every client.

lock-session (locks): Lock every client attached to a session.
    -t <target-session>

move-pane (movep): Move a pane or reposition a floating pane.
    -A
    -b
    -D [lines]
    -d
    -f
    -h
    -L [columns]
    -l <size>
    -M
    -P <position>
    -R [columns]
    -s <src-pane>
    -t <dst-pane>
    -U [lines]
    -v
    -W
    -X <x-position>
    -x <width>
    -Y <y-position>
    -y <height>
    -z <z-index>

move-window (movew): Move a window between sessions.
    -a
    -b
    -d
    -k
    -r
    -s <src-window>
    -t <dst-window>

new-pane (newp): Create a floating pane.
    -A
    -B <border-lines>
    -b
    -C
    -c <start-directory>
    -D
    -d
    -E
    -e <environment>...
    -F <format>
    -f
    -h
    -I
    -K
    -k
    -L
    -l <size>
    -M
    -m <message>
    -O
    -P
    -p <percentage>
    -R <inactive-border-style>
    -S <active-border-style>
    -s <style>
    -T <title>
    -t <target-pane>
    -v
    -W
    -X <x-position>
    -x <width>
    -Y <y-position>
    -y <height>
    -Z
    [shell-command [argument ...]]

new-session (new): Create a new session.
    -A
    -c <start-directory>
    -D
    -d detached
    -E
    -e <environment>...
    -F <format>
    -f <flags>
    -n <window-name>
    -P print
    -s <session-name>
    -t <target-session>
    -X
    -x <width>
    -y <height>
    [shell-command [argument ...]]

new-window (neww): Create a window.
    -a
    -b
    -c <start-directory>
    -d detached
    -E
    -e <environment>...
    -F <format>
    -k
    -n <window-name>
    -P print
    -S
    -t <target-window>
    [shell-command [argument ...]]

next-layout (nextl): Select the next layout.
    -t <target-window>

next-window (next): Select the next window.
    -a
    -t <target-session>

paste-buffer (pasteb): Paste a buffer into a pane.
    -b <buffer-name>
    -d delete -- Delete the buffer after pasting it.
    -p bracketed
    -r raw
    -S
    -s <separator>
    -t <target-pane>

pipe-pane (pipep): Pipe pane input or output to a command.
    -I
    -O
    -o
    -t <target-pane>
    [shell-command]

previous-layout (prevl): Select the previous layout.
    -t <target-window>

previous-window (prev): Select the previous window.
    -a
    -t <target-session>

refresh-client (refresh): Refresh or resize a client.
    -A <pane:state>
    -B <name:what:format>
    -C <XxY>
    -c
    -D
    -F <value>
    -f <flags>
    -L
    -l
    -q
    -R
    -r <pane:report>
    -S
    -t <target-client>
    -U
    [adjustment]

rename-session (rename): Rename a session.
    -n
    -t <target-session>
    new-name

rename-window (renamew): Rename a window.
    -n
    -t <target-window>
    new-name

resize-pane (resizep): Resize or zoom a pane.
    -D [lines] down
    -L [columns] left
    -M
    -R [columns] right
    -T
    -t <target-pane>
    -U [lines] up
    -x <width>
    -y <height>
    -Z zoom
    [adjustment]

resize-window (resizew): Resize a window.
    -A
    -a
    -D
    -L
    -R
    -t <target-window>
    -U
    -x <width>
    -y <height>
    [adjustment]

respawn-pane (respawnp): Restart a pane's command.
    -c <start-directory>
    -E
    -e <environment>...
    -k
    -t <target-pane>
    [shell-command [argument ...]]

respawn-window (respawnw): Restart every pane in a window.
    -c <start-directory>
    -E
    -e <environment>...
    -k
    -t <target-window>
    [shell-command [argument ...]]

rotate-window (rotatew): Rotate panes in a window.
    -D down
    -t <target-window>
    -U up
    -Z

run-shell (run): Run a shell command.
    -b background -- Start it and return at once.
    -C tmux_command -- A tmux command, not a shell command.
    -c <start-directory>
    -d <delay>
    -E
    -n <name>
    -s <value>
    -t <target-pane>
    [shell-command [argument ...]] -- Its #{...} formats are expanded for the target pane.

save-buffer (saveb): Save a paste buffer to a file.
    -a append
    -b <buffer-name>
    path

select-layout (selectl): Choose or apply a layout.
    -E
    -n next
    -o
    -p previous
    -t <target-pane>
    [layout-name]

select-pane (selectp): Select or mark a pane.
    -D down
    -d
    -e
    -g
    -L left
    -l last
    -M
    -m
    -n
    -P <value>
    -R right
    -T <title>
    -t <target-pane>
    -U up
    -Z

select-window (selectw): Select a window.
    -l last
    -n next
    -p previous
    -T
    -t <target-window>

send-keys (send): Send keys to a pane or client.
    -c <target-client>
    -F
    -H
    -K
    -l literal
    -M
    -N <repeat-count>
    -R
    -t <target-pane>
    -X
    [key ...]

send-prefix: Send the prefix key to a pane.
    -2
    -t <target-pane>

server-access: Manage access to the tmux server.
    -a
    -d
    -g
    -l
    -r
    -w
    [user|group]

set-buffer (setb): Create or modify a paste buffer.
    -a append
    -b <buffer-name>
    -n <new-buffer-name>
    -t <target-client>
    -w
    [data]

set-environment (setenv): Set or remove an environment variable.
    -F
    -g
    -h
    -r
    -t <target-session>
    -u
    variable [value]

set-hook: Set or remove a hook.
    -a
    -B <name:what:format>
    -E
    -g
    -p
    -R
    -T
    -t <target-pane>
    -u
    -w
    [hook] [command]

set-option (set): Set a server, session, or pane option.
    -a
    -F
    -g global
    -o
    -p
    -q quiet
    -s
    -t <target-pane>
    -U
    -u unset
    -w window
    option [value]

set-window-option (setw): Set a window option.
    -a
    -F
    -g global
    -o
    -q quiet
    -t <target-window>
    -u unset
    option [value]

show-buffer (showb): Print a paste buffer.
    -b <buffer-name>

show-environment (showenv): Show environment variables.
    -g
    -h
    -s
    -t <target-session>
    [variable]

show-hooks: Show hooks.
    -B
    -F <format>
    -g
    -p
    -t <target-pane>
    -w
    [hook]

show-messages (showmsgs): Show server and client messages.
    -J
    -T
    -t <target-client>

show-options (show): Show server, session, or pane options.
    -A
    -F <format>
    -g
    -H
    -p
    -q
    -s
    -t <target-pane>
    -v
    -w
    [option]

show-prompt-history (showphist): Show interactive prompt history.
    -T <prompt-type>

show-window-options (showw): Show window options.
    -F <format>
    -g
    -t <target-window>
    -v
    [option]

source-file (source): Load commands from a configuration file.
    -F
    -n
    -q quiet
    -t <target-pane>
    -v
    path ...

split-window (splitw): Create a new pane by splitting a window.
    -B <border-lines>
    -b before
    -c <start-directory>
    -d detached
    -E
    -e <environment>...
    -F <format>
    -f
    -h horizontal
    -I
    -k
    -l <size>
    -m <message>
    -P print
    -p <percentage>
    -R <inactive-border-style>
    -S <active-border-style>
    -s <style>
    -T <title>
    -t <target-pane>
    -v vertical
    -W
    -Z
    [shell-command [argument ...]]

start-server (start): Start the tmux server.

suspend-client (suspendc): Suspend a client.
    -t <target-client>

swap-pane (swapp): Swap two panes.
    -D down
    -d
    -s <src-pane>
    -t <dst-pane>
    -U up
    -Z

swap-window (swapw): Swap two windows.
    -d
    -s <src-window>
    -t <dst-window>

switch-client (switchc): Switch a client to another session.
    -c <target-client>
    -E
    -F
    -l
    -n
    -O <order>
    -p
    -r
    -T <key-table>
    -t <target-session>
    -Z

switch-mode: Switch the active pane mode.
    -F <format>
    -f <path>
    -k
    -O <sort-order>
    -r
    -s
    -t <target-pane>
    -w
    -Z
    [command]

unbind-key (unbind): Remove key bindings.
    -a all
    -n root
    -q quiet
    -T <key-table>
    [key]

unlink-window (unlinkw): Unlink a window from a session.
    -k
    -t <target-window>

wait-for (wait): Wait for or signal named channels and events.
    -E
    -F <format>
    -L lock -- Take the channel's lock, waiting for it if another holds it.
    -l
    -S signal -- Wake every client waiting on the channel.
    -U unlock -- Release the channel's lock.
    -v
    -w <waiter>
    name
