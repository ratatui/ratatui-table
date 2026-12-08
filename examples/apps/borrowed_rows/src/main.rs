//! A table over 200,000 rows that the app builds once and draws every frame without copying.
//!
//! ```shell
//! cargo run -p borrowed_rows
//! ```
//!
//! The app keeps three fields: the rows, a [`Table`] with the columns and styles, and the
//! [`TableState`]. [`Table::view`] borrows the rows and the table to draw them, so the state is
//! free to borrow mutably.

use std::io::Result;

use ratatui::crossterm::event::{self, Event, KeyCode};
use ratatui::layout::Constraint;
use ratatui::style::{Color, Style, Stylize};
use ratatui::widgets::Block;
use ratatui::{DefaultTerminal, Frame};
use ratatui_table::{Row, Table, TableState};

fn main() -> Result<()> {
    ratatui::run(|terminal| App::new().run(terminal))
}

struct App {
    rows: Vec<Row<'static>>,
    table: Table<'static>,
    state: TableState,
}

impl App {
    fn new() -> Self {
        let table = Table::default()
            .widths([
                Constraint::Length(8),
                Constraint::Fill(1),
                Constraint::Length(9),
                Constraint::Length(10),
            ])
            .header(Row::new(["#", "Package", "Version", "Downloads"]).bold())
            .block(Block::bordered().title(" 200,000 packages "))
            .row_highlight_style(Style::new().bg(Color::Indexed(17)))
            .highlight_symbol(">> ");
        Self {
            rows: (0..200_000).map(package).collect(),
            table,
            state: TableState::new().with_selected(0),
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let table_view = self.table.view(&self.rows);
        frame.render_stateful_widget(table_view, frame.area(), &mut self.state);
    }

    fn run(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        loop {
            terminal.draw(|frame| self.draw(frame))?;
            if let Event::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Down | KeyCode::Char('j') => self.state.select_next(),
                    KeyCode::Up | KeyCode::Char('k') => self.state.select_previous(),
                    KeyCode::Char('g') | KeyCode::Home => self.state.select_first(),
                    KeyCode::Char('G') | KeyCode::End => self.state.select_last(),
                    _ => {}
                }
            }
        }
    }
}

/// A made-up package, worked out from its index so the example needs no data file.
fn package(index: usize) -> Row<'static> {
    let name = format!("crate-{index:06}");
    let version = format!("{}.{}.{}", index % 3, index % 17, index % 29);
    let downloads = (index * 7919) % 9_999_991;
    Row::new([index.to_string(), name, version, downloads.to_string()])
}
