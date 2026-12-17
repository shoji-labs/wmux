using System.Runtime.InteropServices;
using ShojiTty.Pty;

namespace Wmux.Panes;

/// <summary>
/// What the attach client gave the library to reach its session
/// (<c>RelayCallbacks</c> in src/client_ui.rs): function pointers, each given
/// <see cref="Context"/> back.
/// </summary>
#pragma warning disable CS0649 // filled by the client, never by C#
internal unsafe struct RelayCallbacks
{
    /// <summary>The client's own, given back with every call.</summary>
    public nint Context;

    /// <summary>Waits for what the terminal is to show next: (context, destination, capacity) → its length, 0 when there is no more.</summary>
    public delegate* unmanaged<nint, byte*, int, int> Read;

    /// <summary>Bytes typed at the terminal, or the relay's answers for it: (context, bytes, length).</summary>
    public delegate* unmanaged<nint, byte*, int, void> Typed;

    /// <summary>The terminal's size, at the start and when it changes: (context, columns, rows).</summary>
    public delegate* unmanaged<nint, int, int, void> Resized;
}
#pragma warning restore CS0649

/// <summary>
/// The C exports of the attach client's side (src/client_ui.rs is the
/// caller): the terminal the client runs in is ShojiTty's to read and write
/// (<see cref="ConsoleRelay"/>), and the client only carries bytes to and
/// from its session.
/// </summary>
internal static unsafe class ClientExports
{
    private const int Ok = 0;
    private const int Failed = -1;

    // What the client asks of the relay (src/client_ui.rs, RelayOptions).
    private const int AlternateScreen = 1;
    private const int AnswersClipboard = 2;
    private const int GivesBackModes = 4;
    private const int WrapsWhereTold = 8;

    /// <summary>
    /// Relays between the console this process is on and the client's
    /// callbacks until <c>Read</c> answers 0, then puts the console back.
    /// <paramref name="options"/> are flags: 1 the alternate screen, 2
    /// clipboard requests answered, 4 modes given back at the end, 8 no line
    /// break of the console's own at the right margin.
    /// </summary>
    [UnmanagedCallersOnly(EntryPoint = "wmux_client_relay")]
    public static int Relay(RelayCallbacks* callbacks, int options)
    {
        try
        {
            if (!OperatingSystem.IsWindows())
            {
                return Failed;
            }

            ConsoleRelay.Run(new Peer(*callbacks), new ConsoleRelayOptions
            {
                AlternateScreen = (options & AlternateScreen) != 0,
                AnswersClipboard = (options & AnswersClipboard) != 0,
                GivesBackModes = (options & GivesBackModes) != 0,
                WrapsWhereTold = (options & WrapsWhereTold) != 0,
            });
            return Ok;
        }
#pragma warning disable CA1031 // the caller is native
        catch (Exception)
#pragma warning restore CA1031
        {
            return Failed;
        }
    }

    // The client, as the relay's other side.
    private sealed class Peer(RelayCallbacks client) : IConsoleRelayPeer
    {
        public int Read(Span<byte> frame)
        {
            fixed (byte* start = frame)
            {
                return Math.Max(0, client.Read(client.Context, start, frame.Length));
            }
        }

        public void Typed(ReadOnlySpan<byte> input)
        {
            fixed (byte* start = input)
            {
                client.Typed(client.Context, start, input.Length);
            }
        }

        public void Resized(int columns, int rows) => client.Resized(client.Context, columns, rows);
    }
}
