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

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;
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
    fn empty_db_writes_header_and_returns_none() {
        let tmp = TempDb::new("empty");
        let engine = Engine::open(tmp.path()).unwrap();
        assert_eq!(engine.path(), tmp.path());
        assert_eq!(engine.get(b"missing").unwrap(), None);
        assert_eq!(fs::read(tmp.path()).unwrap(), FILE_HEADER);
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

        {
            let mut engine = Engine::open(tmp.path()).unwrap();
            assert_eq!(engine.get(b"k1").unwrap(), None);
            assert_eq!(engine.get(b"k2").unwrap(), Some(b"v2".to_vec()));

            // Append further mutations after reopen to verify append semantics.
            engine.set(b"k3", b"v3").unwrap();
            engine.delete(b"k2").unwrap();
            assert_eq!(engine.get(b"k2").unwrap(), None);
            assert_eq!(engine.get(b"k3").unwrap(), Some(b"v3".to_vec()));
        }

        let engine = Engine::open_read_only(tmp.path()).unwrap();
        assert_eq!(engine.get(b"k1").unwrap(), None);
        assert_eq!(engine.get(b"k2").unwrap(), None);
        assert_eq!(engine.get(b"k3").unwrap(), Some(b"v3".to_vec()));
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
        assert_eq!(valid_len, FILE_HEADER_LEN as u64 + 9 + 2 + 3);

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

    #[test]
    fn reports_mid_file_corruption_via_get() {
        let tmp = TempDb::new("mid-corrupt");
        let mut engine = Engine::open(tmp.path()).unwrap();
        engine.set(b"k1", b"v1").unwrap();
        let corrupt_offset = fs::metadata(tmp.path()).unwrap().len();

        // Inject an unknown-op record followed by a valid record.
        let mut raw = OpenOptions::new().append(true).open(tmp.path()).unwrap();
        raw.write_all(&[0xFF, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let tail = record::encode_set(b"k2", b"v2").unwrap();
        raw.write_all(&tail).unwrap();

        // Scanning past the earlier match for `k1` still catches mid-file corruption.
        let err = engine.get(b"k1").unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset,
                detail: "unknown operation tag"
            } if offset == corrupt_offset
        ));
    }

    #[test]
    fn round_trips_large_payloads_and_skips_large_unmatched_values() {
        let tmp = TempDb::new("large-skip");
        let mut engine = Engine::open(tmp.path()).unwrap();

        let large_a: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        let large_b: Vec<u8> = (0..100_000).map(|i| ((i * 7) % 251) as u8).collect();

        engine.set(b"other-longer-key", &large_a).unwrap();
        engine.set(b"targeX", &large_b).unwrap();
        engine.set(b"target", &large_a).unwrap();

        assert_eq!(engine.get(b"target").unwrap(), Some(large_a));
        assert_eq!(engine.get(b"targeX").unwrap(), Some(large_b));
        assert_eq!(engine.get(b"missing").unwrap(), None);
    }

    #[test]
    fn golden_on_disk_wire_format() {
        let tmp = TempDb::new("golden-wire");
        let mut engine = Engine::open(tmp.path()).unwrap();
        engine.set(b"k", b"val").unwrap();
        engine.delete(b"k").unwrap();

        let expected: &[u8] = &[
            // 8-byte file header: "DBKV", version 1, 3 reserved zero bytes
            b'D', b'B', b'K', b'V', 0x01, 0x00, 0x00, 0x00,
            // Set("k", "val"): op=0x01, key_len=1 (LE), val_len=3 (LE), "k", "val"
            0x01, 1, 0, 0, 0, 3, 0, 0, 0, b'k', b'v', b'a', b'l',
            // Delete("k"): op=0x02, key_len=1 (LE), val_len=0 (LE), "k"
            0x02, 1, 0, 0, 0, 0, 0, 0, 0, b'k',
        ];
        assert_eq!(fs::read(tmp.path()).unwrap(), expected);
    }

    #[test]
    fn open_rejects_directory_and_missing_parent_dir() {
        let dir = std::env::temp_dir();
        assert!(matches!(Engine::open(&dir), Err(Error::Io(_))));
        assert!(matches!(Engine::open_read_only(&dir), Err(Error::Io(_))));

        let missing_parent = dir
            .join(format!("db-engine-no-such-dir-{}", std::process::id()))
            .join("data.db");
        let err = Engine::open(&missing_parent).unwrap_err();
        assert!(matches!(
            err,
            Error::Io(ref io_err) if io_err.kind() == io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn open_read_only_missing_file_returns_not_found_and_creates_nothing() {
        let tmp = TempDb::new("ro-missing");
        let err = Engine::open_read_only(tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            Error::Io(ref io_err) if io_err.kind() == io::ErrorKind::NotFound
        ));
        assert!(err.source().is_some());
        assert!(!tmp.path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn open_read_only_on_0444_file_allows_get_and_rejects_writes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDb::new("ro-0444");
        {
            let mut rw = Engine::open(tmp.path()).unwrap();
            rw.set(b"lang", b"rust").unwrap();
        }

        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o444)).unwrap();

        let mut ro = Engine::open_read_only(tmp.path()).unwrap();
        assert_eq!(ro.get(b"lang").unwrap(), Some(b"rust".to_vec()));
        assert!(matches!(ro.set(b"lang", b"go"), Err(Error::ReadOnly)));
        assert!(matches!(ro.delete(b"lang"), Err(Error::ReadOnly)));
        assert_eq!(ro.get(b"lang").unwrap(), Some(b"rust".to_vec()));

        // Restore writable mode before TempDb drop.
        let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o644));
    }

    #[test]
    fn open_rejects_arbitrary_existing_file_without_modifying_contents() {
        let tmp = TempDb::new("arbitrary-text");
        let original = b"hello world";
        fs::write(tmp.path(), original).unwrap();

        let err = Engine::open(tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidFormat {
                detail: "invalid file magic"
            }
        ));
        assert_eq!(fs::read(tmp.path()).unwrap(), original);

        let ro_err = Engine::open_read_only(tmp.path()).unwrap_err();
        assert!(matches!(
            ro_err,
            Error::InvalidFormat {
                detail: "invalid file magic"
            }
        ));

        // Truncated (< 8 bytes) existing file is also rejected untouched.
        let short = TempDb::new("short-file");
        fs::write(short.path(), b"DBK").unwrap();
        assert!(matches!(
            Engine::open(short.path()),
            Err(Error::InvalidFormat {
                detail: "truncated file header"
            })
        ));
        assert_eq!(fs::read(short.path()).unwrap(), b"DBK");

        // 0-byte file is rejected by open_read_only.
        let zero = TempDb::new("zero-ro");
        fs::write(zero.path(), b"").unwrap();
        assert!(matches!(
            Engine::open_read_only(zero.path()),
            Err(Error::InvalidFormat {
                detail: "truncated file header"
            })
        ));
    }

    #[test]
    fn rejects_unsupported_version_and_nonzero_reserved_bytes() {
        let bad_ver = TempDb::new("bad-version");
        fs::write(bad_ver.path(), b"DBKV\x02\x00\x00\x00").unwrap();
        assert!(matches!(
            Engine::open(bad_ver.path()),
            Err(Error::UnsupportedVersion { version: 2 })
        ));
        assert!(matches!(
            Engine::open_read_only(bad_ver.path()),
            Err(Error::UnsupportedVersion { version: 2 })
        ));

        let bad_res = TempDb::new("bad-reserved");
        fs::write(bad_res.path(), b"DBKV\x01\x00\x00\x01").unwrap();
        assert!(matches!(
            Engine::open(bad_res.path()),
            Err(Error::InvalidFormat {
                detail: "non-zero reserved header bytes"
            })
        ));
        assert!(matches!(
            Engine::open_read_only(bad_res.path()),
            Err(Error::InvalidFormat {
                detail: "non-zero reserved header bytes"
            })
        ));
    }

    #[test]
    fn inode_continuity_across_rename_and_unlink() {
        let original = TempDb::new("inode-orig");
        let renamed = TempDb::new("inode-renamed");

        let mut engine = Engine::open(original.path()).unwrap();
        engine.set(b"phase", b"initial").unwrap();

        fs::rename(original.path(), renamed.path()).unwrap();
        assert_eq!(engine.get(b"phase").unwrap(), Some(b"initial".to_vec()));
        engine.set(b"phase", b"after-rename").unwrap();
        assert_eq!(
            engine.get(b"phase").unwrap(),
            Some(b"after-rename".to_vec())
        );

        #[cfg(unix)]
        {
            fs::remove_file(renamed.path()).unwrap();
            assert_eq!(
                engine.get(b"phase").unwrap(),
                Some(b"after-rename".to_vec())
            );
            engine.set(b"phase", b"after-unlink").unwrap();
            assert_eq!(
                engine.get(b"phase").unwrap(),
                Some(b"after-unlink".to_vec())
            );
        }
    }

    #[test]
    fn error_display_and_engine_debug() {
        let tmp = TempDb::new("debug-display");
        let engine = Engine::open(tmp.path()).unwrap();
        assert!(format!("{engine:?}").contains("Engine"));

        assert_eq!(Error::ReadOnly.to_string(), "database opened read-only");
        assert!(
            Error::InvalidFormat {
                detail: "bad magic"
            }
            .to_string()
            .contains("bad magic")
        );
        assert!(
            Error::UnsupportedVersion { version: 9 }
                .to_string()
                .contains('9')
        );
        assert!(
            Error::RecordTooLarge {
                field: "key",
                len: usize::MAX,
            }
            .to_string()
            .contains("exceeds maximum of")
        );
        assert!(
            Error::RecordTooLarge {
                field: "record",
                len: usize::MAX
            }
            .to_string()
            .contains("maximum addressable size")
        );
        assert!(Error::ReadOnly.source().is_none());
    }
}
