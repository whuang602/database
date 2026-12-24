# database

A standalone local key-value database written in Rust (`std` only).

## Workspace layout

- `crates/engine` (`db-engine`) — append-only key-value storage engine.
- `crates/cli` (`db-cli`, binary `db`) — command-line interface built on `db-engine`.

## On-disk format

Each database file begins with a fixed 8-byte header followed by an append-only stream of little-endian length-prefixed records:

```text
File header (8 bytes):
+--------------+---------+----------+
| magic        | version | reserved |
| "DBKV" (4 B) | 1 (1 B) | 0 (3 B)  |
+--------------+---------+----------+

Record stream (starting at byte offset 8):
+------+------------+------------+-----------+-------------+
| op   | key_len    | val_len    | key       | value       |
| 1 B  | 4 B (LE)   | 4 B (LE)   | key_len B | val_len B   |
+------+------------+------------+-----------+-------------+
```

- `0x01`: `Set`
- `0x02`: `Delete` (tombstone, `val_len = 0`)

Reads scan the record stream from byte offset 8 to EOF; the last record for a key wins.

## Usage

```bash
cargo run -p db-cli -- set name alice
cargo run -p db-cli -- get name
cargo run -p db-cli -- delete name

# Use a custom database file (defaults to ./data.db; -p / --path=<file> also supported)
cargo run -p db-cli -- --path /tmp/test.db set k v
cargo run -p db-cli -- --path /tmp/test.db get k
```

`get` opens the database file read-only (does not create missing files) and writes the stored value bytes followed by a trailing newline. `del` is an alias for `delete`. Pass `--` to end option parsing before literal keys/values (e.g. `db get -- --help`).

Exit codes:
- `0` — success
- `1` — key not found (`get`, prints `not found` to stderr)
- `2` — invalid arguments or I/O/format/corruption error (including missing database file on `get`)

## Tests

```bash
cargo test
```
