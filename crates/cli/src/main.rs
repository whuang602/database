//! Command-line interface for the local append-only key-value database.

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use db_engine::Engine;

const DEFAULT_DB_PATH: &str = "data.db";

const USAGE: &str = "\
Usage:
  db [--path <file>] set <key> <value>
  db [--path <file>] get <key>
  db [--path <file>] delete <key>
  db [--path <file>] del <key>
  db --help

Options:
  -p, --path <file>   Path to database file (default: data.db)
  -h, --help          Show this help message";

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
    Set { key: String, value: String },
    Get { key: String },
    Delete { key: String },
}

fn main() -> ExitCode {
    let action = match parse_args(env::args().skip(1)) {
        Ok(action) => action,
        Err(msg) => {
            eprintln!("error: {msg}\n\n{USAGE}");
            return ExitCode::from(EXIT_ERROR);
        }
    };

    match action {
        Action::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Action::Run { path, command } => match execute(path, command) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(EXIT_ERROR)
            }
        },
    }
}

fn execute(path: PathBuf, command: Command) -> db_engine::Result<ExitCode> {
    let mut engine = Engine::open(&path)?;
    match command {
        Command::Set { key, value } => {
            engine.set(key.as_bytes(), value.as_bytes())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Get { key } => match engine.get(key.as_bytes())? {
            Some(value) => {
                // Write raw value bytes directly so arbitrary payloads survive round-trips.
                let mut stdout = io::stdout().lock();
                stdout.write_all(&value)?;
                stdout.write_all(b"\n")?;
                Ok(ExitCode::SUCCESS)
            }
            None => {
                eprintln!("not found");
                Ok(ExitCode::from(EXIT_NOT_FOUND))
            }
        },
        Command::Delete { key } => {
            engine.delete(key.as_bytes())?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Parses CLI arguments (excluding `argv[0]`) into an [`Action`].
fn parse_args<I>(args: I) -> Result<Action, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let mut path = PathBuf::from(DEFAULT_DB_PATH);

    // Parse leading global options until the subcommand token is reached.
    let subcommand = loop {
        let Some(arg) = iter.next() else {
            return Err("missing command".to_string());
        };

        match arg.as_str() {
            "-h" | "--help" => return Ok(Action::Help),
            "-p" | "--path" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("option '{arg}' requires a file path"))?;
                if value.is_empty() {
                    return Err("database path cannot be empty".to_string());
                }
                path = PathBuf::from(value);
            }
            _ if arg.starts_with("--path=") => {
                let value = &arg["--path=".len()..];
                if value.is_empty() {
                    return Err("database path cannot be empty".to_string());
                }
                path = PathBuf::from(value);
            }
            _ if arg.starts_with('-') => {
                return Err(format!("unknown option '{arg}'"));
            }
            _ => break arg,
        }
    };

    let command = match subcommand.as_str() {
        "set" => {
            let key = iter
                .next()
                .ok_or_else(|| "set requires <key> and <value>".to_string())?;
            let value = iter
                .next()
                .ok_or_else(|| "set requires <key> and <value>".to_string())?;
            expect_no_extra(&mut iter, "set")?;
            Command::Set { key, value }
        }
        "get" => {
            let key = iter
                .next()
                .ok_or_else(|| "get requires <key>".to_string())?;
            expect_no_extra(&mut iter, "get")?;
            Command::Get { key }
        }
        "delete" | "del" => {
            let key = iter
                .next()
                .ok_or_else(|| format!("{subcommand} requires <key>"))?;
            expect_no_extra(&mut iter, &subcommand)?;
            Command::Delete { key }
        }
        other => return Err(format!("unknown command '{other}'")),
    };

    Ok(Action::Run { path, command })
}

fn expect_no_extra(iter: &mut impl Iterator<Item = String>, cmd: &str) -> Result<(), String> {
    if let Some(extra) = iter.next() {
        return Err(format!("unexpected argument '{extra}' for '{cmd}'"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_set_get_delete_with_default_path() {
        assert_eq!(
            parse_args(args(&["set", "k", "v"])).unwrap(),
            Action::Run {
                path: PathBuf::from(DEFAULT_DB_PATH),
                command: Command::Set {
                    key: "k".into(),
                    value: "v".into(),
                },
            }
        );

        assert_eq!(
            parse_args(args(&["get", "k"])).unwrap(),
            Action::Run {
                path: PathBuf::from(DEFAULT_DB_PATH),
                command: Command::Get { key: "k".into() },
            }
        );

        assert_eq!(
            parse_args(args(&["del", "k"])).unwrap(),
            Action::Run {
                path: PathBuf::from(DEFAULT_DB_PATH),
                command: Command::Delete { key: "k".into() },
            }
        );
    }

    #[test]
    fn parses_custom_path_forms_and_help() {
        assert_eq!(
            parse_args(args(&["-p", "/tmp/a.db", "delete", "foo"])).unwrap(),
            Action::Run {
                path: PathBuf::from("/tmp/a.db"),
                command: Command::Delete { key: "foo".into() },
            }
        );

        assert_eq!(
            parse_args(args(&["--path=/tmp/b.db", "get", "-key"])).unwrap(),
            Action::Run {
                path: PathBuf::from("/tmp/b.db"),
                command: Command::Get { key: "-key".into() },
            }
        );

        assert_eq!(parse_args(args(&["--help"])).unwrap(), Action::Help);
        assert_eq!(parse_args(args(&["-h"])).unwrap(), Action::Help);
    }

    #[test]
    fn rejects_invalid_invocations() {
        assert!(parse_args(args(&[])).is_err());
        assert!(parse_args(args(&["--unknown", "get", "k"])).is_err());
        assert!(parse_args(args(&["--path"])).is_err());
        assert!(parse_args(args(&["--path=", "get", "k"])).is_err());
        assert!(parse_args(args(&["set", "only-key"])).is_err());
        assert!(parse_args(args(&["set", "k", "v", "extra"])).is_err());
        assert!(parse_args(args(&["get"])).is_err());
        assert!(parse_args(args(&["get", "k", "extra"])).is_err());
        assert!(parse_args(args(&["scan"])).is_err());
    }
}
