using System.Runtime.InteropServices;
using System.Text;

namespace Wmux.Panes;

/// <summary>
/// The C exports of the server's UI (src/server_ui.rs is the caller): what
/// the server tells <see cref="ServerUi"/>. Sessions, panes and clients are
/// the server's own ids. Any thread may call; no exception leaves an export.
/// </summary>
internal static unsafe class UiExports
{
    private const int Ok = 0;
    private const int Failed = -1;

    /// <summary>Starts the UI with the server's callbacks (copied) and its prefix key, a control byte.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_start")]
    public static int Start(UiCallbacks* server, byte prefix)
    {
        var callbacks = *server;
        return Run(() => ServerUi.Start(callbacks, prefix));
    }

    /// <summary>The key tables a configuration file or a command set, as <see cref="KeyTables.Parse"/> reads them.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_keys_bound")]
    public static int KeysBound(byte* described, int length)
    {
        var text = Encoding.UTF8.GetString(described, length);
        return Run(() => ServerUi.KeysBound(text));
    }

    /// <summary>The server's paste buffers changed: each name and text ended by NUL, the newest first.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_buffers")]
    public static int Buffers(byte* listed, int length)
    {
        var text = Encoding.UTF8.GetString(listed, length);
        return Run(() => ServerUi.BuffersChanged(text));
    }

    /// <summary>tmux's display-message: text on the status line of a session's clients, for a time in milliseconds (0: display-time).</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_message")]
    public static int Message(uint session, byte* bytes, int length, int milliseconds)
    {
        var text = Encoding.UTF8.GetString(bytes, length);
        return Run(() => ServerUi.Message(session, text, milliseconds));
    }

    /// <summary>tmux's paste-buffer: text into a pane's program.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_paste")]
    public static int Paste(uint pane, byte* bytes, int length)
    {
        var text = Encoding.UTF8.GetString(bytes, length);
        return Run(() => ServerUi.Paste(pane, text));
    }

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_pane_new")]
    public static int PaneNew(uint pane, int columns, int rows) => Run(() => ServerUi.PaneStarted(pane, columns, rows));

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_pane_output")]
    public static int PaneOutput(uint pane, byte* bytes, int length)
    {
        try
        {
            ServerUi.PaneWrote(pane, new ReadOnlySpan<byte>(bytes, length));
            return Ok;
        }
#pragma warning disable CA1031 // the caller is native
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    /// <summary>
    /// A pane's screen as UTF-8 text into <paramref name="destination"/>:
    /// its length, which may exceed <paramref name="capacity"/> (then ask
    /// again with room enough), or -1 when there is no such pane or the UI
    /// did not answer. Waits for the UI thread.
    /// </summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_pane_text")]
    public static int PaneText(uint pane, byte* destination, int capacity) =>
        Answer(() => ServerUi.PaneText(pane) is { } text ? Encoding.UTF8.GetBytes(text) : null, destination, capacity);

    /// <summary>A pane's screen as escape sequences (<see cref="ServerUi.PaneScreen"/>), as <see cref="PaneText"/> answers.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_pane_screen")]
    public static int PaneScreen(uint pane, byte* destination, int capacity) =>
        Answer(() => ServerUi.PaneScreen(pane) is { } screen ? Encoding.UTF8.GetBytes(screen) : null, destination, capacity);

    /// <summary>
    /// A pane's cells with up to <paramref name="historyRows"/> rows of its
    /// history (<see cref="PaneCells"/>) into <paramref name="destination"/>,
    /// as <see cref="PaneText"/> answers.
    /// </summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_pane_snapshot")]
    public static int PaneSnapshot(uint pane, int historyRows, byte* destination, int capacity) =>
        Answer(() => ServerUi.PaneSnapshot(pane, historyRows), destination, capacity);

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_pane_end")]
    public static int PaneEnd(uint pane) => Run(() => ServerUi.PaneEnded(pane));

    /// <summary>A session's status: UTF-8 lines, its name and then each window as tmux lists it.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_session")]
    public static int Session(uint session, byte* status, int length)
    {
        try
        {
            var lines = Encoding.UTF8.GetString(status, length).Split('\n');
            ServerUi.SessionNamed(session, lines[0], lines[1..]);
            return Ok;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    /// <summary>A session's current window: its <paramref name="count"/> cells, and its active pane.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_window")]
    public static int Window(uint session, LayoutCell* cells, int count, uint active)
    {
        try
        {
            ServerUi.WindowLaidOut(session, new ReadOnlySpan<LayoutCell>(cells, count).ToArray(), active);
            return Ok;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_client_attach")]
    public static int ClientAttach(uint client, uint session, int columns, int rows) =>
        Run(() => ServerUi.ClientAttached(client, session, columns, rows));

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_client_input")]
    public static int ClientInput(uint client, byte* bytes, int length)
    {
        try
        {
            ServerUi.ClientTyped(client, new ReadOnlySpan<byte>(bytes, length));
            return Ok;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_client_resize")]
    public static int ClientResize(uint client, int columns, int rows) => Run(() => ServerUi.ClientResized(client, columns, rows));

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_client_leave")]
    public static int ClientLeave(uint client) => Run(() => ServerUi.ClientLeft(client));

    // An answer copied out when it fits; its length either way.
    private static int Answer(Func<byte[]?> read, byte* destination, int capacity)
    {
        try
        {
            if (read() is not { } answer)
            {
                return Failed;
            }

            if (answer.Length <= capacity)
            {
                answer.CopyTo(new Span<byte>(destination, capacity));
            }

            return answer.Length;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    private static int Run(Action call)
    {
        try
        {
            call();
            return Ok;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }
}
