using System.Globalization;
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

    /// <summary>The room a client's terminal has for its session's windows: (client, columns, rows).</summary>
    public delegate* unmanaged<uint, int, int, void> WindowArea;

    /// <summary>A tmux command for a client's session, as UTF-8 words: (client, bytes, length).</summary>
    public delegate* unmanaged<uint, byte*, int, void> Command;

    /// <summary>The title a pane's program gave itself changed (tmux's <c>pane_title</c>), UTF-8: (pane, bytes, length).</summary>
    public delegate* unmanaged<uint, byte*, int, void> PaneTitled;

    /// <summary>A pane copied text, tmux's new paste buffer, UTF-8: (pane, bytes, length).</summary>
    public delegate* unmanaged<uint, byte*, int, void> Copied;

    /// <summary>
    /// A format expanded for a client's session, UTF-8: (client, format,
    /// length, buffer, capacity) gives the expanded length, written into the
    /// buffer when it fits.
    /// </summary>
    public delegate* unmanaged<uint, byte*, int, byte*, int, int> Expand;
}
#pragma warning restore CS0649

/// <summary>
/// A cell of a window as the server divided it (<c>LayoutCell</c> in
/// src/server_ui.rs): a pane, or cells side by side or one above the other.
/// A window's cells come each before the cells it is divided into.
/// </summary>
[StructLayout(LayoutKind.Sequential)]
internal struct LayoutCell
{
    public const int OnePane = 0;
    public const int SideBySide = 1;
    public const int OneAboveTheOther = 2;

    public int Shape;

    /// <summary>The pane, or how many cells this one is divided into.</summary>
    public uint PaneOrCount;
    public int Top;
    public int Left;
    public int Rows;
    public int Columns;

    public readonly bool IsPane => Shape == OnePane;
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

    /// <summary>The prefix as tmux writes it, for the menu.</summary>
    private static string _prefixName = "C-b";

    /// <summary>The prefix the server started with, which a file's prefix replaces.</summary>
    private static (KeyInput Key, string Name) _startPrefix = (_prefix, _prefixName);

    /// <summary>The keys a configuration file or a command bound and unbound.</summary>
    private static volatile KeyTables _keys = KeyTables.None;

    /// <summary>How long display-panes shows the numbers unless display-panes-time says, as tmux's.</summary>
    private static readonly TimeSpan PaneNumbersShownUnlessSet = TimeSpan.FromSeconds(1);

    /// <summary>How long display-panes shows the numbers: display-panes-time, in milliseconds, when a file set it.</summary>
    private static TimeSpan PaneNumbersShown =>
        int.TryParse(_keys.Option("display-panes-time"), NumberStyles.None, CultureInfo.InvariantCulture, out var milliseconds) && milliseconds > 0
            ? TimeSpan.FromMilliseconds(milliseconds)
            : PaneNumbersShownUnlessSet;

    /// <summary>The keys that choose a pane by the number display-panes shows over it.</summary>
    private static readonly RoutedCommand[] PaneNumberKeys = [.. Enumerable.Range(0, 10).Select(number => new RoutedCommand($"&{number}"))];

    /// <summary>The numbers display-panes shows: the active pane's red, the others' blue, as tmux's.</summary>
    private static readonly Style ActivePaneNumber = Style.Colors(Color.BrightWhite, Color.Red);

    private static readonly Style PaneNumber = Style.Colors(Color.BrightWhite, Color.Blue);

    /// <summary>Rows the status line takes, at the bottom as in tmux.</summary>
    private const int StatusRows = 1;

    // The screen's two rows: the window, then the status line under it.
    private const int WindowRow = 0;
    private const int StatusRow = 1;
    private const int OnlyColumn = 0;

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

    /// <summary>tmux's status-left-length and status-right-length.</summary>
    private const int StatusLeftLength = 10, StatusRightLength = 40;

    /// <summary>tmux scrolls five rows a notch of the wheel (<c>send -X -N 5 scroll-up</c>).</summary>
    private const int WheelRows = 5;

    /// <summary>Rows of each pane's history kept for the wheel and <c>capture-pane -S</c>.</summary>
    private const int HistoryRows = 10_000;

    /// <summary>tmux's copy-mode position, <c>[rows back/history]</c> at the top right: black on yellow.</summary>
    private static readonly Style ScrollPositionStyle = new() { Foreground = Color.Black, Background = Color.Yellow };

    /// <summary>How long the server waits for the UI thread to read a pane's screen before it gives up.</summary>
    private static readonly TimeSpan ReadPatience = TimeSpan.FromSeconds(5);

    /// <summary>tmux binds prefix + Alt-arrow to <c>resize-pane -L/-R/-U/-D 5</c>.</summary>
    private const int AltResizeCells = 5;

    /// <summary>Puts away the menu of what the prefix waits for: Esc, as everywhere in ShojiTty.</summary>
    private static readonly RoutedCommand CloseHintsCommand = new("{Esc} Close this menu", "Close the menu of what the prefix waits for", new KeyInput(KeyCode.Escape));

    /// <summary>tmux binds prefix + Alt-1 to Alt-5 to its preset layouts, in this order.</summary>
    private static readonly string[] Layouts = ["even-horizontal", "even-vertical", "main-horizontal", "main-vertical", "tiled"];

    /// <summary>tmux's <c>PANE_MINIMUM</c>: a dragged border leaves a pane a cell.</summary>
    private const int SmallestPane = 1;

    /// <summary>A split container's child sized 0 takes what is left, until the server's size is set.</summary>
    private const int SizedLater = 0;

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
        _prefix = new KeyInput(KeyCode.Character, KeyOf(prefix), KeyModifiers.Control);
        _prefixName = $"C-{KeyOf(prefix)}";
        _startPrefix = (_prefix, _prefixName);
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

    /// <summary>The key tables a configuration file or a command set: the prefix, and the keys bound and unbound.</summary>
    public static void KeysBound(string described)
    {
        var keys = KeyTables.Parse(described);
        App.Ui.Post(() =>
        {
            _keys = keys;
            (_prefix, _prefixName) = keys.PrefixKey is { } prefix ? (prefix.Key, prefix.Name) : _startPrefix;
            foreach (var client in Clients.Values)
            {
                client.ApplyStatusOptions();
            }
        });
    }

    /// <summary>The key typed with Ctrl to give a control byte: ^A is a, ^\ is \.</summary>
    private static char KeyOf(byte control)
    {
        const byte LastLetter = 0x1A; // ^Z
        const byte Lowercase = 0x60, Punctuation = 0x40;
        return (char)(control <= LastLetter ? control | Lowercase : control | Punctuation);
    }

    /// <summary>A pane's program started, <paramref name="columns"/> by <paramref name="rows"/>.</summary>
    /// <remarks>
    /// The program keeps the pane's screen and history (ShojiTty's
    /// <see cref="RelayedProgram.Model"/>): what a terminal that starts
    /// showing the pane draws, what the wheel scrolls through and a drag
    /// selects, and what <c>capture-pane</c> reads (<see cref="PaneText"/>,
    /// <see cref="PaneSnapshot"/>).
    /// </remarks>
    public static void PaneStarted(uint pane, int columns, int rows) => App.Ui.Post(() =>
    {
        var program = new RelayedProgram(App.Ui, new PaneRelay(pane), columns, rows, HistoryRows)
        {
            WheelRows = WheelRows,
            MouseSelection = true,
            ScrollPositionStyle = ScrollPositionStyle,
            MenuItems = () => PaneMenu(pane),
        };
        program.Changed += (_, _) => TitleChanged(pane);
        program.Copied += (_, text) => Copied(pane, text);
        Programs[pane] = program;
    });

    // A format expanded by the server for a client's session (tmux's
    // status-left and status-right), on the UI thread.
    private static unsafe string Expand(uint client, string format)
    {
        const int FirstRoom = 256;
        var bytes = Encoding.UTF8.GetBytes(format);
        var room = new byte[FirstRoom];
        while (true)
        {
            int length;
            fixed (byte* text = bytes)
            fixed (byte* answer = room)
            {
                length = _server.Expand(client, text, bytes.Length, answer, room.Length);
            }

            if (length <= room.Length)
            {
                return Encoding.UTF8.GetString(room, 0, Math.Max(0, length));
            }

            room = new byte[length];
        }
    }

    // tmux's strftime pass over a status line's text, before its formats:
    // %H:%M, %d-%b-%y and the rest; %% is a %.
    private static string Strftime(string text, DateTime now)
    {
        var culture = CultureInfo.InvariantCulture;
        var result = new StringBuilder();
        for (var i = 0; i < text.Length; i++)
        {
            if (text[i] != '%' || i + 1 == text.Length)
            {
                result.Append(text[i]);
                continue;
            }

            var code = text[++i];
            result.Append(code switch
            {
                'H' => now.ToString("HH", culture),
                'M' => now.ToString("mm", culture),
                'S' => now.ToString("ss", culture),
                'I' => now.ToString("hh", culture),
                'p' => now.ToString("tt", culture),
                'd' => now.ToString("dd", culture),
                'e' => now.Day.ToString(culture).PadLeft(2),
                'm' => now.ToString("MM", culture),
                'y' => now.ToString("yy", culture),
                'Y' => now.ToString("yyyy", culture),
                'b' or 'h' => now.ToString("MMM", culture),
                'B' => now.ToString("MMMM", culture),
                'a' => now.ToString("ddd", culture),
                'A' => now.ToString("dddd", culture),
                'R' => now.ToString("HH:mm", culture),
                'T' => now.ToString("HH:mm:ss", culture),
                'F' => now.ToString("yyyy-MM-dd", culture),
                '%' => "%",
                _ => "%" + code,
            });
        }

        return result.ToString();
    }

    // tmux's #[fg=red] style markers: not drawn yet, so taken out.
    private static readonly System.Text.RegularExpressions.Regex StyleMarkers = new(@"#\[[^\]]*\]", System.Text.RegularExpressions.RegexOptions.CultureInvariant);

    // A pane copied text: the server keeps it as a new paste buffer.
    private static unsafe void Copied(uint pane, string text) => Call(_server.Copied, pane, Encoding.UTF8.GetBytes(text));

    // tmux's paste buffers, as the server holds them (its buffer commands):
    // each name and text, the newest first.
    private static List<(string Name, string Text)> Buffers = [];

    /// <summary>
    /// The server's paste buffers changed: each name and text ended by NUL,
    /// the newest first. The choose-buffer menu lists them.
    /// </summary>
    public static void BuffersChanged(string listed) => App.Ui.Post(() =>
    {
        var fields = listed.Split('\0');
        Buffers = [.. Enumerable.Range(0, fields.Length / 2).Select(i => (fields[2 * i], fields[(2 * i) + 1]))];
    });

    /// <summary>tmux's message-style: black on yellow.</summary>
    private static readonly Style MessageStyle = Style.Colors(Color.Black, Color.Yellow);

    /// <summary>tmux's display-time: how long a message stays on the status line.</summary>
    private const int DisplayTime = 750;

    /// <summary>
    /// tmux's display-message: text on the status line of every client of
    /// the session, for &lt;paramref name="milliseconds"/&gt;, or the display-time
    /// option when 0.
    /// </summary>
    public static void Message(uint session, string text, int milliseconds) => App.Ui.Post(() =>
    {
        if (milliseconds <= 0)
        {
            milliseconds = int.TryParse(_keys.Option("display-time"), NumberStyles.None, CultureInfo.InvariantCulture, out var given) && given > 0 ? given : DisplayTime;
        }

        foreach (var client in ClientsOf(session))
        {
            client.ShowMessage(text, TimeSpan.FromMilliseconds(milliseconds));
        }
    });

    /// <summary>tmux's paste-buffer: text into a pane's program, bracketed when it asked for that.</summary>
    public static void Paste(uint pane, string text) => App.Ui.Post(() =>
    {
        if (Programs.TryGetValue(pane, out var program))
        {
            program.Paste(text);
        }
    });

    /// <summary>
    /// tmux's pane menu, which a right click opens over the pane (after
    /// ShojiTty's Paste, when the clipboard holds text): run by a client
    /// that shows the pane, for that pane.
    /// </summary>
    private static IReadOnlyList<MenuItem> PaneMenu(uint pane) =>
        Clients.Values.FirstOrDefault(client => client.Holds(pane)) is { } client ? client.PaneMenu(pane) : [];

    /// <summary>A pane's program wrote; from the pane's own thread. Drawn, and kept, on the UI thread in order.</summary>
    public static void PaneWrote(uint pane, ReadOnlySpan<byte> output)
    {
        var chunk = output.ToArray();
        App.Ui.Post(() =>
        {
            if (Programs.TryGetValue(pane, out var program))
            {
                program.Output(chunk);
            }
        });
    }

    /// <summary>
    /// A pane's screen as the escape sequences that draw it on a terminal of
    /// its size (ShojiTty's <see cref="ScreenModel.Formatted"/>): what a
    /// client attaching to a session whose program has ended is shown before
    /// it is let go. Null when there is no such pane. From any thread.
    /// </summary>
    public static string? PaneScreen(uint pane) => OnUi(() => Programs.TryGetValue(pane, out var program) ? program.Model!.Formatted() : null);

    /// <summary>A pane's screen as text, a line per row as <c>capture-pane -p</c> prints it; null when there is no such pane. From any thread.</summary>
    public static string? PaneText(uint pane) => OnUi(() => Programs.TryGetValue(pane, out var program) ? program.Model!.Text() : null);

    /// <summary>
    /// A pane's screen and up to <paramref name="historyRows"/> rows of its
    /// history above it, cell by cell, for <c>capture --json</c> and
    /// <c>--ansi</c> (<c>Snapshot::from_cells</c> in src/snapshot.rs reads
    /// it); null when there is no such pane. From any thread.
    /// </summary>
    public static byte[]? PaneSnapshot(uint pane, int historyRows) =>
        OnUi(() => Programs.TryGetValue(pane, out var program) ? PaneCells.Encode(program.Model!, historyRows) : null);

    // Read on the UI thread, where the screens are kept, and waited for.
    private static T? OnUi<T>(Func<T?> read)
        where T : class
    {
        if (App.Ui.CheckAccess())
        {
            return read();
        }

        var reading = App.Ui.InvokeAsync(read);
        return reading.Wait(ReadPatience) ? reading.Result : throw new TimeoutException("the UI thread did not answer");
    }

    /// <summary>A pane is gone.</summary>
    public static void PaneEnded(uint pane) => App.Ui.Post(() =>
    {
        Programs.Remove(pane);
        Titles.Remove(pane);
    });

    // The program's title or progress changed: a new title goes to the
    // server (for pane_title) and to the status lines showing the pane.
    private static unsafe void TitleChanged(uint pane)
    {
        var title = Programs.TryGetValue(pane, out var program) ? program.Title ?? string.Empty : string.Empty;
        if (Titles.TryGetValue(pane, out var was) && was == title)
        {
            return;
        }

        Titles[pane] = title;
        Call(_server.PaneTitled, pane, Encoding.UTF8.GetBytes(title));
        foreach (var client in Clients.Values.Where(client => client.Shows(pane)))
        {
            client.ShowRight();
        }
    }

    /// <summary>The title tmux shows for <paramref name="pane"/>.</summary>
    private static string TitleOf(uint pane) =>
        Titles.TryGetValue(pane, out var title) && title.Length > 0 ? title : UntitledPane;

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
    public static void WindowLaidOut(uint session, LayoutCell[] cells, uint active) => App.Ui.Post(() =>
    {
        var shown = ShownOf(session);
        shown.Cells = cells;
        shown.Active = active;
        foreach (var place in cells.Where(cell => cell.IsPane))
        {
            if (Programs.TryGetValue(place.PaneOrCount, out var program))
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

    // What decides which keys after the prefix would do something.
    private readonly record struct HintState(IReadOnlyList<string> Windows, bool HasLastWindow, int Panes, bool Zoomed)
    {
        // Read from the status line's entries, tmux's "0:pwsh*Z": * the
        // current window, - the last one, Z a zoomed window.
        public static HintState Of(SessionShown shown, int panes) => new(
            shown.Windows,
            shown.Windows.Any(window => window.TrimEnd('Z').EndsWith('-')),
            panes,
            shown.Windows.Any(window => window.EndsWith("*Z", StringComparison.Ordinal)));
    }

    // What the UI knows of a session: what the server last said of it.
    private sealed class SessionShown
    {
        public string Name { get; set; } = string.Empty;

        public IReadOnlyList<string> Windows { get; set; } = [];

        public LayoutCell[] Cells { get; set; } = [];

        public uint Active { get; set; }
    }

    // One attached client: its terminal, its view, and what it shows.
    private sealed unsafe class Client(uint id, uint session, ClientTerminal terminal)
    {
        private readonly Dictionary<uint, (TerminalPane Pane, IDisposable? Showing)> _panes = [];
        private readonly ActivePaneBorders _borders = new();

        // The screen: the window above the status line, touching it as tmux
        // draws them. ShojiTty places both and keeps them the terminal's size.
        private readonly Grid _screen = new() { RowDefinitions = $"*,{StatusRows}", ShowBorders = false };

        // Where the window and the status line are, as the status options
        // (status, status-position) put them.
        private int _windowRow = WindowRow;
        private int _statusRow = StatusRow;
        private bool _statusShown = true;

        // The window as the server divided it: an element for each of its cells, in their order.
        private Element[] _cells = [];
        private string _division = string.Empty;
        private TaskBar? _status;
        private Timer? _messageTimer;
        private int _message;
        private volatile bool _prefixPending;
        private uint _active;
        private SessionShown _shown = new();

        // What the keys after the prefix do, shown while the next key is awaited.
        private ContextMenu? _hints;

        // tmux's display-panes: each pane's number over it, in the window's
        // order, while the key that chooses one is awaited.
        private readonly List<(Badge Badge, uint Pane)> _numbers = [];
        private volatile bool _numbersShown;
        private Timer? _numbersShownFor;

        public uint Session { get; } = session;

        public ClientTerminal Terminal { get; } = terminal;

        public TerminalView? View { get; private set; }

        public void Show(TerminalView view, SessionShown shown)
        {
            View = view;
            view.InputHandler = OnInput;
            view.Screen.Content = _screen;
            _status = _screen.Add(new TaskBar { Position = TaskBarPosition.BottomLeft, BarStyle = StatusStyle }, StatusRow, OnlyColumn);
            _status.Activated += OnWindowClicked;
            ShowStatus(shown);
            ShowWindow(shown);
            ApplyStatusOptions();
        }

        // tmux's status, status-position and status-style (with status-bg and
        // status-fg before it): whether the status line shows, at the top or
        // the bottom, and its colours. The window takes the rest.
        public void ApplyStatusOptions()
        {
            _statusShown = !string.Equals(_keys.Option("status"), "off", StringComparison.OrdinalIgnoreCase);
            var top = string.Equals(_keys.Option("status-position"), "top", StringComparison.OrdinalIgnoreCase);
            var rows = _statusShown ? StatusRows : 0;
            _screen.RowDefinitions = top ? $"{rows},*" : $"*,{rows}";
            (_windowRow, _statusRow) = top ? (StatusRow, WindowRow) : (WindowRow, StatusRow);

            if (_status is { } status)
            {
                Grid.SetRow(status, _statusRow);
                var style = StatusStyle;
                style = style with { Background = TmuxStyle.ColorOf(_keys.Option("status-bg") ?? string.Empty) ?? style.Background };
                style = style with { Foreground = TmuxStyle.ColorOf(_keys.Option("status-fg") ?? string.Empty) ?? style.Foreground };
                status.BarStyle = TmuxStyle.Apply(style, _keys.Option("status-style"));
                status.MessageStyle = TmuxStyle.Apply(MessageStyle, _keys.Option("message-style"));
            }

            if (_cells.Length > 0)
            {
                Grid.SetRow(_cells[0], _windowRow);
            }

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
                _server.WindowArea(id, view.Size.Width, Math.Max(1, view.Size.Height - (_statusShown ? StatusRows : 0)));
            }

            view.Screen.UpdateLayout();
            view.Invalidate();
        }

        public void ShowStatus(SessionShown shown)
        {
            _shown = shown;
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

        public bool Holds(uint pane) => _panes.ContainsKey(pane);

        // tmux's pane menu (its MouseDown3Pane binding), for the pane clicked.
        public List<MenuItem> PaneMenu(uint pane)
        {
            var state = HintState.Of(_shown, _panes.Count);
            var panes = state.Panes > 1 || state.Zoomed;
            MenuItem Run(string label, string command, bool enabled = true) => new(label, () =>
            {
                RunCommand($"select-pane -t %{pane}");
                RunCommand(command);
            }) { IsEnabled = enabled };
            return
            [
                Run("&Horizontal split", "split-window -h"),
                Run("&Vertical split", "split-window -v"),
                MenuItem.Separator,
                Run("Swap &up", "swap-pane -U", panes),
                Run("Swap &down", "swap-pane -D", panes),
                Run(state.Zoomed ? "Un&zoom" : "&Zoom", "resize-pane -Z", panes),
                Run("&Next layout", "next-layout", panes),
                MenuItem.Separator,
                Run("&Kill pane", "kill-pane"),
            ];
        }

        // The status line changed with no key or output to draw a frame
        // after it (the clock, a title, a command from another client):
        // Invalidate only resends every cell with the next frame.
        public void ShowRight()
        {
            UpdateRight();
            View?.DrawFrame();
        }

        // A message on the status line until `shown` has passed; a newer one
        // replaces it and its time.
        public void ShowMessage(string text, TimeSpan shown)
        {
            if (_status is not { } status)
            {
                return;
            }

            status.Message = text.ReplaceLineEndings(" ");
            var message = ++_message;
            _messageTimer?.Dispose();
            _messageTimer = new Timer(_ => App.Ui.Post(() => ClearMessage(message)), null, shown, Timeout.InfiniteTimeSpan);
            View?.DrawFrame();
        }

        private void ClearMessage(int message)
        {
            if (message != _message || _status is not { } status)
            {
                return;
            }

            status.Message = null;
            _messageTimer?.Dispose();
            _messageTimer = null;
            View?.DrawFrame();
        }

        // tmux's default status-right: "#{=21:pane_title}" %H:%M %d-%b-%y.
        private void UpdateRight()
        {
            if (_status is not { } status)
            {
                return;
            }

            if (StatusText("status-left", "status-left-length", StatusLeftLength) is { } left)
            {
                status.Left = left;
            }

            if (StatusText("status-right", "status-right-length", StatusRightLength) is { } right)
            {
                status.Right = right;
                return;
            }

            var title = TextCells.Truncate(TitleOf(_active), StatusTitleCells, ellipsis: string.Empty);
            var clock = DateTime.Now.ToString(StatusClock, System.Globalization.CultureInfo.InvariantCulture);
            status.Right = $"\"{title}\" {clock}";
        }

        // A status-left or status-right the configuration set: its strftime
        // codes, then its formats (the server's), at most its length's cells.
        // Null when it set none, and wmux's own is shown.
        private string? StatusText(string option, string lengthOption, int defaultLength)
        {
            if (_keys.Option(option) is not { } format)
            {
                return null;
            }

            var text = StyleMarkers.Replace(Expand(id, Strftime(format, DateTime.Now)), string.Empty);
            var length = int.TryParse(_keys.Option(lengthOption), NumberStyles.None, CultureInfo.InvariantCulture, out var given) ? given : defaultLength;
            return TextCells.Truncate(text, length, ellipsis: string.Empty);
        }

        public void ShowWindow(SessionShown shown)
        {
            _shown = shown;
            if (View is not { } view)
            {
                return;
            }

            // Cells that only changed size keep their elements, so a border
            // being dragged stays the mouse's.
            var division = DivisionOf(shown.Cells);
            var divided = division != _division;
            if (divided)
            {
                Divide(view, shown.Cells);
                _division = division;
            }

            Size(shown.Cells);
            _active = shown.Active;
            UpdateRight();
            var active = _panes.GetValueOrDefault(shown.Active).Pane;
            _borders.Active = active;
            // A menu open (the Ctrl-B keys, a question) keeps the focus; the pane gets it when the menu closes.
            if (active is not null && view.Screen.Focus.Focused is ContextMenu menu)
            {
                menu.ReturnFocus = active;
            }
            else if (active is not null)
            {
                view.Screen.Focus.Focus(active);
            }

            view.Screen.UpdateLayout();
            if (divided)
            {
                ShowPrograms(view);
            }

            view.Invalidate();
            view.DrawFrame();
        }

        // Which panes the window has and how it is divided, whatever their sizes.
        private static string DivisionOf(LayoutCell[] cells) =>
            string.Join(' ', cells.Select(cell => $"{cell.Shape}:{cell.PaneOrCount}"));

        // The window divided anew: a split container for each divided cell, a pane for each of the others.
        private void Divide(TerminalView view, LayoutCell[] cells)
        {
            foreach (var (_, showing) in _panes.Values)
            {
                showing?.Dispose();
            }

            _panes.Clear();
            if (_cells.Length > 0)
            {
                _screen.Remove(_cells[0]);
            }

            _cells = new Element[cells.Length];
            if (cells.Length > 0)
            {
                var next = 0;
                _screen.Add(CellElement(cells, ref next), _windowRow, OnlyColumn);
            }
        }

        // The element of the cell at next and, in it, of the cells it is divided into.
        private Element CellElement(LayoutCell[] cells, ref int next)
        {
            var index = next++;
            var cell = cells[index];
            if (cell.IsPane)
            {
                var pane = new TerminalPane { Chrome = PaneChrome.None };
                pane.GotFocus += OnPaneFocused;
                _panes[cell.PaneOrCount] = (pane, null);
                return _cells[index] = pane;
            }

            var orientation = cell.Shape == LayoutCell.SideBySide ? SplitOrientation.Columns : SplitOrientation.Rows;
            var split = new SplitContainer(orientation) { MinimumSize = SmallestPane, BorderTemplate = _borders };
            split.BorderMoved += OnBorderMoved;
            for (var child = 0; child < cell.PaneOrCount; child++)
            {
                split.Add(CellElement(cells, ref next), SizedLater);
            }

            return _cells[index] = split;
        }

        // Every divided cell's part takes the size the server gave it; the
        // window's own cell fills its row of the screen.
        private void Size(LayoutCell[] cells)
        {
            for (var index = 0; index < cells.Length; index++)
            {
                var (cell, element) = (cells[index], _cells[index]);
                if (element.Parent is SplitContainer split)
                {
                    split.Resize(element, split.Orientation == SplitOrientation.Columns ? cell.Columns : cell.Rows);
                }
            }
        }

        private void ShowPrograms(TerminalView view)
        {
            foreach (var (paneId, (pane, _)) in _panes.ToList())
            {
                if (Programs.TryGetValue(paneId, out var program))
                {
                    var showing = program.Show(view, new TerminalPaneController(pane) { Prefix = UnusedPanePrefix });
                    _panes[paneId] = (pane, showing);
                }
            }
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

        // The mouse dragged a border (tmux's MouseDrag1Border, bound to
        // resize-pane -M): the server gives the cell before it that size.
        private void OnBorderMoved(object? sender, SplitBorderMovedEventArgs e) =>
            RunCommand($"resize-cell {Array.IndexOf(_cells, e.Before)} {e.BeforeSize}");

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
                // The pane numbers are up: a number chooses its pane, any other key puts them away.
                if (_numbersShown)
                {
                    _numbersShown = false;
                    Post(() => ChosePaneNumber(key));
                    return Task.CompletedTask;
                }

                // A key bound on its own (bind -n) runs before anything sees it.
                if (!_prefixPending && _keys.CommandFor(KeyTables.Root, key) is { } bound)
                {
                    Post(() => RunBound(bound));
                    return Task.CompletedTask;
                }

                if (_prefixPending)
                {
                    _prefixPending = false;
                    Post(() =>
                    {
                        HideHints();
                        Prefixed(key);
                    });
                    return Task.CompletedTask;
                }

                if (key == _prefix)
                {
                    _prefixPending = true;
                    Post(ShowHints);
                    return Task.CompletedTask;
                }
            }

            View?.Dispatch(input);
            return Task.CompletedTask;
        }

        // What tmux does not have: the keys the prefix waits for, in a menu
        // by the cursor, those that would do nothing here dimmed. The next
        // key still goes to the binding; a click on an entry runs it.
        private void ShowHints()
        {
            if (!_prefixPending || View is not { } view || _hints is { IsOpen: true })
            {
                return;
            }

            var hints = new ContextMenu(HintsFor(HintState.Of(_shown, _panes.Count))) { LabelsMarkKeys = true };
            hints.Closed += (_, _) =>
            {
                _prefixPending = false;
                if (ReferenceEquals(_hints, hints))
                {
                    _hints = null;
                }

                // The panes under it are drawn by their programs, not by the
                // screen: a repaint has them draw what it covered.
                View?.Repaint();
            };
            var (row, column) = CursorOnScreen();
            var (height, _) = hints.Measure();
            var below = row + 1;
            var top = below + height <= view.Screen.Bounds.Height ? below : Math.Max(0, row - height);
            _hints = hints;
            hints.Show(view.Screen, top, column);
            view.DrawFrame();
        }

        private void HideHints()
        {
            if (_hints is { } hints)
            {
                _hints = null;
                hints.Close();
            }
        }

        // Where the active pane's cursor is on this client's screen.
        private (int Row, int Column) CursorOnScreen()
        {
            if (_panes.GetValueOrDefault(_active).Pane is not { } pane)
            {
                return (0, 0);
            }

            var bounds = pane.ScreenBounds;
            var (row, column) = Programs.TryGetValue(_active, out var program) && program.Model is { } model ? model.Cursor : (0, 0);
            return (bounds.Row + Math.Min(row, Math.Max(0, bounds.Height - 1)), bounds.Column + Math.Min(column, Math.Max(0, bounds.Width - 1)));
        }

        // One of tmux's bindings for the key after the prefix, as a command
        // (ShojiTty's RoutedCommand): labelled as VTree's are, the key marked
        // in a word for it where one fits (&Create) or in braces where none
        // does ({Space}), run by that key, and whether it does anything here.
        // Keys that come in a set (the window numbers, the arrows) are one
        // entry over their own, which the menu expands on demand.
        private sealed record Binding(RoutedCommand Command, Action? Run = null, bool Applies = true)
        {
            public IReadOnlyList<Binding> Set { get; init; } = [];

            public MenuItem Hint() => new(Command.Label, Run) { IsEnabled = Applies, Children = Set.Count > 0 ? Set.Select(member => member.Hint()).ToList() : null };

            // This binding or one of its set, whichever takes the key.
            public Binding? For(KeyInput key) => Command.Takes(key) ? this : Set.Select(member => member.For(key)).FirstOrDefault(found => found is not null);
        }

        // Every binding, in the menu's order; null where the menu draws a line.
        private List<Binding?> Bindings(HintState state)
        {
            var panes = state.Panes > 1 || state.Zoomed;
            Binding Tmux(string label, string command, bool applies = true, params KeyInput[] keys) =>
                new(new RoutedCommand(label, command, keys) { EitherCase = false }, () => RunCommand(command), applies);
            static KeyInput Key(char character, KeyModifiers modifiers = KeyModifiers.None) => new(KeyCode.Character, character, modifiers);
            // tmux's arrows: alone they select the pane that way, with Ctrl
            // they move its border one cell, with Alt five.
            List<Binding> Arrows(KeyModifiers modifiers, string written, Func<string, string> command, string what) =>
            [
                Tmux($"{{{written}←}} {what} left", command("-L"), panes, new KeyInput(KeyCode.Left, '\0', modifiers)),
                Tmux($"{{{written}→}} {what} right", command("-R"), panes, new KeyInput(KeyCode.Right, '\0', modifiers)),
                Tmux($"{{{written}↑}} {what} up", command("-U"), panes, new KeyInput(KeyCode.Up, '\0', modifiers)),
                Tmux($"{{{written}↓}} {what} down", command("-D"), panes, new KeyInput(KeyCode.Down, '\0', modifiers)),
            ];
            var windows = Enumerable.Range(0, 10).Select(number =>
            {
                var name = state.Windows.FirstOrDefault(window => window.StartsWith($"{number}:", StringComparison.Ordinal));
                return Tmux($"&{number} {name?.TrimEnd('*', '-', 'Z') ?? $"Window {number}"}", $"select-window -t :={number}", name is not null);
            }).ToList();
            var layouts = Layouts.Select((layout, at) =>
                Tmux($"{{M-{at + 1}}} {char.ToUpperInvariant(layout[0])}{layout[1..].Replace('-', ' ')}", $"select-layout {layout}", panes, Key((char)('1' + at), KeyModifiers.Alt))).ToList();
            List<Binding?> standard =
            [
                Tmux("&Create window", "new-window"),
                Tmux("&Next window", "next-window", state.Windows.Count > 1),
                Tmux("&Previous window", "previous-window", state.Windows.Count > 1),
                Tmux("&Last window", "last-window", state.HasLastWindow),
                new(new RoutedCommand("{0-9} Window by number"), Applies: state.Windows.Count > 1) { Set = windows },
                null,
                Tmux("&% Split side by side", "split-window -h"),
                Tmux("&\" Split one above the other", "split-window -v"),
                new(new RoutedCommand("{o ; q} Another pane"), Applies: panes)
                {
                    Set =
                    [
                        Tmux("&Other pane", "select-pane -t :.+", panes),
                        Tmux("&; Last pane", "last-pane", panes),
                        new(new RoutedCommand("&q Pane numbers", "Each pane's number over it; its key makes that pane active") { EitherCase = false }, ShowPaneNumbers, panes),
                    ],
                },
                new(new RoutedCommand("{Arrows} Pane that way"), Applies: panes) { Set = Arrows(KeyModifiers.None, string.Empty, way => $"select-pane {way}", "Pane") },
                Tmux(state.Zoomed ? "&Zoom off" : "&Zoom pane", "resize-pane -Z", panes),
                new(new RoutedCommand("{[ ] =} Copy and paste"))
                {
                    Set =
                    [
                        new(new RoutedCommand("&[ Copy mode", "Move through the pane and its history from the keyboard, select and copy"), CopyMode),
                        new(new RoutedCommand("&] Paste the last copy", "Paste the text copied last into the pane"), PasteBuffer, Buffers.Count > 0),
                        new(new RoutedCommand("&= Choose a copy to paste", "Pick one of the texts copied before and paste it into the pane"), ChooseBuffer, Buffers.Count > 0),
                    ],
                },
                new(new RoutedCommand("{{ }} Swap pane"), Applies: panes)
                {
                    Set = [Tmux("&{ With the previous pane", "swap-pane -U", panes), Tmux("&} With the next pane", "swap-pane -D", panes)],
                },
                new(new RoutedCommand("{C-o M-o} Rotate panes"), Applies: panes)
                {
                    Set = [Tmux("{C-o} Rotate up", "rotate-window", panes, Key('o', KeyModifiers.Control)), Tmux("{M-o} Rotate down", "rotate-window -D", panes, Key('o', KeyModifiers.Alt))],
                },
                Tmux("{Space} Next layout", "next-layout", panes, Key(' ')),
                new(new RoutedCommand("{M-1..5} Preset layout"), Applies: panes) { Set = layouts },
                new(new RoutedCommand("{C/M-Arrows} Resize pane"), Applies: panes)
                {
                    Set = [.. Arrows(KeyModifiers.Control, "C-", way => $"resize-pane {way}", "1 cell"), .. Arrows(KeyModifiers.Alt, "M-", way => $"resize-pane {way} {AltResizeCells}", "5 cells")],
                },
                // tmux's x and &: each asks first, as tmux's confirm-before does.
                new(new RoutedCommand("{x &} Kill pane or window"))
                {
                    Set =
                    [
                        new(new RoutedCommand("&x Kill pane", "Kill the pane, after asking") { EitherCase = false }, () => Confirm($"Kill pane %{_active}?", "kill-pane")),
                        new(new RoutedCommand("&& Kill window", "Kill the window and its panes, after asking"), () => Confirm($"Kill window {Plain(CurrentWindow(state))}?", "kill-window")),
                    ],
                },
                null,
                new(new RoutedCommand("&Detach", "Detach this client; the session runs on"), () => Leave(id)),
                new(new RoutedCommand($"{Braced(_prefixName)} Send the prefix", "The prefix key, to the pane's program", _prefix), SendPrefix),
            ];
            return [.. Yours(), .. WithoutReplaced(standard), new(CloseHintsCommand)];
        }

        // The keys the user bound after the prefix, first: in the menu as
        // they are when there are few, else as one entry that expands.
        private List<Binding?> Yours()
        {
            const int MostShownAsThey = 6;
            var yours = _keys.In(KeyTables.Prefix)
                .Where(bound => bound.Command is not null)
                .Select(bound => new Binding(
                    new RoutedCommand($"{Braced(bound.Name)} {bound.Command!.Replace("&", "and", StringComparison.Ordinal)}", bound.Command, bound.Key) { EitherCase = false },
                    () => RunBound(bound.Command!)))
                .ToList();
            if (yours.Count == 0)
            {
                return [];
            }

            return yours.Count <= MostShownAsThey ? [.. yours, null] : [new(new RoutedCommand("{…} Your bindings")) { Set = yours }, null];
        }

        // wmux's bindings less those the user bound again or unbound; a set
        // keeps the members left, and goes when none is.
        private static List<Binding?> WithoutReplaced(List<Binding?> standard)
        {
            bool Replaced(Binding binding) => binding.Command.Keys.Any(key => _keys.Replaces(KeyTables.Prefix, key));
            var kept = new List<Binding?>();
            foreach (var binding in standard)
            {
                var left = binding switch
                {
                    null => null,
                    { Set.Count: > 0 } set => set with { Set = set.Set.Where(member => !Replaced(member)).ToList() } is { Set.Count: > 0 } some ? some : null,
                    _ => Replaced(binding) ? null : binding,
                };
                // A line only between entries, never two together.
                if (left is not null || (binding is null && kept.Count > 0 && kept[^1] is not null))
                {
                    kept.Add(left);
                }
            }

            return kept;
        }

        // A key name in braces, marked in the menu; one that holds a brace is written plainly.
        private static string Braced(string name) => name.Contains('{', StringComparison.Ordinal) || name.Contains('}', StringComparison.Ordinal) ? name : $"{{{name}}}";

        // The prefix on to the pane's program, as the program reads it.
        private void SendPrefix() => View?.Screen.Dispatch(_prefix);

        // Shows each pane's number over it, large, the active pane's in red as
        // tmux draws them, for a second or until a key is pressed.
        private void ShowPaneNumbers()
        {
            HidePaneNumbers();
            if (View is not { } view)
            {
                return;
            }

            var number = 0;
            foreach (var cell in _shown.Cells.Where(cell => cell.Shape == LayoutCell.OnePane))
            {
                if (_panes.GetValueOrDefault(cell.PaneOrCount).Pane is { } pane)
                {
                    var badge = new Badge(number.ToString(CultureInfo.InvariantCulture)) { IsLarge = true, Style = cell.PaneOrCount == _active ? ActivePaneNumber : PaneNumber };
                    badge.Show(view.Screen, pane.ScreenBounds);
                    _numbers.Add((badge, cell.PaneOrCount));
                }

                number++;
            }

            _numbersShown = _numbers.Count > 0;
            _numbersShownFor = new Timer(_ => Post(HidePaneNumbers), null, PaneNumbersShown, Timeout.InfiniteTimeSpan);
            view.DrawFrame();
        }

        // The key pressed while the numbers were up: its pane, if it is a number of one.
        private void ChosePaneNumber(KeyInput key)
        {
            var shown = _numbers.Select(number => number.Pane).ToList();
            HidePaneNumbers();
            var chosen = Array.FindIndex(PaneNumberKeys, command => command.Takes(key));
            // As a click does: the pane takes the focus now, so the next key is already its,
            // and its GotFocus tells the server.
            if (chosen >= 0 && chosen < shown.Count && _panes.TryGetValue(shown[chosen], out var pane))
            {
                View?.Screen.Focus.Focus(pane.Pane);
            }
        }

        private void HidePaneNumbers()
        {
            _numbersShown = false;
            _numbersShownFor?.Dispose();
            _numbersShownFor = null;
            if (_numbers.Count == 0)
            {
                return;
            }

            foreach (var (badge, _) in _numbers)
            {
                badge.Close();
            }

            _numbers.Clear();
            // The panes under them are drawn by their programs: a repaint has them draw what was covered.
            View?.Repaint();
        }

        // A bound key's command: tmux's send-prefix and confirm-before are the
        // UI's, which knows the prefix and asks; any other is the server's.
        // tmux's copy mode, ShojiTty's: in the active pane, until q, Esc or a copy.
        private void CopyMode()
        {
            if (View is { } view && Programs.TryGetValue(_active, out var program))
            {
                program.CopyMode(view);
            }
        }

        // tmux's paste-buffer, the server's: the newest buffer, into the active pane.
        private void PasteBuffer() => RunCommand("paste-buffer");

        // tmux's choose-buffer: a menu of the server's buffers by the cursor,
        // newest first; a number or a click pastes one into the active pane.
        private void ChooseBuffer()
        {
            const int Numbered = 10, Shown = 40;
            if (View is not { } view || Buffers.Count == 0)
            {
                return;
            }

            var items = Buffers.Select((buffer, index) =>
            {
                var line = buffer.Text.ReplaceLineEndings(" ").Trim();
                line = line.Length > Shown ? line[..(Shown - 1)] + "…" : line;
                var key = index < Numbered ? $"&{index} " : "  ";
                return new MenuItem(key + Plain(line), () => RunCommand($"paste-buffer -b {Quoted(buffer.Name)}"));
            }).ToList();
            var menu = new ContextMenu(items) { LabelsMarkKeys = true };
            menu.Closed += (_, _) => View?.Repaint();
            var (row, column) = CursorOnScreen();
            menu.Show(view.Screen, row + 1, column);
            view.DrawFrame();
        }

        private void RunBound(string command)
        {
            var words = Words(command);
            switch (words)
            {
                case ["send-prefix"]:
                    SendPrefix();
                    return;
                case ["display-panes", ..]:
                    ShowPaneNumbers();
                    return;
                case ["copy-mode", ..]:
                    CopyMode();
                    return;
                case ["choose-buffer", ..]:
                    ChooseBuffer();
                    return;
                case ["confirm-before", "-p", var prompt, .. var asked] when asked.Length > 0:
                    Confirm(Question(prompt), string.Join(' ', asked.Select(Quoted)));
                    return;
                case ["confirm-before", .. var asked] when asked.Length > 0:
                    Confirm($"{string.Join(' ', asked)}?", string.Join(' ', asked.Select(Quoted)));
                    return;
                default:
                    RunCommand(command);
                    return;
            }
        }

        // tmux's prompt for this pane and window, less the (y/n) the menu's
        // Yes and No take the place of.
        private string Question(string prompt)
        {
            const string YesOrNo = "(y/n)";
            var question = prompt.Replace(YesOrNo, string.Empty, StringComparison.Ordinal).Trim()
                .Replace("#P", $"%{_active}", StringComparison.Ordinal)
                .Replace("#W", CurrentWindow(HintState.Of(_shown, _panes.Count)), StringComparison.Ordinal);
            return Plain(question);
        }

        // Asks, in a menu by the cursor, whether to run the command: y runs
        // it; n, Esc or a click elsewhere leaves things as they are.
        private void Confirm(string question, string command)
        {
            if (View is not { } view)
            {
                return;
            }

            var ask = new ContextMenu([new MenuItem(question, null) { IsEnabled = false }, new MenuItem("&Yes", () => RunCommand(command)), new MenuItem("&No", () => { })])
            {
                LabelsMarkKeys = true,
            };
            ask.Closed += (_, _) => View?.Repaint();
            var (row, column) = CursorOnScreen();
            ask.Show(view.Screen, row + 1, column);
            view.DrawFrame();
        }

        // The current window's name, as the status line lists it (0:pwsh*).
        private static string CurrentWindow(HintState state)
        {
            const string CurrentMark = "*";
            var current = state.Windows.FirstOrDefault(window => window.Contains(CurrentMark, StringComparison.Ordinal)) ?? string.Empty;
            return current.TrimEnd('*', '-', 'Z');
        }

        // Text shown as it is in a menu whose labels mark keys.
        private static string Plain(string text) =>
            text.Replace("&", "and", StringComparison.Ordinal).Replace("{", "(", StringComparison.Ordinal).Replace("}", ")", StringComparison.Ordinal);

        // A command line split as the server splits it: whitespace, and
        // quotes that keep what they hold in one word.
        private static string[] Words(string line)
        {
            var words = new List<string>();
            var word = new StringBuilder();
            var inWord = false;
            char? quote = null;
            foreach (var c in line)
            {
                if (quote is { } open)
                {
                    if (c == open)
                    {
                        quote = null;
                    }
                    else
                    {
                        word.Append(c);
                    }
                }
                else if (c is '\'' or '"')
                {
                    quote = c;
                    inWord = true;
                }
                else if (char.IsWhiteSpace(c))
                {
                    if (inWord)
                    {
                        words.Add(word.ToString());
                        word.Clear();
                        inWord = false;
                    }
                }
                else
                {
                    word.Append(c);
                    inWord = true;
                }
            }

            if (inWord)
            {
                words.Add(word.ToString());
            }

            return [.. words];
        }

        // A word as the server's splitter reads it back.
        private static string Quoted(string word) =>
            word.Length > 0 && !word.Any(c => char.IsWhiteSpace(c) || c is '\'' or '"') ? word : word.Contains('\'', StringComparison.Ordinal) ? $"\"{word}\"" : $"'{word}'";

        // The menu's entries: the bindings, with what they apply to now.
        private List<MenuItem> HintsFor(HintState state) =>
            Bindings(state).Select(binding => binding?.Hint() ?? MenuItem.Separator).ToList();

        // The key after the prefix runs the command bound to it, as in tmux.
        private void Prefixed(KeyInput key)
        {
            var bound = Bindings(HintState.Of(_shown, _panes.Count)).Select(binding => binding?.For(key)).FirstOrDefault(found => found is not null);
            if (bound is not null)
            {
                bound.Run?.Invoke();
                return;
            }

            // An unbound key after the prefix: both go on, as typed.
            SendPrefix();
            View?.Screen.Dispatch(key);
        }

        private static void Post(Action action) => App.Ui.Post(action);

        private void RunCommand(string command) => Call(_server.Command, id, Encoding.UTF8.GetBytes(command));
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

    // What a pane's program needs from the server: its console. Its screen
    // is kept by the program itself, so the server is never asked for one.
    private sealed unsafe class PaneRelay(uint pane) : IProgramRelay
    {
        public void Write(ReadOnlySpan<byte> input) => Call(_server.ToPane, pane, input);

        public unsafe void Resize(int columns, int rows) => _server.ResizePane(pane, columns, rows);

        public ReadOnlyMemory<byte> Screen() => ReadOnlyMemory<byte>.Empty;
    }

    // The borders between the panes of a window as tmux draws them: lines,
    // green beside the active pane (ShojiTty finds the cells beside it). In a
    // window of exactly two panes, each lights only its half of the line
    // between them (tmux's screen_redraw_pane_border).
    private sealed class ActivePaneBorders : ActiveBorderTemplate
    {
        public ActivePaneBorders() => ActiveStyle = ActiveBorderStyle;

        protected override bool Lights(SplitContainer container, SplitBorder border, int along, Element active)
        {
            if (!IsTwoPanes(container))
            {
                return base.Lights(container, border, along, active);
            }

            var length = border.Orientation == SplitOrientation.Columns ? container.Bounds.Height : container.Bounds.Width;
            var half = length / 2;
            return active == border.Before ? along <= half : active == border.After && along > half;
        }

        // The window's own split, holding two panes and nothing else.
        private static bool IsTwoPanes(SplitContainer container) =>
            container.Parent is not SplitContainer && container.Children.Count == 2 && container.Children.All(child => child is TerminalPane);
    }
}
