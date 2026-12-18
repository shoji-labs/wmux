//! The console wmux runs in: its size, getting one when a command needs it,
//! and keeping its handles from the processes wmux starts. How each is done
//! is the system's (`crate::platform::console`).
//!
//! Reading and writing it while a session is shown (its modes, keys, mouse,
//! the alternate screen) is ShojiTty's: see [`crate::client_ui`].

pub use crate::platform::console::{console_size, ensure_console, keep_std_handles_from_children};

/// Terminal dimensions in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    /// Clamps degenerate sizes. A zero dimension makes ConPTY unhappy, and a
    /// minimized or hidden window can legitimately report one.
    pub fn sanitized(self) -> Size {
        Size {
            cols: self.cols.max(1),
            rows: self.rows.max(1),
        }
    }
}

impl Default for Size {
    fn default() -> Self {
        Size { cols: 80, rows: 24 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_dimensions_are_clamped_to_one() {
        let s = Size { cols: 0, rows: 0 }.sanitized();
        assert_eq!(s, Size { cols: 1, rows: 1 });
    }

    #[test]
    fn ordinary_dimensions_survive_sanitizing() {
        let s = Size {
            cols: 120,
            rows: 30,
        };
        assert_eq!(s.sanitized(), s);
    }

    #[test]
    fn default_size_is_a_classic_terminal() {
        assert_eq!(Size::default(), Size { cols: 80, rows: 24 });
    }
}
