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
}
#pragma warning restore CS0649

/// <summary>
/// The server's UI: one <see cref="HeadlessApplication"/> for every session
/// and client of the server (shoji-labs/wmux#57). The server tells it what
/// its programs write and what its clients type; it decides what each
/// client's terminal shows, and tells the server what to do.
/// </summary>
internal static class ServerUi
{
    /// <summary>tmux's prefix key, Ctrl-B.</summary>
    private static readonly KeyInput TmuxPrefix = new(KeyCode.Character, 'b', KeyModifiers.Control);

    /// <summary>The byte the prefix key types when it is sent on (prefix twice).</summary>
    private const byte PrefixByte = 0x02;

    /// <summary>
    /// The pane controller's own prefix, moved to a chord no one types: wmux's
    /// prefix is decided before a key reaches the pane.
    /// </summary>
    private static readonly KeyInput UnusedPanePrefix = new(KeyCode.F12, '\0', KeyModifiers.Control | KeyModifiers.Alt | KeyModifiers.Shift);

    private static readonly Dictionary<uint, RelayedProgram> Programs = [];
    private static readonly Dictionary<uint, Client> Clients = [];
    private static HeadlessApplication? _app;
    private static UiCallbacks _server;

    private static HeadlessApplication App => _app ?? throw new InvalidOperationException("the UI has not started");

    /// <summary>Starts the UI on a thread of its own.</summary>
    public static void Start(UiCallbacks server)
    {
        if (_app is not null)
        {
            return;
        }

        _server = server;
        _app = new HeadlessApplication("wmux UI");
    }

    /// <summary>A pane's program started, <paramref name="columns"/> by <paramref name="rows"/>.</summary>
    public static void PaneStarted(uint pane, int columns, int rows) =>
        App.Ui.Post(() => Programs[pane] = new RelayedProgram(App.Ui, new PaneRelay(pane), columns, rows));

    /// <summary>A pane's program wrote; from the pane's own thread.</summary>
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

    /// <summary>A pane is gone.</summary>
    public static void PaneEnded(uint pane) => App.Ui.Post(() => Programs.Remove(pane));

    /// <summary>A client attached with a terminal of <paramref name="columns"/> by <paramref name="rows"/>, to be shown <paramref name="pane"/>.</summary>
    public static void ClientAttached(uint client, uint pane, int columns, int rows)
    {
        var terminal = new ClientTerminal(client);
        App.Ui.Post(() => Clients[client] = new Client(client, terminal));
        _ = AttachAsync(client, terminal, pane, new TerminalSize(columns, rows));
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
            known.Fit();
        }
    });

    /// <summary>A client left.</summary>
    public static void ClientLeft(uint client) => App.Ui.Post(() =>
    {
        if (Clients.Remove(client, out var known))
        {
            known.Terminal.Ended();
            if (known.View is { } view)
            {
                App.Detach(view);
            }
        }
    });

    private static async Task AttachAsync(uint client, ClientTerminal terminal, uint pane, TerminalSize size)
    {
        try
        {
            var view = await App.AttachAsync(terminal, terminal, size, new ApplicationOptions { Name = "wmux", MinimumSize = new TerminalSize(1, 1) });
            await App.Ui.InvokeAsync(() =>
            {
                if (!Clients.TryGetValue(client, out var known))
                {
                    App.Detach(view); // it left while attaching
                    return;
                }

                known.Show(view, pane);
            });
        }
#pragma warning disable CA1031 // the UI must outlive one client's failure
        catch (Exception)
#pragma warning restore CA1031
        {
            unsafe
            {
                _server.DetachClient(client);
            }
        }
    }

    // One attached client: its terminal, its view, and the pane it shows.
    private sealed class Client(uint id, ClientTerminal terminal)
    {
        private bool _prefixPending;
        private RelayedProgram? _shown;
        private uint _shownPane;
        private TerminalPane? _pane;

        public ClientTerminal Terminal { get; } = terminal;

        public TerminalView? View { get; private set; }

        public void Show(TerminalView view, uint pane)
        {
            View = view;
            view.InputHandler = OnInput;
            if (!Programs.TryGetValue(pane, out var program))
            {
                return;
            }

            _shown = program;
            _shownPane = pane;
            _pane = view.Screen.Add(new TerminalPane { Chrome = PaneChrome.None, Bounds = new Rect(0, 0, view.Size.Height, view.Size.Width) });
            var controller = new TerminalPaneController(_pane) { Prefix = UnusedPanePrefix };
            view.Screen.Focus.Focus(_pane);
            view.Screen.UpdateLayout();
            Fit();
            program.Show(view, controller);
        }

        // The pane takes the whole terminal, and the program its size: the
        // client that attached or resized last decides it, as before.
        public void Fit()
        {
            if (View is not { } view || _pane is null || _shown is null)
            {
                return;
            }

            _pane.Bounds = new Rect(0, 0, view.Size.Height, view.Size.Width);
            view.Screen.UpdateLayout();
            _shown.Resize(view.Size.Width, view.Size.Height);
        }

        // On the view's input thread: the prefix key is decided here, before
        // a key reaches the pane.
        private Task OnInput(InputEvent input)
        {
            if (input is KeyInput key)
            {
                if (_prefixPending)
                {
                    _prefixPending = false;
                    if (key == TmuxPrefix)
                    {
                        Post(() => TypeIntoPane([PrefixByte]));
                        return Task.CompletedTask;
                    }

                    if (key is { Key: KeyCode.Character, Character: 'd' or 'D', Modifiers: KeyModifiers.None or KeyModifiers.Shift })
                    {
                        Post(Detach);
                        return Task.CompletedTask;
                    }

                    // An unbound key after the prefix: both go on, as typed.
                    Post(() => TypeIntoPane([PrefixByte]));
                }
                else if (key == TmuxPrefix)
                {
                    _prefixPending = true;
                    return Task.CompletedTask;
                }
            }

            View?.Dispatch(input);
            return Task.CompletedTask;
        }

        private static void Post(Action action) => App.Ui.Post(action);

        private unsafe void TypeIntoPane(byte[] bytes)
        {
            if (_shown is null)
            {
                return;
            }

            fixed (byte* start = bytes)
            {
                _server.ToPane(_shownPane, start, bytes.Length);
            }
        }

        private void Detach()
        {
            unsafe
            {
                _server.DetachClient(id);
            }
        }
    }

    // A client's terminal at the other end of the server's pipe: frames go
    // to the server for it, and what it types comes from the server.
    private sealed class ClientTerminal(uint client) : ITerminalOutput, ITerminalInput
    {
        private readonly Decoder _utf8 = Encoding.UTF8.GetDecoder();
        private readonly List<byte[]> _early = []; // typed before the view reads
        private ITerminalInputSink? _sink;
        private bool _ended;

        public unsafe void Write(ReadOnlySpan<byte> frame)
        {
            fixed (byte* start = frame)
            {
                _server.ToClient(client, start, frame.Length);
            }
        }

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
    private sealed class PaneRelay(uint pane) : IProgramRelay
    {
        private const int FirstGuess = 64 * 1024;

        public unsafe void Write(ReadOnlySpan<byte> input)
        {
            fixed (byte* start = input)
            {
                _server.ToPane(pane, start, input.Length);
            }
        }

        public unsafe void Resize(int columns, int rows) => _server.ResizePane(pane, columns, rows);

        public unsafe ReadOnlyMemory<byte> Screen()
        {
            var buffer = new byte[FirstGuess];
            while (true)
            {
                int length;
                fixed (byte* start = buffer)
                {
                    length = _server.PaneScreen(pane, start, buffer.Length);
                }

                if (length <= buffer.Length)
                {
                    return buffer.AsMemory(0, Math.Max(0, length));
                }

                buffer = new byte[length];
            }
        }
    }
}
