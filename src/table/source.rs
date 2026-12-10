//! The rows a table draws, wherever they come from.

use alloc::borrow::Cow;

use super::{LazyRowProvider, Row};

/// Where a row sits vertically: its margins and the lines its cells take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowExtent {
    pub top_margin: u16,
    pub height: u16,
    pub bottom_margin: u16,
}

impl RowExtent {
    /// The lines the row takes, margins included.
    pub const fn total(self) -> u16 {
        self.height
            .saturating_add(self.top_margin)
            .saturating_add(self.bottom_margin)
    }
}

/// The rows a table draws: its own rows, rows passed to [`Table::view`](super::Table::view), or a
/// lazy factory.
///
/// Rendering reads rows only through this trait, and only for the rows on screen, so every source
/// shares one render path and its cost depends on the area, not on the number of rows.
pub(super) trait RowSource {
    /// The number of rows.
    fn len(&self) -> usize;

    /// The vertical extent of the row at `index`, without building the row.
    fn extent(&self, index: usize) -> RowExtent;

    /// The row at `index`, borrowed when the source holds it and built when it does not.
    fn row(&self, index: usize) -> Cow<'_, Row<'_>>;

    /// The number of columns the widest row needs, or `None` when the source cannot tell without
    /// building every row.
    ///
    /// Counting may stop at the first row that reaches `cap`, returning `cap`: the table draws no
    /// more columns than that, so a source does not read rows it does not need to.
    fn column_count(&self, cap: usize) -> Option<usize>;
}

impl RowSource for [Row<'_>] {
    fn len(&self) -> usize {
        <[Row<'_>]>::len(self)
    }

    fn extent(&self, index: usize) -> RowExtent {
        let row = &self[index];
        RowExtent {
            top_margin: row.top_margin,
            height: row.height,
            bottom_margin: row.bottom_margin,
        }
    }

    fn row(&self, index: usize) -> Cow<'_, Row<'_>> {
        Cow::Borrowed(&self[index])
    }

    fn column_count(&self, cap: usize) -> Option<usize> {
        let mut count = 0;
        for row in self {
            if count >= cap {
                break;
            }
            count = count.max(row.column_count());
        }
        Some(count.min(cap))
    }
}

impl RowSource for LazyRowProvider<'_> {
    fn len(&self) -> usize {
        self.count
    }

    /// The provider owns the geometry: a height or margin set on a built row would make what is
    /// drawn disagree with the scroll position, which never sees the row itself.
    fn extent(&self, index: usize) -> RowExtent {
        RowExtent {
            top_margin: 0,
            height: self.height_of(index),
            bottom_margin: 0,
        }
    }

    fn row(&self, index: usize) -> Cow<'_, Row<'_>> {
        Cow::Owned((self.factory)(index))
    }

    fn column_count(&self, _cap: usize) -> Option<usize> {
        None
    }
}
