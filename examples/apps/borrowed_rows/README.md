# Borrowed rows demo

A table over 200,000 rows. The app builds the rows and the `Table` once and keeps them in its state
next to the `TableState`. Each frame draws the rows through `Table::view`, which borrows them, so
drawing copies no rows and takes the same time at 200 rows or 200,000.

```shell
cargo run -p borrowed_rows
```

| key                    | effect                        |
| ---------------------- | ----------------------------- |
| `↑` `↓` / `k` `j`      | move the selection one row    |
| `g` `G` / `Home` `End` | jump to the first or last row |
| `q`                    | quit                          |

The part that matters is in `App::draw`:

```rust
let table_view = self.table.view(&self.rows);
frame.render_stateful_widget(table_view, frame.area(), &mut self.state);
```
