use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Style};
use ratatui::widgets::{Block, StatefulWidget};
use ratatui_table::{Cell, Row, Table, TableBorders, TableState};
use rstest::rstest;

const WIDTHS: [Constraint; 3] = [
    Constraint::Length(6),
    Constraint::Min(8),
    Constraint::Fill(1),
];

fn people() -> Vec<Row<'static>> {
    vec![
        Row::new([Cell::new("Alice").column_span(2), Cell::new("Admin")]),
        Row::new(["Bob\nB.", "Designer", "Active"]).height(2),
        Row::new(["Carol", "Engineer", "Away"])
            .top_margin(1)
            .bottom_margin(1),
        Row::new(["Dave", "Support", "Active"]).style(Style::new().fg(Color::Green)),
        Row::new(["Erin", "Sales", "Idle"]),
    ]
}

fn settings(table: Table<'_>) -> Table<'_> {
    table
        .widths(WIDTHS)
        .header(Row::new(["Name", "Role", "Status"]).style(Style::new().fg(Color::Yellow)))
        .footer(Row::new([Cell::new("5 people").column_span(3)]))
        .block(Block::bordered().title("People"))
        .borders(TableBorders::INNER)
        .highlight_symbol(">>")
        .row_highlight_style(Style::new().bg(Color::Blue))
        .column_highlight_style(Style::new().fg(Color::Red))
        .cell_highlight_style(Style::new().bg(Color::Magenta))
}

#[rstest]
#[case::nothing_selected(0, None, None)]
#[case::last_row_and_a_column(0, Some(4), Some(1))]
#[case::offset_past_the_selection(3, Some(1), None)]
#[case::column_only(3, None, Some(2))]
#[case::selection_past_the_end(0, Some(99), Some(99))]
fn view_renders_like_owned_rows(
    #[case] offset: usize,
    #[case] selected: Option<usize>,
    #[case] selected_column: Option<usize>,
) {
    let rows = people();
    let area = Rect::new(0, 0, 32, 12);
    let state = TableState::default()
        .with_offset(offset)
        .with_selected(selected)
        .with_selected_column(selected_column);

    let mut owned_state = state;
    let mut owned = Buffer::empty(area);
    settings(Table::new(rows.clone(), WIDTHS)).render(area, &mut owned, &mut owned_state);

    let table = settings(Table::default());
    let mut view_state = state;
    let mut viewed = Buffer::empty(area);
    table.view(&rows).render(area, &mut viewed, &mut view_state);

    assert_eq!(viewed, owned);
    assert_eq!(view_state, owned_state);
}

#[test]
fn view_ignores_the_tables_own_rows() {
    let rows = [Row::new(["view"])];
    let table = Table::new([Row::new(["own"])], [Constraint::Length(4)]);
    let area = Rect::new(0, 0, 4, 1);
    let mut buf = Buffer::empty(area);
    ratatui::widgets::Widget::render(table.view(&rows), area, &mut buf);
    assert_eq!(buf, Buffer::with_lines(["view"]));

    let lazy = Table::lazy_rows(5, [Constraint::Length(4)], |_| Row::new(["lazy"]));
    let mut buf = Buffer::empty(area);
    ratatui::widgets::Widget::render(lazy.view(&rows), area, &mut buf);
    assert_eq!(buf, Buffer::with_lines(["view"]));
}

/// The rows can live shorter or longer than the table: `Row<'static>` rows in app state draw
/// through a table built each frame, and a stored `Table<'static>` draws rows borrowed per frame.
#[test]
fn view_lifetimes_are_independent() {
    struct App {
        table: Table<'static>,
        rows: Vec<Row<'static>>,
        state: TableState,
    }
    impl App {
        fn draw(&mut self, area: Rect, buf: &mut Buffer, extra: &str) {
            self.table
                .view(&self.rows)
                .render(area, buf, &mut self.state);
            let borrowed = [Row::new([extra])];
            self.table
                .view(&borrowed)
                .render(area, buf, &mut self.state);
            let local = Table::default().widths([Constraint::Length(3)]);
            local.view(&self.rows).render(area, buf, &mut self.state);
        }
    }
    let mut app = App {
        table: Table::default().widths([Constraint::Length(3)]),
        rows: vec![Row::new(["abc"])],
        state: TableState::default(),
    };
    let area = Rect::new(0, 0, 3, 1);
    let mut buf = Buffer::empty(area);
    app.draw(area, &mut buf, &String::from("xyz"));
}
