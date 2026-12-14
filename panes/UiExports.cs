using System.Runtime.InteropServices;

namespace Wmux.Panes;

/// <summary>
/// The C exports of the server's UI (src/server_ui.rs is the caller): what
/// the server tells <see cref="ServerUi"/>. Panes and clients are the
/// server's own ids. Any thread may call; no exception leaves an export.
/// </summary>
internal static unsafe class UiExports
{
    private const int Ok = 0;
    private const int Failed = -1;

    /// <summary>Starts the UI with the server's callbacks (copied).</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_start")]
    public static int Start(UiCallbacks* server) => Run(() => ServerUi.Start(*server));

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

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_pane_end")]
    public static int PaneEnd(uint pane) => Run(() => ServerUi.PaneEnded(pane));

    [UnmanagedCallersOnly(EntryPoint = "wmux_ui_client_attach")]
    public static int ClientAttach(uint client, uint pane, int columns, int rows) =>
        Run(() => ServerUi.ClientAttached(client, pane, columns, rows));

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
