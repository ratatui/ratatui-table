//! The [`Table`] widget is used to display multiple rows and columns in a grid and allows selecting
//! one or multiple cells.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::hash::Hasher;
use core::panic::RefUnwindSafe;
use core::{fmt, ptr};

use itertools::Itertools;
use ratatui_core::buffer::Buffer;
use ratatui_core::layout::{Constraint, Flex, Layout, Rect};
use ratatui_core::style::{Style, Styled};
use ratatui_core::symbols::line;
use ratatui_core::text::Text;
use ratatui_core::widgets::{StatefulWidget, Widget};
use ratatui_widgets::block::{Block, BlockExt};

use self::border_grid::BorderGrid;
pub use self::cell::Cell;
pub use self::highlight_placement::HighlightPlacement;
pub use self::highlight_spacing::HighlightSpacing;
use self::paint::{apply_style, render_text};
pub use self::row::Row;
use self::source::RowSource;
pub use self::state::TableState;
pub use self::table_borders::TableBorders;

mod border_grid;
mod cell;
mod highlight_placement;
mod highlight_spacing;
mod paint;
mod row;
mod source;
mod state;
mod table_borders;

/// Supplies the height of a lazy row *without* building it.
///
/// Scrolling has to know the geometry of rows that are never drawn (for instance the rows between
/// the current offset and a selection further down the table), so heights are described separately
/// from the rows themselves. This is what keeps variable-height lazy tables correct: the scroll
/// calculation asks for heights, not for rows.
enum LazyRowHeights<'a> {
    /// Every row occupies the same number of lines.
    Uniform(u16),
    /// Row heights are computed on demand from the row index.
    PerRow(Arc<dyn Fn(usize) -> u16 + Send + Sync + RefUnwindSafe + 'a>),
}

impl LazyRowHeights<'_> {
    /// The number of lines occupied by the row at `index`.
    fn height_of(&self, index: usize) -> u16 {
        match self {
            Self::Uniform(height) => *height,
            Self::PerRow(heights) => heights(index),
        }
    }
}

impl fmt::Debug for LazyRowHeights<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uniform(height) => f.debug_tuple("Uniform").field(height).finish(),
            Self::PerRow(_) => f.debug_tuple("PerRow").finish(),
        }
    }
}

impl Clone for LazyRowHeights<'_> {
    fn clone(&self) -> Self {
        match self {
            Self::Uniform(height) => Self::Uniform(*height),
            Self::PerRow(heights) => Self::PerRow(Arc::clone(heights)),
        }
    }
}

impl PartialEq for LazyRowHeights<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Uniform(left), Self::Uniform(right)) => left == right,
            (Self::PerRow(left), Self::PerRow(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

impl Eq for LazyRowHeights<'_> {}

impl core::hash::Hash for LazyRowHeights<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Uniform(height) => {
                "uniform".hash(state);
                height.hash(state);
            }
            Self::PerRow(heights) => {
                "per_row".hash(state);
                ptr::hash(Arc::as_ptr(heights), state);
            }
        }
    }
}

/// Stores the parameters needed to build rows on demand for a lazy table.
struct LazyRowProvider<'a> {
    count: usize,
    heights: LazyRowHeights<'a>,
    factory: Arc<dyn Fn(usize) -> Row<'a> + Send + Sync + RefUnwindSafe + 'a>,
}

impl LazyRowProvider<'_> {
    /// The number of lines occupied by the row at `index`.
    fn height_of(&self, index: usize) -> u16 {
        self.heights.height_of(index)
    }
}

/// Return the indexes of the visible rows of `rows`, reading only their extents.
fn visible_rows<R: RowSource + ?Sized>(
    rows: &R,
    state: &TableState,
    area: Rect,
    borders: TableBorders,
) -> (usize, usize) {
    visible_row_range(rows.len(), state, area, borders, |index| {
        let extent = rows.extent(index);
        (extent.height, extent.total())
    })
}

/// Return the indexes of the visible rows, for eager and lazy rows alike.
///
/// `row_heights` returns two heights for a row: the lines it needs to fit, and the lines it takes
/// with its margins. This function reads nothing else about rows, so a lazy table only builds the
/// rows in the returned range.
///
/// The window starts at the offset, or at the selection if that is above the offset, and fills
/// downwards with the rows that fit completely. When the selection is below the window, this
/// function anchors the window at the selection and grows it upwards instead of scrolling down one
/// row at a time. The work then depends on the height of the area, not on how far the selection
/// moved, and a selected row taller than the area stays on screen, clipped.
fn visible_row_range(
    count: usize,
    state: &TableState,
    area: Rect,
    borders: TableBorders,
    row_heights: impl Fn(usize) -> (u16, u16),
) -> (usize, usize) {
    if count == 0 {
        return (0, 0);
    }
    // The lines a row needs to fit, and the lines it takes with its margins and separator.
    let measure = |index| {
        let (height, height_with_margin) = row_heights(index);
        let extent =
            height_with_margin.saturating_add(borders.separator_height_below(index, count));
        (height, extent)
    };
    let last_row = count - 1;
    let selected = state.selected.map(|selected| selected.min(last_row));

    let mut start = state.offset.min(last_row);
    if let Some(selected) = selected {
        start = start.min(selected);
    }

    // An area with no lines shows no rows. The offset still marks where the table resumes once
    // the area grows, so keep it rather than reset it.
    if area.height == 0 {
        return (start, start);
    }

    // Fill the area downwards from the start with the rows that fit in it completely.
    //
    // `height` only grows by checked or saturating sums, so a row reporting `u16::MAX` lines
    // cannot overflow it, and `end` stops at `count`.
    let mut end = start;
    let mut height = 0_u16;
    while end < count {
        let (row_height, extent) = measure(end);
        let Some(filled) = height.checked_add(row_height) else {
            break;
        };
        if filled > area.height {
            break;
        }
        height = height.saturating_add(extent);
        end += 1;
        if window_is_full(start, end, area) {
            break;
        }
    }

    // Scroll down until the selected row is visible, by anchoring the window at the selection and
    // growing it upwards until the area is full.
    if let Some(selected) = selected
        && selected >= end
    {
        // `selected <= last_row`, so `selected + 1` cannot overflow, and `start` is only
        // decremented while it is above zero.
        start = selected;
        end = selected + 1;
        height = measure(selected).1;
        let hanging_separator = borders.separator_height_below(selected, count);
        while start > 0 && !window_is_full(start, end, area) {
            let Some(filled) = height.checked_add(measure(start - 1).1) else {
                break;
            };
            if filled > area.height.saturating_add(hanging_separator) {
                break;
            }
            height = filled;
            start -= 1;
        }
    }

    // Include a partial row if there is space
    if height < area.height && end < count && !window_is_full(start, end, area) {
        end += 1;
    }

    (start, end)
}

/// Whether a window of rows can be grown no further.
///
/// A window never holds more rows than the area has lines, plus one partial row. Rows are free to
/// report a height of zero, so this bound is what keeps [`visible_row_range`] proportional to the
/// area rather than to the number of rows.
const fn window_is_full(start: usize, end: usize, area: Rect) -> bool {
    end - start > area.height as usize
}

impl fmt::Debug for LazyRowProvider<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LazyRowProvider")
            .field("count", &self.count)
            .field("heights", &self.heights)
            .finish_non_exhaustive()
    }
}

impl Clone for LazyRowProvider<'_> {
    fn clone(&self) -> Self {
        Self {
            count: self.count,
            heights: self.heights.clone(),
            factory: Arc::clone(&self.factory),
        }
    }
}

impl PartialEq for LazyRowProvider<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count
            && self.heights == other.heights
            && Arc::ptr_eq(&self.factory, &other.factory)
    }
}

impl Eq for LazyRowProvider<'_> {}

impl core::hash::Hash for LazyRowProvider<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.count.hash(state);
        self.heights.hash(state);
        ptr::hash(Arc::as_ptr(&self.factory), state);
    }
}

/// A widget to display data in formatted columns.
///
/// A `Table` is a collection of [`Row`]s, each composed of [`Cell`]s:
///
/// You can construct a [`Table`] using either [`Table::new`] or [`Table::default`] and then chain
/// builder style methods to set the desired properties.
///
/// Table cells can be aligned, for more details see [`Cell`].
///
/// Make sure to call the [`Table::widths`] method, otherwise the columns will all have a width of 0
/// and thus not be visible.
///
/// [`Table`] implements [`Widget`] and so it can be drawn using `Frame::render_widget`.
///
/// [`Table`] is also a [`StatefulWidget`], which means you can use it with [`TableState`] to allow
/// the user to scroll through the rows and select one of them. When rendering a [`Table`] with a
/// [`TableState`], the selected row, column and cell will be highlighted. If the selected row is
/// not visible (based on the offset), the table will be scrolled to make the selected row visible.
///
/// Note: if the `widths` field is empty, the table will be rendered with equal widths.
/// Note: Highlight styles are applied in the following order: Row, Column, Cell.
///
/// # Selection and highlighting
///
/// What the selection draws is controlled by three independent settings:
///
/// - the highlight *styles* ([`Table::row_highlight_style`], [`Table::column_highlight_style`],
///   [`Table::cell_highlight_style`]) paint the selected row, column, and their intersection. The
///   column highlight covers the rows area only — never the header or the footer.
/// - [`Table::highlight_symbol`] is the marker drawn in front of the selection, and
///   [`Table::highlight_spacing`] decides *when* space is reserved for it. Because any selection
///   reserves the space, a column-only selection widens the table the same way a row selection
///   does.
/// - [`Table::highlight_placement`] decides *which* columns that space is added to. The default
///   indents the first column only, which is why a table that never selects a column lays out
///   exactly as it did before column selection existed.
///
/// See the table example and the recipe and traceroute tabs in the demo2 example in the [Examples]
/// directory for a more in depth example of the various configuration options and for how to handle
/// state.
///
/// [Examples]: https://github.com/ratatui/ratatui/blob/master/examples/README.md
///
/// # Borders
///
/// [`Table::borders`] takes a [`TableBorders`] that says which lines to draw around and between the
/// cells. [`Table::border_set`] picks their glyphs, and [`Table::border_style`] sets their style.
/// The lines follow these rules:
///
/// - Outer lines sit on the edges of the table area, which is inside the [`Block`] if one is set.
///   In an area at least two cells wide and high, [`TableBorders::OUTER`] draws the same frame as
///   `.block(Block::bordered())`.
/// - An inner vertical line sits in the middle of the gap between two columns, or just left of the
///   middle when the gap is even. It needs a gap of at least one cell, so under
///   [`TableBorders::INNER_VERTICAL`] a [`Table::column_spacing`] of 0 lays out as 1. A highlight
///   symbol stays right of the line, inside the box of the column it precedes.
/// - The header separator, the footer separator and each row separator take a terminal line of
///   their own. Row margins are padding inside a row's box, and vertical lines run through them. A
///   row separator stays blank when the row after it does not fit.
/// - A cell spanning several columns hides the vertical lines it covers, so the lines above and
///   below it end in `┴` and `┬`.
/// - The table patches [`Table::border_style`] over the border cells after drawing everything else.
///   A row highlight also covers the vertical lines inside its row. A column highlight also covers
///   the row separators inside its column. Neither covers the outer frame.
/// - A [`Block`] draws outside the lines and does not join them. Use [`TableBorders::OUTER`] for a
///   frame that joins the inner lines.
///
/// # Constructor methods
///
/// - [`Table::new`] creates a new [`Table`] with the given rows.
/// - [`Table::default`] creates an empty [`Table`]. You can then add rows using [`Table::rows`].
/// - [`Table::view`] draws rows that your app keeps in its state, without copying them. See
///   [Drawing rows from app state](#drawing-rows-from-app-state).
///
/// # Setter methods
///
/// These methods are fluent setters. They return a new `Table` with the specified property set.
///
/// - [`Table::rows`] sets the rows of the [`Table`].
/// - [`Table::header`] sets the header row of the [`Table`].
/// - [`Table::footer`] sets the footer row of the [`Table`].
/// - [`Table::widths`] sets the width constraints of each column.
/// - [`Table::column_spacing`] sets the spacing between each column.
/// - [`Table::block`] wraps the table in a [`Block`] widget.
/// - [`Table::style`] sets the base style of the widget.
/// - [`Table::row_highlight_style`] sets the style of the selected row.
/// - [`Table::column_highlight_style`] sets the style of the selected column.
/// - [`Table::cell_highlight_style`] sets the style of the selected cell.
/// - [`Table::highlight_symbol`] sets the symbol to be displayed in front of the selected row.
/// - [`Table::highlight_spacing`] sets when to show the highlight spacing.
/// - [`Table::highlight_placement`] sets which columns the highlight spacing is added to.
/// - [`Table::borders`] sets which lines to draw around and between the cells.
/// - [`Table::border_set`] sets the glyphs of those lines.
/// - [`Table::border_style`] sets the style of those lines.
///
/// # Example
///
/// ```rust
/// use ratatui::layout::Constraint;
/// use ratatui::style::{Style, Stylize};
/// use ratatui::widgets::Block;
/// use ratatui_table::{Row, Table};
///
/// let rows = [Row::new(vec!["Cell1", "Cell2", "Cell3"])];
/// // Columns widths are constrained in the same way as Layout...
/// let widths = [
///     Constraint::Length(5),
///     Constraint::Length(5),
///     Constraint::Length(10),
/// ];
/// let table = Table::new(rows, widths)
///     // ...and they can be separated by a fixed spacing.
///     .column_spacing(1)
///     // You can set the style of the entire Table.
///     .style(Style::new().blue())
///     // It has an optional header, which is simply a Row always visible at the top.
///     .header(
///         Row::new(vec!["Col1", "Col2", "Col3"])
///             .style(Style::new().bold())
///             // To add space between the header and the rest of the rows, specify the margin
///             .bottom_margin(1),
///     )
///     // It has an optional footer, which is simply a Row always visible at the bottom.
///     .footer(Row::new(vec!["Updated on Dec 28"]))
///     // As any other widget, a Table can be wrapped in a Block.
///     .block(Block::new().title("Table"))
///     // The selected row, column, cell and its content can also be styled.
///     .row_highlight_style(Style::new().reversed())
///     .column_highlight_style(Style::new().red())
///     .cell_highlight_style(Style::new().blue())
///     // ...and potentially show a symbol in front of the selection.
///     .highlight_symbol(">>");
/// ```
///
/// Rows can be created from an iterator of [`Cell`]s. Each row can have an associated height,
/// bottom margin, and style. See [`Row`] for more details.
///
/// ```rust
/// use ratatui::style::{Style, Stylize};
/// use ratatui::text::{Line, Span};
/// use ratatui_table::{Cell, Row, Table};
///
/// // a Row can be created from simple strings.
/// let row = Row::new(vec!["Row11", "Row12", "Row13"]);
///
/// // You can style the entire row.
/// let row = Row::new(vec!["Row21", "Row22", "Row23"]).style(Style::new().red());
///
/// // If you need more control over the styling, create Cells directly
/// let row = Row::new(vec![
///     Cell::from("Row31"),
///     Cell::from("Row32").style(Style::new().yellow()),
///     Cell::from(Line::from(vec![Span::raw("Row"), Span::from("33").green()])),
/// ]);
///
/// // If a Row need to display some content over multiple lines, specify the height.
/// let row = Row::new(vec![
///     Cell::from("Row\n41"),
///     Cell::from("Row\n42"),
///     Cell::from("Row\n43"),
/// ])
/// .height(2);
/// ```
///
/// Cells can be created from anything that can be converted to [`Text`]. See [`Cell`] for more
/// details.
///
/// ```rust
/// use ratatui::style::{Style, Stylize};
/// use ratatui::text::{Line, Span, Text};
/// use ratatui_table::Cell;
///
/// Cell::from("simple string");
/// Cell::from("simple styled span".red());
/// Cell::from(Span::raw("raw span"));
/// Cell::from(Span::styled("styled span", Style::new().red()));
/// Cell::from(Line::from(vec![
///     Span::raw("a vec of "),
///     Span::from("spans").bold(),
/// ]));
/// Cell::from(Text::from("text"));
/// ```
///
/// Just as rows can be collected from iterators of `Cell`s, tables can be collected from iterators
/// of `Row`s.  This will create a table with column widths evenly dividing the space available.
/// These default columns widths can be overridden using the `Table::widths` method.
///
/// ```rust
/// use ratatui::layout::Constraint;
/// use ratatui_table::{Row, Table};
///
/// let text = "Mary had a\nlittle lamb.";
///
/// let table = text
///     .split("\n")
///     .map(|line: &str| -> Row { line.split_ascii_whitespace().collect() })
///     .collect::<Table>()
///     .widths([Constraint::Length(10); 3]);
/// ```
///
/// `Table` also implements the [`Styled`] trait, which means you can use style shorthands from
/// the [`Stylize`] trait to set the style of the widget more concisely.
///
/// ```rust
/// use ratatui::layout::Constraint;
/// use ratatui::style::Stylize;
/// use ratatui_table::{Row, Table};
///
/// let rows = [Row::new(vec!["Cell1", "Cell2", "Cell3"])];
/// let widths = [
///     Constraint::Length(5),
///     Constraint::Length(5),
///     Constraint::Length(10),
/// ];
/// let table = Table::new(rows, widths).red().italic();
/// ```
///
/// # Stateful example
///
/// `Table` is a [`StatefulWidget`], which means you can use it with [`TableState`] to allow the
/// user to scroll through the rows and select one of them.
///
/// ```rust
/// use ratatui::Frame;
/// use ratatui::layout::{Constraint, Rect};
/// use ratatui::style::{Style, Stylize};
/// use ratatui::widgets::Block;
/// use ratatui_table::{Row, Table, TableState};
///
/// # fn ui(frame: &mut Frame) {
/// # let area = Rect::default();
/// // Note: TableState should be stored in your application state (not constructed in your render
/// // method) so that the selected row is preserved across renders
/// let mut table_state = TableState::default();
/// let rows = [
///     Row::new(vec!["Row11", "Row12", "Row13"]),
///     Row::new(vec!["Row21", "Row22", "Row23"]),
///     Row::new(vec!["Row31", "Row32", "Row33"]),
/// ];
/// let widths = [
///     Constraint::Length(5),
///     Constraint::Length(5),
///     Constraint::Length(10),
/// ];
/// let table = Table::new(rows, widths)
///     .block(Block::new().title("Table"))
///     .row_highlight_style(Style::new().reversed())
///     .highlight_symbol(">>");
///
/// frame.render_stateful_widget(table, area, &mut table_state);
/// # }
/// ```
///
/// # Drawing rows from app state
///
/// [`Table::new`] and [`Table::rows`] take ownership of the rows, so an app that keeps its rows in
/// its state would clone all of them every frame. Instead, keep the table, the rows and the
/// [`TableState`] as separate fields, and draw with [`Table::view`]. It borrows the table and the
/// rows, and leaves the state free to borrow mutably:
///
/// ```rust
/// # use ratatui::buffer::Buffer;
/// # use ratatui::layout::{Constraint, Rect};
/// # use ratatui::widgets::StatefulWidget;
/// # use ratatui_table::{Row, Table, TableState};
/// struct App {
///     rows: Vec<Row<'static>>,
///     table: Table<'static>,
///     state: TableState,
/// }
///
/// impl App {
///     fn render(&mut self, area: Rect, buf: &mut Buffer) {
///         let table_view = self.table.view(&self.rows);
///         table_view.render(area, buf, &mut self.state);
///     }
/// }
/// # let mut app = App {
/// #     rows: vec![Row::new(["a", "b"])],
/// #     table: Table::default().widths([Constraint::Length(1); 2]),
/// #     state: TableState::default(),
/// # };
/// # let area = Rect::new(0, 0, 3, 1);
/// # app.render(area, &mut Buffer::empty(area));
/// ```
///
/// Drawing reads only the rows on screen, so a frame takes the same time at a thousand rows or a
/// million, as long as the table has widths. Without widths, the table reads every row to size
/// its default columns.
///
/// [`Stylize`]: ratatui_core::style::Stylize
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct Table<'a> {
    /// Data to display in each row
    rows: Vec<Row<'a>>,

    /// Optional header
    header: Option<Row<'a>>,

    /// Optional footer
    footer: Option<Row<'a>>,

    /// Width constraints for each column
    widths: Vec<Constraint>,

    /// Space between each column
    column_spacing: u16,

    /// A block to wrap the widget in
    block: Option<Block<'a>>,

    /// Base style for the widget
    style: Style,

    /// Style used to render the selected row
    row_highlight_style: Style,

    /// Style used to render the selected column
    column_highlight_style: Style,

    /// Style used to render the selected cell
    cell_highlight_style: Style,

    /// Symbol in front of the selected row
    highlight_symbol: Text<'a>,

    /// Decides when to allocate spacing for the row selection
    highlight_spacing: HighlightSpacing,

    /// Decides which columns get spacing for the highlight symbol
    highlight_placement: HighlightPlacement,

    /// Controls how to distribute extra space among the columns
    flex: Flex,

    /// Optional lazy row provider used instead of `rows` when set
    lazy: Option<LazyRowProvider<'a>>,

    /// Which lines to draw around and between the cells
    borders: TableBorders,

    /// Glyphs of the lines and their junctions
    border_set: line::Set<'a>,

    /// Style patched over the lines
    border_style: Style,
}

impl Default for Table<'_> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            header: None,
            footer: None,
            widths: Vec::new(),
            column_spacing: 1,
            block: None,
            style: Style::new(),
            row_highlight_style: Style::new(),
            column_highlight_style: Style::new(),
            cell_highlight_style: Style::new(),
            highlight_symbol: Text::default(),
            highlight_spacing: HighlightSpacing::default(),
            highlight_placement: HighlightPlacement::default(),
            flex: Flex::Start,
            lazy: None,
            borders: TableBorders::empty(),
            border_set: line::NORMAL,
            border_style: Style::new(),
        }
    }
}

impl<'a> Table<'a> {
    /// Creates a new [`Table`] widget with the given rows.
    ///
    /// The `rows` parameter accepts any value that can be converted into an iterator of [`Row`]s.
    /// This includes arrays, slices, and [`Vec`]s.
    ///
    /// The `widths` parameter accepts any type that implements `IntoIterator<Item =
    /// Into<Constraint>>`. This includes arrays, slices, vectors, iterators. `Into<Constraint>` is
    /// implemented on u16, so you can pass an array, vec, etc. of u16 to this function to create a
    /// table with fixed width columns.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{Row, Table};
    ///
    /// let rows = [
    ///     Row::new(vec!["Cell1", "Cell2"]),
    ///     Row::new(vec!["Cell3", "Cell4"]),
    /// ];
    /// let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths);
    /// ```
    pub fn new<R, C>(rows: R, widths: C) -> Self
    where
        R: IntoIterator,
        R::Item: Into<Row<'a>>,
        C: IntoIterator,
        C::Item: Into<Constraint>,
    {
        let widths = widths.into_iter().map(Into::into).collect_vec();
        ensure_percentages_less_than_100(&widths);

        let rows = rows.into_iter().map(Into::into).collect();
        Self {
            rows,
            widths,
            ..Default::default()
        }
    }

    /// Set the rows
    ///
    /// The `rows` parameter accepts any value that can be converted into an iterator of [`Row`]s.
    /// This includes arrays, slices, and [`Vec`]s.
    ///
    /// # Warning
    ///
    /// This method does not currently set the column widths. You will need to set them manually by
    /// calling [`Table::widths`].
    ///
    /// Setting rows explicitly replaces the rows of a table created with [`Table::lazy_rows`].
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui_table::{Row, Table};
    ///
    /// let rows = [
    ///     Row::new(vec!["Cell1", "Cell2"]),
    ///     Row::new(vec!["Cell3", "Cell4"]),
    /// ];
    /// let table = Table::default().rows(rows);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn rows<T>(mut self, rows: T) -> Self
    where
        T: IntoIterator<Item = Row<'a>>,
    {
        self.rows = rows.into_iter().collect();
        self.lazy = None;
        self
    }

    /// Sets the header row
    ///
    /// The `header` parameter is a [`Row`] which will be displayed at the top of the [`Table`]
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui_table::{Cell, Row, Table};
    ///
    /// let header = Row::new(vec![
    ///     Cell::from("Header Cell 1"),
    ///     Cell::from("Header Cell 2"),
    /// ]);
    /// let table = Table::default().header(header);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn header(mut self, header: Row<'a>) -> Self {
        self.header = Some(header);
        self
    }

    /// Sets the footer row
    ///
    /// The `footer` parameter is a [`Row`] which will be displayed at the bottom of the [`Table`]
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui_table::{Cell, Row, Table};
    ///
    /// let footer = Row::new(vec![
    ///     Cell::from("Footer Cell 1"),
    ///     Cell::from("Footer Cell 2"),
    /// ]);
    /// let table = Table::default().footer(footer);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn footer(mut self, footer: Row<'a>) -> Self {
        self.footer = Some(footer);
        self
    }

    /// Set the widths of the columns.
    ///
    /// The `widths` parameter accepts any type that implements `IntoIterator<Item =
    /// Into<Constraint>>`. This includes arrays, slices, vectors, iterators. `Into<Constraint>` is
    /// implemented on u16, so you can pass an array, vec, etc. of u16 to this function to create a
    /// table with fixed width columns.
    ///
    /// If the widths are empty, the table will be rendered with equal widths.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{Cell, Row, Table};
    ///
    /// let table = Table::default().widths([Constraint::Length(5), Constraint::Length(5)]);
    /// let table = Table::default().widths(vec![Constraint::Length(5); 2]);
    ///
    /// // widths could also be computed at runtime
    /// let widths = [10, 10, 20].into_iter().map(|c| Constraint::Length(c));
    /// let table = Table::default().widths(widths);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn widths<I>(mut self, widths: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<Constraint>,
    {
        let widths = widths.into_iter().map(Into::into).collect_vec();
        ensure_percentages_less_than_100(&widths);
        self.widths = widths;
        self
    }

    /// Set the spacing between columns
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{Row, Table};
    ///
    /// let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).column_spacing(1);
    /// ```
    ///
    /// Under [`TableBorders::INNER_VERTICAL`], a spacing of 0 lays out as 1 so that the line has a
    /// cell to sit in.
    #[must_use = "method moves the value of self and returns the modified value"]
    pub const fn column_spacing(mut self, spacing: u16) -> Self {
        self.column_spacing = spacing;
        self
    }

    /// Wraps the table with a custom [`Block`] widget.
    ///
    /// The `block` parameter is of type [`Block`]. This holds the specified block to be
    /// created around the [`Table`]
    ///
    /// The block's border does not join the table's lines. See [`Table::borders`] for lines
    /// between the cells and a frame that joins them.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui::widgets::Block;
    /// use ratatui_table::{Cell, Row, Table};
    ///
    /// let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let block = Block::bordered().title("Table");
    /// let table = Table::new(rows, widths).block(block);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn block(mut self, block: Block<'a>) -> Self {
        self.block = Some(block);
        self
    }

    /// Sets the base style of the widget
    ///
    /// `style` accepts any type that is convertible to [`Style`] (e.g. [`Style`], [`Color`], or
    /// your own type that implements [`Into<Style>`]).
    ///
    /// All text rendered by the widget will use this style, unless overridden by [`Block::style`],
    /// [`Row::style`], [`Cell::style`], or the styles of cell's content.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui::style::{Style, Stylize};
    /// use ratatui_table::{Row, Table};
    ///
    /// # let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// # let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).style(Style::new().red().italic());
    /// ```
    ///
    /// `Table` also implements the [`Styled`] trait, which means you can use style shorthands from
    /// the [`Stylize`] trait to set the style of the widget more concisely.
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui::style::Stylize;
    /// use ratatui_table::{Cell, Row, Table};
    ///
    /// # let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// # let widths = vec![Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).red().italic();
    /// ```
    ///
    /// [`Color`]: ratatui_core::style::Color
    /// # Drawing rows from app state
    ///
    /// [`Table::new`] and [`Table::rows`] take ownership of the rows, so an app that keeps its rows
    /// in its state would clone all of them every frame. Instead, keep the table, the rows and the
    /// [`TableState`] as separate fields, and draw with [`Table::view`]. It borrows the table and
    /// the rows, and leaves the state free to borrow mutably:
    ///
    /// ```rust
    /// # use ratatui::buffer::Buffer;
    /// # use ratatui::layout::{Constraint, Rect};
    /// # use ratatui::widgets::StatefulWidget;
    /// # use ratatui_table::{Row, Table, TableState};
    /// struct App {
    ///     rows: Vec<Row<'static>>,
    ///     table: Table<'static>,
    ///     state: TableState,
    /// }
    ///
    /// impl App {
    ///     fn render(&mut self, area: Rect, buf: &mut Buffer) {
    ///         let table_view = self.table.view(&self.rows);
    ///         table_view.render(area, buf, &mut self.state);
    ///     }
    /// }
    /// # let mut app = App {
    /// #     rows: vec![Row::new(["a", "b"])],
    /// #     table: Table::default().widths([Constraint::Length(1); 2]),
    /// #     state: TableState::default(),
    /// # };
    /// # let area = Rect::new(0, 0, 3, 1);
    /// # app.render(area, &mut Buffer::empty(area));
    /// ```
    ///
    /// Drawing reads only the rows on screen, so a frame takes the same time at a thousand rows or
    /// a million, as long as the table has widths. Without widths, the table reads every row to
    /// size its default columns.
    ///
    /// [`Stylize`]: ratatui_core::style::Stylize
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn style<S: Into<Style>>(mut self, style: S) -> Self {
        self.style = style.into();
        self
    }

    /// Set the style of the selected row
    ///
    /// `style` accepts any type that is convertible to [`Style`] (e.g. [`Style`], [`Color`], or
    /// your own type that implements [`Into<Style>`]).
    ///
    /// This style will be applied to the entire row, including the selection symbol if it is
    /// displayed, and will override any style set on the row or on the individual cells.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui::style::{Style, Stylize};
    /// use ratatui_table::{Cell, Row, Table};
    ///
    /// let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).highlight_style(Style::new().red().italic());
    /// ```
    ///
    /// [`Color`]: ratatui_core::style::Color
    #[must_use = "method moves the value of self and returns the modified value"]
    #[deprecated(note = "use `row_highlight_style()` instead", since = "0.2.1")]
    pub fn highlight_style<S: Into<Style>>(self, highlight_style: S) -> Self {
        self.row_highlight_style(highlight_style)
    }

    /// Set the style of the selected row
    ///
    /// `style` accepts any type that is convertible to [`Style`] (e.g. [`Style`], [`Color`], or
    /// your own type that implements [`Into<Style>`]).
    ///
    /// This style will be applied to the entire row, including the selection symbol if it is
    /// displayed, and will override any style set on the row or on the individual cells.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use ratatui::{layout::Constraint, style::{Style, Stylize}, widgets::{Row, Table}};
    /// # let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// # let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).row_highlight_style(Style::new().red().italic());
    /// ```
    /// [`Color`]: ratatui_core::style::Color
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn row_highlight_style<S: Into<Style>>(mut self, highlight_style: S) -> Self {
        self.row_highlight_style = highlight_style.into();
        self
    }

    /// Set the style of the selected column
    ///
    /// `style` accepts any type that is convertible to [`Style`] (e.g. [`Style`], [`Color`], or
    /// your own type that implements [`Into<Style>`]).
    ///
    /// This style will be applied to the entire column, and will override any style set on the
    /// row or on the individual cells.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use ratatui::{layout::Constraint, style::{Style, Stylize}, widgets::{Row, Table}};
    /// # let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// # let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).column_highlight_style(Style::new().red().italic());
    /// ```
    /// [`Color`]: ratatui_core::style::Color
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn column_highlight_style<S: Into<Style>>(mut self, highlight_style: S) -> Self {
        self.column_highlight_style = highlight_style.into();
        self
    }

    /// Set the style of the selected cell
    ///
    /// `style` accepts any type that is convertible to [`Style`] (e.g. [`Style`], [`Color`], or
    /// your own type that implements [`Into<Style>`]).
    ///
    /// This style will be applied to the selected cell, and will override any style set on the
    /// row or on the individual cells.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use ratatui::{layout::Constraint, style::{Style, Stylize}, widgets::{Row, Table}};
    /// # let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// # let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).cell_highlight_style(Style::new().red().italic());
    /// ```
    /// [`Color`]: ratatui_core::style::Color
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn cell_highlight_style<S: Into<Style>>(mut self, highlight_style: S) -> Self {
        self.cell_highlight_style = highlight_style.into();
        self
    }

    /// Set the symbol to be displayed in front of the selected row
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{Cell, Row, Table};
    ///
    /// # let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// # let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).highlight_symbol(">>");
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn highlight_symbol<T: Into<Text<'a>>>(mut self, highlight_symbol: T) -> Self {
        self.highlight_symbol = highlight_symbol.into();
        self
    }

    /// Set when to show the highlight spacing
    ///
    /// The highlight spacing is the spacing that is allocated for the selection symbol column (if
    /// enabled) and is used to shift the table when a row is selected. This method allows you to
    /// configure when this spacing is allocated.
    ///
    /// - [`HighlightSpacing::Always`] will always allocate the spacing, regardless of whether a row
    ///   is selected or not. This means that the table will never change size, regardless of if a
    ///   row is selected or not.
    /// - [`HighlightSpacing::WhenSelected`] will only allocate the spacing if a row is selected.
    ///   This means that the table will shift when a row is selected. This is the default setting
    ///   for backwards compatibility, but it is recommended to use `HighlightSpacing::Always` for a
    ///   better user experience.
    /// - [`HighlightSpacing::Never`] will never allocate the spacing, regardless of whether a row
    ///   is selected or not. This means that the highlight symbol will never be drawn.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{HighlightSpacing, Row, Table};
    ///
    /// let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).highlight_spacing(HighlightSpacing::Always);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub const fn highlight_spacing(mut self, value: HighlightSpacing) -> Self {
        self.highlight_spacing = value;
        self
    }

    /// Set which columns get space for the highlight symbol.
    ///
    /// Reads as a pair with [`Table::highlight_spacing`]: that one decides *when* the symbol
    /// column is allocated, this one decides *where*. Defaults to
    /// [`HighlightPlacement::FirstColumn`], which reproduces the layout of a table without column
    /// selection.
    ///
    /// See [`HighlightPlacement`] for how the columns shift as the selection moves.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{HighlightPlacement, Row, Table};
    ///
    /// let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths).highlight_placement(HighlightPlacement::SelectedColumn);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn highlight_placement(mut self, value: HighlightPlacement) -> Self {
        self.highlight_placement = value;
        self
    }

    /// Sets which lines to draw around and between the cells.
    ///
    /// Defaults to [`TableBorders::empty`], which draws no lines. See [Borders](Table#borders) for
    /// where the lines go.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::buffer::Buffer;
    /// use ratatui::layout::{Constraint, Rect};
    /// use ratatui::widgets::Widget;
    /// use ratatui_table::{Row, Table, TableBorders};
    ///
    /// let rows = [Row::new(["1", "2"]), Row::new(["3", "4"])];
    /// let table = Table::new(rows, [Constraint::Length(1); 2])
    ///     .header(Row::new(["A", "B"]))
    ///     .borders(TableBorders::ALL);
    ///
    /// let mut buf = Buffer::empty(Rect::new(0, 0, 5, 7));
    /// Widget::render(table, buf.area, &mut buf);
    /// let expected = Buffer::with_lines([
    ///     "┌─┬─┐",
    ///     "│A│B│",
    ///     "├─┼─┤",
    ///     "│1│2│",
    ///     "├─┼─┤",
    ///     "│3│4│",
    ///     "└─┴─┘",
    /// ]);
    /// assert_eq!(buf, expected);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub const fn borders(mut self, borders: TableBorders) -> Self {
        self.borders = borders;
        self
    }

    /// Sets the glyphs of the lines and of the junctions where they meet.
    ///
    /// Defaults to [`line::NORMAL`]. Any [`line::Set`] works, including one of your own. Each
    /// junction takes the field that matches the lines meeting there, such as `cross` where four
    /// lines meet or `horizontal_down` for a `┬`.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui::symbols::line;
    /// use ratatui_table::{Row, Table, TableBorders};
    ///
    /// let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths)
    ///     .borders(TableBorders::ALL)
    ///     .border_set(line::ROUNDED);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub const fn border_set(mut self, border_set: line::Set<'a>) -> Self {
        self.border_set = border_set;
        self
    }

    /// Sets the style of the lines.
    ///
    /// `style` accepts any type that is convertible to [`Style`] (e.g. [`Style`], [`Color`], or
    /// your own type that implements [`Into<Style>`]).
    ///
    /// The table patches this style over the border cells after drawing everything else, so any
    /// property it leaves unset shows the table, row or highlight style underneath. To keep a
    /// highlight off the lines, set every property that highlight style sets.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui::style::{Style, Stylize};
    /// use ratatui_table::{Row, Table, TableBorders};
    ///
    /// let rows = [Row::new(vec!["Cell1", "Cell2"])];
    /// let widths = [Constraint::Length(5), Constraint::Length(5)];
    /// let table = Table::new(rows, widths)
    ///     .borders(TableBorders::OUTER | TableBorders::INNER_VERTICAL)
    ///     .border_style(Style::new().dark_gray());
    /// ```
    ///
    /// [`Color`]: ratatui_core::style::Color
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn border_style<S: Into<Style>>(mut self, style: S) -> Self {
        self.border_style = style.into();
        self
    }

    /// Set how extra space is distributed amongst columns.
    ///
    /// This determines how the space is distributed when the constraints are satisfied. By default,
    /// the extra space is not distributed at all.  But this can be changed to distribute all extra
    /// space to the last column or to distribute it equally.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Examples
    ///
    /// Create a table that needs at least 30 columns to display.  Any extra space will be assigned
    /// to the last column.
    /// ```
    /// use ratatui::layout::{Constraint, Flex};
    /// use ratatui_table::{Row, Table};
    ///
    /// let widths = [
    ///     Constraint::Min(10),
    ///     Constraint::Min(10),
    ///     Constraint::Min(10),
    /// ];
    /// let table = Table::new(Vec::<Row>::new(), widths).flex(Flex::Legacy);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub const fn flex(mut self, flex: Flex) -> Self {
        self.flex = flex;
        self
    }

    /// Creates a [`Table`] that builds rows lazily, calling the factory only for visible rows.
    ///
    /// Unlike [`Table::new`], which eagerly collects all rows into a `Vec`, this constructor stores
    /// only the total row count and a factory closure. During rendering the factory is called
    /// exclusively for the rows that fall within the visible viewport, so memory allocation and
    /// processing work scale with the visible area rather than the total dataset size.
    ///
    /// Rows are one line tall by default. Use [`Table::lazy_row_height`] for taller rows, or
    /// [`Table::lazy_row_height_with`] when rows have individual heights.
    ///
    /// The `widths` parameter works exactly like [`Table::widths`] and must be provided because
    /// column layout cannot be inferred from rows that have not yet been built.
    ///
    /// # Row geometry
    ///
    /// The height configured on the table is authoritative: [`Row::height`], [`Row::top_margin`]
    /// and [`Row::bottom_margin`] set on rows returned by the factory are ignored, because
    /// scrolling has to reason about rows that are never built. Include any spacing you want in
    /// the row height.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{Row, Table};
    ///
    /// let table = Table::lazy_rows(
    ///     10_000,
    ///     [Constraint::Length(20), Constraint::Fill(1)],
    ///     |index| Row::new([format!("item {index}"), format!("value {index}")]),
    /// );
    /// ```
    pub fn lazy_rows<C, F>(row_count: usize, widths: C, row: F) -> Self
    where
        C: IntoIterator,
        C::Item: Into<Constraint>,
        F: Fn(usize) -> Row<'a> + Send + Sync + RefUnwindSafe + 'a,
    {
        let widths: Vec<Constraint> = widths.into_iter().map(Into::into).collect();
        ensure_percentages_less_than_100(&widths);
        Self {
            lazy: Some(LazyRowProvider {
                count: row_count,
                heights: LazyRowHeights::Uniform(1),
                factory: Arc::new(row),
            }),
            widths,
            ..Default::default()
        }
    }

    /// Set the height, in lines, of every lazily built row.
    ///
    /// Use [`Table::lazy_row_height_with`] when rows have individual heights.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Note
    ///
    /// This only affects rows built by [`Table::lazy_rows`]; rows set with [`Table::new`] or
    /// [`Table::rows`] carry their own [`Row::height`].
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{Row, Table};
    ///
    /// let table = Table::lazy_rows(10_000, [Constraint::Length(20)], |index| {
    ///     Row::new([format!("item {index}")])
    /// })
    /// .lazy_row_height(2);
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn lazy_row_height(mut self, height: u16) -> Self {
        if let Some(ref mut lazy) = self.lazy {
            lazy.heights = LazyRowHeights::Uniform(height);
        }
        self
    }

    /// Set the height, in lines, of each lazily built row individually.
    ///
    /// This is the varying-height counterpart of [`Table::lazy_row_height`].
    ///
    /// Scrolling needs the geometry of rows that are not on screen — for instance to work out how
    /// far to scroll back when the selection is below the viewport — which is why heights are
    /// supplied separately from the rows. `height` should therefore be cheap: it is called for the
    /// rows in the viewport (and, while anchoring a selection, for a viewport's worth of rows
    /// around it), but never allocates a [`Row`]. The row factory itself is still only called for
    /// rows that are actually drawn.
    ///
    /// This is a fluent setter method which must be chained or used as it consumes self
    ///
    /// # Note
    ///
    /// This only affects rows built by [`Table::lazy_rows`]; rows set with [`Table::new`] or
    /// [`Table::rows`] carry their own [`Row::height`].
    ///
    /// # Examples
    ///
    /// ```rust
    /// use ratatui::layout::Constraint;
    /// use ratatui_table::{Row, Table};
    ///
    /// // Every tenth row is a double-height separator.
    /// let table = Table::lazy_rows(10_000, [Constraint::Length(20)], |index| {
    ///     Row::new([format!("item {index}")])
    /// })
    /// .lazy_row_height_with(|index| if index % 10 == 0 { 2 } else { 1 });
    /// ```
    #[must_use = "method moves the value of self and returns the modified value"]
    pub fn lazy_row_height_with<H>(mut self, height: H) -> Self
    where
        H: Fn(usize) -> u16 + Send + Sync + RefUnwindSafe + 'a,
    {
        if let Some(ref mut lazy) = self.lazy {
            lazy.heights = LazyRowHeights::PerRow(Arc::new(height));
        }
        self
    }
}

impl Widget for Table<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        Widget::render(&self, area, buf);
    }
}

impl Widget for &Table<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let mut state = TableState::default();
        StatefulWidget::render(self, area, buf, &mut state);
    }
}

impl StatefulWidget for Table<'_> {
    type State = TableState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        StatefulWidget::render(&self, area, buf, state);
    }
}

impl StatefulWidget for &Table<'_> {
    type State = TableState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        match &self.lazy {
            Some(provider) => self.render_with(provider, area, buf, state),
            None => self.render_with(self.rows.as_slice(), area, buf, state),
        }
    }
}

impl Table<'_> {
    /// Draws the table's settings over `rows`: its own rows, its lazy provider, or rows passed to
    /// [`Table::view`].
    fn render_with<R: RowSource + ?Sized>(
        &self,
        rows: &R,
        area: Rect,
        buf: &mut Buffer,
        state: &mut TableState,
    ) {
        apply_style(buf, area, self.style);
        self.block.as_ref().render(area, buf);
        let frame = self.block.inner_if_some(area);
        let table_area = self.borders.inner(frame);
        let mut grid = BorderGrid::new(self.borders, frame);
        if table_area.is_empty() {
            grid.render(buf, &self.border_set, self.border_style);
            return;
        }

        let row_count = rows.len();
        if state.selected.is_some_and(|s| s >= row_count) {
            state.select(Some(row_count.saturating_sub(1)));
        }

        if row_count == 0 {
            state.select(None);
        }

        let column_count = self.column_count(rows, state.selected_column());
        if state.selected_column.is_some_and(|s| s >= column_count) {
            state.select_column(Some(column_count.saturating_sub(1)));
        }
        if column_count == 0 {
            state.select_column(None);
        }

        let selection_width = self.selection_width(state);
        let symbol_columns = self
            .highlight_placement
            .column_mask(state.selected_column(), column_count);
        let column_widths = self.get_column_widths(
            table_area.width,
            selection_width,
            column_count,
            &symbol_columns,
        );
        grid.add_columns(table_area, &column_widths, &symbol_columns, selection_width);
        let [
            header_top,
            header_area,
            header_bottom,
            header_line,
            rows_area,
            footer_line,
            footer_top,
            footer_area,
            footer_bottom,
        ] = self.layout(table_area);

        self.render_fixed_row(self.header.as_ref(), header_area, buf, &column_widths);
        if let Some(header) = &self.header {
            grid.add_spans(header_top.y..header_bottom.bottom(), header);
        }
        if !header_line.is_empty() {
            grid.add_horizontal(header_line.y);
        }

        self.render_rows(
            rows,
            rows_area,
            buf,
            selection_width,
            state,
            &column_widths,
            &symbol_columns,
            &mut grid,
        );

        if !footer_line.is_empty() {
            grid.add_horizontal(footer_line.y);
        }
        self.render_fixed_row(self.footer.as_ref(), footer_area, buf, &column_widths);
        if let Some(footer) = &self.footer {
            grid.add_spans(footer_top.y..footer_bottom.bottom(), footer);
        }

        grid.render(buf, &self.border_set, self.border_style);
    }
}

// private methods for rendering
impl Table<'_> {
    /// Splits `area` into the header, rows and footer bands, top to bottom.
    ///
    /// Every band but the rows has a fixed height and the rows take what is left, so when the
    /// fixed bands fit this is a running sum. An area too short for them goes to the constraint
    /// solver, which decides which band gives way.
    fn layout(&self, area: Rect) -> [Rect; 9] {
        const ROWS: usize = 4;
        let header = self.header.as_ref();
        let footer = self.footer.as_ref();
        let header_line = header.is_some() && self.borders.contains(TableBorders::HEADER_SEPARATOR);
        let footer_line = footer.is_some() && self.borders.contains(TableBorders::FOOTER_SEPARATOR);
        let mut heights = [
            header.map_or(0, |row| row.top_margin),
            header.map_or(0, |row| row.height),
            header.map_or(0, |row| row.bottom_margin),
            u16::from(header_line),
            0,
            u16::from(footer_line),
            footer.map_or(0, |row| row.top_margin),
            footer.map_or(0, |row| row.height),
            footer.map_or(0, |row| row.bottom_margin),
        ];

        let fixed: u32 = heights.iter().copied().map(u32::from).sum();
        let Some(rows) = u32::from(area.height).checked_sub(fixed) else {
            let mut constraints = heights.map(Constraint::Length);
            constraints[ROWS] = Constraint::Min(0);
            return Layout::vertical(constraints).areas(area);
        };

        heights[ROWS] = rows as u16;
        let mut y = area.y;
        heights.map(|height| {
            let band = Rect { y, height, ..area };
            y = y.saturating_add(height);
            band
        })
    }

    /// The `x` and `width` fields of each `Rect` in `column_widths` denote the starting
    /// x-coordinate and width of each column in the table.
    fn render_fixed_row(
        &self,
        row: Option<&Row>,
        area: Rect,
        buf: &mut Buffer,
        column_widths: &[Rect],
    ) {
        if let Some(row) = row {
            apply_style(buf, area, row.style);
            self.render_row_cells(buf, column_widths, &row.cells, area);
        }
    }

    /// Render the visible rows, building or borrowing only those.
    ///
    /// The `x` and `width` fields of each `Rect` in `column_widths` denote the starting
    /// x-coordinate and width of each column in the table.
    #[expect(clippy::too_many_arguments)]
    fn render_rows<R: RowSource + ?Sized>(
        &self,
        rows: &R,
        area: Rect,
        buf: &mut Buffer,
        selection_width: u16,
        state: &mut TableState,
        columns_widths: &[Rect],
        symbol_columns: &[bool],
        grid: &mut BorderGrid,
    ) {
        let count = rows.len();
        if count == 0 {
            return;
        }

        let (start_index, end_index) = visible_rows(rows, state, area, self.borders);
        state.offset = start_index;

        let mut top = area.y;
        let mut selected_row_area = None;
        for i in start_index..end_index {
            let extent = rows.extent(i);
            let row = rows.row(i);
            let y = top.saturating_add(extent.top_margin);
            let height = y
                .saturating_add(extent.height)
                .min(area.bottom())
                .saturating_sub(y);
            let row_area = Rect { y, height, ..area };
            apply_style(buf, row_area, row.style);

            self.render_highlight_symbol(
                buf,
                row_area,
                &row,
                i,
                start_index,
                state,
                columns_widths,
                symbol_columns,
                selection_width,
            );
            self.render_row_cells(buf, columns_widths, &row.cells, row_area);
            if state.selected() == Some(i) {
                selected_row_area = Some(row_area);
            }
            let line_y = top.saturating_add(extent.total());
            grid.add_spans(top..line_y.min(area.bottom()), &row);
            let below = self.borders.separator_height_below(i, count);
            if below > 0 && i + 1 < end_index && line_y < area.bottom() {
                grid.add_horizontal(line_y);
            }
            top = line_y.saturating_add(below);
        }

        self.apply_highlight_styles(buf, area, selected_row_area, state, columns_widths);
    }

    /// Apply row, column, and cell highlight styles after rows have been rendered.
    fn apply_highlight_styles(
        &self,
        buf: &mut Buffer,
        area: Rect,
        selected_row_area: Option<Rect>,
        state: &TableState,
        columns_widths: &[Rect],
    ) {
        let selected_column_area = state.selected_column().and_then(|s| {
            // The selection is clamped by the column count. Since a user can manually specify an
            // incorrect number of widths, we should use panic free methods.
            columns_widths.get(s).map(|cell_area| Rect {
                x: cell_area.x + area.x,
                width: cell_area.width,
                ..area
            })
        });

        match (selected_row_area, selected_column_area) {
            (Some(row_area), Some(col_area)) => {
                apply_style(buf, row_area, self.row_highlight_style);
                apply_style(buf, col_area, self.column_highlight_style);
                let cell_area = row_area.intersection(col_area);
                apply_style(buf, cell_area, self.cell_highlight_style);
            }
            (Some(row_area), None) => {
                apply_style(buf, row_area, self.row_highlight_style);
            }
            (None, Some(col_area)) => {
                apply_style(buf, col_area, self.column_highlight_style);
            }
            (None, None) => (),
        }
    }

    /// Render cells into the columns of a row
    ///
    /// Render `Cell`s from `cells` into columns specified by `column_widths`, stopping
    /// if either of these iterators are finished.  Each `Cell` gets rendered across
    /// [`Cell::get_column_span`] columns plus the gaps between them, if this value is > 1.
    fn render_row_cells(
        &self,
        buf: &mut Buffer,
        column_widths: &[Rect],
        cells: &[Cell],
        row_area: Rect,
    ) {
        let mut column_widths_iterator = column_widths.iter();
        for current_cell in cells {
            if let Some(cell_area) = Self::get_cell_area(
                &mut column_widths_iterator,
                current_cell.column_span,
                self.borders.column_spacing(self.column_spacing),
            ) {
                let new_x = row_area.x + cell_area.x;
                let area_to_render = Rect::new(new_x, row_area.y, cell_area.width, row_area.height);
                current_cell.render(area_to_render, buf);
            }
        }
    }

    /// Render the highlight symbol into every slot of the selected row.
    ///
    /// The two axes are anchored independently: [`HighlightPlacement`] alone decides which columns
    /// have a slot, and the selection alone decides which row the symbols land on. Requiring the
    /// slot to sit at the *selected* column instead would erase the symbol under the default
    /// [`HighlightPlacement::FirstColumn`] whenever a column other than the first is selected.
    ///
    /// A column-only selection has no row to anchor to, so it uses the topmost visible row —
    /// pinning it to row 0 would hide the symbol as soon as the table scrolls.
    ///
    /// Slots are per *column index*, not per [`Cell`]: [`Cell::column_span`] makes the two differ,
    /// so folding this into `render_row_cells` would misplace the symbol on spanned rows.
    #[expect(clippy::too_many_arguments)]
    fn render_highlight_symbol(
        &self,
        buf: &mut Buffer,
        row_area: Rect,
        row: &Row,
        row_index: usize,
        first_visible_row: usize,
        state: &TableState,
        columns_widths: &[Rect],
        symbol_columns: &[bool],
        selection_width: u16,
    ) {
        if selection_width == 0 {
            return;
        }
        if state.selected().is_none() && state.selected_column().is_none() {
            return;
        }
        if row_index != state.selected().unwrap_or(first_visible_row) {
            return;
        }

        for (column_index, cell_area) in columns_widths.iter().enumerate() {
            if !symbol_columns.get(column_index).copied().unwrap_or(false) {
                continue;
            }
            let symbol_area = Rect {
                x: (row_area.x + cell_area.x).saturating_sub(selection_width),
                width: selection_width,
                ..row_area
            };
            apply_style(buf, symbol_area, row.style);
            render_text(&self.highlight_symbol, symbol_area, buf);
        }
    }

    /// Return the area that a [`Cell`] should occupy, taking into account its
    /// [`Cell::column_span`].
    ///
    /// Returns `None` when there are no more columns for the [`Cell`] to occupy.
    ///
    /// Otherwise, returns `Some(Rect{x, y = 0, width, height = 0})`, representing the start
    /// x-coordinate and width of the [`Cell`].
    ///
    /// This function consumes `cell_column_span` `Rect`s from `column_widths_iterator` (or all the
    /// `Rects` if the iterator is less than `cell_column_span` `Rect`s long). This function adds
    /// the width of each `Rect` plus `column_spacing` to a running total of the final width.  The
    /// return value is the original x coordinate and the final width, or `None` if
    /// `column_widths_iterator` is empty or `cell_column_span` is `0`.
    fn get_cell_area<'a, T>(
        column_widths_iterator: &mut T,
        cell_column_span: u16,
        column_spacing: u16,
    ) -> Option<Rect>
    where
        T: Iterator<Item = &'a Rect>,
    {
        if cell_column_span == 0 {
            return None;
        }
        let first = column_widths_iterator.next()?;
        let (n_columns_taken, all_columns_width) = column_widths_iterator
            .take((cell_column_span - 1).into())
            .map(|rect| (1, rect.width))
            .fold((1, first.width), |so_far, next_column| {
                (next_column.0 + so_far.0, next_column.1 + so_far.1)
            });
        let width = all_columns_width + (n_columns_taken - 1) * column_spacing;
        Some(Rect::new(first.x, first.y, width, 1))
    }

    /// Get all offsets and widths of all user specified columns.
    ///
    /// Returns (x, width). When self.widths is empty, it is assumed `.widths()` has not been called
    /// and a default of equal widths is returned.
    fn get_column_widths(
        &self,
        max_width: u16,
        selection_width: u16,
        col_count: usize,
        symbol_columns: &[bool],
    ) -> Vec<Rect> {
        let widths = if self.widths.is_empty() {
            // Divide the space between each column equally
            vec![Constraint::Length(max_width / col_count.max(1) as u16); col_count]
        } else {
            self.widths.clone()
        };

        // Reserve one symbol slot per qualifying column up front, lay the columns out in what is
        // left, then push each column right past the slots that precede it. Two passes rather
        // than interleaving the slots into the constraints, so `flex` and `column_spacing` keep
        // acting on the columns alone.
        let slots = symbol_columns
            .iter()
            .take(widths.len())
            .filter(|slot| **slot)
            .count() as u16;
        let content_width = max_width.saturating_sub(selection_width * slots);
        let rects = Layout::horizontal(widths)
            .flex(self.flex)
            .spacing(self.borders.column_spacing(self.column_spacing))
            .split(Rect::new(0, 0, content_width, 1));

        let mut shift = 0;
        rects
            .iter()
            .enumerate()
            .map(|(index, rect)| {
                if symbol_columns.get(index).copied().unwrap_or(false) {
                    shift += selection_width;
                }
                Rect::new(rect.x + shift, 0, rect.width, 1)
            })
            .collect()
    }

    /// The number of columns in the widest row, capped at the columns that rendering reads: one
    /// per width, and the selected column.
    ///
    /// The header and footer are counted first, so when either fills every width no row is read.
    /// Without widths, the equal default widths need the exact count, so every row is read.
    fn column_count<R: RowSource + ?Sized>(
        &self,
        rows: &R,
        selected_column: Option<usize>,
    ) -> usize {
        let cap = if self.widths.is_empty() {
            usize::MAX
        } else {
            self.widths
                .len()
                .max(selected_column.map_or(0, |column| column.saturating_add(1)))
        };
        let fixed = self
            .header
            .iter()
            .chain(self.footer.iter())
            .map(Row::column_count)
            .max()
            .unwrap_or(0);
        if fixed >= cap {
            return cap;
        }
        // A source that cannot count its columns without building every row (lazy rows) takes
        // them from the widths, which `Table::lazy_rows` requires.
        let rows_columns = rows.column_count(cap).unwrap_or(self.widths.len());
        fixed.max(rows_columns).min(cap)
    }

    /// Returns the width of the selection column if anything is selected, or the
    /// `highlight_spacing` is set to show the column always, otherwise 0.
    ///
    /// Any selection counts, not just a row: `HighlightPlacement::SelectedColumn` would have
    /// nowhere to draw if a column-only selection reserved no space.
    fn selection_width(&self, state: &TableState) -> u16 {
        let has_selection = state.selected().is_some() || state.selected_column().is_some();
        if self.highlight_spacing.should_add(has_selection) {
            self.highlight_symbol.width() as u16
        } else {
            0
        }
    }
}

impl<'a> Table<'a> {
    /// Draws `rows` with this table's settings, without copying them.
    ///
    /// Use this when your app keeps its rows in its state. The table holds the columns, header,
    /// footer, borders and styles, and the rows are passed in each time you draw. The table's own
    /// rows, including any [lazy rows](Table::lazy_rows), are ignored.
    ///
    /// The table, the rows and the [`TableState`] can be three separate fields of your app, so
    /// drawing borrows each of them on its own.
    ///
    /// ```rust
    /// use ratatui::buffer::Buffer;
    /// use ratatui::layout::{Constraint, Rect};
    /// use ratatui::widgets::StatefulWidget;
    /// use ratatui_table::{Row, Table, TableState};
    ///
    /// struct App {
    ///     table: Table<'static>,
    ///     rows: Vec<Row<'static>>,
    ///     state: TableState,
    /// }
    ///
    /// impl App {
    ///     fn render(&mut self, area: Rect, buf: &mut Buffer) {
    ///         let table_view = self.table.view(&self.rows);
    ///         table_view.render(area, buf, &mut self.state);
    ///     }
    /// }
    ///
    /// let mut app = App {
    ///     table: Table::default()
    ///         .widths([Constraint::Length(5), Constraint::Length(5)])
    ///         .header(Row::new(["Col1", "Col2"])),
    ///     rows: vec![Row::new(["Cell1", "Cell2"]), Row::new(["Cell3", "Cell4"])],
    ///     state: TableState::default().with_selected(0),
    /// };
    /// let area = Rect::new(0, 0, 11, 3);
    /// let mut buf = Buffer::empty(area);
    /// app.render(area, &mut buf);
    /// ```
    #[must_use = "a view draws nothing until it is rendered"]
    pub const fn view<'v>(&'v self, rows: &'v [Row<'v>]) -> TableView<'v, 'a> {
        TableView { table: self, rows }
    }
}

/// A [`Table`] drawn over rows it borrows. Created by [`Table::view`].
#[derive(Debug, Clone, Copy)]
pub struct TableView<'v, 'a> {
    table: &'v Table<'a>,
    rows: &'v [Row<'v>],
}

impl Widget for TableView<'_, '_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        StatefulWidget::render(self, area, buf, &mut TableState::default());
    }
}

impl StatefulWidget for TableView<'_, '_> {
    type State = TableState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        self.table.render_with(self.rows, area, buf, state);
    }
}

fn ensure_percentages_less_than_100(widths: &[Constraint]) {
    for w in widths {
        if let Constraint::Percentage(p) = w {
            assert!(
                *p <= 100,
                "Percentages should be between 0 and 100 inclusively."
            );
        }
    }
}

impl Styled for Table<'_> {
    type Item = Self;

    fn style(&self) -> Style {
        self.style
    }

    fn set_style<S: Into<Style>>(self, style: S) -> Self::Item {
        self.style(style)
    }
}

impl<'a, Item> FromIterator<Item> for Table<'a>
where
    Item: Into<Row<'a>>,
{
    /// Collects an iterator of rows into a table.
    ///
    /// When collecting from an iterator into a table, the user must provide the widths using
    /// `Table::widths` after construction.
    fn from_iter<Iter: IntoIterator<Item = Item>>(rows: Iter) -> Self {
        let widths: [Constraint; 0] = [];
        Self::new(rows, widths)
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::{format, vec};

    use ratatui_core::layout::Constraint::*;
    use ratatui_core::style::{Color, Modifier, Style, Stylize};
    use ratatui_core::text::Line;
    use rstest::{fixture, rstest};

    use super::*;
    use crate::table::Cell;

    /// A row taller than the remaining space must end the window instead of wrapping the
    /// running line total, which needs an area tall enough for that total to reach `u16::MAX`.
    #[test]
    fn lazy_visible_rows_do_not_overflow_the_line_total() {
        let table = Table::lazy_rows(4, [Constraint::Length(1)], |_| Row::new(["x"]))
            .lazy_row_height_with(|index| if index == 0 { u16::MAX } else { 1 });
        let lazy = table.lazy.as_ref().expect("lazy rows");
        let area = Rect::new(0, 0, 1, u16::MAX);

        let state = TableState::default();
        assert_eq!(
            visible_rows(lazy, &state, area, TableBorders::empty()),
            (0, 1)
        );

        let state = TableState::default().with_selected(3);
        assert_eq!(
            visible_rows(lazy, &state, area, TableBorders::empty()),
            (1, 4)
        );
    }

    #[test]
    fn new() {
        let rows = [Row::new(vec![Cell::from("")])];
        let widths = [Constraint::Percentage(100)];
        let table = Table::new(rows.clone(), widths);
        assert_eq!(table.rows, rows);
        assert_eq!(table.header, None);
        assert_eq!(table.footer, None);
        assert_eq!(table.widths, widths);
        assert_eq!(table.column_spacing, 1);
        assert_eq!(table.block, None);
        assert_eq!(table.style, Style::default());
        assert_eq!(table.row_highlight_style, Style::default());
        assert_eq!(table.highlight_symbol, Text::default());
        assert_eq!(table.highlight_spacing, HighlightSpacing::WhenSelected);
        assert_eq!(table.flex, Flex::Start);
    }

    #[test]
    fn default() {
        let table = Table::default();
        assert_eq!(table.rows, []);
        assert_eq!(table.header, None);
        assert_eq!(table.footer, None);
        assert_eq!(table.widths, []);
        assert_eq!(table.column_spacing, 1);
        assert_eq!(table.block, None);
        assert_eq!(table.style, Style::default());
        assert_eq!(table.row_highlight_style, Style::default());
        assert_eq!(table.highlight_symbol, Text::default());
        assert_eq!(table.highlight_spacing, HighlightSpacing::WhenSelected);
        assert_eq!(table.flex, Flex::Start);
    }

    #[test]
    fn collect() {
        let table = (0..4)
            .map(|i| -> Row { (0..4).map(|j| format!("{i}*{j} = {}", i * j)).collect() })
            .collect::<Table>()
            .widths([Constraint::Percentage(25); 4]);

        let expected_rows: Vec<Row> = vec![
            Row::new(["0*0 = 0", "0*1 = 0", "0*2 = 0", "0*3 = 0"]),
            Row::new(["1*0 = 0", "1*1 = 1", "1*2 = 2", "1*3 = 3"]),
            Row::new(["2*0 = 0", "2*1 = 2", "2*2 = 4", "2*3 = 6"]),
            Row::new(["3*0 = 0", "3*1 = 3", "3*2 = 6", "3*3 = 9"]),
        ];

        assert_eq!(table.rows, expected_rows);
        assert_eq!(table.widths, [Constraint::Percentage(25); 4]);
    }

    #[test]
    fn widths() {
        let table = Table::default().widths([Constraint::Length(100)]);
        assert_eq!(table.widths, [Constraint::Length(100)]);

        // ensure that code that uses &[] continues to work as there is a large amount of code that
        // uses this pattern
        #[expect(clippy::needless_borrows_for_generic_args)]
        let table = Table::default().widths(&[Constraint::Length(100)]);
        assert_eq!(table.widths, [Constraint::Length(100)]);

        let table = Table::default().widths(vec![Constraint::Length(100)]);
        assert_eq!(table.widths, [Constraint::Length(100)]);

        // ensure that code that uses &some_vec continues to work as there is a large amount of code
        // that uses this pattern
        #[expect(clippy::needless_borrows_for_generic_args)]
        let table = Table::default().widths(&vec![Constraint::Length(100)]);
        assert_eq!(table.widths, [Constraint::Length(100)]);

        let table = Table::default().widths([100].into_iter().map(Constraint::Length));
        assert_eq!(table.widths, [Constraint::Length(100)]);
    }

    #[test]
    fn rows() {
        let rows = [Row::new(vec![Cell::from("")])];
        let table = Table::default().rows(rows.clone());
        assert_eq!(table.rows, rows);
    }

    #[test]
    fn column_spacing() {
        let table = Table::default().column_spacing(2);
        assert_eq!(table.column_spacing, 2);
    }

    #[test]
    fn block() {
        let block = Block::bordered().title("Table");
        let table = Table::default().block(block.clone());
        assert_eq!(table.block, Some(block));
    }

    #[test]
    fn header() {
        let header = Row::new(vec![Cell::from("")]);
        let table = Table::default().header(header.clone());
        assert_eq!(table.header, Some(header));
    }

    #[test]
    fn footer() {
        let footer = Row::new(vec![Cell::from("")]);
        let table = Table::default().footer(footer.clone());
        assert_eq!(table.footer, Some(footer));
    }

    #[test]
    #[expect(deprecated)]
    fn highlight_style() {
        let style = Style::default().red().italic();
        let table = Table::default().highlight_style(style);
        assert_eq!(table.row_highlight_style, style);
    }

    #[test]
    fn row_highlight_style() {
        let style = Style::default().red().italic();
        let table = Table::default().row_highlight_style(style);
        assert_eq!(table.row_highlight_style, style);
    }

    #[test]
    fn column_highlight_style() {
        let style = Style::default().red().italic();
        let table = Table::default().column_highlight_style(style);
        assert_eq!(table.column_highlight_style, style);
    }

    #[test]
    fn cell_highlight_style() {
        let style = Style::default().red().italic();
        let table = Table::default().cell_highlight_style(style);
        assert_eq!(table.cell_highlight_style, style);
    }

    #[test]
    fn highlight_symbol() {
        let table = Table::default().highlight_symbol(">>");
        assert_eq!(table.highlight_symbol, Text::from(">>"));
    }

    #[test]
    fn highlight_spacing() {
        let table = Table::default().highlight_spacing(HighlightSpacing::Always);
        assert_eq!(table.highlight_spacing, HighlightSpacing::Always);
    }

    #[test]
    #[should_panic = "Percentages should be between 0 and 100 inclusively"]
    fn table_invalid_percentages() {
        let _ = Table::default().widths([Constraint::Percentage(110)]);
    }

    #[test]
    fn widths_conversions() {
        let array = [Constraint::Percentage(100)];
        let table = Table::new(Vec::<Row>::new(), array);
        assert_eq!(table.widths, [Constraint::Percentage(100)], "array");

        let array_ref = &[Constraint::Percentage(100)];
        let table = Table::new(Vec::<Row>::new(), array_ref);
        assert_eq!(table.widths, [Constraint::Percentage(100)], "array ref");

        let vec = vec![Constraint::Percentage(100)];
        let slice = vec.as_slice();
        let table = Table::new(Vec::<Row>::new(), slice);
        assert_eq!(table.widths, [Constraint::Percentage(100)], "slice");

        let vec = vec![Constraint::Percentage(100)];
        let table = Table::new(Vec::<Row>::new(), vec);
        assert_eq!(table.widths, [Constraint::Percentage(100)], "vec");

        let vec_ref = &vec![Constraint::Percentage(100)];
        let table = Table::new(Vec::<Row>::new(), vec_ref);
        assert_eq!(table.widths, [Constraint::Percentage(100)], "vec ref");
    }

    #[cfg(test)]
    mod state {
        use ratatui_core::buffer::Buffer;
        use ratatui_core::layout::{Constraint, Rect};
        use ratatui_core::widgets::StatefulWidget;

        use super::*;
        use crate::table::{Row, Table, TableState};

        #[fixture]
        fn table_buf() -> Buffer {
            Buffer::empty(Rect::new(0, 0, 10, 10))
        }

        #[rstest]
        fn test_list_state_empty_list(mut table_buf: Buffer) {
            let mut state = TableState::default();

            let rows: Vec<Row> = Vec::new();
            let widths = vec![Constraint::Percentage(100)];
            let table = Table::new(rows, widths);
            state.select_first();
            StatefulWidget::render(table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected(), None);
            assert_eq!(state.selected_column(), None);
        }

        #[rstest]
        fn test_list_state_single_item(mut table_buf: Buffer) {
            let mut state = TableState::default();

            let widths = vec![Constraint::Percentage(100)];

            let items = vec![Row::new(vec!["Item 1"])];
            let table = Table::new(items, widths);
            state.select_first();
            StatefulWidget::render(&table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected(), Some(0));
            assert_eq!(state.selected_column(), None);

            state.select_last();
            StatefulWidget::render(&table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected(), Some(0));
            assert_eq!(state.selected_column(), None);

            state.select_previous();
            StatefulWidget::render(&table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected(), Some(0));
            assert_eq!(state.selected_column(), None);

            state.select_next();
            StatefulWidget::render(&table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected(), Some(0));
            assert_eq!(state.selected_column(), None);

            let mut state = TableState::default();

            state.select_first_column();
            StatefulWidget::render(&table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected_column(), Some(0));
            assert_eq!(state.selected(), None);

            state.select_last_column();
            StatefulWidget::render(&table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected_column(), Some(0));
            assert_eq!(state.selected(), None);

            state.select_previous_column();
            StatefulWidget::render(&table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected_column(), Some(0));
            assert_eq!(state.selected(), None);

            state.select_next_column();
            StatefulWidget::render(&table, table_buf.area, &mut table_buf, &mut state);
            assert_eq!(state.selected_column(), Some(0));
            assert_eq!(state.selected(), None);
        }
    }

    #[cfg(test)]
    mod render {
        use ratatui_core::layout::Alignment;

        use super::*;

        #[test]
        fn render_empty_area() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let rows = vec![Row::new(vec!["Cell1", "Cell2"])];
            let table = Table::new(rows, vec![Constraint::Length(5); 2]);
            Widget::render(table, Rect::new(0, 0, 0, 0), &mut buf);
            assert_eq!(buf, Buffer::empty(Rect::new(0, 0, 15, 3)));
        }

        #[test]
        fn render_default() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let table = Table::default();
            Widget::render(table, Rect::new(0, 0, 15, 3), &mut buf);
            assert_eq!(buf, Buffer::empty(Rect::new(0, 0, 15, 3)));
        }

        #[test]
        fn render_with_block() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2"]),
                Row::new(vec!["Cell3", "Cell4"]),
            ];
            let block = Block::bordered().title("Block");
            let table = Table::new(rows, vec![Constraint::Length(5); 2]).block(block);
            Widget::render(table, Rect::new(0, 0, 15, 3), &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "┌Block────────┐",
                "│Cell1 Cell2  │",
                "└─────────────┘",
            ]);
            assert_eq!(buf, expected);
        }

        #[rstest]
        #[case(15, 5, vec![
                Row::new(vec![
                    Cell::new("Cell1").column_span(1),
                    Cell::new("Cell2").column_span(1),
                ]),
                Row::new(vec![
                    Cell::new("Cell3").column_span(1),
                    Cell::new("Cell4").column_span(1),
                ]),
            ],
            &Buffer::with_lines(["Cell1 Cell2    ", "Cell3 Cell4    "]))]
        #[case(15, 5, vec![
                Row::new(vec![
                    Cell::new("Cell1").column_span(0),
                    Cell::new("Cell2").column_span(1),
                ]),
                Row::new(vec![
                    Cell::new("Cell3").column_span(1),
                    Cell::new("Cell4").column_span(1),
                ]),
            ], &Buffer::with_lines(["Cell2          ", "Cell3 Cell4    "]))]
        #[case(15, 5, vec![
                Row::new(vec![
                    Cell::new("Cell1").column_span(2),
                    Cell::new("Cell2").column_span(1),
                ]),
                Row::new(vec![
                    Cell::new("Cell3").column_span(1),
                    Cell::new("Cell4").column_span(1),
                ]),
            ], &Buffer::with_lines(["Cell1          ", "Cell3 Cell4    "]))]
        fn test_colspans_2_cols<'rows, Rows>(
            #[case] width: u16,
            #[case] column_width: u16,
            #[case] rows: Rows,
            #[case] expected: &Buffer,
        ) where
            Rows: IntoIterator<Item = Row<'rows>>,
        {
            let mut buf = Buffer::empty(Rect::new(0, 0, width, 2));
            let table = Table::new(rows, [Constraint::Length(column_width); 2]);
            Widget::render(table, Rect::new(0, 0, width, 2), &mut buf);
            assert_eq!(buf, *expected);
        }

        #[rstest]
        #[case(17, 5, vec![
                Row::new(vec![
                    Cell::new("Cell1").column_span(2),
                    Cell::new("Cell2").column_span(1),
                ]),
                Row::new(vec![
                    Cell::new("Cell3").column_span(1),
                    Cell::new("Cell4").column_span(1),
                    Cell::new("Cell5").column_span(1),
                ]),
            ], &Buffer::with_lines(["Cell1       Cell2", "Cell3 Cell4 Cell5"]))]
        #[case(17, 5, vec![
                Row::new(vec![
                    Cell::new("Cell1").column_span(1),
                    Cell::new("Cell2").column_span(2),
                    Cell::new("Cell3").column_span(1),
                ]),
                Row::new(vec![
                    Cell::new("Cell4").column_span(1),
                    Cell::new("Cell5").column_span(1),
                    Cell::new("Cell6").column_span(1),
                ]),
            ], &Buffer::with_lines(["Cell1 Cell2      ", "Cell4 Cell5 Cell6"]))]
        #[case(15, 5, vec![
                Row::new(vec![
                    Cell::new("11111111111111111111").column_span(2),
                    Cell::new("22222222222222222222").column_span(1),
                ]),
                Row::new(vec![
                    Cell::new("33333333333333333333").column_span(1),
                    Cell::new("44444444444444444444").column_span(2),
                    Cell::new("55555555555555555555").column_span(1),
                ]),
            ], &Buffer::with_lines(["1111111111 2222", "3333 4444444444"]))]
        fn test_colspans_3_cols<'rows, Rows>(
            #[case] width: u16,
            #[case] column_width: u16,
            #[case] rows: Rows,
            #[case] expected: &Buffer,
        ) where
            Rows: IntoIterator<Item = Row<'rows>>,
        {
            let mut buf = Buffer::empty(Rect::new(0, 0, width, 2));
            let table = Table::new(rows, [Constraint::Length(column_width); 3]);
            Widget::render(table, Rect::new(0, 0, width, 2), &mut buf);
            assert_eq!(buf, *expected);
        }

        #[test]
        fn render_with_header() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let header = Row::new(vec!["Head1", "Head2"]);
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2"]),
                Row::new(vec!["Cell3", "Cell4"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 2]).header(header);
            Widget::render(table, Rect::new(0, 0, 15, 3), &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "Head1 Head2    ",
                "Cell1 Cell2    ",
                "Cell3 Cell4    ",
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_footer() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let footer = Row::new(vec!["Foot1", "Foot2"]);
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2"]),
                Row::new(vec!["Cell3", "Cell4"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 2]).footer(footer);
            Widget::render(table, Rect::new(0, 0, 15, 3), &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "Cell1 Cell2    ",
                "Cell3 Cell4    ",
                "Foot1 Foot2    ",
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_header_and_footer() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let header = Row::new(vec!["Head1", "Head2"]);
            let footer = Row::new(vec!["Foot1", "Foot2"]);
            let rows = vec![Row::new(vec!["Cell1", "Cell2"])];
            let table = Table::new(rows, [Constraint::Length(5); 2])
                .header(header)
                .footer(footer);
            Widget::render(table, Rect::new(0, 0, 15, 3), &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "Head1 Head2    ",
                "Cell1 Cell2    ",
                "Foot1 Foot2    ",
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_header_and_footer_cells_across_their_column_span() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 11, 3));
            let table = Table::new([Row::new(["a", "b"])], [Constraint::Length(5); 2])
                .header(Row::new([Cell::new("Header spans").column_span(2)]))
                .footer(Row::new([Cell::new("Footer spans").column_span(2)]));
            Widget::render(table, buf.area, &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "Header span",
                "a     b    ",
                "Footer span",
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_default_widths_split_between_every_spanned_column() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 11, 1));
            let rows = [Row::new([Cell::new("AB").column_span(2), Cell::new("C")])];
            Widget::render(Table::default().rows(rows), buf.area, &mut buf);
            assert_eq!(buf, Buffer::with_lines(["AB      C  "]));
        }

        #[test]
        fn render_keeps_selected_column_covered_by_a_spanned_cell() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 5, 1));
            let rows = [Row::new([Cell::new("AB").column_span(2), Cell::new("C")])];
            let table = Table::new(rows, [Constraint::Length(1); 3]);
            let mut state = TableState::new().with_selected_column(Some(2));
            StatefulWidget::render(table, buf.area, &mut buf, &mut state);
            assert_eq!(state.selected_column(), Some(2));
        }

        #[test]
        fn render_with_header_margin() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let header = Row::new(vec!["Head1", "Head2"]).bottom_margin(1);
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2"]),
                Row::new(vec!["Cell3", "Cell4"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 2]).header(header);
            Widget::render(table, Rect::new(0, 0, 15, 3), &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "Head1 Head2    ",
                "               ",
                "Cell1 Cell2    ",
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_footer_margin() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let footer = Row::new(vec!["Foot1", "Foot2"]).top_margin(1);
            let rows = vec![Row::new(vec!["Cell1", "Cell2"])];
            let table = Table::new(rows, [Constraint::Length(5); 2]).footer(footer);
            Widget::render(table, Rect::new(0, 0, 15, 3), &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "Cell1 Cell2    ",
                "               ",
                "Foot1 Foot2    ",
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_row_margin() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2"]).bottom_margin(1),
                Row::new(vec!["Cell3", "Cell4"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 2]);
            Widget::render(table, Rect::new(0, 0, 15, 3), &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "Cell1 Cell2    ",
                "               ",
                "Cell3 Cell4    ",
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_tall_row() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 23, 3));
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2"]),
                Row::new(vec![
                    Text::raw("Cell3-Line1\nCell3-Line2\nCell3-Line3"),
                    Text::raw("Cell4-Line1\nCell4-Line2\nCell4-Line3"),
                ])
                .height(3),
            ];
            let table = Table::new(rows, [Constraint::Length(11); 2]);
            Widget::render(table, Rect::new(0, 0, 23, 3), &mut buf);
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "Cell1       Cell2      ",
                "Cell3-Line1 Cell4-Line1",
                "Cell3-Line2 Cell4-Line2",
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_alignment() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 10, 3));
            let rows = vec![
                Row::new(vec![Line::from("Left").alignment(Alignment::Left)]),
                Row::new(vec![Line::from("Center").alignment(Alignment::Center)]),
                Row::new(vec![Line::from("Right").alignment(Alignment::Right)]),
            ];
            let table = Table::new(rows, [Percentage(100)]);
            Widget::render(table, Rect::new(0, 0, 10, 3), &mut buf);
            let expected = Buffer::with_lines(["Left      ", "  Center  ", "     Right"]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_overflow_does_not_panic() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 20, 3));
            let table = Table::new(Vec::<Row>::new(), [Constraint::Min(20); 1])
                .header(Row::new([Line::from("").alignment(Alignment::Right)]))
                .footer(Row::new([Line::from("").alignment(Alignment::Right)]));
            Widget::render(table, Rect::new(0, 0, 20, 3), &mut buf);
        }

        #[test]
        fn render_with_selected_column_and_incorrect_width_count_does_not_panic() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 20, 3));
            let table = Table::new(
                vec![Row::new(vec!["Row1", "Row2", "Row3"])],
                [Constraint::Length(10); 1],
            );
            let mut state = TableState::new().with_selected_column(2);
            StatefulWidget::render(table, Rect::new(0, 0, 20, 3), &mut buf, &mut state);
        }

        #[test]
        fn render_with_selected() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2"]),
                Row::new(vec!["Cell3", "Cell4"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 2])
                .row_highlight_style(Style::new().red())
                .highlight_symbol(">>");
            let mut state = TableState::new().with_selected(Some(0));
            StatefulWidget::render(table, Rect::new(0, 0, 15, 3), &mut buf, &mut state);
            let expected = Buffer::with_lines([
                ">>Cell1 Cell2  ".red(),
                "  Cell3 Cell4  ".into(),
                "               ".into(),
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_selected_column() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 15, 3));
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2"]),
                Row::new(vec!["Cell3", "Cell4"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 2])
                .column_highlight_style(Style::new().blue())
                .highlight_symbol(">>");
            let mut state = TableState::new().with_selected_column(Some(1));
            StatefulWidget::render(table, Rect::new(0, 0, 15, 3), &mut buf, &mut state);
            let expected = Buffer::with_lines::<[Line; 3]>([
                Line::from(vec![
                    ">>Cell1".into(),
                    " ".into(),
                    "Cell2".blue(),
                    "  ".into(),
                ]),
                Line::from(vec![
                    "  Cell3".into(),
                    " ".into(),
                    "Cell4".blue(),
                    "  ".into(),
                ]),
                Line::from(vec!["        ".into(), "     ".blue(), "  ".into()]),
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_selected_cell() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 20, 4));
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2", "Cell3"]),
                Row::new(vec!["Cell4", "Cell5", "Cell6"]),
                Row::new(vec!["Cell7", "Cell8", "Cell9"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 3])
                .highlight_symbol(">>")
                .cell_highlight_style(Style::new().green());
            let mut state = TableState::new().with_selected_cell((1, 2));
            StatefulWidget::render(table, Rect::new(0, 0, 20, 4), &mut buf, &mut state);
            let expected = Buffer::with_lines::<[Line; 4]>([
                Line::from(vec!["  Cell1 ".into(), "Cell2 ".into(), "Cell3".into()]),
                Line::from(vec![">>Cell4 Cell5 ".into(), "Cell6".green(), " ".into()]),
                Line::from(vec!["  Cell7 ".into(), "Cell8 ".into(), "Cell9".into()]),
                Line::from(vec!["                    ".into()]),
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_selected_row_and_column() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 20, 4));
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2", "Cell3"]),
                Row::new(vec!["Cell4", "Cell5", "Cell6"]),
                Row::new(vec!["Cell7", "Cell8", "Cell9"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 3])
                .highlight_symbol(">>")
                .row_highlight_style(Style::new().red())
                .column_highlight_style(Style::new().blue());
            let mut state = TableState::new().with_selected(1).with_selected_column(2);
            StatefulWidget::render(table, Rect::new(0, 0, 20, 4), &mut buf, &mut state);
            let expected = Buffer::with_lines::<[Line; 4]>([
                Line::from(vec!["  Cell1 ".into(), "Cell2 ".into(), "Cell3".blue()]),
                Line::from(vec![">>Cell4 Cell5 ".red(), "Cell6".blue(), " ".red()]),
                Line::from(vec!["  Cell7 ".into(), "Cell8 ".into(), "Cell9".blue()]),
                Line::from(vec!["              ".into(), "     ".blue(), " ".into()]),
            ]);
            assert_eq!(buf, expected);
        }

        #[test]
        fn render_with_selected_row_and_column_and_cell() {
            let mut buf = Buffer::empty(Rect::new(0, 0, 20, 4));
            let rows = vec![
                Row::new(vec!["Cell1", "Cell2", "Cell3"]),
                Row::new(vec!["Cell4", "Cell5", "Cell6"]),
                Row::new(vec!["Cell7", "Cell8", "Cell9"]),
            ];
            let table = Table::new(rows, [Constraint::Length(5); 3])
                .highlight_symbol(">>")
                .row_highlight_style(Style::new().red())
                .column_highlight_style(Style::new().blue())
                .cell_highlight_style(Style::new().green());
            let mut state = TableState::new().with_selected(1).with_selected_column(2);
            StatefulWidget::render(table, Rect::new(0, 0, 20, 4), &mut buf, &mut state);
            let expected = Buffer::with_lines::<[Line; 4]>([
                Line::from(vec!["  Cell1 ".into(), "Cell2 ".into(), "Cell3".blue()]),
                Line::from(vec![">>Cell4 Cell5 ".red(), "Cell6".green(), " ".red()]),
                Line::from(vec!["  Cell7 ".into(), "Cell8 ".into(), "Cell9".blue()]),
                Line::from(vec!["              ".into(), "     ".blue(), " ".into()]),
            ]);
            assert_eq!(buf, expected);
        }

        /// Note that this includes a regression test for a bug where the table would not render the
        /// correct rows when there is no selection.
        /// <https://github.com/ratatui/ratatui/issues/1179>
        #[rstest]
        #[case::no_selection(None, 50, ["50", "51", "52", "53", "54"])]
        #[case::selection_before_offset(20, 20, ["20", "21", "22", "23", "24"])]
        #[case::selection_immediately_before_offset(49, 49, ["49", "50", "51", "52", "53"])]
        #[case::selection_at_start_of_offset(50, 50, ["50", "51", "52", "53", "54"])]
        #[case::selection_at_end_of_offset(54, 50, ["50", "51", "52", "53", "54"])]
        #[case::selection_immediately_after_offset(55, 51, ["51", "52", "53", "54", "55"])]
        #[case::selection_after_offset(80, 76, ["76", "77", "78", "79", "80"])]
        fn render_with_selection_and_offset<T: Into<Option<usize>>>(
            #[case] selected_row: T,
            #[case] expected_offset: usize,
            #[case] expected_items: [&str; 5],
        ) {
            // render 100 rows offset at 50, with a selected row
            let rows = (0..100).map(|i| Row::new([i.to_string()]));
            let table = Table::new(rows, [Constraint::Length(2)]);
            let mut buf = Buffer::empty(Rect::new(0, 0, 2, 5));
            let mut state = TableState::new()
                .with_offset(50)
                .with_selected(selected_row.into());

            StatefulWidget::render(table.clone(), Rect::new(0, 0, 5, 5), &mut buf, &mut state);

            assert_eq!(buf, Buffer::with_lines(expected_items));
            assert_eq!(state.offset, expected_offset);
        }
    }

    mod highlight_placement {
        use super::*;

        /// Renders a 3x3 table of `A1`..`C3` in a 24x3 area and compares the lines.
        #[track_caller]
        fn assert_render(
            placement: HighlightPlacement,
            selected_row: Option<usize>,
            selected_column: Option<usize>,
            expected: [&str; 3],
        ) {
            let rows = [
                Row::new(["A1", "A2", "A3"]),
                Row::new(["B1", "B2", "B3"]),
                Row::new(["C1", "C2", "C3"]),
            ];
            let table = Table::new(rows, [Constraint::Length(2); 3])
                .highlight_symbol(">>")
                .highlight_placement(placement);
            let mut state = TableState::new()
                .with_selected(selected_row)
                .with_selected_column(selected_column);
            let area = Rect::new(0, 0, 24, 3);
            let mut buf = Buffer::empty(area);
            StatefulWidget::render(table, area, &mut buf, &mut state);
            assert_eq!(buf, Buffer::with_lines(expected));
        }

        #[test]
        fn first_column_with_row_selection() {
            assert_render(
                HighlightPlacement::FirstColumn,
                Some(1),
                None,
                [
                    "  A1 A2 A3              ",
                    ">>B1 B2 B3              ",
                    "  C1 C2 C3              ",
                ],
            );
        }

        #[test]
        fn first_column_keeps_symbol_when_a_later_column_is_selected() {
            // The slot is at column 0, the selection is at column 2. The symbol still shows.
            assert_render(
                HighlightPlacement::FirstColumn,
                Some(1),
                Some(2),
                [
                    "  A1 A2 A3              ",
                    ">>B1 B2 B3              ",
                    "  C1 C2 C3              ",
                ],
            );
        }

        #[test]
        fn selected_column_moves_the_slot() {
            assert_render(
                HighlightPlacement::SelectedColumn,
                Some(1),
                Some(1),
                [
                    "A1   A2 A3              ",
                    "B1 >>B2 B3              ",
                    "C1   C2 C3              ",
                ],
            );
        }

        #[test]
        fn selected_column_without_a_column_falls_back_to_first() {
            assert_render(
                HighlightPlacement::SelectedColumn,
                Some(0),
                None,
                [
                    ">>A1 A2 A3              ",
                    "  B1 B2 B3              ",
                    "  C1 C2 C3              ",
                ],
            );
        }

        #[test]
        fn columns_indents_each_listed_column() {
            assert_render(
                HighlightPlacement::Columns(vec![1, 2]),
                Some(0),
                None,
                [
                    "A1 >>A2 >>A3            ",
                    "B1   B2   B3            ",
                    "C1   C2   C3            ",
                ],
            );
        }

        #[test]
        fn columns_ignores_out_of_range_indices() {
            // Index 9 does not exist: no panic, and no slot allocated for it.
            assert_render(
                HighlightPlacement::Columns(vec![1, 9]),
                Some(0),
                None,
                [
                    "A1 >>A2 A3              ",
                    "B1   B2 B3              ",
                    "C1   C2 C3              ",
                ],
            );
        }

        #[test]
        fn all_columns() {
            assert_render(
                HighlightPlacement::AllColumns,
                Some(2),
                None,
                [
                    "  A1   A2   A3          ",
                    "  B1   B2   B3          ",
                    ">>C1 >>C2 >>C3          ",
                ],
            );
        }

        #[test]
        fn column_only_selection_anchors_to_the_first_visible_row() {
            // Scrolled past row 0: the symbol must follow the viewport, not stay on row 0 where
            // nobody can see it.
            let rows = ["A", "B", "C", "D"].map(|label| Row::new([label, label]));
            let table = Table::new(rows, [Constraint::Length(1); 2])
                .highlight_symbol(">>")
                .highlight_placement(HighlightPlacement::SelectedColumn);
            let mut state = TableState::new().with_offset(2).with_selected_column(1);
            let area = Rect::new(0, 0, 8, 2);
            let mut buf = Buffer::empty(area);
            StatefulWidget::render(table, area, &mut buf, &mut state);
            assert_eq!(buf, Buffer::with_lines(["C >>C   ", "D   D   "]));
        }

        #[test]
        fn never_spacing_allocates_no_slot() {
            let rows = [Row::new(["A1", "A2"]), Row::new(["B1", "B2"])];
            let table = Table::new(rows, [Constraint::Length(2); 2])
                .highlight_symbol(">>")
                .highlight_spacing(HighlightSpacing::Never)
                .highlight_placement(HighlightPlacement::AllColumns);
            let mut state = TableState::new().with_selected(0);
            let area = Rect::new(0, 0, 12, 2);
            let mut buf = Buffer::empty(area);
            StatefulWidget::render(table, area, &mut buf, &mut state);
            assert_eq!(buf, Buffer::with_lines(["A1 A2       ", "B1 B2       "]));
        }

        #[rstest]
        #[case::no_column_selected(None)]
        #[case::column_past_the_widths_selected(Some(2))]
        fn cells_past_the_widths_get_no_slot(#[case] selected_column: Option<usize>) {
            // The third cell has no width, so the table does not draw it, and its symbol slot
            // must not take space from the columns it does draw.
            let rows = [Row::new(["A1", "A2", "A3"])];
            let table = Table::new(rows, [Constraint::Length(2), Constraint::Fill(1)])
                .highlight_symbol(">>")
                .highlight_placement(HighlightPlacement::AllColumns);
            let mut state = TableState::new()
                .with_selected(0)
                .with_selected_column(selected_column);
            let area = Rect::new(0, 0, 10, 1);
            let mut buf = Buffer::empty(area);
            StatefulWidget::render(table, area, &mut buf, &mut state);
            assert_eq!(buf, Buffer::with_lines([">>A1 >>A2 "]));
        }

        #[test]
        fn symbol_follows_columns_not_spanned_cells() {
            // The first cell spans two columns, so cell index 1 is column index 2. With a slot on
            // every column the symbols must still land on column boundaries.
            let rows = [Row::new([
                Cell::from("A1").column_span(2),
                Cell::from("A3"),
            ])];
            let table = Table::new(rows, [Constraint::Length(2); 3])
                .header(Row::new(["H1", "H2", "H3"]))
                .highlight_symbol(">>")
                .highlight_placement(HighlightPlacement::AllColumns);
            let mut state = TableState::new().with_selected(0);
            let area = Rect::new(0, 0, 20, 2);
            let mut buf = Buffer::empty(area);
            StatefulWidget::render(table, area, &mut buf, &mut state);
            assert_eq!(
                buf,
                Buffer::with_lines(["  H1   H2   H3      ", ">>A1 >>   >>A3      "])
            );
        }

        #[test]
        fn column_highlight_does_not_reach_header_or_footer() {
            let rows = [Row::new(["A1", "A2"])];
            let table = Table::new(rows, [Constraint::Length(2); 2])
                .header(Row::new(["H1", "H2"]))
                .footer(Row::new(["F1", "F2"]))
                .column_highlight_style(Style::new().blue());
            let mut state = TableState::new().with_selected_column(1);
            let area = Rect::new(0, 0, 6, 3);
            let mut buf = Buffer::empty(area);
            StatefulWidget::render(table, area, &mut buf, &mut state);

            let mut expected = Buffer::with_lines(["H1 H2 ", "A1 A2 ", "F1 F2 "]);
            expected.set_style(Rect::new(3, 1, 2, 1), Style::new().blue());
            assert_eq!(buf, expected);
        }
    }

    // test how constraints interact with table column width allocation
    mod bands {
        use super::*;

        /// The `[top margin, height, bottom margin]` of a header or footer.
        type Fixed = Option<[u16; 3]>;

        fn row([top, height, bottom]: [u16; 3]) -> Row<'static> {
            Row::new(["a"])
                .top_margin(top)
                .height(height)
                .bottom_margin(bottom)
        }

        /// A table with the given header and footer, and the heights of its eight fixed bands.
        fn table(header: Fixed, footer: Fixed, separators: bool) -> (Table<'static>, [u16; 8]) {
            let mut table = Table::default();
            if separators {
                table = table.borders(TableBorders::ALL);
            }
            if let Some(header) = header {
                table = table.header(row(header));
            }
            if let Some(footer) = footer {
                table = table.footer(row(footer));
            }
            let [header_top, header_height, header_bottom] = header.unwrap_or_default();
            let [footer_top, footer_height, footer_bottom] = footer.unwrap_or_default();
            let [header_line, footer_line] =
                [header, footer].map(|row| u16::from(separators && row.is_some()));
            let fixed = [
                header_top,
                header_height,
                header_bottom,
                header_line,
                footer_line,
                footer_top,
                footer_height,
                footer_bottom,
            ];
            (table, fixed)
        }

        #[rstest]
        #[case::rows_only(None, None)]
        #[case::header(Some([0, 1, 0]), None)]
        #[case::footer(None, Some([0, 1, 0]))]
        #[case::margins_and_tall_rows(Some([1, 2, 3]), Some([3, 2, 1]))]
        #[case::hidden_header(Some([0, 0, 0]), Some([0, 1, 0]))]
        fn bands_that_fit_match_the_solver(
            #[case] header: Fixed,
            #[case] footer: Fixed,
            #[values(false, true)] separators: bool,
        ) {
            let (table, fixed) = table(header, footer, separators);
            let mut bands = fixed.map(Length).to_vec();
            bands.insert(4, Min(0));
            for spare in [0, 1, 7, 40] {
                let area = Rect::new(3, 5, 9, fixed.iter().sum::<u16>() + spare);
                let solved: [Rect; 9] = Layout::vertical(bands.clone()).areas(area);
                assert_eq!(table.layout(area), solved, "{spare} lines for the rows");
            }
        }

        #[rstest]
        #[case::header_and_footer(Some([0, 1, 0]), Some([0, 1, 0]))]
        #[case::margins_and_tall_rows(Some([1, 2, 3]), Some([3, 2, 1]))]
        fn bands_that_do_not_fit_still_tile_the_area(#[case] header: Fixed, #[case] footer: Fixed) {
            let (table, fixed) = table(header, footer, true);
            for height in 1..fixed.iter().sum() {
                let area = Rect::new(3, 5, 9, height);
                let mut y = area.y;
                for band in table.layout(area) {
                    assert_eq!((band.x, band.width, band.y), (area.x, area.width, y));
                    y = band.bottom();
                }
                assert_eq!(y, area.bottom(), "height {height}");
            }
        }

        #[test]
        fn bands_taller_than_u16_do_not_overflow() {
            let (table, _) = table(Some([0, u16::MAX, 0]), Some([0, u16::MAX, 0]), false);
            let area = Rect::new(0, 0, 4, 10);
            let heights: u16 = table.layout(area).iter().map(|band| band.height).sum();
            assert_eq!(heights, area.height);
        }
    }

    mod column_widths {
        use super::*;

        #[test]
        fn length_constraint() {
            // without selection, more than needed width
            let table = Table::default().widths([Length(4), Length(4)]);
            assert_eq!(
                table.get_column_widths(20, 0, 0, &[]),
                [Rect::new(0, 0, 4, 1), Rect::new(5, 0, 4, 1),]
            );

            // with selection, more than needed width
            let table = Table::default().widths([Length(4), Length(4)]);
            assert_eq!(
                table.get_column_widths(20, 3, 0, &[true]),
                [Rect::new(3, 0, 4, 1), Rect::new(8, 0, 4, 1)]
            );

            // without selection, less than needed width
            let table = Table::default().widths([Length(4), Length(4)]);
            assert_eq!(
                table.get_column_widths(7, 0, 0, &[]),
                [Rect::new(0, 0, 3, 1), Rect::new(4, 0, 3, 1)]
            );

            // with selection, less than needed width
            // <--------7px-------->
            // ┌────────┐x┌────────┐
            // │ (3, 2) │x│ (6, 1) │
            // └────────┘x└────────┘
            // column spacing (i.e. `x`) is always prioritized
            let table = Table::default().widths([Length(4), Length(4)]);
            assert_eq!(
                table.get_column_widths(7, 3, 0, &[true]),
                [Rect::new(3, 0, 2, 1), Rect::new(6, 0, 1, 1)]
            );
        }

        #[test]
        fn max_constraint() {
            // without selection, more than needed width
            let table = Table::default().widths([Max(4), Max(4)]);
            assert_eq!(
                table.get_column_widths(20, 0, 0, &[]),
                [Rect::new(0, 0, 4, 1), Rect::new(5, 0, 4, 1)]
            );

            // with selection, more than needed width
            let table = Table::default().widths([Max(4), Max(4)]);
            assert_eq!(
                table.get_column_widths(20, 3, 0, &[true]),
                [Rect::new(3, 0, 4, 1), Rect::new(8, 0, 4, 1)]
            );

            // without selection, less than needed width
            let table = Table::default().widths([Max(4), Max(4)]);
            assert_eq!(
                table.get_column_widths(7, 0, 0, &[]),
                [Rect::new(0, 0, 3, 1), Rect::new(4, 0, 3, 1)]
            );

            // with selection, less than needed width
            let table = Table::default().widths([Max(4), Max(4)]);
            assert_eq!(
                table.get_column_widths(7, 3, 0, &[true]),
                [Rect::new(3, 0, 2, 1), Rect::new(6, 0, 1, 1)]
            );
        }

        #[test]
        fn min_constraint() {
            // in its currently stage, the "Min" constraint does not grow to use the possible
            // available length and enabling "expand_to_fill" will just stretch the last
            // constraint and not split it with all available constraints

            // without selection, more than needed width
            let table = Table::default().widths([Min(4), Min(4)]);
            assert_eq!(
                table.get_column_widths(20, 0, 0, &[]),
                [Rect::new(0, 0, 10, 1), Rect::new(11, 0, 9, 1)]
            );

            // with selection, more than needed width
            let table = Table::default().widths([Min(4), Min(4)]);
            assert_eq!(
                table.get_column_widths(20, 3, 0, &[true]),
                [Rect::new(3, 0, 8, 1), Rect::new(12, 0, 8, 1)]
            );

            // without selection, less than needed width
            // allocates spacer
            let table = Table::default().widths([Min(4), Min(4)]);
            assert_eq!(
                table.get_column_widths(7, 0, 0, &[]),
                [Rect::new(0, 0, 3, 1), Rect::new(4, 0, 3, 1)]
            );

            // with selection, less than needed width
            // always allocates selection and spacer
            let table = Table::default().widths([Min(4), Min(4)]);
            assert_eq!(
                table.get_column_widths(7, 3, 0, &[true]),
                [Rect::new(3, 0, 2, 1), Rect::new(6, 0, 1, 1)]
            );
        }

        #[test]
        fn percentage_constraint() {
            // without selection, more than needed width
            let table = Table::default().widths([Percentage(30), Percentage(30)]);
            assert_eq!(
                table.get_column_widths(20, 0, 0, &[]),
                [Rect::new(0, 0, 6, 1), Rect::new(7, 0, 6, 1)]
            );

            // with selection, more than needed width
            let table = Table::default().widths([Percentage(30), Percentage(30)]);
            assert_eq!(
                table.get_column_widths(20, 3, 0, &[true]),
                [Rect::new(3, 0, 5, 1), Rect::new(9, 0, 5, 1)]
            );

            // without selection, less than needed width
            // rounds from positions: [0.0, 0.0, 2.1, 3.1, 5.2, 7.0]
            let table = Table::default().widths([Percentage(30), Percentage(30)]);
            assert_eq!(
                table.get_column_widths(7, 0, 0, &[]),
                [Rect::new(0, 0, 2, 1), Rect::new(3, 0, 2, 1)]
            );

            // with selection, less than needed width
            // rounds from positions: [0.0, 3.0, 5.1, 6.1, 7.0, 7.0]
            let table = Table::default().widths([Percentage(30), Percentage(30)]);
            assert_eq!(
                table.get_column_widths(7, 3, 0, &[true]),
                [Rect::new(3, 0, 1, 1), Rect::new(5, 0, 1, 1)]
            );
        }

        #[test]
        fn ratio_constraint() {
            // without selection, more than needed width
            // rounds from positions: [0.00, 0.00, 6.67, 7.67, 14.33]
            let table = Table::default().widths([Ratio(1, 3), Ratio(1, 3)]);
            assert_eq!(
                table.get_column_widths(20, 0, 0, &[]),
                [Rect::new(0, 0, 7, 1), Rect::new(8, 0, 6, 1)]
            );

            // with selection, more than needed width
            // rounds from positions: [0.00, 3.00, 10.67, 17.33, 20.00]
            let table = Table::default().widths([Ratio(1, 3), Ratio(1, 3)]);
            assert_eq!(
                table.get_column_widths(20, 3, 0, &[true]),
                [Rect::new(3, 0, 6, 1), Rect::new(10, 0, 5, 1)]
            );

            // without selection, less than needed width
            // rounds from positions: [0.00, 2.33, 3.33, 5.66, 7.00]
            let table = Table::default().widths([Ratio(1, 3), Ratio(1, 3)]);
            assert_eq!(
                table.get_column_widths(7, 0, 0, &[]),
                [Rect::new(0, 0, 2, 1), Rect::new(3, 0, 3, 1)]
            );

            // with selection, less than needed width
            // rounds from positions: [0.00, 3.00, 5.33, 6.33, 7.00, 7.00]
            let table = Table::default().widths([Ratio(1, 3), Ratio(1, 3)]);
            assert_eq!(
                table.get_column_widths(7, 3, 0, &[true]),
                [Rect::new(3, 0, 1, 1), Rect::new(5, 0, 2, 1)]
            );
        }

        /// When more width is available than requested, the behavior is controlled by flex
        #[test]
        fn underconstrained_flex() {
            let table = Table::default().widths([Min(10), Min(10), Min(1)]);
            assert_eq!(
                table.get_column_widths(62, 0, 0, &[]),
                &[
                    Rect::new(0, 0, 20, 1),
                    Rect::new(21, 0, 20, 1),
                    Rect::new(42, 0, 20, 1)
                ]
            );

            let table = Table::default()
                .widths([Min(10), Min(10), Min(1)])
                .flex(Flex::Legacy);
            assert_eq!(
                table.get_column_widths(62, 0, 0, &[]),
                &[
                    Rect::new(0, 0, 10, 1),
                    Rect::new(11, 0, 10, 1),
                    Rect::new(22, 0, 40, 1)
                ]
            );

            let table = Table::default()
                .widths([Min(10), Min(10), Min(1)])
                .flex(Flex::SpaceBetween);
            assert_eq!(
                table.get_column_widths(62, 0, 0, &[]),
                &[
                    Rect::new(0, 0, 20, 1),
                    Rect::new(21, 0, 20, 1),
                    Rect::new(42, 0, 20, 1)
                ]
            );
        }

        #[test]
        fn underconstrained_segment_size() {
            let table = Table::default().widths([Min(10), Min(10), Min(1)]);
            assert_eq!(
                table.get_column_widths(62, 0, 0, &[]),
                &[
                    Rect::new(0, 0, 20, 1),
                    Rect::new(21, 0, 20, 1),
                    Rect::new(42, 0, 20, 1)
                ]
            );

            let table = Table::default()
                .widths([Min(10), Min(10), Min(1)])
                .flex(Flex::Legacy);
            assert_eq!(
                table.get_column_widths(62, 0, 0, &[]),
                &[
                    Rect::new(0, 0, 10, 1),
                    Rect::new(11, 0, 10, 1),
                    Rect::new(22, 0, 40, 1)
                ]
            );
        }

        #[test]
        fn no_constraint_with_rows() {
            let table = Table::default()
                .rows(vec![
                    Row::new(vec!["a", "b"]),
                    Row::new(vec!["c", "d", "e"]),
                ])
                // rows should get precedence over header
                .header(Row::new(vec!["f", "g"]))
                .footer(Row::new(vec!["h", "i"]))
                .column_spacing(0);
            assert_eq!(
                table.get_column_widths(30, 0, 3, &[]),
                &[
                    Rect::new(0, 0, 10, 1),
                    Rect::new(10, 0, 10, 1),
                    Rect::new(20, 0, 10, 1)
                ]
            );
        }

        #[test]
        fn no_constraint_with_header() {
            let table = Table::default()
                .rows(vec![])
                .header(Row::new(vec!["f", "g"]))
                .column_spacing(0);
            assert_eq!(
                table.get_column_widths(10, 0, 2, &[]),
                [Rect::new(0, 0, 5, 1), Rect::new(5, 0, 5, 1)]
            );
        }

        #[test]
        fn no_constraint_with_footer() {
            let table = Table::default()
                .rows(vec![])
                .footer(Row::new(vec!["h", "i"]))
                .column_spacing(0);
            assert_eq!(
                table.get_column_widths(10, 0, 2, &[]),
                [Rect::new(0, 0, 5, 1), Rect::new(5, 0, 5, 1)]
            );
        }

        #[track_caller]
        fn test_table_with_selection<'line, Lines>(
            highlight_spacing: HighlightSpacing,
            columns: u16,
            spacing: u16,
            selection: Option<usize>,
            expected: Lines,
        ) where
            Lines: IntoIterator,
            Lines::Item: Into<Line<'line>>,
        {
            let table = Table::default()
                .rows(vec![Row::new(vec!["ABCDE", "12345"])])
                .highlight_spacing(highlight_spacing)
                .highlight_symbol(">>>")
                .column_spacing(spacing);
            let area = Rect::new(0, 0, columns, 3);
            let mut buf = Buffer::empty(area);
            let mut state = TableState::default().with_selected(selection);
            StatefulWidget::render(table, area, &mut buf, &mut state);
            assert_eq!(buf, Buffer::with_lines(expected));
        }

        #[test]
        fn excess_area_highlight_symbol_and_column_spacing_allocation() {
            // no highlight_symbol rendered ever
            test_table_with_selection(
                HighlightSpacing::Never,
                15,   // width
                0,    // spacing
                None, // selection
                [
                    "ABCDE  12345   ", /* default layout is Flex::Start but columns length
                                        * constraints are calculated as `max_area / n_columns`,
                                        * i.e. they are distributed amongst available space */
                    "               ", // row 2
                    "               ", // row 3
                ],
            );

            let table = Table::default()
                .rows(vec![Row::new(vec!["ABCDE", "12345"])])
                .widths([5, 5])
                .column_spacing(0);
            let area = Rect::new(0, 0, 15, 3);
            let mut buf = Buffer::empty(area);
            Widget::render(table, area, &mut buf);
            let expected = Buffer::with_lines([
                "ABCDE12345     ", /* As reference, this is what happens when you manually
                                    * specify widths */
                "               ", // row 2
                "               ", // row 3
            ]);
            assert_eq!(buf, expected);

            // no highlight_symbol rendered ever
            test_table_with_selection(
                HighlightSpacing::Never,
                15,      // width
                0,       // spacing
                Some(0), // selection
                [
                    "ABCDE  12345   ", // row 1
                    "               ", // row 2
                    "               ", // row 3
                ],
            );

            // no highlight_symbol rendered because no selection is made
            test_table_with_selection(
                HighlightSpacing::WhenSelected,
                15,   // width
                0,    // spacing
                None, // selection
                [
                    "ABCDE  12345   ", // row 1
                    "               ", // row 2
                    "               ", // row 3
                ],
            );
            // highlight_symbol rendered because selection is made
            test_table_with_selection(
                HighlightSpacing::WhenSelected,
                15,      // width
                0,       // spacing
                Some(0), // selection
                [
                    ">>>ABCDE 12345 ", // row 1
                    "               ", // row 2
                    "               ", // row 3
                ],
            );

            // highlight_symbol always rendered even no selection is made
            test_table_with_selection(
                HighlightSpacing::Always,
                15,   // width
                0,    // spacing
                None, // selection
                [
                    "   ABCDE 12345 ", // row 1
                    "               ", // row 2
                    "               ", // row 3
                ],
            );

            // no highlight_symbol rendered because no selection is made
            test_table_with_selection(
                HighlightSpacing::Always,
                15,      // width
                0,       // spacing
                Some(0), // selection
                [
                    ">>>ABCDE 12345 ", // row 1
                    "               ", // row 2
                    "               ", // row 3
                ],
            );
        }

        #[expect(clippy::too_many_lines)]
        #[test]
        fn insufficient_area_highlight_symbol_and_column_spacing_allocation() {
            // column spacing is prioritized over every other constraint
            test_table_with_selection(
                HighlightSpacing::Never,
                10,   // width
                1,    // spacing
                None, // selection
                [
                    "ABCDE 1234", // spacing is prioritized and column is cut
                    "          ", // row 2
                    "          ", // row 3
                ],
            );
            test_table_with_selection(
                HighlightSpacing::WhenSelected,
                10,   // width
                1,    // spacing
                None, // selection
                [
                    "ABCDE 1234", // spacing is prioritized and column is cut
                    "          ", // row 2
                    "          ", // row 3
                ],
            );

            // this test checks that space for highlight_symbol space is always allocated.
            // this test also checks that space for column is allocated.
            //
            // Space for highlight_symbol is allocated first by splitting horizontal space
            // into highlight_symbol area and column area.
            // Then in a separate step, column widths are calculated.
            // column spacing is prioritized when column widths are calculated and last column here
            // ends up with just 1 wide
            test_table_with_selection(
                HighlightSpacing::Always,
                10,   // width
                1,    // spacing
                None, // selection
                [
                    "   ABC 123", // highlight_symbol and spacing are prioritized
                    "          ", // row 2
                    "          ", // row 3
                ],
            );

            // the following are specification tests
            test_table_with_selection(
                HighlightSpacing::Always,
                9,    // width
                1,    // spacing
                None, // selection
                [
                    "   ABC 12", // highlight_symbol and spacing are prioritized
                    "         ", // row 2
                    "         ", // row 3
                ],
            );
            test_table_with_selection(
                HighlightSpacing::Always,
                8,    // width
                1,    // spacing
                None, // selection
                [
                    "   AB 12", // highlight_symbol and spacing are prioritized
                    "        ", // row 2
                    "        ", // row 3
                ],
            );
            test_table_with_selection(
                HighlightSpacing::Always,
                7,    // width
                1,    // spacing
                None, // selection
                [
                    "   AB 1", // highlight_symbol and spacing are prioritized
                    "       ", // row 2
                    "       ", // row 3
                ],
            );

            let table = Table::default()
                .rows(vec![Row::new(vec!["ABCDE", "12345"])])
                .highlight_spacing(HighlightSpacing::Always)
                .flex(Flex::Legacy)
                .highlight_symbol(">>>")
                .column_spacing(1);
            let area = Rect::new(0, 0, 10, 3);
            let mut buf = Buffer::empty(area);
            Widget::render(table, area, &mut buf);
            // highlight_symbol and spacing are prioritized but columns are evenly distributed
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "   ABCDE 1",
                "          ",
                "          ",
            ]);
            assert_eq!(buf, expected);

            let table = Table::default()
                .rows(vec![Row::new(vec!["ABCDE", "12345"])])
                .highlight_spacing(HighlightSpacing::Always)
                .flex(Flex::Start)
                .highlight_symbol(">>>")
                .column_spacing(1);
            let area = Rect::new(0, 0, 10, 3);
            let mut buf = Buffer::empty(area);
            Widget::render(table, area, &mut buf);
            // highlight_symbol and spacing are prioritized but columns are evenly distributed
            #[rustfmt::skip]
            let expected = Buffer::with_lines([
                "   ABC 123",
                "          ",
                "          ",
            ]);
            assert_eq!(buf, expected);

            test_table_with_selection(
                HighlightSpacing::Never,
                10,      // width
                1,       // spacing
                Some(0), // selection
                [
                    "ABCDE 1234", // spacing is prioritized
                    "          ",
                    "          ",
                ],
            );

            test_table_with_selection(
                HighlightSpacing::WhenSelected,
                10,      // width
                1,       // spacing
                Some(0), // selection
                [
                    ">>>ABC 123", // row 1
                    "          ", // row 2
                    "          ", // row 3
                ],
            );

            test_table_with_selection(
                HighlightSpacing::Always,
                10,      // width
                1,       // spacing
                Some(0), // selection
                [
                    ">>>ABC 123", // highlight column and spacing are prioritized
                    "          ", // row 2
                    "          ", // row 3
                ],
            );
        }

        #[test]
        fn insufficient_area_highlight_symbol_allocation_with_no_column_spacing() {
            test_table_with_selection(
                HighlightSpacing::Never,
                10,   // width
                0,    // spacing
                None, // selection
                [
                    "ABCDE12345", // row 1
                    "          ", // row 2
                    "          ", // row 3
                ],
            );
            test_table_with_selection(
                HighlightSpacing::WhenSelected,
                10,   // width
                0,    // spacing
                None, // selection
                [
                    "ABCDE12345", // row 1
                    "          ", // row 2
                    "          ", // row 3
                ],
            );
            // highlight symbol spacing is prioritized over all constraints
            // even if the constraints are fixed length
            // this is because highlight_symbol column is separated _before_ any of the constraint
            // widths are calculated
            test_table_with_selection(
                HighlightSpacing::Always,
                10,   // width
                0,    // spacing
                None, // selection
                [
                    "   ABCD123", // highlight column and spacing are prioritized
                    "          ", // row 2
                    "          ", // row 3
                ],
            );
            test_table_with_selection(
                HighlightSpacing::Never,
                10,      // width
                0,       // spacing
                Some(0), // selection
                [
                    "ABCDE12345", // row 1
                    "          ", // row 2
                    "          ", // row 3
                ],
            );
            test_table_with_selection(
                HighlightSpacing::WhenSelected,
                10,      // width
                0,       // spacing
                Some(0), // selection
                [
                    ">>>ABCD123", // highlight column and spacing are prioritized
                    "          ", // row 2
                    "          ", // row 3
                ],
            );
            test_table_with_selection(
                HighlightSpacing::Always,
                10,      // width
                0,       // spacing
                Some(0), // selection
                [
                    ">>>ABCD123", // highlight column and spacing are prioritized
                    "          ", // row 2
                    "          ", // row 3
                ],
            );
        }
    }

    #[test]
    fn stylize() {
        assert_eq!(
            Table::new(vec![Row::new(vec![Cell::from("")])], [Percentage(100)])
                .black()
                .on_white()
                .bold()
                .not_crossed_out()
                .style,
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD)
                .remove_modifier(Modifier::CROSSED_OUT)
        );
    }

    #[rstest]
    #[case::no_columns(vec![], vec![], vec![], 0)]
    #[case::only_header(vec!["H1", "H2"], vec![], vec![], 2)]
    #[case::only_rows(
        vec![],
        vec![vec!["C1", "C2"], vec!["C1", "C2", "C3"]],
        vec![],
        3
    )]
    #[case::only_footer(vec![], vec![], vec!["F1", "F2", "F3", "F4"], 4)]
    #[case::rows_longer(
        vec!["H1", "H2", "H3", "H4"],
        vec![vec!["C1", "C2"],vec!["C1", "C2", "C3"]],
        vec!["F1", "F2"],
        4
    )]
    #[case::rows_longer(
        vec!["H1", "H2"],
        vec![vec!["C1", "C2"], vec!["C1", "C2", "C3", "C4"]],
        vec!["F1", "F2"],
        4
    )]
    #[case::footer_longer(
        vec!["H1", "H2"],
        vec![vec!["C1", "C2"], vec!["C1", "C2", "C3"]],
        vec!["F1", "F2", "F3", "F4"],
        4
    )]

    fn column_count(
        #[case] header: Vec<&str>,
        #[case] rows: Vec<Vec<&str>>,
        #[case] footer: Vec<&str>,
        #[case] expected: usize,
    ) {
        let header = Row::new(header);
        let footer = Row::new(footer);
        let rows: Vec<Row> = rows.into_iter().map(Row::new).collect();
        let table = Table::new(rows, Vec::<Constraint>::new())
            .header(header)
            .footer(footer);
        let column_count = table.column_count(table.rows.as_slice(), None);
        assert_eq!(column_count, expected);
    }

    #[rstest]
    #[case::spanned_cell_counts_every_column(
        Row::new([Cell::new("AB").column_span(2), Cell::new("C")]),
        3
    )]
    #[case::zero_span_cell_counts_no_column(
        Row::new([Cell::new("hidden").column_span(0), Cell::new("C")]),
        1
    )]
    fn column_count_counts_spanned_columns(#[case] row: Row, #[case] expected: usize) {
        let table = Table::new([row], Vec::<Constraint>::new());
        assert_eq!(table.column_count(table.rows.as_slice(), None), expected);
    }

    #[test]
    fn column_count_counts_header_and_footer_spans() {
        let table = Table::new([Row::new(["a"])], Vec::<Constraint>::new())
            .header(Row::new([Cell::new("H").column_span(3)]))
            .footer(Row::new([Cell::new("F").column_span(2)]));
        assert_eq!(table.column_count(table.rows.as_slice(), None), 3);
    }

    #[test]
    fn column_count_stops_at_the_widths_and_the_selected_column() {
        let rows = [Row::new(["a", "b"]), Row::new(["a", "b", "c", "d"])];
        let table = Table::new(rows, [Length(1); 2]);
        assert_eq!(table.column_count(table.rows.as_slice(), None), 2);
        assert_eq!(table.column_count(table.rows.as_slice(), Some(2)), 3);
    }

    #[rstest]
    #[case::kept_inside_a_wider_later_row(3, 3)]
    #[case::clamped_to_the_widest_row(9, 3)]
    fn selected_column_past_the_widths_is_clamped_by_the_widest_row(
        #[case] selected: usize,
        #[case] expected: usize,
    ) {
        let rows = [Row::new(["a", "b"]), Row::new(["a", "b", "c", "d"])];
        let table = Table::new(rows, [Length(1); 2]);
        let mut state = TableState::new().with_selected_column(selected);
        let area = Rect::new(0, 0, 4, 2);
        StatefulWidget::render(table, area, &mut Buffer::empty(area), &mut state);
        assert_eq!(state.selected_column(), Some(expected));
    }

    #[test]
    fn render_in_minimal_buffer() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let rows = vec![
            Row::new(vec!["Cell1", "Cell2", "Cell3"]),
            Row::new(vec!["Cell4", "Cell5", "Cell6"]),
        ];
        let table = Table::new(rows, [Constraint::Length(10); 3])
            .header(Row::new(vec!["Header1", "Header2", "Header3"]))
            .footer(Row::new(vec!["Footer1", "Footer2", "Footer3"]));
        // This should not panic, even if the buffer is too small to render the table.
        Widget::render(table, buffer.area, &mut buffer);
        assert_eq!(buffer, Buffer::with_lines([" "]));
    }

    #[test]
    fn render_in_zero_size_buffer() {
        let mut buffer = Buffer::empty(Rect::ZERO);
        let rows = vec![
            Row::new(vec!["Cell1", "Cell2", "Cell3"]),
            Row::new(vec!["Cell4", "Cell5", "Cell6"]),
        ];
        let table = Table::new(rows, [Constraint::Length(10); 3])
            .header(Row::new(vec!["Header1", "Header2", "Header3"]))
            .footer(Row::new(vec!["Footer1", "Footer2", "Footer3"]));
        // This should not panic, even if the buffer has zero size.
        Widget::render(table, buffer.area, &mut buffer);
    }

    #[test]
    fn get_area_for_column_span_one_no_more_columns() {
        let columns = [];
        let column_span = Table::get_cell_area(&mut columns.iter(), 1, 1);
        assert!(column_span.is_none());
    }

    #[test]
    fn get_area_for_column_span_two_no_more_columns() {
        let columns = [];
        let column_span = Table::get_cell_area(&mut columns.iter(), 2, 1);
        assert!(column_span.is_none());
    }

    #[rstest]
    #[case(&[Rect{x: 3, width: 2, y: 0, height: 1}, Rect{x: 3, width: 2, y: 0, height: 1}, Rect{x: 3, width: 2, y: 0, height: 1}], 2, 5)]
    #[case(&[Rect{x: 3, width: 2, y: 0, height: 1}, Rect{x: 3, width: 2, y: 0, height: 1}], 2, 5,)]
    #[case(&[Rect{x: 3, width: 2, y: 0, height: 1}, Rect{x: 3, width: 2, y: 0, height: 1}], 1, 2)]
    #[case(&[Rect{x: 3, width: 2, y: 0, height: 1}, Rect{x: 3, width: 2, y: 0, height: 1}], 3, 5)]
    #[case(&[Rect{x: 3, width: 2, y: 0, height: 1}], 1, 2)]
    #[case(&[Rect{x: 3, width: 2, y: 0, height: 1}], 2, 2)]
    #[case(&[
        Rect{x: 3, width: 2, y: 0, height: 1},
        Rect{x: 3, width: 2, y: 0, height: 1},
        Rect{x: 3, width: 2, y: 0, height: 1},
        Rect{x: 3, width: 2, y: 0, height: 1},
            ], 3, 8)]
    #[case(&[
        Rect{x: 3, width: 2, y: 0, height: 1},
        Rect{x: 3, width: 2, y: 0, height: 1},
        Rect{x: 3, width: 2, y: 0, height: 1},
            ], 3, 8)]
    fn test_colspan_width_single_column_spacing(
        #[case] columns: &[Rect],
        #[case] column_span: u16,
        #[case] expected_column_width: u16,
    ) {
        let column_span = Table::get_cell_area(&mut columns.iter(), column_span, 1);
        assert!(column_span.is_some());
        assert_eq!(column_span.unwrap().width, expected_column_width);
    }

    #[rstest]
    #[case(&[Rect{x: 3, width: 2, y: 0, height: 1}, Rect{x: 3, width: 2, y: 0, height: 1}, Rect{x: 3, width: 2, y: 0, height: 1}], 3, 10)]
    #[case(&[Rect{x: 3, width: 2, y: 0, height: 1}], 3, 2)]
    fn test_colspan_width_two_column_spacing(
        #[case] columns: &[Rect],
        #[case] column_span: u16,
        #[case] expected_column_width: u16,
    ) {
        let column_span = Table::get_cell_area(&mut columns.iter(), column_span, 2);
        assert!(column_span.is_some());
        assert_eq!(column_span.unwrap().width, expected_column_width);
    }

    #[rstest]
    #[case(
        HighlightSpacing::Always,
        15,   // width
        1,    // spacing
        None, // selection
        [
            Cell::new("ABCDEFGHIJK").column_span(2),
            Cell::new("12345678901"),
            Cell::new("XYZXYZXYZXY"),
        ],
        [
            "   ABCDEF 12 XY",
            "               ", // row 2
            "               ", // row 3
        ])]
    #[case(
        HighlightSpacing::Always,
        15,      // width
        1,       // spacing
        Some(0), // selection
        [
            Cell::new("ABCDEFGHIJK").column_span(2),
            Cell::new("12345678901"),
            Cell::new("XYZXYZXYZXY"),
        ],
        [
            ">>>ABCDEF 12 XY",
            "               ", // row 2
            "               ", // row 3
        ])]
    #[case(
        HighlightSpacing::WhenSelected,
        15,   // width
        1,    // spacing
        None, // selection
        [
            Cell::new("ABCDEFGHIJK").column_span(2),
            Cell::new("12345678901"),
            Cell::new("XYZXYZXYZXY"),
        ],
        [
            "ABCDEFG 123 XYZ",
            "               ", // row 2
            "               ", // row 3
        ])]
    #[case(
        HighlightSpacing::WhenSelected,
        15,      // width
        1,       // spacing
        Some(0), // selection
        [
            Cell::new("ABCDEFGHIJK").column_span(2),
            Cell::new("12345678901"),
            Cell::new("XYZXYZXYZXY"),
        ],
        [
            ">>>ABCDEF 12 XY",
            "               ", // row 2
            "               ", // row 3
        ])]
    fn test_table_with_selection_and_column_spans<'line, 'cell, Lines, Cells>(
        #[case] highlight_spacing: HighlightSpacing,
        #[case] columns: u16,
        #[case] spacing: u16,
        #[case] selection: Option<usize>,
        #[case] cells: Cells,
        #[case] expected: Lines,
    ) where
        Cells: IntoIterator,
        Cells::Item: Into<Cell<'cell>>,
        Lines: IntoIterator,
        Lines::Item: Into<Line<'line>>,
    {
        let table = Table::default()
            .rows(vec![Row::new(cells)])
            .highlight_spacing(highlight_spacing)
            .highlight_symbol(">>>")
            .column_spacing(spacing);
        let area = Rect::new(0, 0, columns, 3);
        let mut buf = Buffer::empty(area);
        let mut state = TableState::default().with_selected(selection);
        StatefulWidget::render(table, area, &mut buf, &mut state);
        assert_eq!(buf, Buffer::with_lines(expected));
    }
}
