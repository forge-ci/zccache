# ui

UI fixtures: `disallowed.rs` opens a fjall database, a SQLite connection, an
owner wrapping one, an `f` with an `f_in` sibling and local helpers inside
loops and iterator closures (expected diagnostics in `disallowed.stderr`);
`allowed.rs` hoists the open, transfers ownership, opens lazily through a
`&mut self` owner and uses an unrelated `_in` sibling.
