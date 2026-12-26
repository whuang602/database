use std::error::Error as StdError;
use std::fs::{self, OpenOptions as FsOpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use db_engine::{CasOutcome, Engine, Error, OpenOptions, VersionedValue, WriteBatch};

/// Documented 8-byte v2 file header: `"DBKV"` + version `2` + 3 reserved zero bytes.
const EXPECTED_HEADER: &[u8] = b"DBKV\x02\x00\x00\x00";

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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        let _ = fs::remove_file(&self.path);
    }
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn engine_is_send_and_sync() {
    assert_send_sync::<Engine>();
}

#[test]
fn empty_db_writes_header_and_returns_none() {
    let tmp = TempDb::new("empty");
    let engine = Engine::open(tmp.path()).unwrap();
    assert_eq!(engine.path(), tmp.path());
    assert!(engine.is_empty());
    assert_eq!(engine.len(), 0);
    assert_eq!(engine.get(b"missing").unwrap(), None);
    assert_eq!(engine.get_versioned(b"missing").unwrap(), None);
    assert!(!engine.contains_key(b"missing"));
    assert_eq!(fs::read(tmp.path()).unwrap(), EXPECTED_HEADER);

    let stats = engine.stats();
    assert_eq!(stats.live_keys, 0);
    assert_eq!(stats.file_bytes, EXPECTED_HEADER.len() as u64);
    assert_eq!(stats.live_bytes, EXPECTED_HEADER.len() as u64);
    assert_eq!(stats.dead_bytes, 0);
    assert_eq!(stats.recovered_bytes, 0);
}

#[test]
fn set_get_overwrite_and_delete() {
    let tmp = TempDb::new("crud");
    let engine = Engine::open(tmp.path()).unwrap();

    let v1 = engine.set_versioned(b"name", b"alice").unwrap();
    let v2 = engine.set_versioned(b"role", b"engineer").unwrap();
    assert!(v1 >= 1 && v2 > v1);
    assert_eq!(engine.len(), 2);
    assert!(engine.contains_key(b"name"));
    assert_eq!(engine.get(b"name").unwrap(), Some(b"alice".to_vec()));
    assert_eq!(
        engine.get_versioned(b"role").unwrap(),
        Some(VersionedValue {
            value: b"engineer".to_vec(),
            version: v2,
        })
    );

    // Overwrite: newer version wins and dead bytes accumulate.
    let v3 = engine.set_versioned(b"name", b"bob").unwrap();
    assert!(v3 > v2);
    assert_eq!(engine.get(b"name").unwrap(), Some(b"bob".to_vec()));
    assert!(engine.stats().dead_bytes > 0);

    // Delete writes a tombstone; unrelated keys stay intact.
    engine.delete(b"name").unwrap();
    assert_eq!(engine.get(b"name").unwrap(), None);
    assert!(!engine.contains_key(b"name"));
    assert_eq!(engine.len(), 1);
    assert_eq!(engine.get(b"role").unwrap(), Some(b"engineer".to_vec()));

    // Setting a deleted key again brings it back with a higher version.
    let v4 = engine.set_versioned(b"name", b"carol").unwrap();
    assert!(v4 > v3);
    assert_eq!(engine.get(b"name").unwrap(), Some(b"carol".to_vec()));
}

#[test]
fn persists_across_reopen() {
    let tmp = TempDb::new("reopen");
    let v2_saved;

    {
        let engine = Engine::open(tmp.path()).unwrap();
        engine.set(b"k1", b"v1").unwrap();
        v2_saved = engine.set_versioned(b"k2", b"v2").unwrap();
        engine.delete(b"k1").unwrap();
    }

    {
        let engine = Engine::open(tmp.path()).unwrap();
        assert_eq!(engine.get(b"k1").unwrap(), None);
        assert_eq!(
            engine.get_versioned(b"k2").unwrap(),
            Some(VersionedValue {
                value: b"v2".to_vec(),
                version: v2_saved,
            })
        );

        let v3 = engine.set_versioned(b"k3", b"v3").unwrap();
        assert!(v3 > v2_saved);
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
    let engine = Engine::open(tmp.path()).unwrap();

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
    let engine = Engine::open(tmp.path()).unwrap();

    engine.delete(b"ghost").unwrap();
    assert_eq!(engine.get(b"ghost").unwrap(), None);
    assert_eq!(engine.len(), 0);
}

#[test]
fn golden_v2_on_disk_wire_format() {
    let tmp = TempDb::new("golden-wire-v2");
    let engine = Engine::open(tmp.path()).unwrap();
    engine.set(b"k", b"val").unwrap();
    engine.delete(b"k").unwrap();
    drop(engine);

    let bytes = fs::read(tmp.path()).unwrap();
    assert_eq!(&bytes[..8], EXPECTED_HEADER);

    // Frame 1: Set("k", "val", version=1)
    // tag=0x01, payload_len=16+1+3=20, version=1, key_len=1, val_len=3, "k", "val", crc32(4B)
    let set_frame_end = 8 + 1 + 4 + 20 + 4;
    assert_eq!(bytes[8], 0x01);
    assert_eq!(u32::from_le_bytes(bytes[9..13].try_into().unwrap()), 20);
    assert_eq!(u64::from_le_bytes(bytes[13..21].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(bytes[21..25].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(bytes[25..29].try_into().unwrap()), 3);
    assert_eq!(&bytes[29..33], b"kval");

    // Frame 2: Delete("k")
    // tag=0x02, payload_len=4+1=5, key_len=1, "k", crc32(4B)
    let del_start = set_frame_end;
    let del_end = del_start + 1 + 4 + 5 + 4;
    assert_eq!(bytes[del_start], 0x02);
    assert_eq!(
        u32::from_le_bytes(bytes[del_start + 1..del_start + 5].try_into().unwrap()),
        5
    );
    assert_eq!(
        u32::from_le_bytes(bytes[del_start + 5..del_start + 9].try_into().unwrap()),
        1
    );
    assert_eq!(bytes[del_start + 9], b'k');
    assert_eq!(bytes.len(), del_end);
}

#[test]
fn torn_tail_crash_recovery_truncates_and_heals_on_open() {
    // 1. Truncated trailing header
    {
        let tmp = TempDb::new("torn-header");
        let valid_len;
        {
            let engine = Engine::open(tmp.path()).unwrap();
            engine.set(b"ok", b"yes").unwrap();
            valid_len = fs::metadata(tmp.path()).unwrap().len();
        }
        let mut raw = FsOpenOptions::new().append(true).open(tmp.path()).unwrap();
        raw.write_all(&[0x01, 0x05]).unwrap();
        drop(raw);

        // Read-only rejects torn tail by default without modifying file.
        let ro_err = Engine::open_read_only(tmp.path()).unwrap_err();
        assert!(matches!(
            ro_err,
            Error::CorruptRecord { offset, .. } if offset == valid_len
        ));
        assert_eq!(fs::metadata(tmp.path()).unwrap().len(), valid_len + 2);

        // Read-only with recover_torn_tail(true) reads valid prefix without truncating disk.
        {
            let ro_ok = OpenOptions::new()
                .read_only(true)
                .recover_torn_tail(true)
                .open(tmp.path())
                .unwrap();
            assert_eq!(ro_ok.get(b"ok").unwrap(), Some(b"yes".to_vec()));
            assert_eq!(ro_ok.stats().recovered_bytes, 2);
            assert_eq!(fs::metadata(tmp.path()).unwrap().len(), valid_len + 2);
        }

        // Writable open with recover_torn_tail(false) rejects torn tail.
        let strict_err = OpenOptions::new()
            .recover_torn_tail(false)
            .open(tmp.path())
            .unwrap_err();
        assert!(matches!(
            strict_err,
            Error::CorruptRecord { offset, .. } if offset == valid_len
        ));

        // Default writable open truncates torn tail and heals the file.
        {
            let engine = Engine::open(tmp.path()).unwrap();
            assert_eq!(engine.stats().recovered_bytes, 2);
            assert_eq!(fs::metadata(tmp.path()).unwrap().len(), valid_len);
            assert_eq!(engine.get(b"ok").unwrap(), Some(b"yes".to_vec()));
            engine.set(b"after", b"recovery").unwrap();
        }

        // Subsequent reopen is clean with 0 recovered bytes.
        let engine = Engine::open_read_only(tmp.path()).unwrap();
        assert_eq!(engine.stats().recovered_bytes, 0);
        assert_eq!(engine.get(b"ok").unwrap(), Some(b"yes".to_vec()));
        assert_eq!(engine.get(b"after").unwrap(), Some(b"recovery".to_vec()));
    }

    // 2. Torn multi-key batch (missing final 5 bytes) rolls back ALL ops in the batch.
    {
        let tmp = TempDb::new("torn-batch");
        let valid_len;
        {
            let engine = Engine::open(tmp.path()).unwrap();
            engine.set(b"base", b"1").unwrap();
            valid_len = fs::metadata(tmp.path()).unwrap().len();
            let mut batch = WriteBatch::new();
            batch
                .set(b"b1", b"val1")
                .set(b"b2", b"val2")
                .delete(b"base");
            engine.write_batch(&batch).unwrap();
        }
        let full_len = fs::metadata(tmp.path()).unwrap().len();
        let file = FsOpenOptions::new().write(true).open(tmp.path()).unwrap();
        file.set_len(full_len - 5).unwrap();
        drop(file);

        let engine = Engine::open(tmp.path()).unwrap();
        assert_eq!(engine.stats().recovered_bytes, full_len - 5 - valid_len);
        assert_eq!(engine.get(b"base").unwrap(), Some(b"1".to_vec()));
        assert_eq!(engine.get(b"b1").unwrap(), None);
        assert_eq!(engine.get(b"b2").unwrap(), None);
    }

    // 3. Bit-flipped checksum on final frame -> truncated and recovered.
    {
        let tmp = TempDb::new("torn-crc-tail");
        let valid_len;
        {
            let engine = Engine::open(tmp.path()).unwrap();
            engine.set(b"first", b"safe").unwrap();
            valid_len = fs::metadata(tmp.path()).unwrap().len();
            engine.set(b"second", b"torn").unwrap();
        }
        let mut bytes = fs::read(tmp.path()).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        fs::write(tmp.path(), &bytes).unwrap();

        let engine = Engine::open(tmp.path()).unwrap();
        assert_eq!(engine.get(b"first").unwrap(), Some(b"safe".to_vec()));
        assert_eq!(engine.get(b"second").unwrap(), None);
        assert_eq!(fs::metadata(tmp.path()).unwrap().len(), valid_len);
    }

    // 4. All-zero trailing allocation (power loss zero-fill) -> truncated and recovered.
    {
        let tmp = TempDb::new("torn-zeros");
        let valid_len;
        {
            let engine = Engine::open(tmp.path()).unwrap();
            engine.set(b"k", b"v").unwrap();
            valid_len = fs::metadata(tmp.path()).unwrap().len();
        }
        let mut raw = FsOpenOptions::new().append(true).open(tmp.path()).unwrap();
        raw.write_all(&[0u8; 4096]).unwrap();
        drop(raw);

        let engine = Engine::open(tmp.path()).unwrap();
        assert_eq!(engine.stats().recovered_bytes, 4096);
        assert_eq!(fs::metadata(tmp.path()).unwrap().len(), valid_len);
        assert_eq!(engine.get(b"k").unwrap(), Some(b"v".to_vec()));
    }
}

#[test]
fn mid_file_corruption_is_never_silently_truncated() {
    let tmp = TempDb::new("mid-corrupt");
    let frame1_offset = EXPECTED_HEADER.len() as u64;
    let frame1_end;
    {
        let engine = Engine::open(tmp.path()).unwrap();
        engine.set(b"k1", b"v1").unwrap();
        frame1_end = fs::metadata(tmp.path()).unwrap().len();
        engine.set(b"k2", b"v2").unwrap();
    }

    // Flip a byte inside frame 1 while frame 2 remains valid after it.
    let mut bytes = fs::read(tmp.path()).unwrap();
    bytes[(frame1_end - 6) as usize] ^= 0x40;
    fs::write(tmp.path(), &bytes).unwrap();

    // Writable open MUST reject mid-file corruption rather than truncating k1 + k2!
    let err = Engine::open(tmp.path()).unwrap_err();
    assert!(matches!(
        err,
        Error::CorruptRecord {
            offset,
            detail: "checksum mismatch"
        } if offset == frame1_offset
    ));
    assert_eq!(fs::read(tmp.path()).unwrap(), bytes);
}

#[test]
fn prefix_and_range_scans_return_sorted_live_keys() {
    let tmp = TempDb::new("prefix");
    let engine = Engine::open(tmp.path()).unwrap();

    engine.set(b"user:3", b"carol").unwrap();
    engine.set(b"user:1", b"alice").unwrap();
    engine.set(b"user:2", b"bob").unwrap();
    engine.set(b"conv:1", b"chat").unwrap();
    engine.set(b"user:2", b"robert").unwrap();
    engine.delete(b"user:1").unwrap();
    // Edge case: prefix of all 0xFF bytes (tests unbounded upper bound).
    engine.set(b"\xff\xffa", b"max-a").unwrap();
    engine.set(b"\xff\xffb", b"max-b").unwrap();

    assert_eq!(
        engine.keys_with_prefix(b"user:"),
        vec![b"user:2".to_vec(), b"user:3".to_vec()]
    );
    assert_eq!(
        engine.scan_prefix(b"user:").unwrap(),
        vec![
            (b"user:2".to_vec(), b"robert".to_vec()),
            (b"user:3".to_vec(), b"carol".to_vec()),
        ]
    );
    assert_eq!(
        engine.scan_prefix(b"\xff\xff").unwrap(),
        vec![
            (b"\xff\xffa".to_vec(), b"max-a".to_vec()),
            (b"\xff\xffb".to_vec(), b"max-b".to_vec()),
        ]
    );
    assert!(engine.keys_with_prefix(b"nonexistent:").is_empty());
    assert_eq!(
        engine.keys(),
        vec![
            b"conv:1".to_vec(),
            b"user:2".to_vec(),
            b"user:3".to_vec(),
            b"\xff\xffa".to_vec(),
            b"\xff\xffb".to_vec(),
        ]
    );
}

#[test]
fn write_batch_atomic_commit_and_preconditions() {
    let tmp = TempDb::new("batch");
    let engine = Engine::open(tmp.path()).unwrap();

    let v_conv = engine.set_versioned(b"conv:1", b"members=[a,b]").unwrap();
    engine.set(b"cursor:b", b"10").unwrap();

    // Empty batch is a clean no-op.
    let before_len = fs::metadata(tmp.path()).unwrap().len();
    engine.write_batch(&WriteBatch::new()).unwrap();
    assert_eq!(fs::metadata(tmp.path()).unwrap().len(), before_len);

    // Precondition mismatch rejects the entire batch without touching disk.
    let mut bad_batch = WriteBatch::new();
    bad_batch
        .expect_version(b"conv:1", Some(v_conv + 99))
        .set(b"conv:1", b"stale-overwrite")
        .delete(b"cursor:b");
    let err = engine.write_batch(&bad_batch).unwrap_err();
    assert!(matches!(
        err,
        Error::VersionConflict {
            ref key,
            expected: Some(exp),
            actual: Some(act),
        } if key == b"conv:1" && exp == v_conv + 99 && act == v_conv
    ));
    assert_eq!(fs::metadata(tmp.path()).unwrap().len(), before_len);
    assert_eq!(engine.get(b"cursor:b").unwrap(), Some(b"10".to_vec()));

    // Matching precondition commits all 4 ops atomically in one frame, including duplicate key override.
    let mut good_batch = WriteBatch::new();
    good_batch
        .expect_version(b"conv:1", Some(v_conv))
        .expect_version(b"audit:1", None)
        .set(b"conv:1", b"intermediate")
        .set(b"conv:1", b"members=[a]")
        .delete(b"cursor:b")
        .set(b"audit:1", b"removed-b");
    assert_eq!(good_batch.len(), 4);
    assert!(!good_batch.is_empty());
    engine.write_batch(&good_batch).unwrap();

    assert_eq!(
        engine.get(b"conv:1").unwrap(),
        Some(b"members=[a]".to_vec())
    );
    assert_eq!(engine.get(b"cursor:b").unwrap(), None);
    assert_eq!(engine.get(b"audit:1").unwrap(), Some(b"removed-b".to_vec()));

    // Verify batch survives reopen identically.
    drop(engine);
    let reopened = Engine::open_read_only(tmp.path()).unwrap();
    assert_eq!(
        reopened.get(b"conv:1").unwrap(),
        Some(b"members=[a]".to_vec())
    );
    assert_eq!(reopened.get(b"cursor:b").unwrap(), None);
    assert_eq!(
        reopened.get(b"audit:1").unwrap(),
        Some(b"removed-b".to_vec())
    );
}

#[test]
fn cas_versioned_and_value_based_operations() {
    let tmp = TempDb::new("cas");
    let engine = Engine::open(tmp.path()).unwrap();

    // Create-if-absent via set_if_version(None).
    let CasOutcome::Applied { version: Some(v1) } =
        engine.set_if_version(b"group:1", None, b"v1").unwrap()
    else {
        panic!("expected Applied");
    };

    // Second create-if-absent conflicts.
    assert_eq!(
        engine.set_if_version(b"group:1", None, b"dup").unwrap(),
        CasOutcome::Conflict {
            current_version: Some(v1)
        }
    );

    // Concurrent update B succeeds with v1 -> v2.
    let CasOutcome::Applied { version: Some(v2) } = engine
        .set_if_version(b"group:1", Some(v1), b"kicked-carol")
        .unwrap()
    else {
        panic!("expected Applied");
    };
    assert!(v2 > v1);

    // Stale update A using v1 is rejected (cannot resurrect Carol!).
    assert_eq!(
        engine
            .set_if_version(b"group:1", Some(v1), b"renamed-with-carol")
            .unwrap(),
        CasOutcome::Conflict {
            current_version: Some(v2)
        }
    );
    assert_eq!(
        engine.get(b"group:1").unwrap(),
        Some(b"kicked-carol".to_vec())
    );

    // Value-based compare_and_swap.
    assert_eq!(
        engine
            .compare_and_swap(b"group:1", Some(b"wrong"), Some(b"nope"))
            .unwrap(),
        CasOutcome::Conflict {
            current_version: Some(v2)
        }
    );
    let CasOutcome::Applied { version: Some(v3) } = engine
        .compare_and_swap(b"group:1", Some(b"kicked-carol"), Some(b"final"))
        .unwrap()
    else {
        panic!("expected Applied");
    };

    // delete_if_version rejects stale version, succeeds on current version.
    assert_eq!(
        engine.delete_if_version(b"group:1", v2).unwrap(),
        CasOutcome::Conflict {
            current_version: Some(v3)
        }
    );
    assert_eq!(
        engine.delete_if_version(b"group:1", v3).unwrap(),
        CasOutcome::Applied { version: None }
    );
    assert_eq!(engine.get(b"group:1").unwrap(), None);
}

#[test]
fn compaction_reclaims_bloat_preserves_versions_and_keeps_lock() {
    let tmp = TempDb::new("compact");
    let engine = Engine::open(tmp.path()).unwrap();

    // Generate heavy overwrite + delete bloat.
    for i in 0..100u32 {
        let val = format!("payload-{i:04}-{}", "x".repeat(256));
        engine.set(b"hot:key", val.as_bytes()).unwrap();
    }
    for i in 0..50u32 {
        let k = format!("ephemeral:{i}");
        engine.set(k.as_bytes(), b"temp-data").unwrap();
        engine.delete(k.as_bytes()).unwrap();
    }
    let v_keep = engine.set_versioned(b"keep:me", b"precious").unwrap();
    let v_hot = engine.get_versioned(b"hot:key").unwrap().unwrap().version;

    let before = engine.stats();
    assert_eq!(before.live_keys, 2);
    assert!(before.dead_bytes > 20_000);

    let report = engine.compact().unwrap();
    assert_eq!(report.live_keys, 2);
    assert_eq!(report.bytes_before, before.file_bytes);
    assert!(report.bytes_after < report.bytes_before / 10);

    let after = engine.stats();
    assert_eq!(after.live_keys, 2);
    assert_eq!(after.file_bytes, report.bytes_after);
    assert_eq!(after.dead_bytes, 0);

    // Exact values and versions preserved across compaction.
    assert_eq!(
        engine.get_versioned(b"keep:me").unwrap(),
        Some(VersionedValue {
            value: b"precious".to_vec(),
            version: v_keep,
        })
    );
    assert_eq!(
        engine.get_versioned(b"hot:key").unwrap().unwrap().version,
        v_hot
    );

    // Exclusive lock MUST still be held on the newly compacted file!
    assert!(matches!(Engine::open(tmp.path()), Err(Error::Locked)));

    // Unix permissions remain 0o600 after compaction.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(tmp.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Further writes after compaction persist cleanly across reopen.
    let v_new = engine.set_versioned(b"post:compact", b"ok").unwrap();
    assert!(v_new > v_keep);
    drop(engine);

    let reopened = Engine::open_read_only(tmp.path()).unwrap();
    assert_eq!(reopened.len(), 3);
    assert_eq!(
        reopened.get(b"keep:me").unwrap(),
        Some(b"precious".to_vec())
    );
    assert_eq!(reopened.get(b"post:compact").unwrap(), Some(b"ok".to_vec()));
    assert_eq!(
        reopened.get_versioned(b"keep:me").unwrap().unwrap().version,
        v_keep
    );
}

#[test]
fn file_locking_permissions_and_symlink_protection() {
    let tmp = TempDb::new("security");

    {
        let rw = Engine::open(tmp.path()).unwrap();
        rw.set(b"secret", b"top-secret").unwrap();

        // Exclusive lock prevents second writable OR read-only handle.
        assert!(matches!(Engine::open(tmp.path()), Err(Error::Locked)));
        assert!(matches!(
            Engine::open_read_only(tmp.path()),
            Err(Error::Locked)
        ));

        // Explicit lock(false) opt-out can inspect without locking.
        let unlocked = OpenOptions::new()
            .read_only(true)
            .lock(false)
            .open(tmp.path())
            .unwrap();
        assert_eq!(
            unlocked.get(b"secret").unwrap(),
            Some(b"top-secret".to_vec())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(tmp.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    // Two concurrent read-only handles share the lock cleanly.
    {
        let ro1 = Engine::open_read_only(tmp.path()).unwrap();
        let ro2 = Engine::open_read_only(tmp.path()).unwrap();
        assert_eq!(ro1.get(b"secret").unwrap(), Some(b"top-secret".to_vec()));
        assert_eq!(ro2.get(b"secret").unwrap(), Some(b"top-secret".to_vec()));
        // Writable open while read-only shared locks are held fails with Locked.
        assert!(matches!(Engine::open(tmp.path()), Err(Error::Locked)));
    }

    // Symlink protection (`O_NOFOLLOW`) on Unix.
    #[cfg(unix)]
    {
        let link = TempDb::new("symlink");
        std::os::unix::fs::symlink(tmp.path(), link.path()).unwrap();

        assert!(matches!(Engine::open(link.path()), Err(Error::Io(_))));
        assert!(matches!(
            Engine::open_read_only(link.path()),
            Err(Error::Io(_))
        ));

        // Opting out with no_follow(false) allows following the symlink.
        let followed = OpenOptions::new()
            .read_only(true)
            .no_follow(false)
            .open(link.path())
            .unwrap();
        assert_eq!(
            followed.get(b"secret").unwrap(),
            Some(b"top-secret".to_vec())
        );
    }
}

#[test]
fn concurrent_readers_writers_cas_and_compaction() {
    let tmp = TempDb::new("concurrency");
    let engine = Arc::new(Engine::open(tmp.path()).unwrap());

    for i in 0..20u32 {
        engine
            .set(
                format!("seed:{i:02}").as_bytes(),
                format!("seed-val-{i}").as_bytes(),
            )
            .unwrap();
    }
    engine.set(b"counter", &0u64.to_le_bytes()).unwrap();

    let barrier = Arc::new(Barrier::new(11));
    let mut handles = Vec::new();

    // 6 concurrent reader threads calling get + scan_prefix continuously.
    for _ in 0..6 {
        let eng = Arc::clone(&engine);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for iter in 0..80 {
                let k = format!("seed:{:02}", iter % 20);
                let val = eng.get(k.as_bytes()).unwrap().unwrap();
                assert_eq!(val, format!("seed-val-{}", iter % 20).as_bytes());
                let scanned = eng.scan_prefix(b"seed:").unwrap();
                assert_eq!(scanned.len(), 20);
            }
        }));
    }

    // 4 concurrent CAS writer threads each incrementing `counter` 25 times (= 100 total).
    for tid in 0..4u32 {
        let eng = Arc::clone(&engine);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for step in 0..25u32 {
                // Also write per-thread keys via batch.
                let mut batch = WriteBatch::new();
                batch.set(
                    format!("worker:{tid}:{step:02}"),
                    format!("data-{tid}-{step}"),
                );
                eng.write_batch(&batch).unwrap();

                // Atomic CAS increment loop on shared `counter`.
                loop {
                    let cur = eng.get_versioned(b"counter").unwrap().unwrap();
                    let n = u64::from_le_bytes(cur.value.try_into().unwrap());
                    let next = (n + 1).to_le_bytes();
                    match eng
                        .set_if_version(b"counter", Some(cur.version), &next)
                        .unwrap()
                    {
                        CasOutcome::Applied { .. } => break,
                        CasOutcome::Conflict { .. } => continue,
                    }
                }
            }
        }));
    }

    // 1 concurrent compactor thread compacting repeatedly mid-flight.
    {
        let eng = Arc::clone(&engine);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for _ in 0..8 {
                eng.compact().unwrap();
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let final_counter =
        u64::from_le_bytes(engine.get(b"counter").unwrap().unwrap().try_into().unwrap());
    assert_eq!(final_counter, 100);
    assert_eq!(engine.keys_with_prefix(b"worker:").len(), 100);

    // Reopen cleanly after heavy concurrent writes + compactions.
    drop(engine);
    let reopened = Engine::open_read_only(tmp.path()).unwrap();
    assert_eq!(reopened.len(), 121);
    assert_eq!(
        u64::from_le_bytes(
            reopened
                .get(b"counter")
                .unwrap()
                .unwrap()
                .try_into()
                .unwrap()
        ),
        100
    );
}

#[test]
fn round_trips_large_payloads_and_reads_via_index() {
    let tmp = TempDb::new("large-skip");
    let engine = Engine::open(tmp.path()).unwrap();

    let large_a: Vec<u8> = (0..250_000).map(|i| (i % 251) as u8).collect();
    let large_b: Vec<u8> = (0..250_000).map(|i| ((i * 7) % 251) as u8).collect();

    engine.set(b"other-longer-key", &large_a).unwrap();
    engine.set(b"targeX", &large_b).unwrap();
    engine.set(b"target", &large_a).unwrap();

    assert_eq!(engine.get(b"target").unwrap(), Some(large_a.clone()));
    assert_eq!(engine.get(b"targeX").unwrap(), Some(large_b.clone()));
    assert_eq!(engine.get(b"missing").unwrap(), None);

    drop(engine);
    let reopened = Engine::open_read_only(tmp.path()).unwrap();
    assert_eq!(reopened.get(b"target").unwrap(), Some(large_a));
    assert_eq!(reopened.get(b"targeX").unwrap(), Some(large_b));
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
        let rw = Engine::open(tmp.path()).unwrap();
        rw.set(b"lang", b"rust").unwrap();
    }

    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o444)).unwrap();

    let ro = Engine::open_read_only(tmp.path()).unwrap();
    assert_eq!(ro.get(b"lang").unwrap(), Some(b"rust".to_vec()));
    assert!(matches!(ro.set(b"lang", b"go"), Err(Error::ReadOnly)));
    assert!(matches!(ro.delete(b"lang"), Err(Error::ReadOnly)));
    assert!(matches!(
        ro.write_batch(&WriteBatch::new()),
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        ro.set_if_version(b"lang", None, b"go"),
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        ro.delete_if_version(b"lang", 1),
        Err(Error::ReadOnly)
    ));
    assert!(matches!(
        ro.compare_and_swap(b"lang", Some(b"rust"), Some(b"go")),
        Err(Error::ReadOnly)
    ));
    assert!(matches!(ro.compact(), Err(Error::ReadOnly)));
    assert_eq!(ro.get(b"lang").unwrap(), Some(b"rust".to_vec()));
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

    let short = TempDb::new("short-file");
    fs::write(short.path(), b"DBK").unwrap();
    assert!(matches!(
        Engine::open(short.path()),
        Err(Error::InvalidFormat {
            detail: "truncated file header"
        })
    ));
    assert_eq!(fs::read(short.path()).unwrap(), b"DBK");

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
    let v1_file = TempDb::new("v1-version");
    fs::write(v1_file.path(), b"DBKV\x01\x00\x00\x00").unwrap();
    assert!(matches!(
        Engine::open(v1_file.path()),
        Err(Error::UnsupportedVersion { version: 1 })
    ));
    assert!(matches!(
        Engine::open_read_only(v1_file.path()),
        Err(Error::UnsupportedVersion { version: 1 })
    ));

    let bad_res = TempDb::new("bad-reserved");
    fs::write(bad_res.path(), b"DBKV\x02\x00\x00\x01").unwrap();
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

    let engine = Engine::open(original.path()).unwrap();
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
    assert!(Error::Locked.to_string().contains("locked"));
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
    assert!(
        Error::VersionConflict {
            key: b"k".to_vec(),
            expected: Some(1),
            actual: Some(2),
        }
        .to_string()
        .contains("version conflict")
    );
    assert!(Error::ReadOnly.source().is_none());
    assert!(Error::Locked.source().is_none());
}
