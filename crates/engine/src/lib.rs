#![forbid(unsafe_code)]
//! Append-only key-value storage engine (Format v2, pure `std`, zero `unsafe`).
//!
//! Every database file begins with an 8-byte format header (`DBKV`, version `2`,
//! and three reserved zero bytes) followed by sequential doubly-checksummed
//! IEEE CRC-32 frames (`Set`, `Delete`, atomic multi-key `Batch`, and
//! compaction `VersionFloor` frames).
//!
//! # Key properties
//! - **`O(log N)` in-memory lookups + `O(1)` positional I/O & ordered prefix
//!   scans**: Opening a database builds an in-memory `BTreeMap` mapping each
//!   live key to its exact value offset, byte length, and monotonically
//!   increasing version.
//! - **Crash safety**: Every frame protects its header (`header_crc32`) and
//!   payload (`payload_crc32`) with IEEE CRC-32 checksums. Writable opens
//!   automatically truncate incomplete or checksum-failing trailing writes left
//!   by power loss while rejecting mid-file and frame-header corruption. New
//!   file creation and compaction renames `fsync` the parent directory on Unix.
//! - **Atomic batches & optimistic concurrency (CAS)**: Multi-key [`WriteBatch`]
//!   commits land in a single checksummed frame and single `sync_data()`, with
//!   optional key-version preconditions. Single-key CAS (`set_if_version`,
//!   `delete_if_version`, `compare_and_swap`) prevents stale writers from
//!   clobbering newer updates.
//! - **Online compaction**: [`Engine::compact`] rewrites only live keys (plus a
//!   `VersionFloor` frame when needed to prevent version reuse across restarts)
//!   into a temp file, syncs, atomically replaces the target file, syncs the
//!   parent directory, and swaps the active handle (lock-free for in-flight
//!   readers on Unix; briefly serialized on non-Unix platforms).
//! - **Concurrent readers (`Send + Sync`)**: On Unix, reads acquire a brief
//!   shared lock on the index and perform lock-free positional `pread` I/O
//!   outside any lock. On non-Unix platforms (including Windows), file I/O is
//!   serialized internally behind a mutex.
//! - **Built-in file locking, `0600` permissions, and `O_NOFOLLOW`**: OS file
//!   locking (advisory on Unix, mandatory on Windows), owner-only `0600`
//!   creation permissions on Unix, and symlink refusal (`O_NOFOLLOW`) managed
//!   directly on the opened file descriptor with zero path-reopen TOCTOU.

mod crc32;
pub mod error;
mod record;

use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub use crate::error::{Error, Result};
use crate::record::{
    BatchEncodeOp, EncodedBatchApplied, FILE_HEADER, FILE_HEADER_LEN, FrameScan, ScannedOp,
    VERSION_FLOOR_FRAME_BYTES, encode_batch, encode_delete, encode_set, encode_version_floor,
    read_file_header, scan_frame,
};

/// Default Unix file permissions for newly created database files (`rw-------`).
#[cfg(unix)]
const DEFAULT_UNIX_MODE: u32 = 0o600;

/// Maximum attempts to allocate a unique compaction temp file on `AlreadyExists`.
const MAX_TEMP_FILE_ATTEMPTS: usize = 64;

/// A stored value along with its monotonically increasing key version (`>= 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedValue {
    pub value: Vec<u8>,
    pub version: u64,
}

/// Outcome of a conditional (compare-and-swap or version-checked) write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    /// The mutation was committed. `version` is `Some(v)` for a `Set` and
    /// `None` for a `Delete`.
    Applied { version: Option<u64> },
    /// The key's current version or value did not match the expected
    /// precondition; no write occurred.
    Conflict { current_version: Option<u64> },
}

/// Summary of space reclaimed by [`Engine::compact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionReport {
    /// Number of live keys preserved in the compacted file.
    pub live_keys: usize,
    /// Total file size in bytes before compaction.
    pub bytes_before: u64,
    /// Total file size in bytes after compaction.
    pub bytes_after: u64,
}

/// Snapshot of storage metrics for an open [`Engine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Number of live (non-deleted) keys currently indexed.
    pub live_keys: usize,
    /// Current size of the active database file in bytes.
    pub file_bytes: u64,
    /// Estimated byte size of the file after compaction (header + live records
    /// + optional version floor).
    pub live_bytes: u64,
    /// Estimated reclaimable dead/obsolete bytes (`file_bytes.saturating_sub(live_bytes)`).
    pub dead_bytes: u64,
    /// Number of torn trailing bytes recovered during [`Engine::open`]
    /// (truncated on writable opens; skipped in memory on read-only opens with
    /// `recover_torn_tail(true)`).
    pub recovered_bytes: u64,
}

/// A batch of mutations to apply atomically in a single checksummed frame and
/// single `sync_data()` call.
#[derive(Debug, Default, Clone)]
pub struct WriteBatch {
    ops: Vec<BatchOp>,
    preconditions: Vec<VersionPrecondition>,
}

#[derive(Debug, Clone)]
enum BatchOp {
    Set { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

#[derive(Debug, Clone)]
struct VersionPrecondition {
    key: Vec<u8>,
    expected_version: Option<u64>,
}

impl WriteBatch {
    /// Creates an empty [`WriteBatch`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a `Set` operation to the batch.
    pub fn set(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(BatchOp::Set {
            key: key.into(),
            value: value.into(),
        });
        self
    }

    /// Adds a `Delete` tombstone operation to the batch.
    pub fn delete(&mut self, key: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(BatchOp::Delete { key: key.into() });
        self
    }

    /// Adds an optimistic-concurrency precondition requiring `key` to currently
    /// have `expected_version` (`None` means the key must not exist).
    ///
    /// If any precondition fails when committing via [`Engine::write_batch`],
    /// the entire batch is rejected with [`Error::VersionConflict`] and nothing
    /// is written to disk.
    pub fn expect_version(
        &mut self,
        key: impl Into<Vec<u8>>,
        expected_version: Option<u64>,
    ) -> &mut Self {
        self.preconditions.push(VersionPrecondition {
            key: key.into(),
            expected_version,
        });
        self
    }

    /// Returns the number of queued mutation operations in this batch.
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Returns `true` if no mutations have been added to this batch.
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// Configuration builder for opening a database [`Engine`].
#[derive(Debug, Clone, Copy)]
pub struct OpenOptions {
    read_only: bool,
    lock: bool,
    no_follow: bool,
    recover_torn_tail: Option<bool>,
    #[cfg(unix)]
    mode: u32,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenOptions {
    /// Creates default open options:
    /// - Writable (creates the file if missing)
    /// - OS file locking enabled (`try_lock` exclusive for rw, shared for ro;
    ///   advisory on Unix, mandatory on Windows)
    /// - Symlink rejection (`O_NOFOLLOW`) enabled
    /// - Torn-tail recovery enabled for writable opens, disabled for read-only opens
    /// - Unix creation mode `0o600` (owner read/write only)
    pub fn new() -> Self {
        Self {
            read_only: false,
            lock: true,
            no_follow: true,
            recover_torn_tail: None,
            #[cfg(unix)]
            mode: DEFAULT_UNIX_MODE,
        }
    }

    /// Opens the database in read-only mode without creating missing files.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Enables or disables OS file locking (`File::try_lock` /
    /// `File::try_lock_shared`) on the opened file descriptor (advisory on
    /// Unix, mandatory on Windows).
    pub fn lock(mut self, lock: bool) -> Self {
        self.lock = lock;
        self
    }

    /// Enables or disables refusing symlinks (`O_NOFOLLOW` on Unix).
    pub fn no_follow(mut self, no_follow: bool) -> Self {
        self.no_follow = no_follow;
        self
    }

    /// Controls handling of an incomplete or checksum-failing trailing write at
    /// EOF during open.
    ///
    /// - For writable opens, defaults to `true` (truncates the torn tail and
    ///   syncs). Setting `false` fails with [`Error::CorruptRecord`] instead.
    /// - For read-only opens, defaults to `false` (returns [`Error::CorruptRecord`]).
    ///   Setting `true` ignores the torn tail in memory without modifying disk.
    pub fn recover_torn_tail(mut self, recover: bool) -> Self {
        self.recover_torn_tail = Some(recover);
        self
    }

    /// Sets the Unix permission bits used when creating a new database file
    /// (default: `0o600`). Compaction preserves the existing file's permissions.
    #[cfg(unix)]
    pub fn mode(mut self, mode: u32) -> Self {
        self.mode = mode;
        self
    }

    /// Opens (or creates, unless `read_only(true)`) the database at `path`.
    pub fn open(self, path: impl AsRef<Path>) -> Result<Engine> {
        let path = path.as_ref().to_path_buf();
        let writable = !self.read_only;
        let recover_torn = self.recover_torn_tail.unwrap_or(writable);

        let file = open_db_file(&path, writable, self.no_follow, self.unix_mode())?;

        if self.lock {
            let lock_res = if writable {
                file.try_lock()
            } else {
                file.try_lock_shared()
            };
            match lock_res {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Err(Error::Locked),
                Err(TryLockError::Error(err)) => return Err(Error::Io(err)),
            }

            // Guard against a race where another process atomically replaced
            // `path` (e.g. via compaction rename) between `open()` and `try_lock()`.
            verify_same_inode(&file, &path, self.no_follow)?;
        }

        #[cfg(not(unix))]
        let io_read_lock = Mutex::new(());

        let initial_len = file.metadata()?.len();
        let newly_initialized = writable && initial_len == 0;
        if newly_initialized {
            if let Err(err) = write_and_sync(
                &file,
                &FILE_HEADER,
                #[cfg(not(unix))]
                &io_read_lock,
            ) {
                let _ = truncate_file(
                    &file,
                    0,
                    #[cfg(not(unix))]
                    &io_read_lock,
                );
                return Err(Error::Io(err));
            }
            sync_parent_dir(&path)?;
        }

        let file_arc = Arc::new(file);
        let mut index: BTreeMap<Vec<u8>, IndexEntry> = BTreeMap::new();
        let mut live_data_bytes: u64 = 0;
        let mut next_version: u64 = 1;
        let mut valid_len: u64 = FILE_HEADER_LEN as u64;
        let mut recovered_bytes: u64 = 0;

        if !newly_initialized {
            let mut header_reader = make_reader(
                &file_arc,
                0,
                #[cfg(not(unix))]
                &io_read_lock,
            );
            read_file_header(&mut header_reader)?;

            let mut reader = BufReader::new(make_reader(
                &file_arc,
                FILE_HEADER_LEN as u64,
                #[cfg(not(unix))]
                &io_read_lock,
            ));
            let mut offset = FILE_HEADER_LEN as u64;

            while offset < initial_len {
                let remaining = initial_len - offset;
                match scan_frame(&mut reader, offset, remaining)? {
                    FrameScan::Eof => break,
                    FrameScan::Frame { ops, bytes_read } => {
                        for op in ops {
                            match op {
                                ScannedOp::Set {
                                    key,
                                    val_offset,
                                    val_len,
                                    version,
                                    live_frame_bytes,
                                } => {
                                    next_version = next_version.max(version.saturating_add(1));
                                    let entry = IndexEntry {
                                        val_offset,
                                        val_len,
                                        version,
                                        live_frame_bytes,
                                    };
                                    apply_index_set(&mut index, &mut live_data_bytes, key, entry);
                                }
                                ScannedOp::Delete { key } => {
                                    apply_index_delete(&mut index, &mut live_data_bytes, &key);
                                }
                                ScannedOp::VersionFloor {
                                    next_version: floor,
                                } => {
                                    next_version = next_version.max(floor);
                                }
                            }
                        }
                        offset += bytes_read;
                        valid_len = offset;
                    }
                    FrameScan::TornTail { detail } => {
                        if !recover_torn {
                            return Err(Error::CorruptRecord { offset, detail });
                        }
                        recovered_bytes = initial_len - offset;
                        if writable {
                            truncate_file(
                                &file_arc,
                                offset,
                                #[cfg(not(unix))]
                                &io_read_lock,
                            )?;
                            file_arc.sync_data()?;
                        }
                        valid_len = offset;
                        break;
                    }
                }
            }
        }

        let state = EngineState {
            #[cfg(unix)]
            file: file_arc,
            #[cfg(not(unix))]
            file: Some(file_arc),
            file_len: valid_len,
            index,
            live_data_bytes,
            next_version,
            tail_corrupted: false,
        };

        Ok(Engine {
            path,
            writable,
            write_lock: Mutex::new(()),
            state: RwLock::new(state),
            options: self,
            recovered_bytes,
            #[cfg(not(unix))]
            io_read_lock,
        })
    }

    #[cfg(unix)]
    fn unix_mode(&self) -> u32 {
        self.mode
    }

    #[cfg(not(unix))]
    fn unix_mode(&self) -> u32 {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IndexEntry {
    val_offset: u64,
    val_len: u32,
    version: u64,
    live_frame_bytes: u64,
}

#[derive(Debug)]
struct EngineState {
    #[cfg(unix)]
    file: Arc<File>,
    #[cfg(not(unix))]
    file: Option<Arc<File>>,
    file_len: u64,
    index: BTreeMap<Vec<u8>, IndexEntry>,
    live_data_bytes: u64,
    next_version: u64,
    /// Set if a write failed AND its `set_len(pre_len)` rollback also failed.
    /// Prevents subsequent appends from landing after un-rolled-back garbage.
    tail_corrupted: bool,
}

impl EngineState {
    fn apply_set(&mut self, key: Vec<u8>, entry: IndexEntry) {
        apply_index_set(&mut self.index, &mut self.live_data_bytes, key, entry);
    }

    fn apply_delete(&mut self, key: &[u8]) {
        apply_index_delete(&mut self.index, &mut self.live_data_bytes, key);
    }

    #[cfg(unix)]
    fn file_clone(&self) -> Result<Arc<File>> {
        Ok(Arc::clone(&self.file))
    }

    #[cfg(not(unix))]
    fn file_clone(&self) -> Result<Arc<File>> {
        self.file.as_ref().map(Arc::clone).ok_or_else(|| {
            Error::Io(io::Error::other(
                "database file handle is closed after a failed compaction recovery",
            ))
        })
    }

    #[cfg(not(unix))]
    fn file_ref(&self) -> Result<&File> {
        self.file.as_deref().ok_or_else(|| {
            Error::Io(io::Error::other(
                "database file handle is closed after a failed compaction recovery",
            ))
        })
    }
}

/// Thread-safe (`Send + Sync`) handle to a local append-only key-value database file.
#[derive(Debug)]
pub struct Engine {
    path: PathBuf,
    writable: bool,
    /// Serializes all mutations (`set`, `delete`, `write_batch`, CAS, `compact`).
    /// Lock order invariant: `write_lock` -> `state` -> `io_read_lock` (non-Unix).
    /// Readers only acquire `state.read()` (and `io_read_lock` on non-Unix) and
    /// never acquire `write_lock`.
    write_lock: Mutex<()>,
    state: RwLock<EngineState>,
    options: OpenOptions,
    recovered_bytes: u64,
    /// Serializes all file cursor I/O (`seek`+`read`, `seek`+`write`+`sync`,
    /// `set_len`) on non-Unix platforms where `pread` and `O_APPEND` truncation
    /// semantics are unavailable.
    #[cfg(not(unix))]
    io_read_lock: Mutex<()>,
}

impl Engine {
    /// Opens an existing database file for reading and appending, or creates and
    /// initializes a new one at `path` using default [`OpenOptions`]
    /// (exclusive OS lock — advisory on Unix, mandatory on Windows — `0600`
    /// mode on Unix, `O_NOFOLLOW`, torn-tail crash recovery).
    ///
    /// Existing non-empty files have their 8-byte header and frame checksums
    /// validated before any write is permitted. Parent directories are not
    /// created automatically.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        OpenOptions::new().open(path)
    }

    /// Opens an existing database file in read-only mode without creating it.
    ///
    /// Validates the 8-byte header and frame checksums on open and acquires a
    /// shared OS lock (advisory on Unix, mandatory on Windows). Calling write
    /// methods on a read-only handle returns [`Error::ReadOnly`].
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        OpenOptions::new().read_only(true).open(path)
    }

    /// Opens a database with custom [`OpenOptions`].
    pub fn open_with_options(path: impl AsRef<Path>, options: OpenOptions) -> Result<Self> {
        options.open(path)
    }

    /// Returns the filesystem path the database handle was opened with.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the number of live keys currently stored in the database.
    pub fn len(&self) -> usize {
        self.read_state().index.len()
    }

    /// Returns `true` if the database currently holds no live keys.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns storage and compaction metrics for this database.
    pub fn stats(&self) -> Stats {
        let state = self.read_state();
        let floor_bytes = if needs_version_floor(&state.index, state.next_version) {
            VERSION_FLOOR_FRAME_BYTES
        } else {
            0
        };
        let live_bytes = FILE_HEADER_LEN as u64 + state.live_data_bytes + floor_bytes;
        Stats {
            live_keys: state.index.len(),
            file_bytes: state.file_len,
            live_bytes,
            dead_bytes: state.file_len.saturating_sub(live_bytes),
            recovered_bytes: self.recovered_bytes,
        }
    }

    /// Returns `true` if `key` currently exists in the database (pure in-memory lookup).
    pub fn contains_key(&self, key: &[u8]) -> bool {
        self.read_state().index.contains_key(key)
    }

    /// Returns the latest value for `key`, or `None` if never set or deleted.
    ///
    /// Performs an `O(log N)` in-memory index lookup followed by a single
    /// `O(1)` positional read (lock-free `pread` outside any lock on Unix;
    /// mutex-serialized on non-Unix platforms).
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.get_versioned(key)?.map(|v| v.value))
    }

    /// Returns the latest value and monotonically increasing version for `key`.
    pub fn get_versioned(&self, key: &[u8]) -> Result<Option<VersionedValue>> {
        #[cfg(unix)]
        {
            let (file, entry) = {
                let state = self.read_state();
                let Some(&entry) = state.index.get(key) else {
                    return Ok(None);
                };
                (state.file_clone()?, entry)
            };

            let value = self.read_value_at(&file, entry)?;
            Ok(Some(VersionedValue {
                value,
                version: entry.version,
            }))
        }

        #[cfg(not(unix))]
        {
            let state = self.read_state();
            let Some(&entry) = state.index.get(key) else {
                return Ok(None);
            };
            let value = self.read_value_at(state.file_ref()?, entry)?;
            Ok(Some(VersionedValue {
                value,
                version: entry.version,
            }))
        }
    }

    /// Returns all live keys in lexicographical byte order (pure in-memory).
    pub fn keys(&self) -> Vec<Vec<u8>> {
        self.read_state().index.keys().cloned().collect()
    }

    /// Returns all live keys starting with `prefix` in lexicographical byte
    /// order (pure in-memory).
    pub fn keys_with_prefix(&self, prefix: &[u8]) -> Vec<Vec<u8>> {
        let state = self.read_state();
        prefix_range(&state.index, prefix)
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Returns a point-in-time consistent snapshot of all `(key, value)` pairs
    /// whose keys start with `prefix`, ordered lexicographically by key.
    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let versioned = self.scan_prefix_versioned(prefix)?;
        Ok(versioned.into_iter().map(|(k, v)| (k, v.value)).collect())
    }

    /// Returns a point-in-time consistent snapshot of all `(key, VersionedValue)`
    /// pairs whose keys start with `prefix`, ordered lexicographically by key.
    pub fn scan_prefix_versioned(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, VersionedValue)>> {
        #[cfg(unix)]
        {
            let (file, entries): (Arc<File>, Vec<(Vec<u8>, IndexEntry)>) = {
                let state = self.read_state();
                let file = state.file_clone()?;
                let entries = prefix_range(&state.index, prefix)
                    .map(|(k, &e)| (k.clone(), e))
                    .collect();
                (file, entries)
            };

            let mut out = Vec::with_capacity(entries.len());
            for (key, entry) in entries {
                let value = self.read_value_at(&file, entry)?;
                out.push((
                    key,
                    VersionedValue {
                        value,
                        version: entry.version,
                    },
                ));
            }
            Ok(out)
        }

        #[cfg(not(unix))]
        {
            let state = self.read_state();
            let file = state.file_ref()?;
            let mut out = Vec::new();
            for (key, &entry) in prefix_range(&state.index, prefix) {
                let value = self.read_value_at(file, entry)?;
                out.push((
                    key.clone(),
                    VersionedValue {
                        value,
                        version: entry.version,
                    },
                ));
            }
            Ok(out)
        }
    }

    /// Persists `key -> value` by appending a CRC-32-checksummed `Set` frame.
    pub fn set(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.set_versioned(key, value)?;
        Ok(())
    }

    /// Persists `key -> value` and returns the newly assigned monotonic version.
    pub fn set_versioned(&self, key: &[u8], value: &[u8]) -> Result<u64> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let _guard = self.lock_writer();
        self.append_set_locked(key, value)
    }

    /// Logically removes `key` by appending a CRC-32-checksummed `Delete`
    /// tombstone frame.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let _guard = self.lock_writer();
        self.append_delete_locked(key)
    }

    /// Atomically commits all operations in `batch` as a single CRC-32-checksummed
    /// frame with a single `sync_data()`.
    ///
    /// If any [`WriteBatch::expect_version`] precondition fails, returns
    /// [`Error::VersionConflict`] without writing to disk.
    pub fn write_batch(&self, batch: &WriteBatch) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let _guard = self.lock_writer();

        let (file, pre_len, mut next_ver) = {
            let state = self.read_state();
            if state.tail_corrupted {
                return Err(tail_corrupted_error());
            }
            for pre in &batch.preconditions {
                let actual = state.index.get(&pre.key).map(|e| e.version);
                if actual != pre.expected_version {
                    return Err(Error::VersionConflict {
                        key: pre.key.clone(),
                        expected: pre.expected_version,
                        actual,
                    });
                }
            }
            if batch.ops.is_empty() {
                return Ok(());
            }
            (state.file_clone()?, state.file_len, state.next_version)
        };

        let mut encode_ops = Vec::with_capacity(batch.ops.len());
        for op in &batch.ops {
            match op {
                BatchOp::Set { key, value } => {
                    let version = next_ver;
                    next_ver = next_ver.checked_add(1).ok_or(Error::VersionExhausted)?;
                    encode_ops.push(BatchEncodeOp::Set {
                        key,
                        value,
                        version,
                    });
                }
                BatchOp::Delete { key } => {
                    encode_ops.push(BatchEncodeOp::Delete { key });
                }
            }
        }

        let encoded = encode_batch(&encode_ops)?;
        self.append_bytes_locked(&file, pre_len, &encoded.bytes)?;
        let new_len = pre_len + encoded.bytes.len() as u64;

        let mut state = self.write_state();
        for op in encoded.applied {
            match op {
                EncodedBatchApplied::Set {
                    key,
                    val_rel_offset,
                    val_len,
                    version,
                    live_frame_bytes,
                } => {
                    let entry = IndexEntry {
                        val_offset: pre_len + val_rel_offset,
                        val_len,
                        version,
                        live_frame_bytes,
                    };
                    state.apply_set(key, entry);
                }
                EncodedBatchApplied::Delete { key } => {
                    state.apply_delete(&key);
                }
            }
        }
        state.file_len = new_len;
        state.next_version = next_ver;

        Ok(())
    }

    /// Conditionally writes `key -> value` only if `key`'s current version equals
    /// `expected_version` (`None` means the key must not currently exist).
    pub fn set_if_version(
        &self,
        key: &[u8],
        expected_version: Option<u64>,
        value: &[u8],
    ) -> Result<CasOutcome> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let _guard = self.lock_writer();

        let current_version = self.read_state().index.get(key).map(|e| e.version);
        if current_version != expected_version {
            return Ok(CasOutcome::Conflict { current_version });
        }

        let version = self.append_set_locked(key, value)?;
        Ok(CasOutcome::Applied {
            version: Some(version),
        })
    }

    /// Conditionally deletes `key` only if `key` currently exists with version
    /// `expected_version`.
    pub fn delete_if_version(&self, key: &[u8], expected_version: u64) -> Result<CasOutcome> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let _guard = self.lock_writer();

        let current_version = self.read_state().index.get(key).map(|e| e.version);
        if current_version != Some(expected_version) {
            return Ok(CasOutcome::Conflict { current_version });
        }

        self.append_delete_locked(key)?;
        Ok(CasOutcome::Applied { version: None })
    }

    /// Value-based compare-and-swap: atomically replaces `key` with `new_value`
    /// (`Some(bytes)` to set, `None` to delete) only if its current stored value
    /// equals `expected_value` (`None` means the key must not currently exist).
    pub fn compare_and_swap(
        &self,
        key: &[u8],
        expected_value: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<CasOutcome> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let _guard = self.lock_writer();

        let (matched, current_entry) = {
            #[cfg(unix)]
            {
                let (file, current_entry) = {
                    let state = self.read_state();
                    (state.file_clone()?, state.index.get(key).copied())
                };
                let matched = match (current_entry, expected_value) {
                    (None, None) => true,
                    (Some(entry), Some(expected)) => {
                        if u64::from(entry.val_len) != expected.len() as u64 {
                            false
                        } else {
                            let actual = self.read_value_at(&file, entry)?;
                            actual.as_slice() == expected
                        }
                    }
                    _ => false,
                };
                (matched, current_entry)
            }

            #[cfg(not(unix))]
            {
                let state = self.read_state();
                let current_entry = state.index.get(key).copied();
                let matched = match (current_entry, expected_value) {
                    (None, None) => true,
                    (Some(entry), Some(expected)) => {
                        if u64::from(entry.val_len) != expected.len() as u64 {
                            false
                        } else {
                            let actual = self.read_value_at(state.file_ref()?, entry)?;
                            actual.as_slice() == expected
                        }
                    }
                    _ => false,
                };
                (matched, current_entry)
            }
        };

        if !matched {
            return Ok(CasOutcome::Conflict {
                current_version: current_entry.map(|e| e.version),
            });
        }

        match new_value {
            Some(val) => {
                let version = self.append_set_locked(key, val)?;
                Ok(CasOutcome::Applied {
                    version: Some(version),
                })
            }
            None => {
                if current_entry.is_some() {
                    self.append_delete_locked(key)?;
                }
                Ok(CasOutcome::Applied { version: None })
            }
        }
    }

    /// Rewrites only live keys (plus an optional `VersionFloor` frame when
    /// needed to prevent version reuse across restarts) into a new compacted
    /// database file in the target directory, syncs it, atomically replaces the
    /// target file, syncs the parent directory on Unix, and swaps the active
    /// handle (without blocking in-flight readers on Unix; briefly serialized
    /// on non-Unix platforms).
    pub fn compact(&self) -> Result<CompactionReport> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let _guard = self.lock_writer();
        self.compact_locked()
    }

    fn resolve_compaction_target(&self) -> Result<PathBuf> {
        if !self.options.no_follow {
            Ok(fs::canonicalize(&self.path)?)
        } else {
            Ok(self.path.clone())
        }
    }

    #[cfg(unix)]
    fn compact_locked(&self) -> Result<CompactionReport> {
        use std::os::unix::fs::PermissionsExt;

        let target_path = self.resolve_compaction_target()?;
        let (old_file, bytes_before, entries, next_version) = {
            let state = self.read_state();
            let entries: Vec<(Vec<u8>, IndexEntry)> =
                state.index.iter().map(|(k, &e)| (k.clone(), e)).collect();
            (
                state.file_clone()?,
                state.file_len,
                entries,
                state.next_version,
            )
        };

        let preserved_mode = old_file.metadata()?.permissions().mode() & 0o777;
        let (temp_path, temp_file) =
            create_compaction_temp_file(&target_path, self.options.no_follow, DEFAULT_UNIX_MODE)?;

        // Acquire the exclusive lock on the new inode BEFORE renaming it over
        // `target_path` so no competing process can ever observe an unlocked
        // inode at `target_path` across the atomic rename.
        if self.options.lock {
            match temp_file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    let _ = fs::remove_file(&temp_path);
                    return Err(Error::Locked);
                }
                Err(TryLockError::Error(err)) => {
                    let _ = fs::remove_file(&temp_path);
                    return Err(Error::Io(err));
                }
            }
        }

        let build_result: Result<(BTreeMap<Vec<u8>, IndexEntry>, u64, u64)> = (|| {
            let res = self.write_compacted_file(&temp_file, &entries, next_version, |entry| {
                self.read_value_at(&old_file, entry)
            })?;
            temp_file.set_permissions(fs::Permissions::from_mode(preserved_mode))?;
            Ok(res)
        })();

        let (new_index, bytes_after, new_live_data_bytes) = match build_result {
            Ok(res) => res,
            Err(err) => {
                let _ = fs::remove_file(&temp_path);
                return Err(err);
            }
        };

        if let Err(err) = fs::rename(&temp_path, &target_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(Error::Io(err));
        }

        // Swap in-memory state IMMEDIATELY after `fs::rename` succeeds so that
        // a failure in `sync_parent_dir` never drops `temp_file` (releasing the
        // lock on the live file) or leaves `Engine` writing to the unlinked old
        // inode.
        let live_keys = new_index.len();
        {
            let mut state = self.write_state();
            state.file = Arc::new(temp_file);
            state.file_len = bytes_after;
            state.index = new_index;
            state.live_data_bytes = new_live_data_bytes;
            state.tail_corrupted = false;
        }

        sync_parent_dir(&target_path)?;

        Ok(CompactionReport {
            live_keys,
            bytes_before,
            bytes_after,
        })
    }

    #[cfg(not(unix))]
    fn compact_locked(&self) -> Result<CompactionReport> {
        let target_path = self.resolve_compaction_target()?;
        let (bytes_before, entries, next_version) = {
            let state = self.read_state();
            let _ = state.file_ref()?;
            let entries: Vec<(Vec<u8>, IndexEntry)> =
                state.index.iter().map(|(k, &e)| (k.clone(), e)).collect();
            (state.file_len, entries, state.next_version)
        };

        let (temp_path, temp_file) =
            create_compaction_temp_file(&target_path, self.options.no_follow, 0)?;

        let build_result = self.write_compacted_file(&temp_file, &entries, next_version, |entry| {
            let state = self.read_state();
            self.read_value_at(state.file_ref()?, entry)
        });

        // Close the temp file handle BEFORE renaming or removing on Windows.
        drop(temp_file);

        let (new_index, bytes_after, new_live_data_bytes) = match build_result {
            Ok(res) => res,
            Err(err) => {
                let _ = fs::remove_file(&temp_path);
                return Err(err);
            }
        };

        // Acquire `state.write()` so zero concurrent readers hold references to
        // `state.file`, then drop the old handle (releasing its Windows handle
        // and `LockFileEx` lock) before renaming over `target_path`.
        let mut state = self.write_state();
        drop(state.file.take());

        if let Err(err) = fs::rename(&temp_path, &target_path) {
            let _ = fs::remove_file(&temp_path);
            if let Ok(reopened) = reopen_and_lock_non_unix(&target_path, self.options) {
                state.file = Some(Arc::new(reopened));
            }
            return Err(Error::Io(err));
        }

        let new_file = reopen_and_lock_non_unix(&target_path, self.options)?;
        let live_keys = new_index.len();
        state.file = Some(Arc::new(new_file));
        state.file_len = bytes_after;
        state.index = new_index;
        state.live_data_bytes = new_live_data_bytes;
        state.tail_corrupted = false;
        drop(state);

        sync_parent_dir(&target_path)?;

        Ok(CompactionReport {
            live_keys,
            bytes_before,
            bytes_after,
        })
    }

    fn write_compacted_file<F>(
        &self,
        temp_file: &File,
        entries: &[(Vec<u8>, IndexEntry)],
        next_version: u64,
        mut read_value: F,
    ) -> Result<(BTreeMap<Vec<u8>, IndexEntry>, u64, u64)>
    where
        F: FnMut(IndexEntry) -> Result<Vec<u8>>,
    {
        let mut writer = BufWriter::new(temp_file);
        writer.write_all(&FILE_HEADER)?;
        let mut new_offset = FILE_HEADER_LEN as u64;
        let mut new_index = BTreeMap::new();
        let mut new_live_data_bytes = 0u64;
        let mut max_live_version = 0u64;

        for (key, old_entry) in entries {
            let value = read_value(*old_entry)?;
            let encoded = encode_set(key, &value, old_entry.version)?;
            writer.write_all(&encoded.bytes)?;
            let new_entry = IndexEntry {
                val_offset: new_offset + encoded.val_rel_offset,
                val_len: encoded.val_len,
                version: old_entry.version,
                live_frame_bytes: encoded.live_frame_bytes,
            };
            new_offset += encoded.bytes.len() as u64;
            new_live_data_bytes += new_entry.live_frame_bytes;
            max_live_version = max_live_version.max(old_entry.version);
            new_index.insert(key.clone(), new_entry);
        }

        if next_version > max_live_version.saturating_add(1) {
            let floor_frame = encode_version_floor(next_version);
            writer.write_all(&floor_frame)?;
            new_offset += floor_frame.len() as u64;
        }

        writer.flush()?;
        temp_file.sync_data()?;
        Ok((new_index, new_offset, new_live_data_bytes))
    }

    fn append_set_locked(&self, key: &[u8], value: &[u8]) -> Result<u64> {
        let (file, pre_len, version) = {
            let state = self.read_state();
            if state.tail_corrupted {
                return Err(tail_corrupted_error());
            }
            (state.file_clone()?, state.file_len, state.next_version)
        };
        let next_version = version.checked_add(1).ok_or(Error::VersionExhausted)?;
        let encoded = encode_set(key, value, version)?;
        self.append_bytes_locked(&file, pre_len, &encoded.bytes)?;

        let entry = IndexEntry {
            val_offset: pre_len + encoded.val_rel_offset,
            val_len: encoded.val_len,
            version,
            live_frame_bytes: encoded.live_frame_bytes,
        };
        let mut state = self.write_state();
        state.apply_set(key.to_vec(), entry);
        state.file_len = pre_len + encoded.bytes.len() as u64;
        state.next_version = next_version;
        Ok(version)
    }

    fn append_delete_locked(&self, key: &[u8]) -> Result<()> {
        let (file, pre_len) = {
            let state = self.read_state();
            if state.tail_corrupted {
                return Err(tail_corrupted_error());
            }
            (state.file_clone()?, state.file_len)
        };
        let encoded = encode_delete(key)?;
        self.append_bytes_locked(&file, pre_len, &encoded)?;

        let mut state = self.write_state();
        state.apply_delete(key);
        state.file_len = pre_len + encoded.len() as u64;
        Ok(())
    }

    /// Appends `bytes` to `file` and calls `sync_data()`. On failure, attempts
    /// to roll back EOF to `pre_len`; if rollback also fails, poisons
    /// `state.tail_corrupted` so subsequent writes fail cleanly rather than
    /// appending after un-rolled-back garbage. Must hold `self.write_lock`.
    fn append_bytes_locked(&self, file: &File, pre_len: u64, bytes: &[u8]) -> Result<()> {
        if let Err(err) = write_and_sync(
            file,
            bytes,
            #[cfg(not(unix))]
            &self.io_read_lock,
        ) {
            if truncate_file(
                file,
                pre_len,
                #[cfg(not(unix))]
                &self.io_read_lock,
            )
            .is_err()
            {
                self.write_state().tail_corrupted = true;
            }
            return Err(Error::Io(err));
        }
        Ok(())
    }

    fn read_value_at(&self, file: &File, entry: IndexEntry) -> Result<Vec<u8>> {
        let len = usize::try_from(entry.val_len).map_err(|_| Error::CorruptRecord {
            offset: entry.val_offset,
            detail: "value length exceeds platform address space",
        })?;
        let mut buf = vec![0u8; len];
        let mut reader = make_reader(
            file,
            entry.val_offset,
            #[cfg(not(unix))]
            &self.io_read_lock,
        );
        if let Err(err) = reader.read_exact(&mut buf) {
            return if err.kind() == io::ErrorKind::UnexpectedEof {
                Err(Error::CorruptRecord {
                    offset: entry.val_offset,
                    detail: "truncated value",
                })
            } else {
                Err(Error::Io(err))
            };
        }
        Ok(buf)
    }

    fn lock_writer(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, EngineState> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, EngineState> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }
}

fn tail_corrupted_error() -> Error {
    Error::Io(io::Error::other(
        "database tail could not be rolled back after a failed write; reopen or compact to recover",
    ))
}

fn needs_version_floor(index: &BTreeMap<Vec<u8>, IndexEntry>, next_version: u64) -> bool {
    let max_live_version = index.values().map(|e| e.version).max().unwrap_or(0);
    next_version > max_live_version.saturating_add(1)
}

fn apply_index_set(
    index: &mut BTreeMap<Vec<u8>, IndexEntry>,
    live_data_bytes: &mut u64,
    key: Vec<u8>,
    entry: IndexEntry,
) {
    if let Some(old) = index.insert(key, entry) {
        *live_data_bytes = (*live_data_bytes - old.live_frame_bytes) + entry.live_frame_bytes;
    } else {
        *live_data_bytes += entry.live_frame_bytes;
    }
}

fn apply_index_delete(
    index: &mut BTreeMap<Vec<u8>, IndexEntry>,
    live_data_bytes: &mut u64,
    key: &[u8],
) {
    if let Some(old) = index.remove(key) {
        *live_data_bytes -= old.live_frame_bytes;
    }
}

/// Computes the exclusive lexicographical upper bound for all keys starting
/// with `prefix`, or `None` if `prefix` is empty or consists solely of `0xFF`.
fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut upper = prefix.to_vec();
    while let Some(last) = upper.pop() {
        if last < u8::MAX {
            upper.push(last + 1);
            return Some(upper);
        }
    }
    None
}

fn prefix_range<'a>(
    index: &'a BTreeMap<Vec<u8>, IndexEntry>,
    prefix: &[u8],
) -> Box<dyn Iterator<Item = (&'a Vec<u8>, &'a IndexEntry)> + 'a> {
    if prefix.is_empty() {
        return Box::new(index.iter());
    }
    let start = Bound::Included(prefix.to_vec());
    let end = match prefix_upper_bound(prefix) {
        Some(upper) => Bound::Excluded(upper),
        None => Bound::Unbounded,
    };
    Box::new(index.range((start, end)))
}

#[cfg(unix)]
fn write_and_sync(mut file: &File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_data()
}

#[cfg(not(unix))]
fn write_and_sync(mut file: &File, bytes: &[u8], io_lock: &Mutex<()>) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let _guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    file.seek(SeekFrom::End(0))?;
    file.write_all(bytes)?;
    file.sync_data()
}

#[cfg(unix)]
fn truncate_file(file: &File, len: u64) -> io::Result<()> {
    file.set_len(len)
}

#[cfg(not(unix))]
fn truncate_file(file: &File, len: u64, io_lock: &Mutex<()>) -> io::Result<()> {
    let _guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    file.set_len(len)
}

#[cfg(not(unix))]
fn reopen_and_lock_non_unix(path: &Path, options: OpenOptions) -> Result<File> {
    let file = open_db_file(path, true, options.no_follow, 0)?;
    if options.lock {
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Locked),
            Err(TryLockError::Error(err)) => return Err(Error::Io(err)),
        }
    }
    Ok(file)
}

/// Platform-specific `O_NOFOLLOW` constant (pure `std`, zero `libc` dependency).
#[cfg(unix)]
fn unix_o_nofollow() -> Option<i32> {
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "riscv64",
            target_arch = "riscv32",
            target_arch = "s390x",
            target_arch = "loongarch64",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        )
    ))]
    {
        Some(0o0400000)
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        Some(0o0100000)
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        Some(0x0100)
    }
    #[cfg(not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "riscv64",
                target_arch = "riscv32",
                target_arch = "s390x",
                target_arch = "loongarch64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "powerpc",
                target_arch = "powerpc64"
            )
        ),
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        None
    }
}

fn open_db_file(path: &Path, writable: bool, no_follow: bool, _unix_mode: u32) -> Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    if writable {
        #[cfg(unix)]
        opts.create(true).append(true);
        // On Windows, `append(true)` omits `FILE_WRITE_DATA`, causing
        // `File::set_len()` to fail with `ERROR_ACCESS_DENIED`. Use
        // `write(true)` instead and serialize `SeekFrom::End(0)` writes under
        // `io_read_lock`.
        #[cfg(not(unix))]
        opts.create(true).write(true);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if writable {
            opts.mode(_unix_mode);
        }
        if no_follow {
            if let Some(flag) = unix_o_nofollow() {
                opts.custom_flags(flag);
            } else if let Ok(meta) = fs::symlink_metadata(path)
                && meta.file_type().is_symlink()
            {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow symlink",
                )));
            }
        }
    }

    #[cfg(not(unix))]
    {
        if no_follow
            && let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            )));
        }
    }

    Ok(opts.open(path)?)
}

fn create_temp_file(path: &Path, _no_follow: bool, _unix_mode: u32) -> Result<File> {
    let mut opts = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Open with `append(true)` + `read(true)` + `create_new(true)` so the exact
        // same handle serves both sequential writes during compaction and future
        // appends/preads after the atomic swap without reopening by path.
        opts.create_new(true).read(true).append(true);
        opts.mode(_unix_mode);
        if _no_follow && let Some(flag) = unix_o_nofollow() {
            opts.custom_flags(flag);
        }
    }

    #[cfg(not(unix))]
    {
        opts.create_new(true).read(true).write(true);
    }

    Ok(opts.open(path)?)
}

fn create_compaction_temp_file(
    target_path: &Path,
    no_follow: bool,
    unix_mode: u32,
) -> Result<(PathBuf, File)> {
    create_compaction_temp_file_with(|| compaction_temp_path(target_path), no_follow, unix_mode)
}

fn create_compaction_temp_file_with<F>(
    mut next_path: F,
    no_follow: bool,
    unix_mode: u32,
) -> Result<(PathBuf, File)>
where
    F: FnMut() -> PathBuf,
{
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let temp_path = next_path();
        match create_temp_file(&temp_path, no_follow, unix_mode) {
            Ok(file) => return Ok((temp_path, file)),
            Err(Error::Io(ref err)) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(Error::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique compaction temp file after retries",
    )))
}

fn compaction_temp_path(db_path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut file_name = db_path
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "db".into());
    file_name.push(format!(".compact.{pid}.{nanos:x}.{seq}.tmp"));
    db_path.with_file_name(file_name)
}

/// Ensures the opened & locked file descriptor still refers to the same inode as
/// `path` (catches the rare race where `path` was atomically replaced by
/// compaction between `open()` and `try_lock()`).
#[cfg(unix)]
fn verify_same_inode(file: &File, path: &Path, no_follow: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let fd_meta = file.metadata()?;
    let path_meta = if no_follow {
        fs::symlink_metadata(path)?
    } else {
        fs::metadata(path)?
    };
    if fd_meta.dev() != path_meta.dev() || fd_meta.ino() != path_meta.ino() {
        return Err(Error::Locked);
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_same_inode(_file: &File, _path: &Path, _no_follow: bool) -> Result<()> {
    Ok(())
}

/// Flushes the parent directory entry to disk on Unix so newly created files
/// and atomic compaction renames survive abrupt power loss.
#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let dir = File::open(parent)?;
    dir.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn make_reader<'a>(
    file: &'a File,
    start_offset: u64,
    #[cfg(not(unix))] lock: &'a Mutex<()>,
) -> PositionalReader<'a> {
    PositionalReader {
        file,
        offset: start_offset,
        #[cfg(not(unix))]
        lock,
    }
}

/// Sequential [`Read`] adapter over a shared `&File` starting at a fixed offset.
///
/// On Unix, reads use `FileExt::read_at` (`pread`) so reads neither depend on
/// nor mutate the file handle's cursor while staying bound to the same inode.
struct PositionalReader<'a> {
    file: &'a File,
    offset: u64,
    #[cfg(not(unix))]
    lock: &'a Mutex<()>,
}

#[cfg(unix)]
impl Read for PositionalReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        let n = self.file.read_at(buf, self.offset)?;
        self.offset = self
            .offset
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "file offset overflow"))?;
        Ok(n)
    }
}

#[cfg(not(unix))]
impl Read for PositionalReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::io::{Seek, SeekFrom};
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.file;
        file.seek(SeekFrom::Start(self.offset))?;
        let n = file.read(buf)?;
        self.offset = self
            .offset
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "file offset overflow"))?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_compaction_temp_file_retries_on_already_exists() {
        let dir = std::env::temp_dir().join(format!(
            "db-engine-temp-retry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&dir).unwrap();

        let existing = dir.join("collide.tmp");
        fs::write(&existing, b"stale").unwrap();
        let fresh = dir.join("fresh.tmp");

        let mut attempts = 0usize;
        let (chosen, file) = create_compaction_temp_file_with(
            || {
                attempts += 1;
                if attempts <= 3 {
                    existing.clone()
                } else {
                    fresh.clone()
                }
            },
            true,
            0o600,
        )
        .unwrap();
        drop(file);
        assert_eq!(attempts, 4);
        assert_eq!(chosen, fresh);
        assert!(fresh.exists());

        // Exhausting all 64 attempts returns AlreadyExists cleanly.
        let mut exhaust_attempts = 0usize;
        let err = create_compaction_temp_file_with(
            || {
                exhaust_attempts += 1;
                existing.clone()
            },
            true,
            0o600,
        )
        .unwrap_err();
        assert_eq!(exhaust_attempts, MAX_TEMP_FILE_ATTEMPTS);
        assert!(matches!(
            err,
            Error::Io(ref io_err) if io_err.kind() == io::ErrorKind::AlreadyExists
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_corrupted_flag_blocks_writes_until_compacted() {
        let path = std::env::temp_dir().join(format!(
            "db-engine-tail-corrupt-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_file(&path);

        let engine = Engine::open(&path).unwrap();
        engine.set(b"k1", b"v1").unwrap();

        // Simulate failed write + failed set_len rollback.
        engine.write_state().tail_corrupted = true;

        assert!(matches!(engine.set(b"k2", b"v2"), Err(Error::Io(_))));
        assert!(matches!(engine.delete(b"k1"), Err(Error::Io(_))));
        let mut batch = WriteBatch::new();
        batch.set(b"k3", b"v3");
        assert!(matches!(engine.write_batch(&batch), Err(Error::Io(_))));

        // Compaction rewrites only verified live entries and clears tail_corrupted.
        engine.compact().unwrap();
        engine.set(b"k2", b"v2").unwrap();
        assert_eq!(engine.get(b"k1").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(engine.get(b"k2").unwrap(), Some(b"v2".to_vec()));

        drop(engine);
        let _ = fs::remove_file(&path);
    }
}
