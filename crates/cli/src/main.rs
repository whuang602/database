//! Command-line interface for the local append-only key-value database.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use db_engine::Engine;

const DEFAULT_DB_PATH: &str = "data.db";

const USAGE: &str = "\
Usage:
  db [--path <file>] set [--] <key> <value>
  db [--path <file>] get [--] <key>
  db [--path <file>] delete [--] <key>
  db [--path <file>] del [--] <key>
  db --help

Options:
  -p, --path <file>   Path to database file (also --path=<file>; default: data.db)
  -h, --help          Show this help message
  --                  End option parsing (treat following arguments literally)";

/// Exit code returned by `get` when the requested key does not exist.
const EXIT_NOT_FOUND: u8 = 1;
/// Exit code returned on invalid CLI arguments or storage engine errors.
const EXIT_ERROR: u8 = 2;

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Help,
    Run { path: PathBuf, command: Command },
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Set { key: Vec<u8>, value: Vec<u8> },
    Get { key: Vec<u8> },
    Delete { key: Vec<u8> },
}

enum ExecError {
    Engine(db_engine::Error),
    Stdout(io::Error),
}

fn main() -> ExitCode {
    let action = match parse_args(env::args_os().skip(1)) {
        Ok(action) => action,
        Err(msg) => {
            eprintln!("error: {msg}\n\n{USAGE}");
            return ExitCode::from(EXIT_ERROR);
        }
    };

    match action {
        Action::Help => match write_stdout_line(USAGE.as_bytes()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: stdout: {err}");
                ExitCode::from(EXIT_ERROR)
            }
        },
        Action::Run { path, command } => match execute(&path, command) {
            Ok(code) => code,
            Err(ExecError::Engine(err)) => {
                eprintln!("error: {}: {err}", path.display());
                ExitCode::from(EXIT_ERROR)
            }
            Err(ExecError::Stdout(err)) => {
                eprintln!("error: stdout: {err}");
                ExitCode::from(EXIT_ERROR)
            }
        },
    }
}

fn execute(path: &Path, command: Command) -> Result<ExitCode, ExecError> {
    match command {
        Command::Set { key, value } => {
            let mut engine = Engine::open(path).map_err(ExecError::Engine)?;
            engine.set(&key, &value).map_err(ExecError::Engine)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Get { key } => {
            let engine = Engine::open_read_only(path).map_err(ExecError::Engine)?;
            match engine.get(&key).map_err(ExecError::Engine)? {
                Some(value) => {
                    // Write raw value bytes directly followed by a trailing newline.
                    write_stdout_line(&value).map_err(ExecError::Stdout)?;
                    Ok(ExitCode::SUCCESS)
                }
                None => {
                    eprintln!("not found");
                    Ok(ExitCode::from(EXIT_NOT_FOUND))
                }
            }
        }
        Command::Delete { key } => {
            let mut engine = Engine::open(path).map_err(ExecError::Engine)?;
            engine.delete(&key).map_err(ExecError::Engine)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn write_stdout_line(bytes: &[u8]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    let res = stdout
        .write_all(bytes)
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush());
    match res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

/// Parses CLI arguments (excluding `argv[0]`) into an [`Action`].
fn parse_args<I>(args: I) -> Result<Action, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut iter = args.into_iter();
    let mut path = PathBuf::from(DEFAULT_DB_PATH);

    // Parse leading global options until the subcommand token is reached.
    let subcommand = loop {
        let Some(arg) = iter.next() else {
            return Err("missing command".to_string());
        };

        if arg == "-h" || arg == "--help" {
            return Ok(Action::Help);
        } else if arg == "--" {
            break iter.next().ok_or_else(|| "missing command".to_string())?;
        } else if arg == "-p" || arg == "--path" {
            let value = iter.next().ok_or_else(|| {
                format!("option '{}' requires a file path", arg.to_string_lossy())
            })?;
            if value.is_empty() {
                return Err("database path cannot be empty".to_string());
            }
            path = PathBuf::from(value);
        } else if let Some(value) = strip_os_prefix(&arg, "--path=") {
            if value.is_empty() {
                return Err("database path cannot be empty".to_string());
            }
            path = PathBuf::from(value);
        } else if arg.as_encoded_bytes().starts_with(b"-") {
            return Err(format!("unknown option '{}'", arg.to_string_lossy()));
        } else {
            break arg;
        }
    };

    let cmd_name = match subcommand.to_str() {
        Some(cmd @ ("set" | "get" | "delete" | "del")) => cmd,
        _ => {
            return Err(format!(
                "unknown command '{}'",
                subcommand.to_string_lossy()
            ));
        }
    };

    let mut raw_args: Vec<OsString> = iter.collect();
    let literal_mode = if raw_args.first().is_some_and(|a| a == "--") {
        raw_args.remove(0);
        true
    } else {
        false
    };

    if !literal_mode {
        if raw_args.iter().any(|a| a == "-h" || a == "--help") {
            return Ok(Action::Help);
        }
        if let Some(opt) = raw_args.iter().find(|a| is_global_path_option(a)) {
            return Err(format!(
                "global option '{}' must appear before '{cmd_name}' (use '--' before literal keys/values)",
                opt.to_string_lossy()
            ));
        }
    }

    let mut pos_iter = raw_args.into_iter();
    let command = match cmd_name {
        "set" => {
            let key = pos_iter
                .next()
                .ok_or_else(|| "set requires <key> and <value>".to_string())?;
            let value = pos_iter
                .next()
                .ok_or_else(|| "set requires <key> and <value>".to_string())?;
            expect_no_extra(&mut pos_iter, "set")?;
            Command::Set {
                key: os_string_to_bytes(key, "key")?,
                value: os_string_to_bytes(value, "value")?,
            }
        }
        "get" => {
            let key = pos_iter
                .next()
                .ok_or_else(|| "get requires <key>".to_string())?;
            expect_no_extra(&mut pos_iter, "get")?;
            Command::Get {
                key: os_string_to_bytes(key, "key")?,
            }
        }
        "delete" | "del" => {
            let key = pos_iter
                .next()
                .ok_or_else(|| format!("{cmd_name} requires <key>"))?;
            expect_no_extra(&mut pos_iter, cmd_name)?;
            Command::Delete {
                key: os_string_to_bytes(key, "key")?,
            }
        }
        _ => unreachable!(),
    };

    Ok(Action::Run { path, command })
}

fn is_global_path_option(arg: &OsStr) -> bool {
    arg == "-p" || arg == "--path" || strip_os_prefix(arg, "--path=").is_some()
}

fn expect_no_extra(iter: &mut impl Iterator<Item = OsString>, cmd: &str) -> Result<(), String> {
    if let Some(extra) = iter.next() {
        return Err(format!(
            "unexpected argument '{}' for '{cmd}'",
            extra.to_string_lossy()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn strip_os_prefix(arg: &OsStr, prefix: &str) -> Option<OsString> {
    use std::os::unix::ffi::OsStrExt;
    arg.as_bytes()
        .strip_prefix(prefix.as_bytes())
        .map(|rest| OsStr::from_bytes(rest).to_os_string())
}

#[cfg(windows)]
fn strip_os_prefix(arg: &OsStr, prefix: &str) -> Option<OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let prefix_utf16: Vec<u16> = prefix.encode_utf16().collect();
    let wide: Vec<u16> = arg.encode_wide().collect();
    wide.strip_prefix(prefix_utf16.as_slice())
        .map(OsString::from_wide)
}

#[cfg(not(any(unix, windows)))]
fn strip_os_prefix(arg: &OsStr, prefix: &str) -> Option<OsString> {
    arg.to_str()
        .and_then(|s| s.strip_prefix(prefix))
        .map(OsString::from)
}

#[cfg(unix)]
fn os_string_to_bytes(arg: OsString, _label: &str) -> Result<Vec<u8>, String> {
    use std::os::unix::ffi::OsStringExt;
    Ok(arg.into_vec())
}

#[cfg(not(unix))]
fn os_string_to_bytes(arg: OsString, label: &str) -> Result<Vec<u8>, String> {
    arg.into_string()
        .map(String::into_bytes)
        .map_err(|_| format!("{label} must be valid UTF-8"))
}

#[cfg(test)]
mod tests {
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
}
