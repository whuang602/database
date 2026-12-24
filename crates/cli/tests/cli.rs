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
        Self::from_path(path)
    }

    fn from_path(path: PathBuf) -> Self {
        let _ = fs::remove_file(&path);
        Self { path }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o644));
        }
        let _ = fs::remove_file(&self.path);
    }
}

#[test]
fn cli_get_on_missing_db_exits_2_and_creates_nothing() {
    let tmp = TempFile::new("missing");

    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["get", "greeting"])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&tmp.path.display().to_string()),
        "expected path in stderr, got: {stderr}"
    );
    assert!(
        !tmp.path.exists(),
        "get must not create a missing database file"
    );
}

#[test]
fn cli_set_get_overwrite_delete_roundtrip() {
    let tmp = TempFile::new("roundtrip");

    // Set key -> exits 0.
    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["set", "greeting", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success());

    // Get returns stored value.
    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["get", "greeting"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"hello\n");

    // Overwrite updates value.
    let out = Command::new(BIN)
        .arg("-p")
        .arg(&tmp.path)
        .args(["set", "greeting", "world"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = Command::new(BIN)
        .arg("-p")
        .arg(&tmp.path)
        .args(["get", "greeting"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"world\n");

    // Delete removes key.
    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["delete", "greeting"])
        .output()
        .unwrap();
    assert!(out.status.success());

    // Missing key exits 1 with "not found" on stderr and empty stdout.
    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["get", "greeting"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not found"));

    // Verify `del` alias works end-to-end too.
    let out = Command::new(BIN)
        .arg("-p")
        .arg(&tmp.path)
        .args(["set", "temp", "val"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = Command::new(BIN)
        .arg("-p")
        .arg(&tmp.path)
        .args(["del", "temp"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = Command::new(BIN)
        .arg("-p")
        .arg(&tmp.path)
        .args(["get", "temp"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not found"));
}

#[cfg(unix)]
#[test]
fn cli_get_on_readonly_db_succeeds() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempFile::new("readonly");

    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["set", "k", "readonly-value"])
        .output()
        .unwrap();
    assert!(out.status.success());

    fs::set_permissions(&tmp.path, fs::Permissions::from_mode(0o444)).unwrap();

    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["get", "k"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected exit 0 on 0444 db, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"readonly-value\n");
}

#[test]
fn cli_set_on_existing_non_db_file_exits_2_and_preserves_bytes() {
    let tmp = TempFile::new("non-db");
    let original = b"hello plain text file\n";
    fs::write(&tmp.path, original).unwrap();

    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["set", "k", "v"])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&tmp.path.display().to_string()),
        "expected path in stderr, got: {stderr}"
    );
    assert_eq!(fs::read(&tmp.path).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn cli_handles_non_utf8_path_key_and_value() {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let mut filename = format!("db-cli-nonutf8-{}-", std::process::id()).into_bytes();
    filename.extend_from_slice(&[0xff, 0xfe]);
    filename.extend_from_slice(b".db");
    let tmp = TempFile::from_path(std::env::temp_dir().join(OsString::from_vec(filename)));

    let key = OsString::from_vec(vec![b'k', 0xff, b'1']);
    let value = OsString::from_vec(vec![b'v', 0xfe, 0x80, b'2']);

    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .arg("set")
        .arg(&key)
        .arg(&value)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Round-trip via `--path=<non-utf8>` form as well.
    let mut path_arg = b"--path=".to_vec();
    path_arg.extend_from_slice(tmp.path.as_os_str().as_bytes());
    let out = Command::new(BIN)
        .arg(OsString::from_vec(path_arg))
        .arg("get")
        .arg(&key)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, vec![b'v', 0xfe, 0x80, b'2', b'\n']);

    // Invalid non-UTF-8 option/subcommand exits 2, never panics (101).
    let out = Command::new(BIN)
        .arg(OsString::from_vec(vec![b'-', 0xff]))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    let out = Command::new(BIN)
        .arg(OsString::from_vec(vec![0xff, 0xfe]))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn cli_help_and_invalid_usage() {
    let out = Command::new(BIN).arg("--help").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Usage:"));

    let tmp = TempFile::new("usage");
    let out = Command::new(BIN)
        .arg("--path")
        .arg(&tmp.path)
        .args(["set", "missing-val"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
    assert!(!tmp.path.exists());
}
