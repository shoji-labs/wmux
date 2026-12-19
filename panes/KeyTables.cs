using ShojiTty.Terminal;

namespace Wmux.Panes;

/// <summary>
/// The key tables a tmux configuration file and commands set: the prefix,
/// and what each key of a table runs, as the server describes them
/// (src/config.rs, <c>described</c>). wmux's own bindings stay in
/// <see cref="ServerUi"/>; a key bound or unbound here takes their place.
/// </summary>
internal sealed class KeyTables
{
    /// <summary>The table of the key after the prefix.</summary>
    public const string Prefix = "prefix";

    /// <summary>The table of a key on its own, before the prefix (<c>bind -n</c>).</summary>
    public const string Root = "root";

    private readonly Dictionary<string, List<BoundKey>> _tables;
    private readonly HashSet<string> _cleared;
    private readonly Dictionary<string, string> _options;

    private KeyTables(BoundKey? prefixKey, Dictionary<string, List<BoundKey>> tables, HashSet<string> cleared, Dictionary<string, string> options)
    {
        PrefixKey = prefixKey;
        _tables = tables;
        _cleared = cleared;
        _options = options;
    }

    /// <summary>No file and no command: wmux's own bindings only.</summary>
    public static KeyTables None { get; } = new(null, [], [], []);

    /// <summary>An option the file set (<c>set -g display-panes-time 2000</c>), as written, or none.</summary>
    public string? Option(string name) => _options.GetValueOrDefault(name);

    /// <summary>The prefix the file set, if it set one.</summary>
    public BoundKey? PrefixKey { get; }

    /// <summary>The keys bound or unbound in <paramref name="table"/>, in the order they were.</summary>
    public IReadOnlyList<BoundKey> In(string table) => _tables.TryGetValue(table, out var keys) ? keys : [];

    /// <summary>Whether <paramref name="key"/> no longer does what wmux binds it to in <paramref name="table"/>.</summary>
    public bool Replaces(string table, KeyInput key) => _cleared.Contains(table) || In(table).Any(bound => bound.Key == key);

    /// <summary>The command <paramref name="key"/> runs in <paramref name="table"/>, if one is bound to it.</summary>
    public string? CommandFor(string table, KeyInput key) => In(table).FirstOrDefault(bound => bound.Key == key)?.Command;

    /// <summary>The tables as the server describes them, one line each; a line it cannot read is left out.</summary>
    public static KeyTables Parse(string described)
    {
        ArgumentNullException.ThrowIfNull(described);
        BoundKey? prefix = null;
        var tables = new Dictionary<string, List<BoundKey>>(StringComparer.Ordinal);
        var cleared = new HashSet<string>(StringComparer.Ordinal);
        var options = new Dictionary<string, string>(StringComparer.Ordinal);
        foreach (var line in described.Split('\n', StringSplitOptions.RemoveEmptyEntries))
        {
            var fields = line.Split('\t');
            switch (fields)
            {
                case ["prefix", var modifiers, var what, var name] when KeyOf(modifiers, what) is { } key:
                    prefix = new BoundKey(key, name, null);
                    break;
                case ["option", var name, var value]:
                    options[name] = value;
                    break;
                case ["cleared", var table]:
                    cleared.Add(table);
                    break;
                case ["bind", var table, var modifiers, var what, var name, var command] when KeyOf(modifiers, what) is { } key:
                    if (!tables.TryGetValue(table, out var keys))
                    {
                        tables[table] = keys = [];
                    }

                    keys.Add(new BoundKey(key, name, command.Length > 0 ? command : null));
                    break;
            }
        }

        return new KeyTables(prefix, tables, cleared, options);
    }

    // A key as the server writes it: its modifier bits (ShojiTty's), and
    // c:x for a character or the name of any other key.
    private static KeyInput? KeyOf(string modifiers, string what)
    {
        if (!int.TryParse(modifiers, out var bits))
        {
            return null;
        }

        var held = (KeyModifiers)bits;
        if (what.StartsWith("c:", StringComparison.Ordinal) && what.Length == 3)
        {
            var character = what[2];
            // Ctrl-A and Ctrl-a are one control character, decoded as the lowercase letter.
            if (held.HasFlag(KeyModifiers.Control) && char.IsLetter(character))
            {
                character = char.ToLowerInvariant(character);
            }

            return new KeyInput(KeyCode.Character, character, held);
        }

        return what switch
        {
            "Space" => new KeyInput(KeyCode.Character, ' ', held),
            "Esc" => new KeyInput(KeyCode.Escape, '\0', held),
            _ when Enum.TryParse<KeyCode>(what, out var code) && code != KeyCode.Character => new KeyInput(code, '\0', held),
            _ => null, // F13 to F24: no terminal key ShojiTty reads
        };
    }
}

/// <summary>A key of a table: how tmux writes it (<c>C-a</c>), and the command it runs, none when it was unbound.</summary>
internal sealed record BoundKey(KeyInput Key, string Name, string? Command);
