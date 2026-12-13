//! How a window is divided among its panes: tmux's layout cells
//! (`layout.c`), its choice of the pane beside another (`window.c`) and the
//! lines it draws between them (`screen-redraw.c`).
//!
//! A cell is a pane, or a row or column of cells with one line of border
//! between each two. Sizes are worked out as tmux works them out, so a
//! window split the same way has panes of the same sizes.

/// The smallest a pane gets in either direction (tmux's `PANE_MINIMUM`).
pub const PANE_MINIMUM: u16 = 1;

/// The line between two cells.
const BORDER: u16 = 1;

/// Which way a cell's children are laid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    /// Side by side: `split-window -h`.
    LeftRight,
    /// One above the other: `split-window -v`.
    TopBottom,
}

/// A rectangle of the window, in cells from its top left corner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: u16,
    pub top: u16,
    pub cols: u16,
    pub rows: u16,
}

impl Rect {
    fn size(&self, split: Split) -> u16 {
        match split {
            Split::LeftRight => self.cols,
            Split::TopBottom => self.rows,
        }
    }

    fn size_mut(&mut self, split: Split) -> &mut u16 {
        match split {
            Split::LeftRight => &mut self.cols,
            Split::TopBottom => &mut self.rows,
        }
    }

    fn start_mut(&mut self, split: Split) -> &mut u16 {
        match split {
            Split::LeftRight => &mut self.left,
            Split::TopBottom => &mut self.top,
        }
    }

    fn holds(&self, x: u16, y: u16) -> bool {
        x >= self.left && x < self.left + self.cols && y >= self.top && y < self.top + self.rows
    }
}

/// The size `split-window -l` asks for the new pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    Cells(u16),
    /// Of the pane that is split.
    Percent(u16),
}

/// Where the pane beside another is looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// The pane is too small to be split (tmux: "pane too small").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooSmall;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Content {
    Pane(u32),
    Cells(Split, Vec<Cell>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cell {
    rect: Rect,
    content: Content,
}

impl Cell {
    fn is_pane(&self, id: u32) -> bool {
        matches!(self.content, Content::Pane(pane) if pane == id)
    }
}

/// A window's cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    root: Cell,
}

impl Layout {
    /// A window that is all one pane.
    pub fn of_one_pane(pane: u32, cols: u16, rows: u16) -> Layout {
        Layout {
            root: Cell {
                rect: Rect {
                    left: 0,
                    top: 0,
                    cols: cols.max(PANE_MINIMUM),
                    rows: rows.max(PANE_MINIMUM),
                },
                content: Content::Pane(pane),
            },
        }
    }

    /// `(cols, rows)` of the window.
    pub fn size(&self) -> (u16, u16) {
        (self.root.rect.cols, self.root.rect.rows)
    }

    /// Each pane and where it is, in the order tmux numbers them.
    pub fn panes(&self) -> Vec<(u32, Rect)> {
        let mut panes = Vec::new();
        collect(&self.root, &mut panes);
        panes
    }

    pub fn rect(&self, pane: u32) -> Option<Rect> {
        self.panes()
            .into_iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, rect)| rect)
    }

    /// Divides `pane` in two and gives `new` the second part, or the first
    /// when it goes `before`. Without a size the two share the space.
    pub fn split(
        &mut self,
        pane: u32,
        new: u32,
        split: Split,
        before: bool,
        size: Option<Size>,
    ) -> Result<(), TooSmall> {
        let cut = Cut {
            pane,
            new,
            split,
            before,
            size,
        };
        if self.root.is_pane(pane) {
            self.root = cut.in_two(self.root.rect)?;
        } else {
            cut.under(&mut self.root)?;
        }
        fix_offsets(&mut self.root);
        Ok(())
    }

    /// Takes a pane out and gives its space to the cell before it, or to
    /// the one after when it was first. False when it is not there, or is
    /// the only one.
    pub fn close(&mut self, pane: u32) -> bool {
        let closed = close_under(&mut self.root, pane);
        fix_offsets(&mut self.root);
        closed
    }

    /// Fits the cells to a window of another size, as far as their panes can
    /// shrink.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        for (split, wanted) in [(Split::LeftRight, cols), (Split::TopBottom, rows)] {
            let now = i32::from(self.root.rect.size(split));
            let most = i32::from(shrinkable(&self.root, split));
            let change = (i32::from(wanted) - now).max(-most);
            if change != 0 {
                adjust(&mut self.root, split, change);
            }
        }
        fix_offsets(&mut self.root);
    }

    /// The pane across `pane`'s border in a direction, past the window's
    /// edge to the other side: of those that touch, the one `recency` ranks
    /// highest.
    pub fn neighbour(
        &self,
        pane: u32,
        direction: Direction,
        recency: &dyn Fn(u32) -> u64,
    ) -> Option<u32> {
        let from = self.rect(pane)?;
        let (cols, rows) = self.size();
        // The line the neighbour starts or ends on, and whether it is the
        // neighbour's far or near side that meets it.
        let edge = match direction {
            Direction::Left if from.left == 0 => cols + BORDER,
            Direction::Left => from.left,
            Direction::Up if from.top == 0 => rows + BORDER,
            Direction::Up => from.top,
            Direction::Right if from.left + from.cols + BORDER >= cols => 0,
            Direction::Right => from.left + from.cols + BORDER,
            Direction::Down if from.top + from.rows + BORDER >= rows => 0,
            Direction::Down => from.top + from.rows + BORDER,
        };
        self.panes()
            .into_iter()
            .filter(|(id, _)| *id != pane)
            .filter(|(_, rect)| match direction {
                Direction::Left => rect.left + rect.cols + BORDER == edge,
                Direction::Right => rect.left == edge,
                Direction::Up => rect.top + rect.rows + BORDER == edge,
                Direction::Down => rect.top == edge,
            })
            .filter(|(_, rect)| match direction {
                Direction::Left | Direction::Right => {
                    overlap(rect.top, rect.rows, from.top, from.rows)
                }
                Direction::Up | Direction::Down => {
                    overlap(rect.left, rect.cols, from.left, from.cols)
                }
            })
            .max_by_key(|(id, _)| recency(*id))
            .map(|(id, _)| id)
    }

    /// The escape sequences that draw the lines between the panes, those of
    /// the `active` pane in tmux's colour for them.
    pub fn borders(&self, active: u32) -> Vec<u8> {
        /// `pane-active-border-style` and `pane-border-style` as tmux ships
        /// them: green, and the terminal's own colour.
        const ACTIVE: &str = "\x1b[32m";
        const OTHER: &str = "\x1b[39m";

        let panes = self.panes();
        let (cols, rows) = self.size();
        let is_border = |x: i32, y: i32| {
            x >= 0
                && y >= 0
                && x < i32::from(cols)
                && y < i32::from(rows)
                && !panes.iter().any(|(_, rect)| rect.holds(x as u16, y as u16))
        };
        let active_rect = self.rect(active);
        let halves = self.two_pane_split();

        let mut out = String::new();
        // The colour the terminal was last told, and where on the row its
        // cursor was left.
        let mut colour: Option<bool> = None;
        for y in 0..rows {
            let mut cursor: Option<u16> = None;
            for x in 0..cols {
                let (ix, iy) = (i32::from(x), i32::from(y));
                if !is_border(ix, iy) {
                    continue;
                }
                let lit = active_rect.is_some_and(|rect| on_border_of(rect, x, y, halves));
                if cursor != Some(x) {
                    out.push_str(&format!("\x1b[{};{}H", y + 1, x + 1));
                }
                if colour != Some(lit) {
                    out.push_str(if lit { ACTIVE } else { OTHER });
                    colour = Some(lit);
                }
                out.push(line_piece(
                    is_border(ix - 1, iy),
                    is_border(ix + 1, iy),
                    is_border(ix, iy - 1),
                    is_border(ix, iy + 1),
                ));
                cursor = Some(x + 1);
            }
        }
        if !out.is_empty() {
            out.push_str("\x1b[0m");
        }
        out.into_bytes()
    }

    /// The way the window is split when it holds exactly two panes: tmux
    /// then gives each pane half of the one line between them.
    fn two_pane_split(&self) -> Option<Split> {
        match &self.root.content {
            Content::Cells(split, cells)
                if cells.len() == 2
                    && cells
                        .iter()
                        .all(|cell| matches!(cell.content, Content::Pane(_))) =>
            {
                Some(*split)
            }
            _ => None,
        }
    }
}

/// Whether two spans of a line (`start`, `length`) share a cell, or one
/// holds the other, as tmux's `window_pane_find_*` ask it.
fn overlap(start: u16, length: u16, other_start: u16, other_length: u16) -> bool {
    let (end, other_end) = (start + length, other_start + other_length);
    (start < other_start && end > other_end)
        || (start >= other_start && start <= other_end)
        || (end >= other_start && end <= other_end)
}

/// Whether the border cell at `x`, `y` is one of `pane`'s
/// (tmux's `screen_redraw_pane_border`).
fn on_border_of(pane: Rect, x: u16, y: u16, two_panes: Option<Split>) -> bool {
    let (end_x, end_y) = (pane.left + pane.cols, pane.top + pane.rows);
    let before_left = pane.left != 0 && x == pane.left - 1;
    let before_top = pane.top != 0 && y == pane.top - 1;

    let beside = if two_panes == Some(Split::LeftRight) {
        (pane.left == 0 && x == pane.cols && y <= pane.rows / 2)
            || (before_left && y > pane.rows / 2)
    } else {
        (pane.top == 0 || y + 1 >= pane.top) && y <= end_y && (before_left || x == end_x)
    };
    let above_or_below = if two_panes == Some(Split::TopBottom) {
        (pane.top == 0 && y == pane.rows && x <= pane.cols / 2) || (before_top && x > pane.cols / 2)
    } else {
        (pane.left == 0 || x + 1 >= pane.left) && x <= end_x && (before_top || y == end_y)
    };
    beside || above_or_below
}

/// The line-drawing character for a border cell, from which of its four
/// neighbours are border too.
fn line_piece(left: bool, right: bool, up: bool, down: bool) -> char {
    match (left, right, up, down) {
        (true, true, true, true) => '┼',
        (true, true, true, false) => '┴',
        (true, true, false, true) => '┬',
        (true, false, true, true) => '┤',
        (false, true, true, true) => '├',
        (true, false, true, false) => '┘',
        (false, true, true, false) => '└',
        (true, false, false, true) => '┐',
        (false, true, false, true) => '┌',
        (_, _, false, false) => '─',
        (false, false, _, _) => '│',
    }
}

fn collect(cell: &Cell, panes: &mut Vec<(u32, Rect)>) {
    match &cell.content {
        Content::Pane(id) => panes.push((*id, cell.rect)),
        Content::Cells(_, cells) => cells.iter().for_each(|cell| collect(cell, panes)),
    }
}

/// One `split-window`.
struct Cut {
    pane: u32,
    new: u32,
    split: Split,
    before: bool,
    size: Option<Size>,
}

impl Cut {
    /// The sizes of the first and second part of a cell of `whole` cells
    /// (tmux's `layout_split_pane`).
    fn parts(&self, whole: u16) -> Result<(u16, u16), TooSmall> {
        if whole < PANE_MINIMUM * 2 + BORDER {
            return Err(TooSmall);
        }
        let asked = self.size.map(|size| match size {
            Size::Cells(cells) => cells,
            Size::Percent(percent) => (u32::from(whole) * u32::from(percent.min(100)) / 100) as u16,
        });
        let second = match asked {
            None => whole.div_ceil(2) - BORDER,
            Some(cells) if self.before => whole.saturating_sub(cells + BORDER),
            Some(cells) => cells,
        };
        let second = second.clamp(PANE_MINIMUM, whole - BORDER - PANE_MINIMUM);
        Ok((whole - BORDER - second, second))
    }

    /// The two panes that take the place of the one at `whole`, in order.
    fn halves(&self, whole: Rect) -> Result<[Cell; 2], TooSmall> {
        let (first, second) = self.parts(whole.size(self.split))?;
        let mut first_rect = whole;
        *first_rect.size_mut(self.split) = first;
        let mut second_rect = whole;
        *second_rect.size_mut(self.split) = second;
        *second_rect.start_mut(self.split) += first + BORDER;
        let (first_pane, second_pane) = if self.before {
            (self.new, self.pane)
        } else {
            (self.pane, self.new)
        };
        Ok([
            Cell {
                rect: first_rect,
                content: Content::Pane(first_pane),
            },
            Cell {
                rect: second_rect,
                content: Content::Pane(second_pane),
            },
        ])
    }

    /// A row or column of the two, in place of the pane.
    fn in_two(&self, whole: Rect) -> Result<Cell, TooSmall> {
        Ok(Cell {
            rect: whole,
            content: Content::Cells(self.split, self.halves(whole)?.into()),
        })
    }

    /// Splits the pane wherever it is below `parent`. A row split into a row
    /// (or a column into a column) gains a cell; any other split puts a new
    /// row or column where the pane was.
    fn under(&self, parent: &mut Cell) -> Result<bool, TooSmall> {
        let Content::Cells(kind, cells) = &mut parent.content else {
            return Ok(false);
        };
        let Some(at) = cells.iter().position(|cell| cell.is_pane(self.pane)) else {
            for cell in cells {
                if self.under(cell)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        };
        if *kind == self.split {
            let halves = self.halves(cells[at].rect)?;
            cells.splice(at..=at, halves);
        } else {
            cells[at] = self.in_two(cells[at].rect)?;
        }
        Ok(true)
    }
}

/// tmux's `layout_destroy_cell`.
fn close_under(parent: &mut Cell, pane: u32) -> bool {
    let Content::Cells(kind, cells) = &mut parent.content else {
        return false;
    };
    let Some(at) = cells.iter().position(|cell| cell.is_pane(pane)) else {
        return cells.iter_mut().any(|cell| close_under(cell, pane));
    };
    let kind = *kind;
    let gone = cells.remove(at);
    let heir = at.saturating_sub(1);
    adjust(
        &mut cells[heir],
        kind,
        i32::from(gone.rect.size(kind) + BORDER),
    );
    if cells.len() == 1 {
        // A row or column of one is that one.
        let only = cells.remove(0);
        let place = parent.rect;
        *parent = only;
        parent.rect.left = place.left;
        parent.rect.top = place.top;
    }
    true
}

/// How far a cell can shrink one way (tmux's `layout_resize_check`).
fn shrinkable(cell: &Cell, split: Split) -> u16 {
    match &cell.content {
        Content::Pane(_) => cell.rect.size(split).saturating_sub(PANE_MINIMUM),
        Content::Cells(kind, cells) if *kind == split => {
            cells.iter().map(|cell| shrinkable(cell, split)).sum()
        }
        Content::Cells(_, cells) => cells
            .iter()
            .map(|cell| shrinkable(cell, split))
            .min()
            .unwrap_or(0),
    }
}

/// Grows or shrinks a cell one way (tmux's `layout_resize_adjust`). Cells
/// laid that way share the change one cell at a time, first to last; cells
/// laid the other way each take all of it.
fn adjust(cell: &mut Cell, split: Split, change: i32) {
    let size = cell.rect.size_mut(split);
    *size = (i32::from(*size) + change).max(0) as u16;
    let Content::Cells(kind, cells) = &mut cell.content else {
        return;
    };
    if *kind != split {
        for cell in cells {
            adjust(cell, split, change);
        }
        return;
    }
    let mut left = change;
    while left != 0 {
        let before = left;
        for cell in cells.iter_mut() {
            if left > 0 {
                adjust(cell, split, 1);
                left -= 1;
            } else if left < 0 && shrinkable(cell, split) > 0 {
                adjust(cell, split, -1);
                left += 1;
            }
        }
        if left == before {
            // Nothing can shrink any further.
            break;
        }
    }
}

/// Puts each cell where its size and the cells before it say.
fn fix_offsets(cell: &mut Cell) {
    let rect = cell.rect;
    let Content::Cells(kind, cells) = &mut cell.content else {
        return;
    };
    let mut at = match kind {
        Split::LeftRight => rect.left,
        Split::TopBottom => rect.top,
    };
    for child in cells {
        child.rect.left = rect.left;
        child.rect.top = rect.top;
        *child.rect.start_mut(*kind) = at;
        at += child.rect.size(*kind) + BORDER;
        fix_offsets(child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: u32 = 0;
    const SECOND: u32 = 1;
    const THIRD: u32 = 2;
    /// tmux's own default window.
    const COLS: u16 = 80;
    const ROWS: u16 = 24;

    fn window() -> Layout {
        Layout::of_one_pane(FIRST, COLS, ROWS)
    }

    fn rect(left: u16, top: u16, cols: u16, rows: u16) -> Rect {
        Rect {
            left,
            top,
            cols,
            rows,
        }
    }

    fn text(bytes: Vec<u8>) -> String {
        String::from_utf8(bytes).unwrap()
    }

    /// 80 columns split side by side are 40 and 39 with the line between
    /// them, as `tmux split-window -h` leaves them.
    #[test]
    fn a_split_shares_the_pane_as_tmux_does() {
        let mut layout = window();
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        assert_eq!(
            layout.panes(),
            [
                (FIRST, rect(0, 0, 40, ROWS)),
                (SECOND, rect(41, 0, 39, ROWS))
            ]
        );

        let mut layout = window();
        layout
            .split(FIRST, SECOND, Split::TopBottom, false, None)
            .unwrap();
        assert_eq!(
            layout.panes(),
            [
                (FIRST, rect(0, 0, COLS, 12)),
                (SECOND, rect(0, 13, COLS, 11))
            ]
        );
    }

    #[test]
    fn a_new_pane_goes_before_or_takes_the_size_asked() {
        let asked = 20;
        let mut layout = window();
        layout
            .split(
                FIRST,
                SECOND,
                Split::LeftRight,
                true,
                Some(Size::Cells(asked)),
            )
            .unwrap();
        assert_eq!(
            layout.panes(),
            [
                (SECOND, rect(0, 0, asked, ROWS)),
                (FIRST, rect(asked + 1, 0, COLS - asked - 1, ROWS))
            ]
        );

        let quarter = 25;
        let mut layout = window();
        layout
            .split(
                FIRST,
                SECOND,
                Split::TopBottom,
                false,
                Some(Size::Percent(quarter)),
            )
            .unwrap();
        assert_eq!(layout.rect(SECOND), Some(rect(0, 18, COLS, 6)));
    }

    #[test]
    fn a_pane_too_small_to_split_is_left_alone() {
        let mut layout = Layout::of_one_pane(FIRST, 2, ROWS);
        let before = layout.clone();
        assert_eq!(
            layout.split(FIRST, SECOND, Split::LeftRight, false, None),
            Err(TooSmall)
        );
        assert_eq!(layout, before);
    }

    #[test]
    fn splitting_the_other_way_nests_and_the_same_way_adds_a_cell() {
        let mut layout = window();
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        layout
            .split(SECOND, THIRD, Split::TopBottom, false, None)
            .unwrap();
        assert_eq!(
            layout.panes(),
            [
                (FIRST, rect(0, 0, 40, ROWS)),
                (SECOND, rect(41, 0, 39, 12)),
                (THIRD, rect(41, 13, 39, 11)),
            ]
        );

        let mut row = window();
        row.split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        row.split(FIRST, THIRD, Split::LeftRight, false, None)
            .unwrap();
        assert_eq!(
            row.panes(),
            [
                (FIRST, rect(0, 0, 20, ROWS)),
                (THIRD, rect(21, 0, 19, ROWS)),
                (SECOND, rect(41, 0, 39, ROWS)),
            ]
        );
    }

    #[test]
    fn a_closed_pane_leaves_its_space_to_the_one_before_it() {
        let mut layout = window();
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        layout
            .split(SECOND, THIRD, Split::TopBottom, false, None)
            .unwrap();

        assert!(layout.close(THIRD));
        assert_eq!(
            layout.panes(),
            [
                (FIRST, rect(0, 0, 40, ROWS)),
                (SECOND, rect(41, 0, 39, ROWS))
            ]
        );
        assert!(layout.close(FIRST));
        assert_eq!(layout.panes(), [(SECOND, rect(0, 0, COLS, ROWS))]);
        assert!(!layout.close(SECOND), "the last pane is the window");
    }

    #[test]
    fn a_resized_window_shares_the_change_among_its_cells() {
        let mut layout = window();
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        let (wider, taller) = (COLS + 3, ROWS + 6);
        layout.resize(wider, taller);
        assert_eq!(layout.size(), (wider, taller));
        assert_eq!(
            layout.panes(),
            [
                (FIRST, rect(0, 0, 42, taller)),
                (SECOND, rect(43, 0, 40, taller))
            ]
        );

        // Two panes and their border cannot be narrower than three cells.
        layout.resize(1, taller);
        assert_eq!(layout.size(), (3, taller));
    }

    #[test]
    fn the_pane_beside_another_is_found_across_the_border_and_the_edge() {
        let mut layout = window();
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        layout
            .split(SECOND, THIRD, Split::TopBottom, false, None)
            .unwrap();
        let recent_third = |pane: u32| u64::from(pane == THIRD);
        let recent_second = |pane: u32| u64::from(pane == SECOND);

        assert_eq!(
            layout.neighbour(FIRST, Direction::Right, &recent_third),
            Some(THIRD)
        );
        assert_eq!(
            layout.neighbour(FIRST, Direction::Right, &recent_second),
            Some(SECOND)
        );
        assert_eq!(
            layout.neighbour(THIRD, Direction::Left, &recent_second),
            Some(FIRST)
        );
        assert_eq!(
            layout.neighbour(SECOND, Direction::Down, &recent_second),
            Some(THIRD)
        );
        assert_eq!(
            layout.neighbour(SECOND, Direction::Up, &recent_second),
            Some(THIRD),
            "past the top edge is the bottom of the window"
        );
        assert_eq!(layout.neighbour(FIRST, Direction::Up, &recent_second), None);
    }

    /// Two panes side by side in a window four rows high: the line between
    /// them is the left pane's above the middle and the right pane's below.
    #[test]
    fn two_panes_each_light_half_of_the_line_between_them() {
        let mut layout = Layout::of_one_pane(FIRST, 7, 4);
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        assert_eq!(
            text(layout.borders(FIRST)),
            "\x1b[1;4H\x1b[32m│\x1b[2;4H│\x1b[3;4H│\x1b[4;4H\x1b[39m│\x1b[0m"
        );
        assert_eq!(
            text(layout.borders(SECOND)),
            "\x1b[1;4H\x1b[39m│\x1b[2;4H│\x1b[3;4H│\x1b[4;4H\x1b[32m│\x1b[0m"
        );
    }

    #[test]
    fn lines_that_meet_are_joined() {
        let mut layout = Layout::of_one_pane(FIRST, 7, 5);
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        layout
            .split(SECOND, THIRD, Split::TopBottom, false, None)
            .unwrap();
        let drawn = text(layout.borders(FIRST));
        assert!(drawn.contains('├'), "{drawn:?}");
        assert!(drawn.contains("───"), "{drawn:?}");
        assert!(text(Layout::of_one_pane(FIRST, COLS, ROWS).borders(FIRST)).is_empty());
    }
}
