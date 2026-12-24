//! Append-only key-value storage engine.
//!
//! Every database file begins with an 8-byte format header (`DBKV`, version `1`,
//! and three reserved zero bytes) followed by sequential length-prefixed binary
//! records. Every write (`set` or `delete`) appends a record to the open file
//! handle and flushes it via `sync_data`, rolling back to the pre-write length
//! if the write or sync fails. Reads scan the same open file handle from byte
//! offset `8` to EOF; the last record for a given key wins.
//!
//! Intentionally out of scope for this foundation layer (to be added in later steps):
//! - In-memory indexing or compaction (reads are O(log size) full scans)
//! - Cross-process or concurrent write coordination
//! - Parent directory fsync on new file creation
//! - Checksums and power-loss torn-write crash recovery

pub mod error;
mod record;

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

pub use crate::error::{Error, Result};
use crate::record::{FILE_HEADER, FILE_HEADER_LEN, KeyMatch, read_file_header, scan_for_key};

/// Handle to a local append-only key-value database file.
#[derive(Debug)]
pub struct Engine {
    path: PathBuf,
    file: File,
    writable: bool,
    /// Serializes `seek` + `read` pairs on non-Unix platforms where `pread` is unavailable.
    #[cfg(not(unix))]
    read_lock: std::sync::Mutex<()>,
}

impl Engine {
    /// Opens an existing database file for reading and appending, or creates and
    /// initializes a new one at `path`.
    ///
    /// Existing non-empty files have their 8-byte header validated before any
    /// write is permitted, so non-database files are rejected without modification.
    /// Parent directories are not created automatically.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)?;

        let newly_initialized = file.metadata()?.len() == 0;
        if newly_initialized && let Err(err) = write_and_sync(&mut file, &FILE_HEADER) {
            let _ = file.set_len(0);
            return Err(Error::Io(err));
        }

        let engine = Self {
            path,
            file,
            writable: true,
            #[cfg(not(unix))]
            read_lock: std::sync::Mutex::new(()),
        };
        if !newly_initialized {
            let mut header_reader = engine.reader(0);
            read_file_header(&mut header_reader)?;
        }

        Ok(engine)
    }

    /// Opens an existing database file in read-only mode without creating it.
    ///
    /// Validates the 8-byte file header on open. Calling [`Engine::set`] or
    /// [`Engine::delete`] on a read-only handle returns [`Error::ReadOnly`].
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new().read(true).open(&path)?;

        let engine = Self {
            path,
            file,
            writable: false,
            #[cfg(not(unix))]
            read_lock: std::sync::Mutex::new(()),
        };
        let mut header_reader = engine.reader(0);
        read_file_header(&mut header_reader)?;

        Ok(engine)
    }

    /// Returns the filesystem path the database handle was opened with.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Persists `key -> value` by appending a `Set` record to the log.
    pub fn set(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let bytes = record::encode_set(key, value)?;
        self.append_record(&bytes)
    }

    /// Logically removes `key` by appending a `Delete` tombstone record to the log.
    pub fn delete(&mut self, key: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let bytes = record::encode_delete(key)?;
        self.append_record(&bytes)
    }

    /// Returns the latest value for `key`, or `None` if never set or deleted.
    ///
    /// Reads directly from the open file handle starting immediately after the
    /// 8-byte file header so reads always observe the same inode as writes.
    /// Non-matching records are skipped without heap allocation.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let file_len = self.file.metadata()?.len();
        let mut reader = BufReader::new(self.reader(FILE_HEADER_LEN as u64));
        let mut offset: u64 = FILE_HEADER_LEN as u64;
        let mut latest: Option<Vec<u8>> = None;

        while let Some((hit, bytes_read)) = scan_for_key(
            &mut reader,
            key,
            offset,
            Some(file_len.saturating_sub(offset)),
        )? {
            offset += bytes_read;
            match hit {
                KeyMatch::Set(value) => latest = Some(value),
                KeyMatch::Delete => latest = None,
                KeyMatch::Unmatched => {}
            }
        }

        Ok(latest)
    }

    fn reader(&self, start_offset: u64) -> PositionalReader<'_> {
        PositionalReader {
            file: &self.file,
            offset: start_offset,
            #[cfg(not(unix))]
            lock: &self.read_lock,
        }
    }

    /// Appends a pre-encoded record buffer and syncs file data to disk.
    ///
    /// If either `write_all` or `sync_data` fails, performs a best-effort
    /// truncation back to `pre_len` so partial or un-synced bytes do not remain
    /// visible at EOF. This rollback relies on Step 1's single-writer model and
    /// must be revisited when Step 2+ adds concurrent writers.
    fn append_record(&mut self, encoded: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let pre_len = self.file.metadata()?.len();
        if let Err(err) = write_and_sync(&mut self.file, encoded) {
            let _ = self.file.set_len(pre_len);
            return Err(Error::Io(err));
        }
        Ok(())
    }
}

fn write_and_sync(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_data()
}

/// Sequential [`Read`] adapter over a shared `&File` starting at a fixed offset.
///
/// On Unix, reads use `FileExt::read_at` (`pread`) so reads neither depend on
/// nor mutate the file handle's cursor while staying bound to the same inode.
/// On non-Unix targets, `seek` + `read` is serialized through `Engine`'s lock
/// so concurrent `&Engine::get` calls never race on the shared cursor.
struct PositionalReader<'a> {
    file: &'a File,
    offset: u64,
    #[cfg(not(unix))]
    lock: &'a std::sync::Mutex<()>,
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
