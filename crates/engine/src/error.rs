use std::fmt;
use std::io;

/// Convenience alias for fallible storage engine operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by the storage engine.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Underlying filesystem or OS I/O failure.
    Io(io::Error),
    /// A write operation (`set`, `delete`, `write_batch`, `compact`, etc.) was
    /// attempted on a read-only handle.
    ReadOnly,
    /// Another handle or process already holds a conflicting lock on the database file.
    Locked,
    /// The file header is missing, truncated, or does not match the expected format.
    InvalidFormat { detail: &'static str },
    /// The file header specifies a format version this engine does not support.
    UnsupportedVersion { version: u8 },
    /// A key, value, or batch exceeded the 32-bit on-disk length prefix (`u32::MAX`).
    RecordTooLarge { field: &'static str, len: usize },
    /// The log file contained malformed, truncated, or checksum-failing bytes at `offset`.
    CorruptRecord { offset: u64, detail: &'static str },
    /// A batch optimistic-concurrency precondition failed because the key's
    /// current version differed from the expected version.
    VersionConflict {
        key: Vec<u8>,
        expected: Option<u64>,
        actual: Option<u64>,
    },
    /// The 64-bit monotonic key version counter has reached `u64::MAX` and
    /// cannot allocate another version.
    VersionExhausted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(err) => write!(f, "i/o error: {err}"),
            Error::ReadOnly => write!(f, "database opened read-only"),
            Error::Locked => write!(f, "database file is locked by another handle"),
            Error::InvalidFormat { detail } => write!(f, "invalid database format: {detail}"),
            Error::UnsupportedVersion { version } => {
                write!(f, "unsupported database format version: {version}")
            }
            Error::RecordTooLarge { field, len } => {
                if *field == "record" {
                    write!(
                        f,
                        "encoded record exceeds maximum addressable size ({len} bytes)"
                    )
                } else {
                    write!(
                        f,
                        "{field} length {len} exceeds maximum of {} bytes",
                        u32::MAX
                    )
                }
            }
            Error::CorruptRecord { offset, detail } => {
                write!(f, "corrupt record at byte offset {offset}: {detail}")
            }
            Error::VersionConflict {
                key,
                expected,
                actual,
            } => write!(
                f,
                "version conflict for key {:?}: expected {expected:?}, actual {actual:?}",
                String::from_utf8_lossy(key)
            ),
            Error::VersionExhausted => write!(f, "version counter exhausted (reached u64::MAX)"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(err) => Some(err),
            Error::ReadOnly
            | Error::Locked
            | Error::InvalidFormat { .. }
            | Error::UnsupportedVersion { .. }
            | Error::RecordTooLarge { .. }
            | Error::CorruptRecord { .. }
            | Error::VersionConflict { .. }
            | Error::VersionExhausted => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::Io(err)
    }
}
