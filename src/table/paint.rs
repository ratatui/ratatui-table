//! Buffer writes for the render path that skip work the core text widgets always do.

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::{Alignment, Rect};
use ratatui_core::style::Style;
use ratatui_core::text::{Line, Span, Text};
use ratatui_core::widgets::Widget;

/// Patches `style` onto every cell of `area`.
///
/// An empty style changes nothing, so it skips the walk over the cells that
/// [`Buffer::set_style`] would still make.
pub(super) fn apply_style(buf: &mut Buffer, area: Rect, style: Style) {
    if style != Style::new() {
        buf.set_style(area, style);
    }
}

/// Draws `text` into `area`, matching what its [`Widget`] implementation draws.
///
/// That implementation clones each span before drawing it, which copies the string of every span
/// that owns its content, and it patches the text and line styles even when they are empty. A
/// table draws one text per visible cell, so this skips both.
pub(super) fn render_text(text: &Text, area: Rect, buf: &mut Buffer) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    apply_style(buf, area, text.style);
    for (line, line_area) in text.iter().zip(area.rows()) {
        render_line(line, line_area, buf, text.alignment);
    }
}

/// Draws one line of a text, following `Line::render_with_alignment` in `ratatui-core`.
fn render_line(line: &Line, area: Rect, buf: &mut Buffer, text_alignment: Option<Alignment>) {
    let line_width = line.width();
    if line_width == 0 {
        return;
    }
    let alignment = line.alignment.or(text_alignment);
    let free = usize::from(area.width).checked_sub(line_width);
    let indent = match alignment {
        Some(Alignment::Center) => free.map(|free| free / 2),
        Some(Alignment::Right) => free,
        Some(Alignment::Left) | None => Some(0),
    };
    let Some(indent) = indent else {
        // The line is cut off at its start, and that truncation belongs to the core widget. It
        // gets borrowed spans, so it still copies no strings.
        let spans = line
            .spans
            .iter()
            .map(|span| Span::styled(span.content.as_ref(), span.style))
            .collect();
        let line = Line {
            spans,
            alignment,
            style: line.style,
        };
        line.render(area, buf);
        return;
    };

    apply_style(buf, area, line.style);
    let mut area = indent_x(area, indent);
    for span in &line.spans {
        let span_width = span.width();
        if span_width == 0 {
            continue;
        }
        if area.is_empty() {
            break;
        }
        span.render(area, buf);
        area = indent_x(area, span_width);
    }
}

/// Returns `area` with its left edge moved `offset` columns to the right.
///
/// `Rect::indent_x` does the same, but is private to `ratatui-core`.
fn indent_x(area: Rect, offset: usize) -> Rect {
    let offset = u16::try_from(offset).unwrap_or(u16::MAX);
    Rect {
        x: area.x.saturating_add(offset),
        width: area.width.saturating_sub(offset),
        ..area
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec;

    use pretty_assertions::assert_eq;
    use ratatui_core::buffer::Cell;
    use ratatui_core::style::Stylize;
    use rstest::rstest;

    use super::*;

    /// A buffer whose cells already hold a symbol and a style, so a write that was skipped or
    /// misplaced shows up in a comparison.
    fn painted(area: Rect) -> Buffer {
        let mut cell = Cell::new("#");
        cell.set_style(Style::new().red().on_blue().italic());
        Buffer::filled(area, cell)
    }

    #[test]
    fn empty_style_leaves_the_cells_as_they_were() {
        let area = Rect::new(0, 0, 4, 2);
        let mut buf = painted(area);
        apply_style(&mut buf, area, Style::new());
        assert_eq!(buf, painted(area));
    }

    #[test]
    fn style_is_patched_onto_the_area() {
        let area = Rect::new(0, 0, 4, 2);
        let style = Style::new().green().bold();
        let mut buf = painted(area);
        apply_style(&mut buf, Rect::new(1, 0, 2, 1), style);
        let mut expected = painted(area);
        expected.set_style(Rect::new(1, 0, 2, 1), style);
        assert_eq!(buf, expected);
    }

    #[rstest]
    #[case::left(Alignment::Left, "abcd")]
    #[case::center(Alignment::Center, "bcde")]
    #[case::right(Alignment::Right, "cdef")]
    fn line_wider_than_the_area_keeps_the_side_it_is_aligned_to(
        #[case] alignment: Alignment,
        #[case] expected: &str,
    ) {
        let area = Rect::new(0, 0, 4, 1);
        let mut buf = Buffer::empty(area);
        render_text(&Text::from("abcdef").alignment(alignment), area, &mut buf);
        assert_eq!(buf, Buffer::with_lines([expected]));
    }

    #[test]
    fn spans_follow_each_other_and_stop_at_the_area() {
        let text = Text::from(Line::from(vec![
            "ab".into(),
            "".into(),
            "cd".into(),
            "ef".into(),
        ]));
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
        render_text(&text, Rect::new(1, 0, 3, 1), &mut buf);
        assert_eq!(buf, Buffer::with_lines([" abc  "]));
    }

    #[rstest]
    #[case::plain(Text::from("hello"))]
    #[case::owned(Text::from(String::from("process 12345")))]
    #[case::styled_spans(Text::from(
        Line::from(vec!["ab".red(), "".into(), "cdef".bold(), "ghi".into()]).on_green()
    ))]
    #[case::wide(Text::from("こんにちは世界"))]
    #[case::joined_emoji(Text::from("👨‍👩‍👧 family"))]
    #[case::combining_and_zero_width(Text::from("e\u{301}x\u{200b}y"))]
    #[case::zero_width_only(Text::from(Line::from(vec!["\u{200b}".into(), "\u{200b}".bold()])))]
    #[case::control_characters(Text::from("tab\there\u{7}bell"))]
    #[case::aligned_lines(Text::from(vec![
        Line::from("left").left_aligned(),
        Line::from("center").centered().underlined(),
        Line::from("a long right aligned line").right_aligned(),
        Line::from(""),
        Line::from("unaligned"),
    ]).on_yellow())]
    #[case::empty(Text::default())]
    fn text_is_drawn_like_its_widget(
        #[case] text: Text<'static>,
        #[values(
            None,
            Some(Alignment::Left),
            Some(Alignment::Center),
            Some(Alignment::Right)
        )]
        alignment: Option<Alignment>,
    ) {
        let mut text = text;
        text.alignment = alignment;
        let full = Rect::new(0, 0, 24, 5);
        for x in [0, 3, 20, 30] {
            for width in [0, 1, 2, 5, 9, 24] {
                for (y, height) in [(0, 0), (0, 1), (1, 3), (2, 5)] {
                    let area = Rect::new(x, y, width, height);
                    let mut drawn = painted(full);
                    render_text(&text, area, &mut drawn);
                    let mut expected = painted(full);
                    (&text).render(area, &mut expected);
                    assert_eq!(drawn, expected, "{area:?}");
                }
            }
        }
    }
}
