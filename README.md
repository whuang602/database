# database

A standalone local key-value database written in Rust (`std` only, zero external crates, `#![forbid(unsafe_code)]`).

## Workspace layout

- `crates/engine` (`db-engine`) — indexed, checksummed, append-only key-value storage engine.
- `crates/cli` (`db-cli`, binary `db`) — command-line interface built on `db-engine`.

## Capabilities

- **In-memory `BTreeMap` offset index**: `O(log N)` in-memory lookups followed by `O(1)` positional reads (`get`, `get_versioned`) and ordered prefix scans (`keys`, `keys_with_prefix`, `scan_prefix`, `scan_prefix_versioned`).
- **Online log compaction**: `Engine::compact()` rewrites only live keys (plus an optional `VersionFloor` frame when needed to prevent version reuse across restarts) into a temp file, syncs, atomically replaces the target file, syncs the parent directory on Unix, and swaps handles (lock-free for in-flight readers on Unix; briefly serialized on non-Unix platforms).
- **Checksums & crash recovery**: Every frame carries both a `header_crc32` (protecting `frame_tag` and `payload_len`) and a trailing `payload_crc32` (IEEE 802.3 CRC-32). Writable opens automatically truncate incomplete or checksum-failing trailing writes left by power loss while rejecting mid-file and frame-header corruption. New file creation and compaction renames `fsync` the parent directory on Unix.
- **Atomic multi-key batches & CAS**: `WriteBatch` commits multiple `set`/`delete` operations in a single checksummed frame and single `sync_data()`, with optional `expect_version` preconditions. Single-key optimistic concurrency is supported via `set_if_version`, `delete_if_version`, and `compare_and_swap`.
- **Concurrent readers (`Send + Sync`)**: `Engine` can be shared across threads via `Arc<Engine>`. On Unix, reads perform lock-free positional `pread` I/O while writes are serialized internally; on non-Unix platforms (including Windows), file I/O is serialized behind an internal mutex.
- **File locking, `0600` mode & `O_NOFOLLOW`**: Built-in OS file locking (`File::try_lock` / `try_lock_shared`; advisory on Unix, mandatory on Windows), owner-only `0600` creation permissions on Unix (compaction preserves existing file permissions), and symlink refusal (`O_NOFOLLOW`), configurable via `OpenOptions`.

## On-disk format (v2)

Each database file begins with a fixed 8-byte header followed by a stream of doubly-checksummed CRC-32 frames:

```text
File header (8 bytes):
+--------------+---------+----------+
| magic        | version | reserved |
| "DBKV" (4 B) | 2 (1 B) | 0 (3 B)  |
+--------------+---------+----------+

Frame stream (starting at byte offset 8):
+-----------+---------------+----------------+---------------------+---------------+
| frame_tag | payload_len   | header_crc32   | payload             | payload_crc32 |
| 1 B       | 4 B (u32 LE)  | 4 B (u32 LE)   | payload_len B       | 4 B (u32 LE)  |
+-----------+---------------+----------------+---------------------+---------------+
```

- `header_crc32`: IEEE 802.3 CRC-32 computed over `[frame_tag || payload_len]`. Validated before `payload_len` is trusted so mid-file length corruption is always rejected as `CorruptRecord`.
- `payload_crc32`: IEEE 802.3 CRC-32 computed over `[frame_tag || payload_len || header_crc32 || payload]`.
- `frame_tag = 0x01` (`Set`): `[version: u64 LE][key_len: u32 LE][val_len: u32 LE][key][value]`
- `frame_tag = 0x02` (`Delete`): `[key_len: u32 LE][key]`
- `frame_tag = 0x03` (`Batch`): `[op_count: u32 LE]` followed by `op_count` sub-ops (`0x01` Set / `0x02` Delete).
- `frame_tag = 0x04` (`VersionFloor`): `[next_version: u64 LE]` — emitted by compaction when `next_version > max_live_version + 1` to preserve version monotonicity across deletes, compaction, and restarts.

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
- `2` — invalid arguments or I/O/format/corruption/lock error (including missing database file on `get`, `keys`, and `stats`)

## Tests

```bash
cargo test
```

## License

MIT — see [LICENSE](LICENSE).
