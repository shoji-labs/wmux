//! How a window is divided among its panes: tmux's layout cells
//! (`layout.c`) and its choice of the pane beside another (`window.c`). The
//! lines between them are the server's UI's to draw (`panes/ServerUi.cs`).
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
}

/// The size `split-window -l` asks for the new pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    Cells(u16),
    /// Of the pane that is split.
    Percent(u16),
}

impl Size {
    /// split-window's size: -l in cells or as a percentage (30%), else -p,
    /// tmux's older spelling of a percentage; None for half.
    pub fn parse(size: Option<&str>, percentage: Option<&str>) -> Result<Option<Size>, String> {
        let number = |text: &str| {
            text.parse::<u16>()
                .map_err(|_| format!("size is not a number: {text}"))
        };
        match (size, percentage) {
            (Some(size), _) => match size.strip_suffix('%') {
                Some(percent) => Ok(Some(Size::Percent(number(percent)?))),
                None => Ok(Some(Size::Cells(number(size)?))),
            },
            (None, Some(percent)) => Ok(Some(Size::Percent(number(percent)?))),
            (None, None) => Ok(None),
        }
    }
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

/// What a cell is, for [`Layout::cells`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Pane(u32),
    /// Divided `Split`'s way into this many cells, which follow it.
    Divided(Split, usize),
}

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

    /// Moves the border after `pane`'s cell in the nearest row (or column)
    /// laid `split`'s way by `change` cells, the one before it when the cell
    /// is last: tmux's `layout_resize_pane`. As far as the cells can
    /// shrink; a growing cell takes from the cells before it too when
    /// `opposite` (as `resize-pane -L/-R/-U/-D` does, and a drag does not).
    /// Nothing when no row or column is laid that way.
    pub fn resize_pane(&mut self, pane: u32, split: Split, change: i32, opposite: bool) {
        if change != 0 {
            resize_under(&mut self.root, pane, split, change, opposite);
            fix_offsets(&mut self.root);
        }
    }

    /// The mouse dragged the border after a cell until the cell was `size`
    /// cells along the row or column it is in: the border moves as tmux's
    /// `cmd_resize_pane_mouse_update` moves it, without taking from the
    /// cells before. `index` is the cell's place in [`Layout::cells`].
    /// Nothing when no cell is there, or it has no border after it.
    pub fn resize_cell(&mut self, index: usize, size: u16) {
        let mut next = 0;
        if resize_at(&mut self.root, &mut next, index, size) {
            fix_offsets(&mut self.root);
        }
    }

    /// tmux's `swap-pane`: `a` and `b` trade places, each taking the
    /// other's size.
    pub fn swap(&mut self, a: u32, b: u32) {
        let swapped = |id: u32| match id {
            id if id == a => b,
            id if id == b => a,
            id => id,
        };
        rename(&mut self.root, &mut |id| swapped(id));
    }

    /// tmux's `rotate-window`: every pane moves one place in tmux's order,
    /// towards the first (`up`), the first going to the last place, or
    /// towards the last.
    pub fn rotate(&mut self, up: bool) {
        let order: Vec<u32> = self.panes().into_iter().map(|(id, _)| id).collect();
        let count = order.len();
        if count < 2 {
            return;
        }
        let mut place = 0;
        rename(&mut self.root, &mut |_| {
            let from = (if up { place + 1 } else { place + count - 1 }) % count;
            place += 1;
            order[from]
        });
    }

    /// Every cell, each before the cells it is divided into: what the UI
    /// builds the window from.
    pub fn cells(&self) -> Vec<(Shape, Rect)> {
        let mut cells = Vec::new();
        collect_cells(&self.root, &mut cells);
        cells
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
}

/// Whether two spans of a line (`start`, `length`) share a cell, or one
/// holds the other, as tmux's `window_pane_find_*` ask it.
fn overlap(start: u16, length: u16, other_start: u16, other_length: u16) -> bool {
    let (end, other_end) = (start + length, other_start + other_length);
    (start < other_start && end > other_end)
        || (start >= other_start && start <= other_end)
        || (end >= other_start && end <= other_end)
}

fn collect(cell: &Cell, panes: &mut Vec<(u32, Rect)>) {
    match &cell.content {
        Content::Pane(id) => panes.push((*id, cell.rect)),
        Content::Cells(_, cells) => cells.iter().for_each(|cell| collect(cell, panes)),
    }
}

/// tmux's preset layouts (`select-layout`), in the order `next-layout`
/// steps through them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// Side by side, of even widths.
    EvenHorizontal,
    /// One above the other, of even heights.
    EvenVertical,
    /// The first pane across the top, the others side by side under it.
    MainHorizontal,
    /// The first pane down the left, the others one above the other beside it.
    MainVertical,
    /// As near a square grid as the panes make.
    Tiled,
}

impl Preset {
    /// Every preset, in `next-layout`'s order.
    pub const ALL: [Preset; 5] = [
        Preset::EvenHorizontal,
        Preset::EvenVertical,
        Preset::MainHorizontal,
        Preset::MainVertical,
        Preset::Tiled,
    ];

    /// tmux's name for it.
    pub fn name(self) -> &'static str {
        match self {
            Preset::EvenHorizontal => "even-horizontal",
            Preset::EvenVertical => "even-vertical",
            Preset::MainHorizontal => "main-horizontal",
            Preset::MainVertical => "main-vertical",
            Preset::Tiled => "tiled",
        }
    }

    /// The preset tmux names so.
    pub fn named(name: &str) -> Option<Preset> {
        Preset::ALL.into_iter().find(|preset| preset.name() == name)
    }

    /// The preset after this one, the last leading to the first, or before.
    pub fn step(self, forward: bool) -> Preset {
        let at = Preset::ALL
            .iter()
            .position(|preset| *preset == self)
            .unwrap_or(0);
        let count = Preset::ALL.len();
        Preset::ALL[(if forward { at + 1 } else { at + count - 1 }) % count]
    }
}

/// tmux's `main-pane-height` and `main-pane-width`: the main pane's size,
/// as much as the window leaves the others room.
const MAIN_PANE_ROWS: u16 = 24;
const MAIN_PANE_COLS: u16 = 80;

impl Layout {
    /// `panes`, in this order, laid out as `preset` lays them in a window
    /// of `cols` by `rows` (tmux's `layout_set_*`).
    pub fn arranged(
        preset: Preset,
        panes: &[u32],
        cols: u16,
        rows: u16,
    ) -> Result<Layout, TooSmall> {
        let whole = Rect {
            left: 0,
            top: 0,
            cols,
            rows,
        };
        let root = match (preset, panes) {
            (_, []) => return Err(TooSmall),
            (_, [only]) => Cell {
                rect: whole,
                content: Content::Pane(*only),
            },
            (Preset::EvenHorizontal, _) => row_of(whole, Split::LeftRight, panes)?,
            (Preset::EvenVertical, _) => row_of(whole, Split::TopBottom, panes)?,
            (Preset::MainHorizontal, [main, others @ ..]) => {
                main_and_others(whole, Split::TopBottom, MAIN_PANE_ROWS, *main, others)?
            }
            (Preset::MainVertical, [main, others @ ..]) => {
                main_and_others(whole, Split::LeftRight, MAIN_PANE_COLS, *main, others)?
            }
            (Preset::Tiled, _) => tiled(whole, panes)?,
        };
        let mut layout = Layout { root };
        fix_offsets(&mut layout.root);
        Ok(layout)
    }
}

/// `whole` cells shared among `count` cells and the borders between them,
/// evenly, the first cells taking what does not divide (tmux's
/// `layout_spread_cell`).
fn spread(whole: u16, count: usize) -> Result<Vec<u16>, TooSmall> {
    let count16 = u16::try_from(count).map_err(|_| TooSmall)?;
    let room = whole
        .checked_sub(count16.saturating_sub(1) * BORDER)
        .ok_or(TooSmall)?;
    let each = room / count16.max(1);
    if each < PANE_MINIMUM {
        return Err(TooSmall);
    }
    let over = room % count16.max(1);
    Ok((0..count16).map(|at| each + u16::from(at < over)).collect())
}

/// `whole` divided `split`'s way into `parts`, each sized as `spread` says.
fn divided(whole: Rect, split: Split, parts: Vec<Content>) -> Result<Cell, TooSmall> {
    if parts.len() == 1 {
        let content = parts.into_iter().next().expect("one part");
        return Ok(Cell {
            rect: whole,
            content,
        });
    }
    let sizes = spread(whole.size(split), parts.len())?;
    let cells = parts
        .into_iter()
        .zip(sizes)
        .map(|(content, size)| {
            let mut rect = whole;
            *rect.size_mut(split) = size;
            let mut cell = Cell { rect, content };
            resize_children(&mut cell)?;
            Ok(cell)
        })
        .collect::<Result<Vec<_>, TooSmall>>()?;
    Ok(Cell {
        rect: whole,
        content: Content::Cells(split, cells),
    })
}

/// A cell's own cells, spread anew over the size it was given.
fn resize_children(cell: &mut Cell) -> Result<(), TooSmall> {
    let rect = cell.rect;
    if let Content::Cells(split, children) = &mut cell.content {
        let sizes = spread(rect.size(*split), children.len())?;
        for (child, size) in children.iter_mut().zip(sizes) {
            child.rect = rect;
            *child.rect.size_mut(*split) = size;
            resize_children(child)?;
        }
    }
    Ok(())
}

/// The panes in a row (or a column) of even cells.
fn row_of(whole: Rect, split: Split, panes: &[u32]) -> Result<Cell, TooSmall> {
    divided(
        whole,
        split,
        panes.iter().map(|id| Content::Pane(*id)).collect(),
    )
}

/// The main pane first, `main_size` cells `split`'s way as far as the
/// window leaves room, and the other panes evenly in the rest, the other way.
fn main_and_others(
    whole: Rect,
    split: Split,
    main_size: u16,
    main: u32,
    others: &[u32],
) -> Result<Cell, TooSmall> {
    let room = whole.size(split);
    let most = room.checked_sub(BORDER + PANE_MINIMUM).ok_or(TooSmall)?;
    let main_size = main_size.min(most);
    if main_size < PANE_MINIMUM {
        return Err(TooSmall);
    }
    let mut main_rect = whole;
    *main_rect.size_mut(split) = main_size;
    let mut rest = whole;
    *rest.size_mut(split) = room - main_size - BORDER;
    let across = match split {
        Split::LeftRight => Split::TopBottom,
        Split::TopBottom => Split::LeftRight,
    };
    let others = row_of(rest, across, others)?;
    Ok(Cell {
        rect: whole,
        content: Content::Cells(
            split,
            vec![
                Cell {
                    rect: main_rect,
                    content: Content::Pane(main),
                },
                others,
            ],
        ),
    })
}

/// The panes in rows of as many as tmux puts side by side: rows and
/// columns grow in turn until there is a cell for each pane; the last row
/// shares its width among what is left.
fn tiled(whole: Rect, panes: &[u32]) -> Result<Cell, TooSmall> {
    let (mut rows, mut columns) = (1usize, 1usize);
    while rows * columns < panes.len() {
        rows += 1;
        if rows * columns < panes.len() {
            columns += 1;
        }
    }
    let lines = panes
        .chunks(columns)
        .map(|line| {
            if line.len() == 1 {
                Content::Pane(line[0])
            } else {
                Content::Cells(
                    Split::LeftRight,
                    line.iter()
                        .map(|id| Cell {
                            rect: whole,
                            content: Content::Pane(*id),
                        })
                        .collect(),
                )
            }
        })
        .collect();
    divided(whole, Split::TopBottom, lines)
}

/// Gives each pane, in tmux's order, the id `renamed` says.
fn rename(cell: &mut Cell, renamed: &mut dyn FnMut(u32) -> u32) {
    match &mut cell.content {
        Content::Pane(id) => *id = renamed(*id),
        Content::Cells(_, cells) => {
            for cell in cells {
                rename(cell, renamed);
            }
        }
    }
}

fn collect_cells(cell: &Cell, cells: &mut Vec<(Shape, Rect)>) {
    match &cell.content {
        Content::Pane(id) => cells.push((Shape::Pane(*id), cell.rect)),
        Content::Cells(split, children) => {
            cells.push((Shape::Divided(*split, children.len()), cell.rect));
            children
                .iter()
                .for_each(|child| collect_cells(child, cells));
        }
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

fn holds(cell: &Cell, pane: u32) -> bool {
    match &cell.content {
        Content::Pane(id) => *id == pane,
        Content::Cells(_, cells) => cells.iter().any(|cell| holds(cell, pane)),
    }
}

/// Resizes in the row or column laid `split`'s way nearest above `pane`.
/// `None` when `pane` is not below `cell`; whether it was resized below.
fn resize_under(
    cell: &mut Cell,
    pane: u32,
    split: Split,
    change: i32,
    opposite: bool,
) -> Option<bool> {
    let Content::Cells(kind, cells) = &mut cell.content else {
        return cell.is_pane(pane).then_some(false);
    };
    let at = cells.iter().position(|cell| holds(cell, pane))?;
    if resize_under(&mut cells[at], pane, split, change, opposite)? {
        return Some(true);
    }
    if *kind != split {
        return Some(false);
    }
    // The last cell has no border after it: the one before it moves.
    let at = if at + 1 == cells.len() {
        at.saturating_sub(1)
    } else {
        at
    };
    move_border(cells, at, split, change, opposite);
    Some(true)
}

/// tmux's `layout_resize_layout`: the border after cell `at` moves by
/// `change`, as far as the cells can shrink.
fn move_border(cells: &mut [Cell], at: usize, split: Split, change: i32, opposite: bool) {
    let mut needed = change;
    while needed != 0 {
        let moved = if change > 0 {
            grow(cells, at, split, needed, opposite)
        } else {
            shrink(cells, at, split, -needed)
        };
        if moved == 0 {
            break;
        }
        needed -= change.signum() * i32::from(moved);
    }
}

/// Gives the cell numbered `index` the `size` it was dragged to, by moving
/// the border after it. `next` numbers the cells as [`Layout::cells`] lists
/// them. Whether the cell is under `cell`.
fn resize_at(cell: &mut Cell, next: &mut usize, index: usize, size: u16) -> bool {
    *next += 1;
    let Content::Cells(split, cells) = &mut cell.content else {
        return false;
    };
    let split = *split;
    for at in 0..cells.len() {
        if *next == index {
            if at + 1 < cells.len() {
                let change = i32::from(size) - i32::from(cells[at].rect.size(split));
                move_border(cells, at, split, change, false);
            }
            return true;
        }
        if resize_at(&mut cells[at], next, index, size) {
            return true;
        }
    }
    false
}

/// tmux's `layout_resize_pane_grow`: `at` grows by up to `needed`, taken
/// from the first cell after it that can shrink, else with `opposite` the
/// nearest before it. How much it grew.
fn grow(cells: &mut [Cell], at: usize, split: Split, needed: i32, opposite: bool) -> u16 {
    let after = (at + 1..cells.len()).find(|&i| shrinkable(&cells[i], split) > 0);
    let before = || (0..at).rev().find(|&i| shrinkable(&cells[i], split) > 0);
    let Some(from) = after.or_else(|| if opposite { before() } else { None }) else {
        return 0;
    };
    let size = shrinkable(&cells[from], split).min(u16::try_from(needed).unwrap_or(u16::MAX));
    adjust(&mut cells[at], split, i32::from(size));
    adjust(&mut cells[from], split, -i32::from(size));
    size
}

/// tmux's `layout_resize_pane_shrink`: the nearest cell from `at` back
/// that can shrink gives up to `needed` to the cell after `at`. How much.
fn shrink(cells: &mut [Cell], at: usize, split: Split, needed: i32) -> u16 {
    let Some(from) = (0..=at).rev().find(|&i| shrinkable(&cells[i], split) > 0) else {
        return 0;
    };
    if at + 1 >= cells.len() {
        return 0;
    }
    let size = shrinkable(&cells[from], split).min(u16::try_from(needed).unwrap_or(u16::MAX));
    adjust(&mut cells[at + 1], split, i32::from(size));
    adjust(&mut cells[from], split, -i32::from(size));
    size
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

    /// `resize-pane -L/-R/-U/-D`: a growing pane takes from either side.
    const EITHER_SIDE: bool = true;

    /// Two panes side by side, 40 and 39 columns, as tmux splits 80.
    fn side_by_side() -> Layout {
        let mut layout = window();
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        layout
    }

    #[test]
    fn resizing_a_pane_moves_the_border_after_it() {
        const STEP: u16 = 5;
        const FIRST_COLS: u16 = 40;
        let border = |first: u16| {
            [
                (FIRST, rect(0, 0, first, ROWS)),
                (SECOND, rect(first + 1, 0, COLS - first - 1, ROWS)),
            ]
        };

        let mut layout = side_by_side();
        layout.resize_pane(FIRST, Split::LeftRight, i32::from(STEP), EITHER_SIDE);
        assert_eq!(layout.panes(), border(FIRST_COLS + STEP));

        let mut layout = side_by_side();
        layout.resize_pane(FIRST, Split::LeftRight, -i32::from(STEP), EITHER_SIDE);
        assert_eq!(layout.panes(), border(FIRST_COLS - STEP));

        // The last pane has no border after it: the one before it moves.
        let mut layout = side_by_side();
        layout.resize_pane(SECOND, Split::LeftRight, i32::from(STEP), EITHER_SIDE);
        assert_eq!(layout.panes(), border(FIRST_COLS + STEP));
    }

    #[test]
    fn a_pane_is_resized_only_as_far_as_its_neighbour_shrinks() {
        const FAR_TOO_MUCH: i32 = 1000;
        let widest = COLS - BORDER - PANE_MINIMUM;
        let mut layout = side_by_side();
        layout.resize_pane(FIRST, Split::LeftRight, FAR_TOO_MUCH, EITHER_SIDE);
        assert_eq!(
            layout.panes(),
            [
                (FIRST, rect(0, 0, widest, ROWS)),
                (SECOND, rect(widest + BORDER, 0, PANE_MINIMUM, ROWS)),
            ]
        );
    }

    #[test]
    fn a_pane_resizes_in_the_nearest_row_or_column_laid_that_way() {
        const STEP: u16 = 2;
        // FIRST beside a column of SECOND above THIRD.
        let mut layout = side_by_side();
        layout
            .split(SECOND, THIRD, Split::TopBottom, false, None)
            .unwrap();
        let (second_rows, column_left, column_cols) = (12, 41, 39);

        // THIRD is last in its column: the border above it moves down.
        layout.resize_pane(THIRD, Split::TopBottom, i32::from(STEP), EITHER_SIDE);
        assert_eq!(
            layout.rect(THIRD),
            Some(rect(
                column_left,
                second_rows + STEP + BORDER,
                column_cols,
                ROWS - second_rows - STEP - BORDER
            ))
        );

        // Across, the column is the row's last cell: the border before it moves.
        layout.resize_pane(THIRD, Split::LeftRight, -i32::from(STEP), EITHER_SIDE);
        assert_eq!(layout.rect(FIRST), Some(rect(0, 0, 40 - STEP, ROWS)));
        assert_eq!(
            layout.rect(SECOND).map(|second| (second.left, second.cols)),
            Some((column_left - STEP, column_cols + STEP))
        );
    }

    #[test]
    fn a_pane_with_no_row_or_column_that_way_stays_as_it_is() {
        const STEP: i32 = 3;
        let mut layout = side_by_side();
        let before = layout.clone();
        layout.resize_pane(FIRST, Split::TopBottom, STEP, EITHER_SIDE);
        assert_eq!(layout, before);
    }

    /// Where [`Layout::cells`] lists the cells of `side_by_side`: the window
    /// first, then its two panes.
    const FIRST_CELL: usize = 1;
    const SECOND_CELL: usize = 2;

    #[test]
    fn even_layouts_share_the_window_as_tmux_does() {
        let ids = [FIRST, SECOND, THIRD];
        let even = Layout::arranged(Preset::EvenHorizontal, &ids, COLS, ROWS).unwrap();
        // 80 columns less two borders, 78, in three: 26 each.
        assert_eq!(
            even.panes(),
            [
                (FIRST, rect(0, 0, 26, ROWS)),
                (SECOND, rect(27, 0, 26, ROWS)),
                (THIRD, rect(54, 0, 26, ROWS))
            ]
        );
        let stacked = Layout::arranged(Preset::EvenVertical, &ids, COLS, ROWS).unwrap();
        // 24 rows less two borders, 22, in three: 8, 7 and 7.
        assert_eq!(
            stacked.panes(),
            [
                (FIRST, rect(0, 0, COLS, 8)),
                (SECOND, rect(0, 9, COLS, 7)),
                (THIRD, rect(0, 17, COLS, 7))
            ]
        );
    }

    #[test]
    fn a_main_layout_gives_the_first_pane_its_size_and_the_others_the_rest() {
        const WIDE: u16 = 160;
        const TALL: u16 = 50;
        let ids = [FIRST, SECOND, THIRD];
        let main = Layout::arranged(Preset::MainVertical, &ids, WIDE, TALL).unwrap();
        // tmux's main-pane-width, 80; the others share the 79 columns after the border.
        assert_eq!(
            main.panes(),
            [
                (FIRST, rect(0, 0, MAIN_PANE_COLS, TALL)),
                (SECOND, rect(81, 0, 79, 25)),
                (THIRD, rect(81, 26, 79, 24))
            ]
        );
        let across = Layout::arranged(Preset::MainHorizontal, &ids, WIDE, TALL).unwrap();
        assert_eq!(across.panes()[0], (FIRST, rect(0, 0, WIDE, MAIN_PANE_ROWS)));
    }

    #[test]
    fn tiled_panes_fill_rows_and_the_last_row_shares_its_width() {
        let ids = [FIRST, SECOND, THIRD];
        let tiled = Layout::arranged(Preset::Tiled, &ids, COLS, ROWS).unwrap();
        // Two rows of two columns' room: the third pane has the last row to itself.
        assert_eq!(
            tiled.panes(),
            [
                (FIRST, rect(0, 0, 40, 12)),
                (SECOND, rect(41, 0, 39, 12)),
                (THIRD, rect(0, 13, COLS, 11))
            ]
        );
    }

    #[test]
    fn presets_step_round_and_are_found_by_tmux_s_names() {
        assert_eq!(Preset::Tiled.step(true), Preset::EvenHorizontal);
        assert_eq!(Preset::EvenHorizontal.step(false), Preset::Tiled);
        assert_eq!(Preset::named("main-vertical"), Some(Preset::MainVertical));
        assert_eq!(Preset::named("sideways"), None);
    }

    #[test]
    fn swapped_panes_trade_places_and_sizes() {
        const FIRST: u32 = 1;
        const SECOND: u32 = 2;
        const WIDTH: u16 = 80;
        const HEIGHT: u16 = 24;
        let mut layout = Layout::of_one_pane(FIRST, WIDTH, HEIGHT);
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .expect("room for two");
        let before = layout.panes();

        layout.swap(FIRST, SECOND);

        let after = layout.panes();
        assert_eq!(after[0], (SECOND, before[0].1));
        assert_eq!(after[1], (FIRST, before[1].1));
    }

    #[test]
    fn rotating_moves_every_pane_one_place_and_back() {
        const FIRST: u32 = 1;
        const SECOND: u32 = 2;
        const THIRD: u32 = 3;
        const WIDTH: u16 = 120;
        const HEIGHT: u16 = 40;
        let mut layout = Layout::of_one_pane(FIRST, WIDTH, HEIGHT);
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .expect("room for two");
        layout
            .split(SECOND, THIRD, Split::TopBottom, false, None)
            .expect("room for three");
        let ids = |layout: &Layout| {
            layout
                .panes()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };

        layout.rotate(true);
        assert_eq!(ids(&layout), [SECOND, THIRD, FIRST]);

        layout.rotate(false);
        assert_eq!(ids(&layout), [FIRST, SECOND, THIRD]);
    }

    #[test]
    fn a_dragged_border_leaves_the_cell_before_it_the_size_it_was_dragged_to() {
        const FIRST_COLS: u16 = 40;
        const DRAG: u16 = 7;
        let mut layout = side_by_side();

        layout.resize_cell(FIRST_CELL, FIRST_COLS + DRAG);
        assert_eq!(
            layout.rect(FIRST).map(|first| first.cols),
            Some(FIRST_COLS + DRAG)
        );

        layout.resize_cell(FIRST_CELL, FIRST_COLS);
        assert_eq!(layout.rect(FIRST).map(|first| first.cols), Some(FIRST_COLS));
    }

    #[test]
    fn a_cell_with_no_border_after_it_stays_as_it_is() {
        const WINDOW: usize = 0;
        const NO_SUCH_CELL: usize = 9;
        const ANY_SIZE: u16 = 7;
        let mut layout = side_by_side();
        let before = layout.clone();
        for cell in [WINDOW, SECOND_CELL, NO_SUCH_CELL] {
            layout.resize_cell(cell, ANY_SIZE);
            assert_eq!(layout, before);
        }
    }

    #[test]
    fn a_dragged_border_stops_at_the_pane_after_it() {
        // tmux drags without `opposite`: once the pane after the border is
        // as small as it gets, the border before it stays where it is.
        let mut layout = side_by_side();
        layout
            .split(SECOND, THIRD, Split::LeftRight, false, None)
            .unwrap();
        let first = layout.rect(FIRST);
        layout.resize_cell(SECOND_CELL, COLS);
        assert_eq!(
            layout.rect(THIRD).map(|third| third.cols),
            Some(PANE_MINIMUM)
        );
        assert_eq!(layout.rect(FIRST), first);
    }

    #[test]
    fn a_border_between_panes_one_above_the_other_drags_up_and_down() {
        const DRAG: u16 = 2;
        const SECOND_ROWS: u16 = 12;
        /// FIRST beside a column of SECOND above THIRD: the window, FIRST,
        /// the column, then SECOND.
        const SECOND_IN_THE_COLUMN: usize = 3;
        let mut layout = side_by_side();
        layout
            .split(SECOND, THIRD, Split::TopBottom, false, None)
            .unwrap();
        layout.resize_cell(SECOND_IN_THE_COLUMN, SECOND_ROWS + DRAG);
        assert_eq!(
            layout.rect(SECOND).map(|second| second.rows),
            Some(SECOND_ROWS + DRAG)
        );
    }

    #[test]
    fn a_border_beside_divided_cells_moves_the_whole_cell_before_it() {
        // A column of two rows, each a pair of panes side by side, with a
        // pane beside the column: the border after the column is no pane's
        // own, and every pair in the column follows it.
        const FOURTH: u32 = 3;
        const BESIDE: u32 = 4;
        const DRAG: u16 = 4;
        /// The window first, then the column.
        const COLUMN: usize = 1;
        let mut layout = window();
        layout
            .split(FIRST, BESIDE, Split::LeftRight, false, None)
            .unwrap();
        layout
            .split(FIRST, THIRD, Split::TopBottom, false, None)
            .unwrap();
        layout
            .split(FIRST, SECOND, Split::LeftRight, false, None)
            .unwrap();
        layout
            .split(THIRD, FOURTH, Split::LeftRight, false, None)
            .unwrap();
        let beside = layout.rect(BESIDE).unwrap();
        let column_cols = beside.left - BORDER;
        let right_edge = |layout: &Layout, pane| {
            let rect = layout.rect(pane).unwrap();
            rect.left + rect.cols
        };

        layout.resize_cell(COLUMN, column_cols + DRAG);

        assert_eq!(
            layout.rect(BESIDE).map(|rect| (rect.left, rect.cols)),
            Some((beside.left + DRAG, beside.cols - DRAG))
        );
        assert_eq!(right_edge(&layout, SECOND), column_cols + DRAG);
        assert_eq!(right_edge(&layout, FOURTH), column_cols + DRAG);
    }

    #[test]
    fn the_cells_are_listed_each_before_what_it_is_divided_into() {
        const HALVES: usize = 2;
        // FIRST beside a column of SECOND above THIRD.
        let mut layout = side_by_side();
        layout
            .split(SECOND, THIRD, Split::TopBottom, false, None)
            .unwrap();
        let cells = layout.cells();
        let shapes: Vec<Shape> = cells.iter().map(|(shape, _)| *shape).collect();
        assert_eq!(
            shapes,
            [
                Shape::Divided(Split::LeftRight, HALVES),
                Shape::Pane(FIRST),
                Shape::Divided(Split::TopBottom, HALVES),
                Shape::Pane(SECOND),
                Shape::Pane(THIRD),
            ]
        );
        assert_eq!(cells[0].1, rect(0, 0, COLS, ROWS));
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
}
