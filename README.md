# database

A standalone local key-value database written in Rust (`std` only).

## Workspace layout

- `crates/engine` (`db-engine`) — append-only key-value storage engine.
- `crates/cli` (`db`) — command-line interface built on `db-engine`.

## On-disk format

Records are appended sequentially to a single binary log file using little-endian length prefixes:

```text
+------+------------+------------+-----------+-------------+
| op   | key_len    | val_len    | key       | value       |
| 1 B  | 4 B (LE)   | 4 B (LE)   | key_len B | val_len B   |
+------+------------+------------+-----------+-------------+
```

- `0x01`: `Set`
- `0x02`: `Delete` (tombstone, `val_len = 0`)

Reads scan the log from byte 0 to EOF; the last record for a key wins.

## Usage

```bash
cargo run -- set name alice
cargo run -- get name
cargo run -- delete name

# Use a custom database file (defaults to ./data.db)
cargo run -- --path /tmp/test.db set k v
cargo run -- --path /tmp/test.db get k
```

Exit codes:
- `0` — success
- `1` — key not found (`get`)
- `2` — invalid arguments or I/O/corruption error

## Tests

```bash
cargo test
```
