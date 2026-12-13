using System.Buffers;
using System.Runtime.InteropServices;

namespace Wmux.Panes;

/// <summary>
/// The library's C exports (src/viewport.rs is the caller). A pane is a
/// handle from <c>wmux_pane_new</c>; each call that draws leaves its result in
/// the pane, read with <c>wmux_pane_pending</c> and <c>wmux_pane_take</c>.
/// One caller at a time per pane. No exception leaves an export: it would
/// end the server.
/// </summary>
internal static unsafe class PaneExports
{
    private const int Ok = 0;
    private const int Failed = -1;

    /// <summary>A pane of rows x columns at 0-based top, left of the terminal; 0 when it cannot be made.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_pane_new")]
    public static nint New(int top, int left, int rows, int columns)
    {
        try
        {
            return GCHandle.ToIntPtr(GCHandle.Alloc(new HostedPane(top, left, rows, columns)));
        }
#pragma warning disable CA1031 // the caller is native
        catch (Exception)
#pragma warning restore CA1031
        {
            return 0;
        }
    }

    [UnmanagedCallersOnly(EntryPoint = "wmux_pane_free")]
    public static void Free(nint pane)
    {
        if (pane != 0)
        {
            GCHandle.FromIntPtr(pane).Free();
        }
    }

    [UnmanagedCallersOnly(EntryPoint = "wmux_pane_move")]
    public static int Move(nint pane, int top, int left, int rows, int columns) =>
        Try(pane, hosted => hosted.Move(top, left, rows, columns));

    /// <summary>The program wrote <paramref name="length"/> bytes; <paramref name="showing"/> is a <see cref="Showing"/>.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_pane_output")]
    public static int Output(nint pane, byte* bytes, int length, int showing)
    {
        try
        {
            Of(pane).Output(new ReadOnlySpan<byte>(bytes, length), (Showing)showing);
            return Ok;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    [UnmanagedCallersOnly(EntryPoint = "wmux_pane_redraw")]
    public static int Redraw(nint pane, byte* screen, int length)
    {
        try
        {
            Of(pane).Redraw(new ReadOnlySpan<byte>(screen, length));
            return Ok;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    [UnmanagedCallersOnly(EntryPoint = "wmux_pane_cursor")]
    public static int Cursor(nint pane) => Try(pane, hosted => hosted.Cursor());

    /// <summary>How many bytes the last call left: <paramref name="replies"/> 0 for the terminal, 1 for the program.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_pane_pending")]
    public static int Pending(nint pane, int replies)
    {
        try
        {
            return Left(pane, replies).WrittenCount;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    /// <summary>Copies what the last call left into <paramref name="destination"/> and returns how many bytes that was.</summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_pane_take")]
    public static int Take(nint pane, int replies, byte* destination, int capacity)
    {
        try
        {
            var left = Left(pane, replies);
            var taken = Math.Min(left.WrittenCount, capacity);
            left.WrittenSpan[..taken].CopyTo(new Span<byte>(destination, taken));
            left.ResetWrittenCount();
            return taken;
        }
#pragma warning disable CA1031
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    private static HostedPane Of(nint pane) =>
        (HostedPane)(GCHandle.FromIntPtr(pane).Target ?? throw new ArgumentException("not a pane", nameof(pane)));

    private static ArrayBufferWriter<byte> Left(nint pane, int replies) =>
        replies == 0 ? Of(pane).Terminal : Of(pane).Replies;

    private static int Try(nint pane, Action<HostedPane> act)
    {
        try
        {
            act(Of(pane));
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
