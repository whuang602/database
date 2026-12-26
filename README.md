# database

A standalone local key-value database written in Rust (`std` only, zero external crates, `#![forbid(unsafe_code)]`).

## Workspace layout

- `crates/engine` (`db-engine`) — indexed, checksummed, append-only key-value storage engine.
- `crates/cli` (`db-cli`, binary `db`) — command-line interface built on `db-engine`.

## Capabilities

- **In-memory `BTreeMap` offset index**: O(1) positional `pread` lookups (`get`, `get_versioned`) and ordered prefix scans (`keys`, `keys_with_prefix`, `scan_prefix`, `scan_prefix_versioned`).
- **Online log compaction**: `Engine::compact()` rewrites only live keys to a temp file, syncs, locks the new inode, atomically renames, syncs the parent directory, and swaps handles without blocking in-flight readers.
- **Checksums & crash recovery**: Every frame carries an IEEE 802.3 CRC-32 checksum. Writable opens automatically truncate incomplete or checksum-failing trailing writes left by power loss while rejecting mid-file corruption. New file creation and compaction renames `fsync` the parent directory on Unix.
- **Atomic multi-key batches & CAS**: `WriteBatch` commits multiple `set`/`delete` operations in a single checksummed frame and single `sync_data()`, with optional `expect_version` preconditions. Single-key optimistic concurrency is supported via `set_if_version`, `delete_if_version`, and `compare_and_swap`.
- **Concurrent readers (`Send + Sync`)**: `Engine` can be shared across threads via `Arc<Engine>`; reads perform lock-free positional I/O while writes are serialized internally.
- **File locking, `0600` mode & `O_NOFOLLOW`**: Built-in OS advisory locking (`File::try_lock` / `try_lock_shared`), owner-only `0600` creation permissions on Unix, and symlink refusal (`O_NOFOLLOW`), configurable via `OpenOptions`.

## On-disk format (v2)

Each database file begins with a fixed 8-byte header followed by a stream of CRC-32-checksummed frames:

```text
File header (8 bytes):
+--------------+---------+----------+
| magic        | version | reserved |
| "DBKV" (4 B) | 2 (1 B) | 0 (3 B)  |
+--------------+---------+----------+

Frame stream (starting at byte offset 8):
+-----------+---------------+---------------------+---------------+
| frame_tag | payload_len   | payload             | crc32         |
| 1 B       | 4 B (u32 LE)  | payload_len B       | 4 B (u32 LE)  |
+-----------+---------------+---------------------+---------------+
```

- `crc32`: IEEE 802.3 CRC-32 computed over `[frame_tag || payload_len || payload]`.
- `frame_tag = 0x01` (`Set`): `[version: u64 LE][key_len: u32 LE][val_len: u32 LE][key][value]`
- `frame_tag = 0x02` (`Delete`): `[key_len: u32 LE][key]`
- `frame_tag = 0x03` (`Batch`): `[op_count: u32 LE]` followed by `op_count` sub-ops (`0x01` Set / `0x02` Delete).

## Build & Install

Compile a standalone native executable (`target/release/db`) with no runtime dependencies:

```bash
cargo build --release -p db-cli
```

Copy `target/release/db` anywhere on your `PATH`, or install it directly with:

```bash
cargo install --path crates/cli
```

## Usage

Once `db` is built/installed (or invoke `./target/release/db` directly):

```bash
db set user:1 alice
db set user:2 bob
db get user:1
db keys user:
db stats
db compact
db delete user:1

# Use a custom database file (defaults to ./data.db; -p / --path=<file> also supported)
db --path /tmp/test.db set k v
db --path /tmp/test.db get k
```

If you prefer running from source during development without installing, feel free to use Cargo directly as well (e.g. `cargo run -p db-cli -- get name`).

`get`, `keys`, and `stats` open the database file read-only (never creating missing files). `del` is an alias for `delete`. Pass `--` to end option parsing before literal keys/values (e.g. `db get -- --help`).

Exit codes:
- `0` — success
- `1` — key not found (`get`, prints `not found` to stderr)
- `2` — invalid arguments or I/O/format/corruption/lock error (including missing database file on `get`)

## Tests

```bash
cargo test
```

## License

MIT — see [LICENSE](LICENSE).
