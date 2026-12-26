#![forbid(unsafe_code)]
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
  db [--path <file>] keys [--] [<prefix>]
  db [--path <file>] compact
  db [--path <file>] stats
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
    Keys { prefix: Vec<u8> },
    Compact,
    Stats,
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
            let engine = Engine::open(path).map_err(ExecError::Engine)?;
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
            let engine = Engine::open(path).map_err(ExecError::Engine)?;
            engine.delete(&key).map_err(ExecError::Engine)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Keys { prefix } => {
            let engine = Engine::open_read_only(path).map_err(ExecError::Engine)?;
            let keys = if prefix.is_empty() {
                engine.keys()
            } else {
                engine.keys_with_prefix(&prefix)
            };
            write_stdout_lines(&keys).map_err(ExecError::Stdout)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Compact => {
            let engine = Engine::open(path).map_err(ExecError::Engine)?;
            let report = engine.compact().map_err(ExecError::Engine)?;
            let msg = format!(
                "compacted {} keys ({} -> {} bytes)",
                report.live_keys, report.bytes_before, report.bytes_after
            );
            write_stdout_line(msg.as_bytes()).map_err(ExecError::Stdout)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Stats => {
            let engine = Engine::open_read_only(path).map_err(ExecError::Engine)?;
            let stats = engine.stats();
            let msg = format!(
                "live_keys: {}\nfile_bytes: {}\nlive_bytes: {}\ndead_bytes: {}",
                stats.live_keys, stats.file_bytes, stats.live_bytes, stats.dead_bytes
            );
            write_stdout_line(msg.as_bytes()).map_err(ExecError::Stdout)?;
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

fn write_stdout_lines(lines: &[Vec<u8>]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    for line in lines {
        let res = stdout
            .write_all(line)
            .and_then(|()| stdout.write_all(b"\n"));
        match res {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    match stdout.flush() {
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
        Some(cmd @ ("set" | "get" | "delete" | "del" | "keys" | "compact" | "stats")) => cmd,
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
        "keys" => {
            let prefix = match pos_iter.next() {
                Some(p) => os_string_to_bytes(p, "prefix")?,
                None => Vec::new(),
            };
            expect_no_extra(&mut pos_iter, "keys")?;
            Command::Keys { prefix }
        }
        "compact" => {
            expect_no_extra(&mut pos_iter, "compact")?;
            Command::Compact
        }
        "stats" => {
            expect_no_extra(&mut pos_iter, "stats")?;
            Command::Stats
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
mod tests;
