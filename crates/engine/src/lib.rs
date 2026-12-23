//! Append-only key-value storage engine.
//!
//! Every write (`set` or `delete`) appends a length-prefixed binary record to a
//! single local log file and flushes it to disk via `sync_data`. Reads scan the
//! log sequentially from the start; the last record for a given key wins.
//!
//! Intentionally out of scope for this foundation layer (to be added in later steps):
//! - In-memory indexing or compaction (reads are O(log size) full scans)
//! - Cross-process or concurrent write coordination
//! - Checksums and torn-write crash recovery

pub mod error;
mod record;

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};

pub use crate::error::{Error, Result};
use crate::record::Record;

/// Handle to a local append-only key-value database file.
pub struct Engine {
    path: PathBuf,
    /// Opened with `O_APPEND` so every write lands at the current end of the log.
    writer: File,
}

impl Engine {
    /// Opens an existing database file or creates a new empty one at `path`.
    ///
    /// Parent directories are not created automatically.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let writer = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self { path, writer })
    }

    /// Returns the filesystem path of the underlying log file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Persists `key -> value` by appending a `Set` record to the log.
    pub fn set(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let bytes = Record::encode_set(key, value)?;
        self.append_record(&bytes)
    }

    /// Logically removes `key` by appending a `Delete` tombstone record to the log.
    pub fn delete(&mut self, key: &[u8]) -> Result<()> {
        let bytes = Record::encode_delete(key)?;
        self.append_record(&bytes)
    }

    /// Returns the latest value for `key`, or `None` if never set or deleted.
    ///
    /// Opens an independent read handle and scans the log from byte 0 to EOF so
    /// read cursors never interfere with the append-only writer handle.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let file = File::open(&self.path)?;
        let mut reader = BufReader::new(file);
        let mut offset: u64 = 0;
        let mut latest: Option<Vec<u8>> = None;

        while let Some((record, bytes_read)) = Record::decode(&mut reader, offset)? {
            offset += bytes_read;
            match record {
                Record::Set {
                    key: rec_key,
                    value,
                } if rec_key.as_slice() == key => {
                    latest = Some(value);
                }
                Record::Delete { key: rec_key } if rec_key.as_slice() == key => {
                    latest = None;
                }
                Record::Set { .. } | Record::Delete { .. } => {}
            }
        }

        Ok(latest)
    }

    /// Writes a pre-encoded record buffer in one call and syncs file data to disk.
    ///
    /// Note: `sync_data` flushes file contents out of the OS page cache, but does
    /// not yet guard against partial writes on abrupt power loss (checksums and
    /// recovery truncation come in a later step).
    fn append_record(&mut self, encoded: &[u8]) -> Result<()> {
        self.writer.write_all(encoded)?;
        self.writer.sync_data()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// Unique per-test temp file that cleans itself up on drop.
    struct TempDb {
        path: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("db-engine-{name}-{pid}-{id}.db"));
            let _ = fs::remove_file(&path);
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    #[test]
    fn empty_db_returns_none() {
        let tmp = TempDb::new("empty");
        let engine = Engine::open(tmp.path()).unwrap();
        assert_eq!(engine.get(b"missing").unwrap(), None);
    }

    #[test]
    fn set_get_overwrite_and_delete() {
        let tmp = TempDb::new("crud");
        let mut engine = Engine::open(tmp.path()).unwrap();

        engine.set(b"name", b"alice").unwrap();
        engine.set(b"role", b"engineer").unwrap();
        assert_eq!(engine.get(b"name").unwrap(), Some(b"alice".to_vec()));
        assert_eq!(engine.get(b"role").unwrap(), Some(b"engineer".to_vec()));

        // Overwrite: last record in the append-only log wins.
        engine.set(b"name", b"bob").unwrap();
        assert_eq!(engine.get(b"name").unwrap(), Some(b"bob".to_vec()));

        // Delete writes a tombstone; unrelated keys stay intact.
        engine.delete(b"name").unwrap();
        assert_eq!(engine.get(b"name").unwrap(), None);
        assert_eq!(engine.get(b"role").unwrap(), Some(b"engineer".to_vec()));

        // Setting a deleted key again brings it back.
        engine.set(b"name", b"carol").unwrap();
        assert_eq!(engine.get(b"name").unwrap(), Some(b"carol".to_vec()));
    }

    #[test]
    fn persists_across_reopen() {
        let tmp = TempDb::new("reopen");

        {
            let mut engine = Engine::open(tmp.path()).unwrap();
            engine.set(b"k1", b"v1").unwrap();
            engine.set(b"k2", b"v2").unwrap();
            engine.delete(b"k1").unwrap();
        }

        let engine = Engine::open(tmp.path()).unwrap();
        assert_eq!(engine.get(b"k1").unwrap(), None);
        assert_eq!(engine.get(b"k2").unwrap(), Some(b"v2".to_vec()));
    }

    #[test]
    fn supports_arbitrary_binary_keys_and_values() {
        let tmp = TempDb::new("binary");
        let mut engine = Engine::open(tmp.path()).unwrap();

        let key = b"bin\0key\nwith\xffbytes";
        let val = b"\x00\x01\x02\r\n\xfe\xff";
        engine.set(key, val).unwrap();
        engine.set(b"empty-val", b"").unwrap();

        assert_eq!(engine.get(key).unwrap(), Some(val.to_vec()));
        assert_eq!(engine.get(b"empty-val").unwrap(), Some(Vec::new()));
    }

    #[test]
    fn delete_of_nonexistent_key_remains_none() {
        let tmp = TempDb::new("delete-missing");
        let mut engine = Engine::open(tmp.path()).unwrap();

        engine.delete(b"ghost").unwrap();
        assert_eq!(engine.get(b"ghost").unwrap(), None);
    }

    #[test]
    fn reports_corrupt_trailing_bytes_with_offset() {
        let tmp = TempDb::new("corrupt");
        let mut engine = Engine::open(tmp.path()).unwrap();
        engine.set(b"ok", b"yes").unwrap();
        let valid_len = fs::metadata(tmp.path()).unwrap().len();

        // Append a partial header simulating a torn write.
        let mut raw = OpenOptions::new().append(true).open(tmp.path()).unwrap();
        raw.write_all(&[0x01, 0x05]).unwrap();

        let err = engine.get(b"ok").unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset,
                detail: "truncated header"
            } if offset == valid_len
        ));
    }
}
