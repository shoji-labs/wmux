//! A screen snapshot: characters *and* colours.
//!
//! `capture` returns plain text, which is enough to check what a shell
//! printed but not to see what a full-screen program looks like: highlight
//! bars, colour-coded file types, and dialog frames are all attributes. A
//! [`Snapshot`] keeps one console attribute per cell.
//!
//! Attributes use the classic console encoding regardless of backend, since
//! that is what a legacy program actually writes: the low nibble is the
//! foreground colour, the high nibble the background, each `IRGB` (bit 3 is
//! intensity, then red, green, blue). `0x1E` is bright yellow on blue. ConPTY
//! sessions are converted to the same encoding from the UI's screen model, mapping
//! 256-colour and RGB values to the nearest of the 16.

/// One character cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    /// Console attribute: `bg << 4 | fg`, each IRGB.
    pub attr: u8,
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            ch: ' ',
            attr: DEFAULT_ATTR,
        }
    }
}

/// Light grey on black: the console's own default.
pub const DEFAULT_ATTR: u8 = 0x07;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub cols: u16,
    /// Rows in `cells`, including `history`.
    pub rows: u16,
    /// How many of the leading rows are scrollback above the visible screen.
    pub history: u16,
    /// Cursor position relative to the visible screen.
    pub cursor_x: u16,
    pub cursor_y: u16,
    /// Row-major, `cols * rows` long.
    pub cells: Vec<Cell>,
}

impl Snapshot {
    pub fn blank(cols: u16, rows: u16) -> Snapshot {
        Snapshot {
            cols,
            rows,
            history: 0,
            cursor_x: 0,
            cursor_y: 0,
            cells: vec![Cell::default(); cols as usize * rows as usize],
        }
    }

    pub fn row(&self, y: u16) -> &[Cell] {
        let start = y as usize * self.cols as usize;
        &self.cells[start..start + self.cols as usize]
    }

    /// Each row with trailing blanks removed.
    pub fn lines(&self) -> Vec<String> {
        (0..self.rows)
            .map(|y| {
                let s: String = self.row(y).iter().map(|c| c.ch).collect();
                s.trim_end().to_string()
            })
            .collect()
    }

    /// The rows as text, newline separated, with trailing blank rows dropped
    /// so the output matches what `capture` has always printed.
    pub fn to_text(&self) -> String {
        let mut lines = self.lines();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// The attributes of row `y` as two hex digits per cell.
    pub fn attr_hex(&self, y: u16) -> String {
        use std::fmt::Write;
        let mut s = String::with_capacity(self.cols as usize * 2);
        for c in self.row(y) {
            let _ = write!(s, "{:02X}", c.attr);
        }
        s
    }

    /// JSON with untrimmed `lines` and parallel `attrs`, so column `x` of
    /// `lines[y]` is described by `attrs[y][2x..2x+2]`.
    ///
    /// Hand-written to keep the dependency list as small as the rest of the
    /// crate; the shape is fixed and flat.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "{{\"cols\":{},\"rows\":{},\"history\":{},\"cursor\":{{\"x\":{},\"y\":{}}},\"lines\":[",
            self.cols,
            self.rows - self.history,
            self.history,
            self.cursor_x,
            self.cursor_y
        ));
        for y in 0..self.rows {
            if y > 0 {
                out.push(',');
            }
            let s: String = self.row(y).iter().map(|c| c.ch).collect();
            push_json_string(&mut out, &s);
        }
        out.push_str("],\"attrs\":[");
        for y in 0..self.rows {
            if y > 0 {
                out.push(',');
            }
            out.push('"');
            out.push_str(&self.attr_hex(y));
            out.push('"');
        }
        out.push_str("]}");
        out
    }

    /// The screen as VT text that redraws it in colour on any terminal:
    /// `Get-Content -Raw file | Write-Host` or straight to the console.
    ///
    /// Starts by asking the terminal to become the session's size
    /// (`CSI 8;rows;cols t`, honoured by conhost and xterm, ignored by
    /// terminals that do not resize on request), then clears and homes. Each
    /// run of cells with one attribute gets a single SGR, using the 16 basic
    /// colours so the output looks the same as the console it came from.
    pub fn to_ansi(&self) -> String {
        let mut out = String::with_capacity(self.cells.len() * 2);
        out.push_str(&format!(
            "\x1b[8;{};{}t\x1b[2J\x1b[H",
            self.rows - self.history,
            self.cols
        ));
        for y in 0..self.rows {
            let mut prev = None;
            for cell in self.row(y) {
                if prev != Some(cell.attr) {
                    out.push_str(&sgr(cell.attr));
                    prev = Some(cell.attr);
                }
                out.push(cell.ch);
            }
            out.push_str("\x1b[0m");
            if y + 1 < self.rows {
                out.push_str("\r\n");
            }
        }
        out
    }

    /// Wire encoding: five u16 header fields, then `ch u32, attr u8` per cell.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(10 + self.cells.len() * 5);
        for n in [
            self.cols,
            self.rows,
            self.history,
            self.cursor_x,
            self.cursor_y,
        ] {
            v.extend_from_slice(&n.to_le_bytes());
        }
        for c in &self.cells {
            v.extend_from_slice(&(c.ch as u32).to_le_bytes());
            v.push(c.attr);
        }
        v
    }

    pub fn decode(b: &[u8]) -> Option<Snapshot> {
        if b.len() < 10 {
            return None;
        }
        let u = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let (cols, rows, history, cursor_x, cursor_y) = (u(0), u(2), u(4), u(6), u(8));
        let n = cols as usize * rows as usize;
        let body = &b[10..];
        if body.len() != n * 5 || history > rows {
            return None;
        }
        let cells = body
            .chunks_exact(5)
            .map(|c| Cell {
                ch: char::from_u32(u32::from_le_bytes([c[0], c[1], c[2], c[3]])).unwrap_or('?'),
                attr: c[4],
            })
            .collect();
        Some(Snapshot {
            cols,
            rows,
            history,
            cursor_x,
            cursor_y,
            cells,
        })
    }

    /// Reads a pane's cells as the UI gives them (`PaneCells` in
    /// `panes/PaneCells.cs`): a header of five little-endian u16s (columns,
    /// rows, history rows, cursor column, cursor row), then each cell as its
    /// character (u32), its foreground and background (each a colour kind,
    /// an index and red, green, blue) and a byte of flags. `None` when the
    /// bytes are not that.
    pub fn from_cells(b: &[u8]) -> Option<Snapshot> {
        const HEADER: usize = 10;
        const COLOUR: usize = 5;
        const CELL: usize = 4 + 2 * COLOUR + 1;
        if b.len() < HEADER {
            return None;
        }
        let u = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let (cols, rows, history, cursor_x, cursor_y) = (u(0), u(2), u(4), u(6), u(8));
        let body = &b[HEADER..];
        if body.len() != usize::from(cols) * usize::from(rows) * CELL || history > rows {
            return None;
        }
        let colour = |c: &[u8]| Colour::of(c[0], c[1], (c[2], c[3], c[4]));
        let cells = body
            .chunks_exact(CELL)
            .map(|c| {
                let ch = char::from_u32(u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .filter(|ch| *ch != '\0')
                    .unwrap_or(' ');
                let flags = c[CELL - 1];
                let attr = console_attr(
                    colour(&c[4..4 + COLOUR]),
                    colour(&c[4 + COLOUR..4 + 2 * COLOUR]),
                    flags & BOLD != 0,
                    flags & INVERSE != 0,
                );
                Cell { ch, attr }
            })
            .collect();
        Some(Snapshot {
            cols,
            rows,
            history,
            cursor_x,
            cursor_y,
            cells,
        })
    }
}

/// A cell's flags as the UI gives them.
const BOLD: u8 = 1;
const INVERSE: u8 = 2;

/// A cell's colour as the UI gives it (ShojiTty's `ColorKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Colour {
    Default,
    /// One of the 16, in ANSI order.
    Basic(u8),
    /// An entry of the 256-colour palette.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl Colour {
    fn of(kind: u8, index: u8, (r, g, b): (u8, u8, u8)) -> Colour {
        match kind {
            1 => Colour::Basic(index),
            2 => Colour::Indexed(index),
            3 => Colour::Rgb(r, g, b),
            _ => Colour::Default,
        }
    }
}

/// A cell's colours as a console attribute byte.
fn console_attr(foreground: Colour, background: Colour, bold: bool, inverse: bool) -> u8 {
    let mut fg = match foreground {
        Colour::Default => 0x7,
        c => to_console16(c),
    };
    let mut bg = match background {
        Colour::Default => 0x0,
        c => to_console16(c),
    };
    // Bold on a basic colour is how most terminals show "bright".
    if bold && fg < 8 {
        fg |= 8;
    }
    if inverse {
        std::mem::swap(&mut fg, &mut bg);
    }
    (bg << 4) | fg
}

/// Converts an indexed or RGB colour to the nearest console colour.
fn to_console16(c: Colour) -> u8 {
    let (r, g, b) = match c {
        Colour::Default => return 7,
        Colour::Basic(i) => return ansi_to_console(i & 15),
        Colour::Indexed(i) if i < 16 => return ansi_to_console(i),
        Colour::Indexed(i) => xterm256_rgb(i),
        Colour::Rgb(r, g, b) => (r, g, b),
    };
    nearest16(r, g, b)
}

/// ANSI orders colours `BGR` (1 is red); the console orders them `RGB`
/// (4 is red). Swap bits 0 and 2, keep intensity.
pub fn ansi_to_console(i: u8) -> u8 {
    let base = i & 7;
    let swapped = ((base & 1) << 2) | (base & 2) | ((base & 4) >> 2);
    swapped | (i & 8)
}

fn xterm256_rgb(i: u8) -> (u8, u8, u8) {
    if i >= 232 {
        let v = 8 + (i - 232) * 10;
        return (v, v, v);
    }
    let i = i - 16;
    let level = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
    (level(i / 36), level((i / 6) % 6), level(i % 6))
}

/// The classic console palette, indexed by console colour.
const CONSOLE_RGB: [(u8, u8, u8); 16] = [
    (0, 0, 0),
    (0, 0, 128),
    (0, 128, 0),
    (0, 128, 128),
    (128, 0, 0),
    (128, 0, 128),
    (128, 128, 0),
    (192, 192, 192),
    (128, 128, 128),
    (0, 0, 255),
    (0, 255, 0),
    (0, 255, 255),
    (255, 0, 0),
    (255, 0, 255),
    (255, 255, 0),
    (255, 255, 255),
];

fn nearest16(r: u8, g: u8, b: u8) -> u8 {
    let dist = |&(pr, pg, pb): &(u8, u8, u8)| {
        let d = |a: u8, b: u8| (a as i32 - b as i32).pow(2);
        d(r, pr) + d(g, pg) + d(b, pb)
    };
    CONSOLE_RGB
        .iter()
        .enumerate()
        .min_by_key(|(_, p)| dist(p))
        .map_or(7, |(i, _)| i as u8)
}

/// The SGR sequence for a console attribute. Console colours are IRGB and
/// ANSI ones IBGR, so [`ansi_to_console`] (which swaps red and blue) maps
/// both ways.
fn sgr(attr: u8) -> String {
    let fg = ansi_to_console(attr & 0x0F);
    let bg = ansi_to_console(attr >> 4);
    let fg = if fg < 8 { 30 + fg } else { 90 + fg - 8 };
    let bg = if bg < 8 { 40 + bg } else { 100 + bg - 8 };
    format!("\x1b[0;{fg};{bg}m")
}

fn push_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Snapshot {
        let mut s = Snapshot::blank(3, 2);
        s.cells[0] = Cell {
            ch: 'a',
            attr: 0x1E,
        };
        s.cells[1] = Cell {
            ch: '"',
            attr: 0x70,
        };
        s.cursor_x = 1;
        s
    }

    #[test]
    fn wire_roundtrip() {
        let s = sample();
        assert_eq!(Snapshot::decode(&s.encode()), Some(s));
    }

    #[test]
    fn decode_rejects_a_body_of_the_wrong_length() {
        let mut bytes = sample().encode();
        bytes.pop();
        assert_eq!(Snapshot::decode(&bytes), None);
    }

    #[test]
    fn text_trims_trailing_blanks_and_blank_rows() {
        assert_eq!(sample().to_text(), "a\"");
    }

    #[test]
    fn json_escapes_and_keeps_columns_aligned() {
        let json = sample().to_json();
        assert!(json.contains(r#""lines":["a\" ","   "]"#), "{json}");
        assert!(json.contains(r#""attrs":["1E7007","070707"]"#), "{json}");
        assert!(json.contains(r#""cursor":{"x":1,"y":0}"#), "{json}");
    }

    #[test]
    fn ansi_resizes_then_colours_each_run_once() {
        let ansi = sample().to_ansi();
        assert!(ansi.starts_with("\x1b[8;2;3t\x1b[2J\x1b[H"), "{ansi:?}");
        // 1E: bright yellow on blue. 70: black on grey. 07: grey on black.
        assert!(
            ansi.contains("\x1b[0;93;44ma\x1b[0;30;47m\"\x1b[0;37;40m \x1b[0m\r\n"),
            "{ansi:?}"
        );
        // The second row is one run, so one SGR.
        assert!(ansi.ends_with("\x1b[0;37;40m   \x1b[0m"), "{ansi:?}");
    }

    #[test]
    fn sgr_covers_bright_backgrounds() {
        assert_eq!(sgr(0xF0), "\x1b[0;30;107m");
        assert_eq!(sgr(0x1B), "\x1b[0;96;44m");
    }

    #[test]
    fn ansi_colours_map_to_console_order() {
        assert_eq!(ansi_to_console(1), 4); // red
        assert_eq!(ansi_to_console(4), 1); // blue
        assert_eq!(ansi_to_console(3), 6); // yellow
        assert_eq!(ansi_to_console(11), 14); // bright yellow
        assert_eq!(ansi_to_console(7), 7);
    }

    /// A cell as the UI gives it: its character, foreground and background
    /// (kind, index, red, green, blue), and flags.
    fn ui_cell(ch: char, foreground: [u8; 5], background: [u8; 5], flags: u8) -> Vec<u8> {
        let mut cell = (ch as u32).to_le_bytes().to_vec();
        cell.extend(foreground);
        cell.extend(background);
        cell.push(flags);
        cell
    }

    /// The UI's cells for a screen `cols` wide: the header, then `cells`.
    fn ui_cells(cols: u16, history: u16, cells: &[Vec<u8>]) -> Vec<u8> {
        let rows = u16::try_from(cells.len()).unwrap() / cols;
        let mut bytes = Vec::new();
        for n in [cols, rows, history, 0, 0] {
            bytes.extend(n.to_le_bytes());
        }
        bytes.extend(cells.concat());
        bytes
    }

    const DEFAULT: [u8; 5] = [0, 0, 0, 0, 0];
    const fn basic(index: u8) -> [u8; 5] {
        [1, index, 0, 0, 0]
    }

    #[test]
    fn the_ui_s_colours_become_console_attributes() {
        const BRIGHT_YELLOW: u8 = 11;
        const BLUE: u8 = 4;
        let bytes = ui_cells(
            3,
            0,
            &[
                ui_cell('Z', basic(BRIGHT_YELLOW), basic(BLUE), 0),
                ui_cell('R', DEFAULT, DEFAULT, INVERSE),
                ui_cell('\0', DEFAULT, DEFAULT, 0),
            ],
        );
        let s = Snapshot::from_cells(&bytes).expect("cells the snapshot reads");
        assert_eq!(
            s.cells[0],
            Cell {
                ch: 'Z',
                attr: 0x1E
            }
        );
        assert_eq!(
            s.cells[1],
            Cell {
                ch: 'R',
                attr: 0x70
            }
        );
        assert_eq!(s.cells[2], Cell::default());
    }

    #[test]
    fn the_ui_s_history_rows_come_first() {
        const COLS: u16 = 1;
        const HISTORY: u16 = 2;
        let rows: Vec<Vec<u8>> = ['a', 'b', 'c']
            .into_iter()
            .map(|ch| ui_cell(ch, DEFAULT, DEFAULT, 0))
            .collect();
        let s = Snapshot::from_cells(&ui_cells(COLS, HISTORY, &rows))
            .expect("cells the snapshot reads");
        assert_eq!(s.history, HISTORY);
        assert_eq!(s.lines(), vec!["a", "b", "c"]);
    }

    #[test]
    fn cells_of_the_wrong_length_are_refused() {
        let mut bytes = ui_cells(1, 0, &[ui_cell('a', DEFAULT, DEFAULT, 0)]);
        bytes.pop();
        assert_eq!(Snapshot::from_cells(&bytes), None);
    }

    #[test]
    fn rgb_maps_to_the_nearest_console_colour() {
        assert_eq!(to_console16(Colour::Rgb(250, 5, 5)), 12);
        assert_eq!(to_console16(Colour::Indexed(21)), 9); // 256-colour blue
    }
}
