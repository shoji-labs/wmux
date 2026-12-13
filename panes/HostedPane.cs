using System.Buffers;
using Roslyn.Utilities;
using ShojiTty.Terminal;

namespace Wmux.Panes;

/// <summary>How much of a pane's output the attached terminal gets.</summary>
internal enum Showing
{
    /// <summary>Nothing: the pane's window is not the one shown.</summary>
    Hidden = 0,

    /// <summary>Its output, with the cursor left hidden for the active pane to place.</summary>
    Shown = 1,

    /// <summary>Its output and its cursor: the active pane.</summary>
    Focused = 2,
}

/// <summary>
/// One pane's program as the attached terminal sees it: a viewport that
/// follows every byte the program writes, shown or not, so its cursor,
/// margins and modes are known the moment the pane is drawn.
/// </summary>
internal sealed class HostedPane(int top, int left, int rows, int columns)
{
    private readonly ViewportProxy _proxy = new(top, left, rows, columns);
    private readonly ArrayBufferWriter<byte> _unseen = new();

    /// <summary>What the last call drew, for the attached terminal.</summary>
    public ArrayBufferWriter<byte> Terminal { get; } = new();

    /// <summary>What the last call answered, for the program's input.</summary>
    public ArrayBufferWriter<byte> Replies { get; } = new();

    [PerformanceSensitive(PaneExports.KeystrokeLatency)]
    public void Move(int top, int left, int rows, int columns) => _proxy.Move(top, left, rows, columns);

    [PerformanceSensitive(PaneExports.KeystrokeLatency)]
    public void Output(ReadOnlySpan<byte> output, Showing showing)
    {
        Terminal.ResetWrittenCount();
        Replies.ResetWrittenCount();
        if (showing == Showing.Hidden)
        {
            _unseen.ResetWrittenCount();
            _proxy.Output(output, _unseen, Replies);
            return;
        }

        _proxy.Begin(Terminal);
        _proxy.Output(output, Terminal, Replies);
        End(showing == Showing.Focused);
    }

    /// <summary>
    /// Draws a remembered screen (the escape sequences that reproduce it) in
    /// the pane, through a viewport of its own: the program's state is not
    /// what the replay leaves behind.
    /// </summary>
    public void Redraw(ReadOnlySpan<byte> screen)
    {
        Terminal.ResetWrittenCount();
        Replies.ResetWrittenCount();
        var replay = new ViewportProxy(_proxy.Top, _proxy.Left, _proxy.Rows, _proxy.Columns);
        replay.Begin(Terminal);
        replay.Clear(Terminal);
        replay.Output(screen, Terminal, _unseen);
        replay.End(Terminal, focused: false);
        _unseen.ResetWrittenCount();
    }

    /// <summary>Leaves the terminal's cursor and input modes as the program has them.</summary>
    [PerformanceSensitive(PaneExports.KeystrokeLatency)]
    public void Cursor()
    {
        Terminal.ResetWrittenCount();
        Replies.ResetWrittenCount();
        End(focused: true);
    }

    [PerformanceSensitive(PaneExports.KeystrokeLatency)]
    private void End(bool focused)
    {
        _proxy.End(Terminal, focused);
        if (focused)
        {
            Terminal.Write(_proxy.ApplicationCursorKeys ? "\u001b[?1h"u8 : "\u001b[?1l"u8);
            Terminal.Write(_proxy.BracketedPaste ? "\u001b[?2004h"u8 : "\u001b[?2004l"u8);
        }
    }
}
