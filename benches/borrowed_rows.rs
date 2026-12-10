//! One frame of a 120x40 table over rows that the app keeps in its state.
//!
//! ```shell
//! cargo bench --bench borrowed_rows
//! ```
//!
//! The `ratatui` crate turns its layout cache on by default, and the dev-dependency here leaves it
//! off, so the run above solves the column widths in every frame. To measure a frame with the
//! widths cached, as an app on the default features draws it:
//!
//! ```shell
//! cargo bench --bench borrowed_rows --features std,ratatui-core/layout-cache
//! ```
//!
//! Each variant draws the same rows, widths, header and selection. Only the way the rows reach the
//! table differs:
//!
//! - `clone`: `Table::new(rows.clone())`, which copies every row each frame.
//! - `lazy`: `Table::lazy_rows`, cloning only the visible rows.
//! - `view`: a stored table drawn with `Table::view(&rows)`, which copies nothing.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Rect};
use ratatui::widgets::StatefulWidget;
use ratatui_table::{Row, Table, TableState};

const AREA: Rect = Rect::new(0, 0, 120, 40);
const WIDTHS: [Constraint; 4] = [
    Constraint::Length(8),
    Constraint::Fill(1),
    Constraint::Length(12),
    Constraint::Length(10),
];
const HEADER: [&str; 4] = ["PID", "Name", "Memory", "State"];

fn rows(n: usize) -> Vec<Row<'static>> {
    (0..n)
        .map(|i| {
            Row::new([
                format!("{i}"),
                format!("process {i}"),
                format!("{}.{} MB", i % 977, i % 10),
                if i % 3 == 0 { "running" } else { "sleeping" }.to_string(),
            ])
        })
        .collect()
}

fn borrowed_rows(c: &mut Criterion) {
    let mut group = c.benchmark_group("borrowed_rows");
    for n in [1_000, 100_000] {
        let rows = rows(n);
        let mut state = TableState::default().with_selected(n / 2);
        let mut buf = Buffer::empty(AREA);

        group.bench_function(BenchmarkId::new("clone", n), |b| {
            b.iter(|| {
                Table::new(black_box(&rows).clone(), WIDTHS)
                    .header(Row::new(HEADER))
                    .highlight_symbol(">> ")
                    .render(AREA, &mut buf, &mut state);
            });
        });

        group.bench_function(BenchmarkId::new("lazy", n), |b| {
            b.iter(|| {
                let rows = black_box(&rows);
                Table::lazy_rows(rows.len(), WIDTHS, |i| rows[i].clone())
                    .header(Row::new(HEADER))
                    .highlight_symbol(">> ")
                    .render(AREA, &mut buf, &mut state);
            });
        });

        let table = Table::default()
            .widths(WIDTHS)
            .header(Row::new(HEADER))
            .highlight_symbol(">> ");
        group.bench_function(BenchmarkId::new("view", n), |b| {
            b.iter(|| {
                let table_view = table.view(black_box(&rows));
                table_view.render(AREA, &mut buf, &mut state);
            });
        });
    }
    group.finish();
}

criterion_group!(benches, borrowed_rows);
criterion_main!(benches);
