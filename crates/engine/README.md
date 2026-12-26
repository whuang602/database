# db-engine

Indexed, doubly-checksummed, append-only key-value storage engine (Format v2) written in pure Rust `std` with zero external dependencies and `#![forbid(unsafe_code)]`.

## Capabilities

- **In-memory `BTreeMap` offset index**: `O(log N)` in-memory lookups followed by `O(1)` positional reads (`get`, `get_versioned`) and lexicographically ordered prefix scans (`keys`, `keys_with_prefix`, `scan_prefix`, `scan_prefix_versioned`).
- **Online log compaction**: `Engine::compact()` rewrites only live keys (plus an optional `VersionFloor` frame when needed to prevent version reuse across restarts) into a unique temp file, syncs, atomically replaces the target file, syncs the parent directory on Unix, and swaps handles (lock-free for in-flight readers on Unix; briefly serialized on non-Unix platforms). On Unix, compaction preserves the existing file's permission bits; when opened with `no_follow(false)`, compaction resolves and replaces the symlink target without destroying the symlink.
- **Doubly-checksummed frames & crash recovery**: Every frame carries both a `header_crc32` (protecting `frame_tag` and `payload_len`) and a trailing `payload_crc32` (IEEE 802.3 CRC-32). Writable opens automatically truncate incomplete or checksum-failing trailing writes left by power loss while rejecting mid-file and frame-header corruption. New file creation and compaction renames `fsync` the parent directory on Unix.
- **Atomic multi-key batches & CAS**: `WriteBatch` commits multiple `set`/`delete` operations in a single checksummed frame and single `sync_data()`, with optional `expect_version` preconditions (`Error::VersionConflict` on mismatch). Single-key optimistic concurrency is supported via `set_if_version`, `delete_if_version`, and `compare_and_swap`.
- **Concurrent readers (`Send + Sync`)**: `Engine` can be shared across threads via `Arc<Engine>`. On Unix, reads perform lock-free positional `pread` I/O outside any lock while writes are serialized internally; on non-Unix platforms (including Windows), file cursor I/O is serialized behind an internal mutex.
- **Built-in OS file locking, `0600` mode & `O_NOFOLLOW`**: OS file locking (`File::try_lock` / `File::try_lock_shared`; advisory on Unix, mandatory on Windows), owner-only `0600` creation permissions on Unix, and symlink refusal (`O_NOFOLLOW`), all configurable via `OpenOptions`.

## On-disk format (v2)

Every database file begins with a fixed 8-byte header at offset `0`, followed by a sequential stream of doubly-checksummed CRC-32 frames:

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

- `header_crc32`: IEEE 802.3 CRC-32 computed over `[frame_tag || payload_len]`. Validated **before** `payload_len` is trusted so a mid-file bit-flip in `payload_len` is always rejected as `Error::CorruptRecord` and can never masquerade as a truncated torn tail.
- `payload_crc32`: IEEE 802.3 CRC-32 computed over `[frame_tag || payload_len || header_crc32 || payload]`.
- Frame types:
  - `frame_tag = 0x01` (`Set`): `[version: u64 LE][key_len: u32 LE][val_len: u32 LE][key][value]` (`version >= 1`).
  - `frame_tag = 0x02` (`Delete`): `[key_len: u32 LE][key]`.
  - `frame_tag = 0x03` (`Batch`): `[op_count: u32 LE]` (`op_count >= 1`) followed by `op_count` sub-operations:
    - `0x01` (`Set`): `[0x01][version: u64 LE][key_len: u32 LE][val_len: u32 LE][key][value]`
    - `0x02` (`Delete`): `[0x02][key_len: u32 LE][key]`
  - `frame_tag = 0x04` (`VersionFloor`): `[next_version: u64 LE]` (`next_version >= 1`). Emitted at the end of `Engine::compact()` whenever `next_version > max_live_version + 1` so monotonic key versions never regress (preventing CAS ABA reuse) across delete + compact + reopen cycles.

## Crash recovery semantics

During `OpenOptions::open` (and `Engine::open` / `Engine::open_read_only`), the engine validates the 8-byte file header and scans every frame sequentially, streaming value bytes through a fixed stack buffer to avoid allocating memory for untrusted lengths:

- **Recoverable torn tail** (only at EOF):
  - All-zero trailing bytes (`0x00` followed exclusively by `0x00` to EOF, e.g. power-loss zero-filled block allocations).
  - Fewer than 9 remaining bytes starting with a known frame tag (`0x01`–`0x04`).
  - Valid `header_crc32` where `9 + payload_len + 4 > remaining` (truncated payload or trailing checksum).
  - Valid `header_crc32` where `9 + payload_len + 4 == remaining` and `payload_crc32` fails.
- **Hard corruption (`Error::CorruptRecord`, never truncated)**:
  - Any `header_crc32` mismatch (regardless of position in the file).
  - Any unknown frame tag, or `0x00` followed by non-zero bytes.
  - Any `payload_crc32` mismatch on a non-final frame (`9 + payload_len + 4 < remaining`).
  - Any structurally invalid payload whose CRCs match (e.g. `version == 0`, `op_count == 0`, unknown batch sub-op tag, trailing payload bytes).
- **Recovery policy (`OpenOptions::recover_torn_tail`)**:
  - Writable opens default to `true`: truncate the file at the torn-tail offset, call `sync_data()`, and record the byte count in `Stats::recovered_bytes`.
  - Read-only opens default to `false`: return `Error::CorruptRecord` without modifying disk. Passing `recover_torn_tail(true)` with `read_only(true)` ignores the torn tail in memory without modifying disk.
- **Failed write rollback**: If an append write or `sync_data()` fails, the engine truncates EOF back to the pre-write length. If that rollback truncation also fails, the handle is marked tail-corrupted and refuses further appends until reopened or compacted.

## Concurrency & OS locking semantics

- **Thread safety (`Send + Sync`)**: Share an `Arc<Engine>` freely across threads. All mutations (`set`, `delete`, `write_batch`, CAS, `compact`) serialize on an internal write mutex while readers never acquire the write mutex.
- **Unix**:
  - Reads briefly acquire a shared `RwLock` on the in-memory index, clone `Arc<File>`, drop the lock, and execute lock-free positional `pread` (`FileExt::read_at`).
  - `Engine::compact()` acquires the exclusive OS lock on the new temp inode *before* `fs::rename`, swaps in-memory state immediately after rename, and then `fsync`s the parent directory. In-flight readers finish cleanly on the unlinked old inode without blocking.
  - OS file locks (`File::try_lock` / `File::try_lock_shared`) are **advisory**; multiple read-only handles share the lock concurrently, while a writable handle requires exclusive access. `OpenOptions::lock(false)` opts out of locking.
- **Windows / non-Unix**:
  - Writable files open with `.read(true).write(true).create(true)` (without `.append(true)`) so `File::set_len()` works for torn-tail recovery and rollback.
  - All file cursor I/O (`seek` + `read`, `seek(End(0))` + `write_all` + `sync_data`, `set_len`) is serialized behind an internal mutex, and readers hold the shared state lock across reads.
  - `Engine::compact()` closes the temp handle, acquires the exclusive state lock (ensuring zero open reader handles), drops the old file handle (releasing its Windows handle and lock), renames over the target path, and re-opens and re-locks the compacted file.
  - OS file locks (`LockFileEx`) are **mandatory**: other handles cannot read or write a file locked exclusively even with `lock(false)`.

## Usage

```rust
use db_engine::{CasOutcome, Engine, OpenOptions, WriteBatch};

fn main() -> db_engine::Result<()> {
    // Open (or create with 0600 permissions on Unix) and acquire an exclusive OS lock.
    let engine = Engine::open("data.db")?;

    // Basic key-value and versioned writes.
    engine.set(b"user:1", b"alice")?;
    let v2 = engine.set_versioned(b"user:2", b"bob")?;

    // Point lookups and ordered prefix scans.
    assert_eq!(engine.get(b"user:1")?, Some(b"alice".to_vec()));
    let users = engine.scan_prefix(b"user:")?;
    assert_eq!(users.len(), 2);

    // Optimistic concurrency (CAS).
    match engine.set_if_version(b"user:2", Some(v2), b"robert")? {
        CasOutcome::Applied { version } => assert!(version.unwrap() > v2),
        CasOutcome::Conflict { .. } => unreachable!(),
    }

    // Atomic multi-key batch with version precondition.
    let v1 = engine.get_versioned(b"user:1")?.unwrap().version;
    let mut batch = WriteBatch::new();
    batch
        .expect_version(b"user:1", Some(v1))
        .set(b"user:1", b"alice-v2")
        .set(b"audit:1", b"updated user:1")
        .delete(b"user:2");
    engine.write_batch(&batch)?;

    // Inspect metrics and reclaim dead bytes online.
    let stats = engine.stats();
    if stats.dead_bytes > 0 {
        let report = engine.compact()?;
        assert!(report.bytes_after <= report.bytes_before);
    }
    drop(engine);

    // Read-only open with custom options (shared lock, never creates missing files).
    let ro = OpenOptions::new().read_only(true).open("data.db")?;
    assert_eq!(ro.get(b"user:1")?, Some(b"alice-v2".to_vec()));
    Ok(())
}
```

## License

MIT — see [../../LICENSE](../../LICENSE).
