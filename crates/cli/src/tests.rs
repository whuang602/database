use super::*;

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

#[test]
fn parses_set_get_delete_with_default_path() {
    assert_eq!(
        parse_args(args(&["set", "k", "v"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Set {
                key: b"k".to_vec(),
                value: b"v".to_vec(),
            },
        }
    );

    assert_eq!(
        parse_args(args(&["get", "k"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Get { key: b"k".to_vec() },
        }
    );

    assert_eq!(
        parse_args(args(&["del", "k"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Delete { key: b"k".to_vec() },
        }
    );

    assert_eq!(
        parse_args(args(&["keys"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Keys { prefix: Vec::new() },
        }
    );

    assert_eq!(
        parse_args(args(&["keys", "user:"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Keys {
                prefix: b"user:".to_vec(),
            },
        }
    );

    assert_eq!(
        parse_args(args(&["compact"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Compact,
        }
    );

    assert_eq!(
        parse_args(args(&["stats"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Stats,
        }
    );
}

#[test]
fn parses_custom_path_forms_and_help() {
    assert_eq!(
        parse_args(args(&["-p", "/tmp/a.db", "delete", "foo"])).unwrap(),
        Action::Run {
            path: PathBuf::from("/tmp/a.db"),
            command: Command::Delete {
                key: b"foo".to_vec(),
            },
        }
    );

    assert_eq!(
        parse_args(args(&["--path=/tmp/b.db", "get", "-key"])).unwrap(),
        Action::Run {
            path: PathBuf::from("/tmp/b.db"),
            command: Command::Get {
                key: b"-key".to_vec(),
            },
        }
    );

    assert_eq!(parse_args(args(&["--help"])).unwrap(), Action::Help);
    assert_eq!(parse_args(args(&["-h"])).unwrap(), Action::Help);
    assert_eq!(
        parse_args(args(&["delete", "--help"])).unwrap(),
        Action::Help
    );
    assert_eq!(parse_args(args(&["get", "--help"])).unwrap(), Action::Help);
    assert_eq!(parse_args(args(&["set", "--help"])).unwrap(), Action::Help);
    assert_eq!(parse_args(args(&["del", "-h"])).unwrap(), Action::Help);
    assert_eq!(
        parse_args(args(&["set", "k", "--help"])).unwrap(),
        Action::Help
    );
}

#[test]
fn parses_end_of_options_and_negative_positionals() {
    // `--` before subcommand ends global option parsing.
    assert_eq!(
        parse_args(args(&["--", "get", "k"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Get { key: b"k".to_vec() },
        }
    );

    // `--` after subcommand allows flag-like literals, including `--`.
    assert_eq!(
        parse_args(args(&["get", "--", "--help"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Get {
                key: b"--help".to_vec(),
            },
        }
    );
    assert_eq!(
        parse_args(args(&["set", "--", "--path", "val"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Set {
                key: b"--path".to_vec(),
                value: b"val".to_vec(),
            },
        }
    );
    assert_eq!(
        parse_args(args(&["set", "--", "--", "v"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Set {
                key: b"--".to_vec(),
                value: b"v".to_vec(),
            },
        }
    );

    // Normal negative numbers/keys still work without `--`.
    assert_eq!(
        parse_args(args(&["set", "temp", "-5"])).unwrap(),
        Action::Run {
            path: PathBuf::from(DEFAULT_DB_PATH),
            command: Command::Set {
                key: b"temp".to_vec(),
                value: b"-5".to_vec(),
            },
        }
    );
}

#[test]
fn rejects_invalid_invocations() {
    assert!(
        parse_args(args(&[]))
            .unwrap_err()
            .contains("missing command")
    );
    assert!(
        parse_args(args(&["--"]))
            .unwrap_err()
            .contains("missing command")
    );
    assert!(
        parse_args(args(&["--unknown", "get", "k"]))
            .unwrap_err()
            .contains("unknown option")
    );
    assert!(
        parse_args(args(&["--path"]))
            .unwrap_err()
            .contains("requires a file path")
    );
    assert!(
        parse_args(args(&["--path=", "get", "k"]))
            .unwrap_err()
            .contains("cannot be empty")
    );
    assert!(
        parse_args(args(&["set", "--path", "/tmp/x.db"]))
            .unwrap_err()
            .contains("must appear before 'set'")
    );
    assert!(
        parse_args(args(&["set", "k", "v", "--path", "/tmp/x.db"]))
            .unwrap_err()
            .contains("must appear before 'set'")
    );
    assert!(
        parse_args(args(&["delete", "-p"]))
            .unwrap_err()
            .contains("must appear before 'delete'")
    );
    assert!(
        parse_args(args(&["get", "--path=/tmp/x.db"]))
            .unwrap_err()
            .contains("must appear before 'get'")
    );
    assert!(
        parse_args(args(&["set", "only-key"]))
            .unwrap_err()
            .contains("set requires")
    );
    assert!(
        parse_args(args(&["set", "k", "v", "extra"]))
            .unwrap_err()
            .contains("unexpected argument")
    );
    assert!(
        parse_args(args(&["get"]))
            .unwrap_err()
            .contains("get requires")
    );
    assert!(
        parse_args(args(&["get", "--"]))
            .unwrap_err()
            .contains("get requires")
    );
    assert!(
        parse_args(args(&["get", "k", "extra"]))
            .unwrap_err()
            .contains("unexpected argument")
    );
    assert!(
        parse_args(args(&["scan"]))
            .unwrap_err()
            .contains("unknown command")
    );
}

#[cfg(unix)]
#[test]
fn parses_non_utf8_unix_args_without_panicking() {
    use std::os::unix::ffi::OsStringExt;

    let raw_path = OsString::from_vec(b"/tmp/db-\xff\xfe.db".to_vec());
    let raw_key = OsString::from_vec(vec![b'k', 0xff, 0x80]);
    let raw_val = OsString::from_vec(vec![b'v', 0xfe, 0x01]);

    assert_eq!(
        parse_args(vec![
            OsString::from("--path"),
            raw_path.clone(),
            OsString::from("set"),
            raw_key.clone(),
            raw_val.clone(),
        ])
        .unwrap(),
        Action::Run {
            path: PathBuf::from(&raw_path),
            command: Command::Set {
                key: vec![b'k', 0xff, 0x80],
                value: vec![b'v', 0xfe, 0x01],
            },
        }
    );

    let mut eq_path = b"--path=".to_vec();
    eq_path.extend_from_slice(b"/tmp/eq-\xff.db");
    assert_eq!(
        parse_args(vec![
            OsString::from_vec(eq_path),
            OsString::from("get"),
            raw_key,
        ])
        .unwrap(),
        Action::Run {
            path: PathBuf::from(OsString::from_vec(b"/tmp/eq-\xff.db".to_vec())),
            command: Command::Get {
                key: vec![b'k', 0xff, 0x80],
            },
        }
    );

    // Non-UTF-8 unknown option / command returns clean Err, never panics.
    assert!(
        parse_args(vec![OsString::from_vec(vec![b'-', 0xff])])
            .unwrap_err()
            .contains("unknown option")
    );
    assert!(
        parse_args(vec![OsString::from_vec(vec![0xff, 0xfe])])
            .unwrap_err()
            .contains("unknown command")
    );
}
