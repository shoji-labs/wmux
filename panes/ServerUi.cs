using System.Buffers.Binary;
using System.Runtime.InteropServices;
using System.Text;
using ShojiTty.Controls;
using ShojiTty.Hosting;
using ShojiTty.Terminal;

namespace Wmux.Panes;

/// <summary>
/// What the server gave the UI to reach it (src/server_ui.rs): function
/// pointers, called on the UI thread, never re-entering the UI.
/// </summary>
#pragma warning disable CS0649 // filled by the server, never by C#
internal unsafe struct UiCallbacks
{
    /// <summary>Bytes for a client's terminal: (client, bytes, length).</summary>
    public delegate* unmanaged<uint, byte*, int, void> ToClient;

    /// <summary>The client is to be detached: (client).</summary>
    public delegate* unmanaged<uint, void> DetachClient;

    /// <summary>Bytes for a pane's program, as typed: (pane, bytes, length).</summary>
    public delegate* unmanaged<uint, byte*, int, void> ToPane;

    /// <summary>A pane's console is to take a size: (pane, columns, rows).</summary>
    public delegate* unmanaged<uint, int, int, void> ResizePane;

    /// <summary>A pane's screen as escape sequences: (pane, destination, capacity) → its length, which may exceed the capacity.</summary>
    public delegate* unmanaged<uint, byte*, int, int> PaneScreen;

    /// <summary>What a pane's program wrote, for the server's copy of its screen, in the order the panes draw it: (pane, bytes, length) → 1 when it changed the pane's title.</summary>
    public delegate* unmanaged<uint, byte*, int, int> Modeled;

    /// <summary>The room a client's terminal has for its session's windows: (client, columns, rows).</summary>
    public delegate* unmanaged<uint, int, int, void> WindowArea;

    /// <summary>A tmux command for a client's session, as UTF-8 words: (client, bytes, length).</summary>
    public delegate* unmanaged<uint, byte*, int, void> Command;

    /// <summary>The title a pane's program gave itself, UTF-8: (pane, destination, capacity) → its length, which may exceed the capacity.</summary>
    public delegate* unmanaged<uint, byte*, int, int> PaneTitle;

    /// <summary>A pane's screen some rows back in its history, as escape sequences: (pane, rows back, the rows back shown, destination, capacity) → its length, which may exceed the capacity.</summary>
    public delegate* unmanaged<uint, int, int*, byte*, int, int> PaneHistory;

    /// <summary>A pane's screen with a selection shown, after the text it holds (its UTF-8 length as four little-endian bytes, then the text): (pane, rows back, selection, destination, capacity) → the length of it all, which may exceed the capacity.</summary>
    public delegate* unmanaged<uint, int, SelectedCells*, byte*, int, int> PaneSelected;
}
#pragma warning restore CS0649

/// <summary>What the mouse selected in a pane, in its cells from zero (<c>SelectedCells</c> in src/server_ui.rs).</summary>
[StructLayout(LayoutKind.Sequential)]
internal struct SelectedCells
{
    public int AnchorRow;
    public int AnchorColumn;
    public int FocusRow;
    public int FocusColumn;
    public int Block;
}

/// <summary>Where the server put a pane in its window (<c>PanePlace</c> in src/server_ui.rs).</summary>
[StructLayout(LayoutKind.Sequential)]
internal struct PanePlace
{
    public uint Pane;
    public int Top;
    public int Left;
    public int Rows;
    public int Columns;
}

/// <summary>
/// The server's UI: one <see cref="HeadlessApplication"/> for every session
/// and client of the server (shoji-labs/wmux#57), tmux's model. The server
/// keeps the sessions, their windows and how each is divided; the UI draws
/// the current window of each client's session, its status line, and decides
/// what each key does.
/// </summary>
internal static class ServerUi
{
    /// <summary>tmux's prefix key, Ctrl-B, unless the server was given another.</summary>
    private static KeyInput _prefix = new(KeyCode.Character, 'b', KeyModifiers.Control);

    /// <summary>The control byte the prefix key types when it is sent on (prefix twice).</summary>
    private static byte _prefixByte = 0x02;

    /// <summary>Rows the status line takes, at the bottom as in tmux.</summary>
    private const int StatusRows = 1;

    /// <summary>
    /// The pane controller's own prefix, moved to a chord no one types: wmux's
    /// prefix is decided before a key reaches the pane.
    /// </summary>
    private static readonly KeyInput UnusedPanePrefix = new(KeyCode.F12, '\0', KeyModifiers.Control | KeyModifiers.Alt | KeyModifiers.Shift);

    /// <summary>tmux's default status line: black on green.</summary>
    private static readonly Style StatusStyle = new() { Foreground = Color.Black, Background = Color.Green };

    /// <summary>The border of the active pane, in tmux's green.</summary>
    private static readonly Style ActiveBorderStyle = new() { Foreground = Color.Green };

    /// <summary>tmux's <c>#{=21:pane_title}</c>: the title is cut at 21 cells, with no ellipsis.</summary>
    private const int StatusTitleCells = 21;

    /// <summary>tmux scrolls five rows a notch of the wheel (<c>send -X -N 5 scroll-up</c>).</summary>
    private const int WheelRows = 5;

    /// <summary>tmux binds prefix + Alt-arrow to <c>resize-pane -L/-R/-U/-D 5</c>.</summary>
    private const int AltResizeCells = 5;

    /// <summary>tmux's default status-right clock, <c>%H:%M %d-%b-%y</c>.</summary>
    private const string StatusClock = "HH:mm dd-MMM-yy";

    /// <summary>tmux starts a pane's title as the host's name.</summary>
    private static readonly string UntitledPane = Environment.GetEnvironmentVariable("COMPUTERNAME") ?? string.Empty;

    /// <summary>The clock on the status line shows minutes.</summary>
    private static readonly TimeSpan ClockTick = TimeSpan.FromMinutes(1);

    private static readonly Dictionary<uint, RelayedProgram> Programs = [];
    private static readonly Dictionary<uint, string> Titles = [];
    private static Timer? _clock;
    private static readonly Dictionary<uint, SessionShown> Sessions = [];
    private static readonly Dictionary<uint, Client> Clients = [];
    private static HeadlessApplication? _app;
    private static UiCallbacks _server;

    private static HeadlessApplication App => _app ?? throw new InvalidOperationException("the UI has not started");

    /// <summary>Starts the UI on a thread of its own, with <paramref name="prefix"/> (a control byte) as the prefix key.</summary>
    public static void Start(UiCallbacks server, byte prefix)
    {
        if (_app is not null)
        {
            return;
        }

        _server = server;
        _prefixByte = prefix;
        _prefix = new KeyInput(KeyCode.Character, KeyOf(prefix), KeyModifiers.Control);
        _app = new HeadlessApplication("wmux UI");
        _clock = new Timer(OnClockTick, null, UntilNextMinute(), ClockTick);
    }

    private static TimeSpan UntilNextMinute()
    {
        var now = DateTime.Now;
        return ClockTick - TimeSpan.FromTicks(now.TimeOfDay.Ticks % ClockTick.Ticks);
    }

    private static void OnClockTick(object? state) => App.Ui.Post(ShowEveryClock);

    private static void ShowEveryClock()
    {
        foreach (var client in Clients.Values)
        {
            client.ShowRight();
        }
    }

    /// <summary>The key typed with Ctrl to give a control byte: ^A is a, ^\ is \.</summary>
    private static char KeyOf(byte control)
    {
        const byte LastLetter = 0x1A; // ^Z
        const byte Lowercase = 0x60, Punctuation = 0x40;
        return (char)(control <= LastLetter ? control | Lowercase : control | Punctuation);
    }

    /// <summary>A pane's program started, <paramref name="columns"/> by <paramref name="rows"/>.</summary>
    public static void PaneStarted(uint pane, int columns, int rows) =>
        App.Ui.Post(() => Programs[pane] = new RelayedProgram(App.Ui, new PaneRelay(pane), columns, rows) { WheelRows = WheelRows, MouseSelection = true });

    /// <summary>
    /// A pane's program wrote; from the pane's own thread. On the UI thread
    /// the server's copy of the screen takes it, then the panes showing it:
    /// a pane that starts showing it draws that copy, which then holds what
    /// it has drawn, no more and no less.
    /// </summary>
    public static unsafe void PaneWrote(uint pane, ReadOnlySpan<byte> output)
    {
        var chunk = output.ToArray();
        App.Ui.Post(() =>
        {
            if (Model(pane, chunk))
            {
                TitleChanged(pane);
            }

            if (Programs.TryGetValue(pane, out var program))
            {
                program.Output(chunk);
            }
        });
    }

    /// <summary>A pane is gone.</summary>
    public static void PaneEnded(uint pane) => App.Ui.Post(() =>
    {
        Programs.Remove(pane);
        Titles.Remove(pane);
    });

    // The server's copy of the screen takes the chunk; true when the title changed.
    private static unsafe bool Model(uint pane, byte[] chunk)
    {
        fixed (byte* start = chunk)
        {
            return _server.Modeled(pane, start, chunk.Length) != 0;
        }
    }

    private static unsafe void TitleChanged(uint pane)
    {
        Titles[pane] = Encoding.UTF8.GetString(Fetch(_server.PaneTitle, pane).Span);
        foreach (var client in Clients.Values.Where(client => client.Shows(pane)))
        {
            client.ShowRight();
        }
    }

    /// <summary>The title tmux shows for <paramref name="pane"/>.</summary>
    private static string TitleOf(uint pane) =>
        Titles.TryGetValue(pane, out var title) && title.Length > 0 ? title : UntitledPane;

    // A buffer the server fills: asked again with room enough when it did not fit.
    private static unsafe ReadOnlyMemory<byte> Fetch(delegate* unmanaged<uint, byte*, int, int> callback, uint id, int firstGuess = 256)
    {
        var buffer = new byte[firstGuess];
        while (true)
        {
            int length;
            fixed (byte* start = buffer)
            {
                length = callback(id, start, buffer.Length);
            }

            if (length <= buffer.Length)
            {
                return buffer.AsMemory(0, Math.Max(0, length));
            }

            buffer = new byte[length];
        }
    }

    /// <summary>A session's name and its windows as its status line lists them.</summary>
    public static void SessionNamed(uint session, string name, IReadOnlyList<string> windows) => App.Ui.Post(() =>
    {
        var shown = ShownOf(session);
        shown.Name = name;
        shown.Windows = windows;
        foreach (var client in ClientsOf(session))
        {
            client.ShowStatus(shown);
        }
    });

    /// <summary>A session's current window, as the server divided it.</summary>
    public static void WindowLaidOut(uint session, PanePlace[] places, uint active) => App.Ui.Post(() =>
    {
        var shown = ShownOf(session);
        shown.Places = places;
        shown.Active = active;
        foreach (var place in places)
        {
            if (Programs.TryGetValue(place.Pane, out var program))
            {
                program.Resize(place.Columns, place.Rows);
            }
        }

        foreach (var client in ClientsOf(session))
        {
            client.ShowWindow(shown);
        }
    });

    /// <summary>A client attached to <paramref name="session"/> with a terminal of <paramref name="columns"/> by <paramref name="rows"/>.</summary>
    public static void ClientAttached(uint client, uint session, int columns, int rows)
    {
        var terminal = new ClientTerminal(client);
        App.Ui.Post(() => Clients[client] = new Client(client, session, terminal));
        _ = AttachAsync(client, terminal, new TerminalSize(columns, rows));
    }

    /// <summary>A client's terminal sent bytes (keys, mouse, answers); from the client's own thread.</summary>
    public static void ClientTyped(uint client, ReadOnlySpan<byte> input)
    {
        var bytes = input.ToArray();
        App.Ui.Post(() =>
        {
            if (Clients.TryGetValue(client, out var known))
            {
                known.Terminal.Typed(bytes);
            }
        });
    }

    /// <summary>A client's terminal changed size.</summary>
    public static void ClientResized(uint client, int columns, int rows) => App.Ui.Post(() =>
    {
        if (Clients.TryGetValue(client, out var known) && known.View is { } view)
        {
            view.Resize(new TerminalSize(columns, rows));
            known.ClaimArea();
        }
    });

    /// <summary>
    /// A client left. Its input ends: what it typed before it left still
    /// reaches the panes, then its view closes itself.
    /// </summary>
    public static void ClientLeft(uint client) => App.Ui.Post(() =>
    {
        if (Clients.Remove(client, out var known))
        {
            known.Terminal.Ended();
        }
    });

    private static SessionShown ShownOf(uint session)
    {
        if (!Sessions.TryGetValue(session, out var shown))
        {
            shown = new SessionShown();
            Sessions[session] = shown;
        }

        return shown;
    }

    private static IEnumerable<Client> ClientsOf(uint session) =>
        Clients.Values.Where(client => client.Session == session && client.View is not null);

    private static async Task AttachAsync(uint client, ClientTerminal terminal, TerminalSize size)
    {
        try
        {
            // Drag tracking: a border follows the mouse while the button is held.
            var options = new ApplicationOptions { Name = "wmux", MinimumSize = new TerminalSize(1, 1), Mouse = MouseTracking.Drag };
            var view = await App.AttachAsync(terminal, terminal, size, options);
            await App.Ui.InvokeAsync(() =>
            {
                if (!Clients.TryGetValue(client, out var known))
                {
                    App.Detach(view); // it left while attaching
                    return;
                }

                known.Show(view, ShownOf(known.Session));
            });
        }
#pragma warning disable CA1031 // the UI must outlive one client's failure
        catch (Exception)
#pragma warning restore CA1031
        {
            await App.Ui.InvokeAsync(() => Leave(client));
        }
    }

    // The client's terminal is given back (its modes, its cursor) before the
    // server lets the client go: both reach it in that order.
    private static unsafe void Leave(uint client)
    {
        if (Clients.Remove(client, out var known) && known.View is { } view)
        {
            App.Detach(view);
        }

        _server.DetachClient(client);
    }

    private static unsafe void Call(delegate* unmanaged<uint, byte*, int, void> callback, uint id, ReadOnlySpan<byte> bytes)
    {
        fixed (byte* start = bytes)
        {
            callback(id, start, bytes.Length);
        }
    }

    // What the UI knows of a session: what the server last said of it.
    private sealed class SessionShown
    {
        public string Name { get; set; } = string.Empty;

        public IReadOnlyList<string> Windows { get; set; } = [];

        public PanePlace[] Places { get; set; } = [];

        public uint Active { get; set; }
    }

    // One attached client: its terminal, its view, and what it shows.
    private sealed unsafe class Client(uint id, uint session, ClientTerminal terminal)
    {
        private readonly Dictionary<uint, (TerminalPane Pane, IDisposable? Showing)> _panes = [];
        private PaneBorders? _borders;
        private TaskBar? _status;
        private bool _prefixPending;
        private uint _active;

        public uint Session { get; } = session;

        public ClientTerminal Terminal { get; } = terminal;

        public TerminalView? View { get; private set; }

        public void Show(TerminalView view, SessionShown shown)
        {
            View = view;
            view.InputHandler = OnInput;
            _borders = view.Screen.Add(new PaneBorders());
            _borders.Dragged += OnBorderDragged;
            _status = view.Screen.Add(new TaskBar { Position = TaskBarPosition.BottomLeft, BarStyle = StatusStyle });
            _status.Activated += OnWindowClicked;
            ShowStatus(shown);
            ShowWindow(shown);
            ClaimArea();
        }

        // The server lays the session's windows out for the room this
        // terminal has: the client that attached or resized last decides it.
        public void ClaimArea()
        {
            if (View is not { } view)
            {
                return;
            }

            unsafe
            {
                _server.WindowArea(id, view.Size.Width, Math.Max(1, view.Size.Height - StatusRows));
            }

            if (_status is not null)
            {
                _status.Bounds = new Rect(Math.Max(0, view.Size.Height - StatusRows), 0, StatusRows, view.Size.Width);
            }

            view.Screen.UpdateLayout();
            view.Invalidate();
        }

        public void ShowStatus(SessionShown shown)
        {
            if (_status is not { } status)
            {
                return;
            }

            status.Left = $"[{shown.Name}] ";
            status.Entries.Clear();
            foreach (var window in shown.Windows)
            {
                status.Entries.Add(new TaskBarEntry(window));
            }

            ShowRight();
        }

        public bool Shows(uint pane) => pane == _active;

        // The status line changed with no key or output to draw a frame
        // after it (the clock, a title, a command from another client):
        // Invalidate only resends every cell with the next frame.
        public void ShowRight()
        {
            UpdateRight();
            View?.DrawFrame();
        }

        // tmux's default status-right: "#{=21:pane_title}" %H:%M %d-%b-%y.
        private void UpdateRight()
        {
            if (_status is not { } status)
            {
                return;
            }

            var title = TextCells.Truncate(TitleOf(_active), StatusTitleCells, ellipsis: string.Empty);
            var clock = DateTime.Now.ToString(StatusClock, System.Globalization.CultureInfo.InvariantCulture);
            status.Right = $"\"{title}\" {clock}";
        }

        public void ShowWindow(SessionShown shown)
        {
            if (View is not { } view || _borders is null)
            {
                return;
            }

            var placed = shown.Places.Select(place => place.Pane).ToHashSet();
            foreach (var gone in _panes.Keys.Where(pane => !placed.Contains(pane)).ToList())
            {
                _panes[gone].Showing?.Dispose();
                view.Screen.Remove(_panes[gone].Pane);
                _panes.Remove(gone);
            }

            var fresh = new List<(uint Id, TerminalPane Pane)>();
            foreach (var place in shown.Places)
            {
                var bounds = new Rect(place.Top, place.Left, place.Rows, place.Columns);
                if (_panes.TryGetValue(place.Pane, out var known))
                {
                    known.Pane.Bounds = bounds;
                    continue;
                }

                var pane = view.Screen.Add(new TerminalPane { Chrome = PaneChrome.None, Bounds = bounds });
                pane.GotFocus += OnPaneFocused;
                _panes[place.Pane] = (pane, null);
                fresh.Add((place.Pane, pane));
            }

            _active = shown.Active;
            UpdateRight();
            _borders.Bounds = new Rect(0, 0, Math.Max(0, view.Size.Height - StatusRows), view.Size.Width);
            _borders.Places = shown.Places;
            _borders.Active = shown.Active;
            if (_panes.TryGetValue(shown.Active, out var active))
            {
                view.Screen.Focus.Focus(active.Pane);
            }

            view.Screen.UpdateLayout();
            foreach (var (paneId, pane) in fresh)
            {
                if (Programs.TryGetValue(paneId, out var program))
                {
                    var showing = program.Show(view, new TerminalPaneController(pane) { Prefix = UnusedPanePrefix });
                    _panes[paneId] = (pane, showing);
                }
            }

            view.Invalidate();
            view.DrawFrame();
        }

        // A click put the focus on a pane: it becomes the session's active one.
        private void OnPaneFocused(object? sender, EventArgs e)
        {
            var clicked = _panes.FirstOrDefault(known => ReferenceEquals(known.Value.Pane, sender));
            if (clicked.Value.Pane is not null && clicked.Key != _active)
            {
                _active = clicked.Key;
                ShowRight();
                RunCommand($"select-pane -t %{clicked.Key}");
            }
        }

        private void OnBorderDragged(object? sender, BorderDrag drag) =>
            RunCommand($"drag-border {drag.From.Column} {drag.From.Row} {drag.To.Column} {drag.To.Row}");

        private void OnWindowClicked(object? sender, TaskBarEntryEventArgs e)
        {
            var index = e.Entry.Title.Split(':', 2)[0];
            RunCommand($"select-window -t :={index}");
        }

        // On the view's input thread: the prefix key and what follows it are
        // decided here, before a key reaches the pane.
        private Task OnInput(InputEvent input)
        {
            if (input is KeyInput key)
            {
                if (_prefixPending)
                {
                    _prefixPending = false;
                    Post(() => Prefixed(key));
                    return Task.CompletedTask;
                }

                if (key == _prefix)
                {
                    _prefixPending = true;
                    return Task.CompletedTask;
                }
            }

            View?.Dispatch(input);
            return Task.CompletedTask;
        }

        // tmux's default bindings for the keys after the prefix.
        private void Prefixed(KeyInput key)
        {
            if (key == _prefix)
            {
                TypeIntoActivePane([_prefixByte]);
                return;
            }

            if (key is { Key: KeyCode.Character, Character: 'd' or 'D' })
            {
                Leave(id);
                return;
            }

            if (CommandFor(key) is { } command)
            {
                RunCommand(command);
                return;
            }

            // An unbound key after the prefix: both go on, as typed.
            TypeIntoActivePane([_prefixByte]);
            View?.Screen.Dispatch(key);
        }

        private static string? CommandFor(KeyInput key) => key.Key switch
        {
            KeyCode.Left or KeyCode.Right or KeyCode.Up or KeyCode.Down => ArrowCommand(key),
            KeyCode.Character => key.Character switch
            {
                'c' => "new-window",
                'n' => "next-window",
                'p' => "previous-window",
                'l' => "last-window",
                >= '0' and <= '9' => $"select-window -t :={key.Character}",
                '%' => "split-window -h",
                '"' => "split-window -v",
                'o' => "select-pane -t :.+",
                ';' => "last-pane",
                _ => null,
            },
            _ => null,
        };

        // tmux's arrows after the prefix: alone they select the pane that
        // way, with Ctrl they move its border one cell, with Alt five.
        private static string ArrowCommand(KeyInput key)
        {
            var way = key.Key switch
            {
                KeyCode.Left => "-L",
                KeyCode.Right => "-R",
                KeyCode.Up => "-U",
                _ => "-D",
            };
            if ((key.Modifiers & KeyModifiers.Alt) != 0)
            {
                return $"resize-pane {way} {AltResizeCells}";
            }

            return (key.Modifiers & KeyModifiers.Control) != 0 ? $"resize-pane {way}" : $"select-pane {way}";
        }

        private static void Post(Action action) => App.Ui.Post(action);

        private void RunCommand(string command) => Call(_server.Command, id, Encoding.UTF8.GetBytes(command));

        private void TypeIntoActivePane(byte[] bytes)
        {
            if (_panes.ContainsKey(_active))
            {
                Call(_server.ToPane, _active, bytes);
            }
        }
    }

    // A client's terminal at the other end of the server's pipe: frames go
    // to the server for it, and what it types comes from the server.
    private sealed unsafe class ClientTerminal(uint client) : ITerminalOutput, ITerminalInput
    {
        private readonly Decoder _utf8 = Encoding.UTF8.GetDecoder();
        private readonly List<byte[]> _early = []; // typed before the view reads
        private ITerminalInputSink? _sink;
        private bool _ended;

        public void Write(ReadOnlySpan<byte> frame) => Call(_server.ToClient, client, frame);

        public void Start(ITerminalInputSink sink)
        {
            _sink = sink;
            foreach (var bytes in _early)
            {
                Typed(bytes);
            }

            _early.Clear();
            if (_ended)
            {
                sink.OnEnded();
            }
        }

        public void Typed(byte[] bytes)
        {
            if (_sink is not { } sink)
            {
                _early.Add(bytes);
                return;
            }

            var chars = new char[_utf8.GetCharCount(bytes, flush: false)];
            var count = _utf8.GetChars(bytes, chars, flush: false);
            sink.OnInput(chars.AsSpan(0, count));
            sink.OnIdle();
        }

        public void Ended()
        {
            _ended = true;
            _sink?.OnEnded();
        }

        public void Pause()
        {
        }

        public void Unpause()
        {
        }

        public void Dispose()
        {
        }
    }

    // What a pane's program needs from the server.
    private sealed unsafe class PaneRelay(uint pane) : IProgramRelay, IProgramHistory, IProgramSelection
    {
        private const int FirstGuess = 64 * 1024;

        public void Write(ReadOnlySpan<byte> input) => Call(_server.ToPane, pane, input);

        public unsafe void Resize(int columns, int rows) => _server.ResizePane(pane, columns, rows);

        public unsafe ReadOnlyMemory<byte> Screen() => Fetch(_server.PaneScreen, pane, FirstGuess);

        // The server's copy of the screen keeps the history: asked again
        // with room enough when it did not fit.
        public unsafe ReadOnlyMemory<byte> ScreenBack(int rowsBack, out int shown)
        {
            var buffer = new byte[FirstGuess];
            while (true)
            {
                int length, at;
                fixed (byte* start = buffer)
                {
                    length = _server.PaneHistory(pane, rowsBack, &at, start, buffer.Length);
                }

                if (length <= buffer.Length)
                {
                    shown = at;
                    return buffer.AsMemory(0, Math.Max(0, length));
                }

                buffer = new byte[length];
            }
        }

        // The server has the cells, so it shows the selection and says what
        // text it holds.
        public unsafe ReadOnlyMemory<byte> ScreenSelected(int rowsBack, TextSelection selection, out string text)
        {
            var cells = new SelectedCells
            {
                AnchorRow = selection.Anchor.Row,
                AnchorColumn = selection.Anchor.Column,
                FocusRow = selection.Focus.Row,
                FocusColumn = selection.Focus.Column,
                Block = selection.IsBlock ? 1 : 0,
            };
            var buffer = new byte[FirstGuess];
            while (true)
            {
                int length;
                fixed (byte* start = buffer)
                {
                    length = _server.PaneSelected(pane, rowsBack, &cells, start, buffer.Length);
                }

                if (length <= buffer.Length)
                {
                    return SelectedText(buffer.AsMemory(0, Math.Max(0, length)), out text);
                }

                buffer = new byte[length];
            }
        }

        // The answer is the text's length, the text, then the screen.
        private static ReadOnlyMemory<byte> SelectedText(ReadOnlyMemory<byte> answer, out string text)
        {
            text = string.Empty;
            if (answer.Length < sizeof(uint))
            {
                return answer;
            }

            var textLength = (int)BinaryPrimitives.ReadUInt32LittleEndian(answer.Span);
            var screenAt = Math.Min(sizeof(uint) + textLength, answer.Length);
            text = Encoding.UTF8.GetString(answer.Span[sizeof(uint)..screenAt]);
            return answer[screenAt..];
        }
    }

    // A dragged border moved from one cell to another, in window cells.
    private sealed record BorderDrag(CellPosition From, CellPosition To);

    // The lines between the panes of a window, as tmux draws them: the
    // cells no pane covers, joined into box-drawing lines, green around the
    // active pane.
    private sealed class PaneBorders : Element
    {
        // Where the pointer was at the press or the last move of a drag.
        private CellPosition? _dragAt;

        public PaneBorders() => Mouse += OnMouse;

        // The left button is held on a border and the pointer moved: tmux's
        // MouseDrag1Border, bound to resize-pane -M.
        public event EventHandler<BorderDrag>? Dragged;

        public PanePlace[] Places { get; set; } = [];

        public uint Active { get; set; }

        private void OnMouse(object? sender, MouseEventArgs e)
        {
            var at = new CellPosition(Math.Max(0, e.Row), Math.Max(0, e.Column));
            switch (e.Action)
            {
                case MouseAction.Press when e.Button == MouseButton.Left && !Places.Any(place => Covers(place, at.Row, at.Column)):
                    _dragAt = at;
                    e.Handled = true;
                    break;
                case MouseAction.Move when _dragAt is { } from:
                    if (from != at)
                    {
                        _dragAt = at;
                        Dragged?.Invoke(this, new BorderDrag(from, at));
                    }

                    e.Handled = true;
                    break;
                case MouseAction.Release when _dragAt is not null:
                    _dragAt = null;
                    e.Handled = true;
                    break;
            }
        }

        public override void Render(Canvas canvas)
        {
            if (Places.Length < 2)
            {
                return;
            }

            for (var row = 0; row < canvas.Height; row++)
            {
                for (var column = 0; column < canvas.Width; column++)
                {
                    if (IsBorder(row, column, canvas))
                    {
                        var style = BesideActive(row, column) ? ActiveBorderStyle : default;
                        canvas.Write(row, column, Glyph(row, column, canvas).ToString(), style);
                    }
                }
            }
        }

        private bool IsBorder(int row, int column, Canvas canvas) =>
            row >= 0 && column >= 0 && row < canvas.Height && column < canvas.Width && !Places.Any(place => Covers(place, row, column));

        private static bool Covers(PanePlace place, int row, int column) =>
            row >= place.Top && row < place.Top + place.Rows && column >= place.Left && column < place.Left + place.Columns;

        private bool BesideActive(int row, int column) =>
            Places.Any(place => place.Pane == Active && OnBorderOf(place, row, column));

        // Whether a border cell is the pane's (tmux's screen_redraw_pane_border):
        // two panes each light half of the one line between them.
        private bool OnBorderOf(PanePlace pane, int row, int column)
        {
            var (endRow, endColumn) = (pane.Top + pane.Rows, pane.Left + pane.Columns);
            var beforeLeft = pane.Left != 0 && column == pane.Left - 1;
            var beforeTop = pane.Top != 0 && row == pane.Top - 1;
            var halves = TwoPaneSplit();
            var beside = halves == Halves.SideBySide
                ? (pane.Left == 0 && column == pane.Columns && row <= pane.Rows / 2) || (beforeLeft && row > pane.Rows / 2)
                : (pane.Top == 0 || row + 1 >= pane.Top) && row <= endRow && (beforeLeft || column == endColumn);
            var aboveOrBelow = halves == Halves.OneAbove
                ? (pane.Top == 0 && row == pane.Rows && column <= pane.Columns / 2) || (beforeTop && column > pane.Columns / 2)
                : (pane.Left == 0 || column + 1 >= pane.Left) && column <= endColumn && (beforeTop || row == endRow);
            return beside || aboveOrBelow;
        }

        // How a window of exactly two panes is divided.
        private Halves TwoPaneSplit()
        {
            if (Places.Length != 2)
            {
                return Halves.None;
            }

            var (first, second) = (Places[0], Places[1]);
            if (first.Top == second.Top && first.Rows == second.Rows)
            {
                return Halves.SideBySide;
            }

            return first.Left == second.Left && first.Columns == second.Columns ? Halves.OneAbove : Halves.None;
        }

        private enum Halves
        {
            None,
            SideBySide,
            OneAbove,
        }

        // The line through a border cell joins the border cells around it.
        private char Glyph(int row, int column, Canvas canvas)
        {
            var up = IsBorder(row - 1, column, canvas);
            var down = IsBorder(row + 1, column, canvas);
            var left = IsBorder(row, column - 1, canvas);
            var right = IsBorder(row, column + 1, canvas);
            return (up || down, left || right) switch
            {
                (true, false) => '│',
                (false, _) => '─',
                (true, true) => (up, down, left, right) switch
                {
                    (true, true, true, true) => '┼',
                    (false, true, true, true) => '┬',
                    (true, false, true, true) => '┴',
                    (true, true, false, true) => '├',
                    (true, true, true, false) => '┤',
                    (false, true, false, true) => '┌',
                    (false, true, true, false) => '┐',
                    (true, false, false, true) => '└',
                    _ => '┘',
                },
            };
        }
    }
}
