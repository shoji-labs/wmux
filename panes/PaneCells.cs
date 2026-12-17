using System.Buffers.Binary;
using System.Text;
using ShojiTty.Terminal;

namespace Wmux.Panes;

/// <summary>
/// A pane's cells as the server reads them for a snapshot
/// (<c>Snapshot::from_cells</c> in src/snapshot.rs): a header of five
/// little-endian u16s (columns, rows, history rows, cursor column, cursor
/// row), then row by row, oldest history first, each cell as its character
/// (u32), its foreground and background (each a <see cref="ColorKind"/>
/// byte, an index and red, green, blue) and a byte of flags.
/// </summary>
internal static class PaneCells
{
    public const int HeaderBytes = 5 * sizeof(ushort);
    public const int CellBytes = sizeof(uint) + (2 * ColorBytes) + 1;
    public const byte Bold = 1;
    public const byte Inverse = 2;
    private const int ColorBytes = 5;

    /// <summary>The screen of <paramref name="model"/> and up to <paramref name="historyRows"/> rows of its history above it.</summary>
    public static byte[] Encode(ScreenModel model, int historyRows)
    {
        var (rows, columns) = (model.Rows, model.Columns);
        var history = Math.Min(Math.Clamp(historyRows, 0, model.HistoryCount), ushort.MaxValue - rows);
        var first = model.HistoryCount - history;
        var bytes = new byte[HeaderBytes + ((history + rows) * columns * CellBytes)];
        var at = bytes.AsSpan();
        var (cursorRow, cursorColumn) = model.Cursor;
        foreach (var n in new[] { columns, history + rows, history, cursorColumn, cursorRow })
        {
            BinaryPrimitives.WriteUInt16LittleEndian(at, (ushort)n);
            at = at[sizeof(ushort)..];
        }

        for (var line = first; line < first + history + rows; line++)
        {
            for (var column = 0; column < columns; column++)
            {
                var cell = model.Cell(line, column);
                BinaryPrimitives.WriteUInt32LittleEndian(at, (uint)Character(cell.Text));
                Colour(at[sizeof(uint)..], cell.Foreground);
                Colour(at[(sizeof(uint) + ColorBytes)..], cell.Background);
                at[CellBytes - 1] = (byte)((cell.Bold ? Bold : 0) | (cell.Inverse ? Inverse : 0));
                at = at[CellBytes..];
            }
        }

        return bytes;
    }

    // The first character of a cell, a blank for the right half of a wide one.
    private static int Character(string text) =>
        text.Length > 0 && Rune.DecodeFromUtf16(text, out var rune, out _) == System.Buffers.OperationStatus.Done ? rune.Value : ' ';

    private static void Colour(Span<byte> at, Color color)
    {
        at[0] = (byte)color.Kind;
        at[1] = color.Index;
        at[2] = color.R;
        at[3] = color.G;
        at[4] = color.B;
    }
}
