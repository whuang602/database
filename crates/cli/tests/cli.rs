use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_db");

struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn new(name: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("db-cli-{name}-{pid}-{id}.db"));
        let _ = fs::remove_file(&path);
        Self { path }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[test]
fn cli_set_get_overwrite_delete_roundtrip() {
    let tmp = TempFile::new("roundtrip");
    let db_path = tmp.path.to_str().unwrap();

    // Missing key exits 1 with empty stdout.
    let out = Command::new(BIN)
        .args(["--path", db_path, "get", "greeting"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());

    // Set key -> exits 0.
    let out = Command::new(BIN)
        .args(["--path", db_path, "set", "greeting", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success());

    // Get returns stored value.
    let out = Command::new(BIN)
        .args(["--path", db_path, "get", "greeting"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");

    // Overwrite updates value.
    let out = Command::new(BIN)
        .args(["--path", db_path, "set", "greeting", "world"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = Command::new(BIN)
        .args(["--path", db_path, "get", "greeting"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "world\n");

    // Delete removes key.
    let out = Command::new(BIN)
        .args(["--path", db_path, "delete", "greeting"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = Command::new(BIN)
        .args(["--path", db_path, "get", "greeting"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn cli_invalid_usage_exits_with_code_2() {
    let out = Command::new(BIN)
        .args(["set", "missing-val"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
}
