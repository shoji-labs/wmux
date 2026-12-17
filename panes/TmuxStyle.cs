using System.Globalization;
using ShojiTty.Terminal;

namespace Wmux.Panes;

/// <summary>
/// tmux's style strings (<c>status-style "fg=white,bg=colour235,bold"</c>) and
/// colours (<c>red</c>, <c>brightred</c>, <c>colour123</c>, <c>#1e90ff</c>,
/// <c>default</c>), as ShojiTty styles.
/// </summary>
internal static class TmuxStyle
{
    private static readonly string[] BasicNames = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];

    /// <summary>
    /// <paramref name="start"/> with what <paramref name="text"/> sets: each of
    /// its comma- or space-separated parts. A part tmux has that this does not
    /// know is left out, as a colour it cannot read is.
    /// </summary>
    public static Style Apply(Style start, string? text)
    {
        var style = start;
        foreach (var part in (text ?? string.Empty).Split([',', ' '], StringSplitOptions.RemoveEmptyEntries))
        {
            var (name, value) = part.Split('=', 2) is [var key, var given] ? (key, given) : (part, string.Empty);
            style = name.ToLowerInvariant() switch
            {
                "fg" when ColorOf(value) is { } color => style with { Foreground = color },
                "bg" when ColorOf(value) is { } color => style with { Background = color },
                "bold" or "bright" => style with { Bold = true },
                "nobold" => style with { Bold = false },
                "dim" => style with { Dim = true },
                "italics" => style with { Italic = true },
                "underscore" => style with { Underline = true },
                "blink" => style with { Blink = true },
                "reverse" => style with { Inverse = true },
                "noreverse" => style with { Inverse = false },
                "none" or "default" => new Style { Foreground = style.Foreground, Background = style.Background },
                _ => style,
            };
        }

        return style;
    }

    /// <summary>A tmux colour; null when it is none tmux names.</summary>
    public static Color? ColorOf(string text)
    {
        var name = text.Trim().ToLowerInvariant();
        if (name is "default" or "terminal")
        {
            return Color.Default;
        }

        var bright = name.StartsWith("bright", StringComparison.Ordinal);
        var basic = Array.IndexOf(BasicNames, bright ? name["bright".Length..] : name);
        if (basic >= 0)
        {
            return Color.Basic(bright ? basic + BasicNames.Length : basic);
        }

        foreach (var prefix in (string[])["colour", "color"])
        {
            if (name.StartsWith(prefix, StringComparison.Ordinal)
                && byte.TryParse(name[prefix.Length..], NumberStyles.None, CultureInfo.InvariantCulture, out var index))
            {
                return Color.Indexed(index);
            }
        }

        if (name is ['#', .. var hex] && hex.Length == 6
            && int.TryParse(hex, NumberStyles.HexNumber, CultureInfo.InvariantCulture, out var rgb))
        {
            return Color.FromRgb((byte)(rgb >> 16), (byte)(rgb >> 8), (byte)rgb);
        }

        return null;
    }
}
