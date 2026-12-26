# db-cli (`db`)

Standalone command-line interface for [`db-engine`](../engine/README.md), compiling to a single native binary (`db`) with zero external dependencies and `#![forbid(unsafe_code)]`.

## Build & Install

From the workspace root:

```bash
# Compile a standalone release binary at target/release/db
cargo build --release -p db-cli

# Or install `db` directly onto your Cargo bin PATH
cargo install --path crates/cli
```

During development you can also invoke it through Cargo without installing:

```bash
cargo run -p db-cli -- --path /tmp/test.db set greeting hello
```

## Usage

```text
Usage:
  db [--path <file>] set [--] <key> <value>
  db [--path <file>] get [--] <key>
  db [--path <file>] delete [--] <key>
  db [--path <file>] del [--] <key>
  db [--path <file>] keys [--] [<prefix>]
  db [--path <file>] compact
  db [--path <file>] stats
  db --help

Options:
  -p, --path <file>   Path to database file (also --path=<file>; default: data.db)
  -h, --help          Show this help message
  --                  End option parsing (treat following arguments literally)
```

### Examples

```bash
# Write and read keys (defaults to ./data.db)
db set user:1 alice
db set user:2 bob
db get user:1

# List all keys or filter by prefix (lexicographically sorted)
db keys
db keys user:

# Inspect storage metrics and reclaim dead bytes
db stats
db compact

# Delete a key (`del` is an alias for `delete`)
db delete user:1
db del user:2

# Target a custom database file (-p / --path / --path=<file>)
db --path /tmp/app.db set mode prod
db -p /tmp/app.db get mode
db --path=/tmp/app.db stats

# Escape literal keys or values that look like flags using `--`
db set -- --help literal-help
db get -- --help
```

## Behavior

- **Read-only commands**: `get`, `keys`, and `stats` open the database file read-only with a shared OS lock and never create missing database files.
- **Writable commands**: `set`, `delete`/`del`, and `compact` open the database file with an exclusive OS lock (creating the file if missing with `0600` permissions on Unix) and automatically recover torn trailing writes on open.
- **Global options**: `-p` / `--path` / `--path=<file>` must appear before the subcommand; pass `--` after the subcommand to treat subsequent arguments literally.
- **Non-UTF-8 arguments**: On Unix, keys, values, prefixes, and paths accept arbitrary raw OS bytes and `get`/`keys` emit raw bytes directly to stdout. On non-Unix platforms (including Windows), keys, values, and prefixes must be valid UTF-8.
- **Pipe safety**: Writing to a closed stdout pipe (e.g. `db keys | head -n 5`) handles `BrokenPipe` cleanly with exit code `0` and empty stderr.

## Exit codes

- `0` — success
- `1` — key not found (`get`, prints `not found` to stderr)
- `2` — invalid arguments or I/O/format/corruption/lock error (including missing database file on `get`, `keys`, and `stats`)

## License

MIT — see [../../LICENSE](../../LICENSE).
