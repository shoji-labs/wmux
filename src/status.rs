//! The status line at the foot of an attached terminal, drawn as tmux draws
//! its default one: the session, the windows, and the host and time.

/// Rows the status line takes from the bottom of the attached terminal.
pub const STATUS_ROWS: u16 = 1;

/// How often the clock on the line is brought up to date: tmux's default
/// `status-interval`, in seconds.
pub const CLOCK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// tmux's `status-left-length` and `status-right-length` defaults.
const LEFT_LENGTH: usize = 10;
const RIGHT_LENGTH: usize = 40;
/// tmux's default right side takes the first 21 characters of the pane title.
const TITLE_LENGTH: usize = 21;

/// tmux's default `status-style`: black on green.
const STYLE: &str = "\x1b[0;30;42m";
const PLAIN: &str = "\x1b[0m";

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A window as the status line lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowTab {
    pub index: u32,
    pub name: String,
    pub current: bool,
    pub last: bool,
}

/// A local date and time, to the minute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clock {
    pub year: u16,
    /// 1 to 12.
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
}

impl Clock {
    /// The time now, in the machine's time zone.
    #[cfg(windows)]
    pub fn now() -> Clock {
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        // SAFETY: GetLocalTime fills the structure it is given.
        let time = unsafe {
            let mut time = std::mem::zeroed();
            GetLocalTime(&mut time);
            time
        };
        Clock {
            year: time.wYear,
            month: time.wMonth,
            day: time.wDay,
            hour: time.wHour,
            minute: time.wMinute,
        }
    }

    /// tmux's default `%H:%M %d-%b-%y`.
    fn shown(&self) -> String {
        let month = MONTHS[usize::from(self.month.clamp(1, 12)) - 1];
        format!(
            "{:02}:{:02} {:02}-{month}-{:02}",
            self.hour,
            self.minute,
            self.day,
            self.year % 100
        )
    }
}

/// What the status line shows.
#[derive(Clone, Debug, PartialEq)]
pub struct StatusLine {
    pub session: String,
    pub windows: Vec<WindowTab>,
    /// What tmux shows as the pane title: the host's name.
    pub title: String,
    pub clock: Clock,
}

impl StatusLine {
    /// The line's text, exactly `cols` characters wide: the session and the
    /// windows from the left, the title and the time against the right.
    pub fn text(&self, cols: u16) -> String {
        let cols = usize::from(cols);
        let left: String = format!("[{}] ", self.session)
            .chars()
            .take(LEFT_LENGTH)
            .collect();
        let tabs: Vec<String> = self.windows.iter().map(WindowTab::shown).collect();
        let title: String = self.title.chars().take(TITLE_LENGTH).collect();
        let right: String = format!("\"{title}\" {}", self.clock.shown())
            .chars()
            .take(RIGHT_LENGTH)
            .collect();
        let right_len = right.chars().count();
        let mut line: String = format!("{left}{}", tabs.join(" "));
        // The right side gives way to the windows when the terminal is narrow.
        let room = cols.saturating_sub(right_len);
        if line.chars().count() < room {
            let pad = room - line.chars().count();
            line.extend(std::iter::repeat_n(' ', pad));
            line.push_str(&right);
        }
        let mut line: String = line.chars().take(cols).collect();
        let short = cols.saturating_sub(line.chars().count());
        line.extend(std::iter::repeat_n(' ', short));
        line
    }

    /// The escape sequences that draw the line on the bottom row of a
    /// terminal `cols` by `rows`, and keep the program's output above it: the
    /// scrolling region ends on the row before. The cursor and its attributes
    /// are left as they were.
    pub fn drawn(&self, cols: u16, rows: u16) -> Vec<u8> {
        if rows <= STATUS_ROWS {
            return Vec::new();
        }
        let above = rows - STATUS_ROWS;
        format!(
            "\x1b7\x1b[1;{above}r\x1b[{rows};1H{STYLE}{}{PLAIN}\x1b8",
            self.text(cols)
        )
        .into_bytes()
    }
}

impl WindowTab {
    /// tmux's `#I:#W#F`, with a space where there are no flags.
    fn shown(&self) -> String {
        let flag = match (self.current, self.last) {
            (true, _) => '*',
            (false, true) => '-',
            (false, false) => ' ',
        };
        format!("{}:{}{flag}", self.index, self.name)
            .trim_end()
            .to_string()
    }
}

/// Whether a program's output can have wiped the status line or moved the
/// region that keeps it: an erase of the display (`ED`), a new scrolling
/// region (`DECSTBM`) or a reset (`RIS`).
pub fn disturbed_by(chunk: &[u8]) -> bool {
    const ESC: u8 = 0x1b;
    chunk.windows(2).enumerate().any(|(at, pair)| match pair {
        [ESC, b'c'] => true,
        [ESC, b'['] => {
            let rest = &chunk[at + 2..];
            let end = rest
                .iter()
                .position(|b| !(b.is_ascii_digit() || *b == b';' || *b == b'?'));
            matches!(end.map(|end| rest[end]), Some(b'J' | b'r'))
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOCK: Clock = Clock {
        year: 2026,
        month: 12,
        day: 3,
        hour: 9,
        minute: 5,
    };

    fn line(windows: Vec<WindowTab>) -> StatusLine {
        StatusLine {
            session: "work".into(),
            windows,
            title: "ATLAS".into(),
            clock: CLOCK,
        }
    }

    fn tab(index: u32, name: &str, current: bool, last: bool) -> WindowTab {
        WindowTab {
            index,
            name: name.into(),
            current,
            last,
        }
    }

    #[test]
    fn the_line_reads_as_tmuxs_default() {
        const WIDE: u16 = 80;
        let status = line(vec![
            tab(0, "pwsh", false, true),
            tab(1, "vim", true, false),
        ]);
        let text = status.text(WIDE);
        let right = "\"ATLAS\" 09:05 03-Dec-26";
        assert_eq!(text.chars().count(), usize::from(WIDE));
        assert!(text.starts_with("[work] 0:pwsh- 1:vim* "), "{text:?}");
        assert!(text.ends_with(right), "{text:?}");
    }

    #[test]
    fn a_window_neither_current_nor_last_has_no_flag() {
        const WIDE: u16 = 80;
        let status = line(vec![
            tab(0, "pwsh", true, false),
            tab(2, "git", false, false),
        ]);
        assert!(status.text(WIDE).starts_with("[work] 0:pwsh* 2:git "));
    }

    #[test]
    fn a_long_session_name_is_cut_as_tmux_cuts_it() {
        const WIDE: u16 = 80;
        let mut status = line(vec![tab(0, "pwsh", true, false)]);
        status.session = "a-very-long-session".into();
        let left: String = "[a-very-long-session] ".chars().take(LEFT_LENGTH).collect();
        assert!(status.text(WIDE).starts_with(&format!("{left}0:pwsh*")));
    }

    #[test]
    fn on_a_narrow_terminal_the_windows_keep_their_place() {
        const NARROW: u16 = 20;
        let status = line(vec![tab(0, "pwsh", true, false)]);
        let text = status.text(NARROW);
        assert_eq!(text.chars().count(), usize::from(NARROW));
        assert!(text.starts_with("[work] 0:pwsh*"));
        assert!(!text.contains("ATLAS"));
    }

    #[test]
    fn the_line_is_drawn_on_the_last_row_below_the_scrolling_region() {
        const COLS: u16 = 40;
        const ROWS: u16 = 12;
        let drawn =
            String::from_utf8(line(vec![tab(0, "pwsh", true, false)]).drawn(COLS, ROWS)).unwrap();
        let region = format!("\x1b[1;{}r", ROWS - STATUS_ROWS);
        let last_row = format!("\x1b[{ROWS};1H");
        assert!(drawn.starts_with("\x1b7"));
        assert!(drawn.contains(&region));
        assert!(drawn.contains(&last_row));
        assert!(drawn.ends_with("\x1b8"));
    }

    #[test]
    fn a_terminal_with_no_row_to_spare_gets_no_line() {
        const COLS: u16 = 40;
        let status = line(vec![tab(0, "pwsh", true, false)]);
        assert!(status.drawn(COLS, STATUS_ROWS).is_empty());
    }

    #[test]
    fn an_erase_a_region_or_a_reset_disturbs_the_line() {
        for chunk in [
            &b"\x1b[2J"[..],
            b"text\x1b[J",
            b"\x1b[1;5r",
            b"\x1b[r",
            b"\x1bc",
        ] {
            assert!(disturbed_by(chunk), "{chunk:?}");
        }
    }

    #[test]
    fn ordinary_output_leaves_the_line_alone() {
        for chunk in [
            &b"hello\r\n"[..],
            b"\x1b[2K",
            b"\x1b[31mred\x1b[0m",
            b"\x1b[5;1H",
        ] {
            assert!(!disturbed_by(chunk), "{chunk:?}");
        }
    }
}
