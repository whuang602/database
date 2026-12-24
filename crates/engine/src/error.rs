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
    /// A write operation (`set` or `delete`) was attempted on a read-only handle.
    ReadOnly,
    /// The file header is missing, truncated, or does not match the expected format.
    InvalidFormat { detail: &'static str },
    /// The file header specifies a format version this engine does not support.
    UnsupportedVersion { version: u8 },
    /// A key or value exceeded the 32-bit on-disk length prefix (`u32::MAX`).
    RecordTooLarge { field: &'static str, len: usize },
    /// The log file contained malformed or truncated bytes at `offset`.
    CorruptRecord { offset: u64, detail: &'static str },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(err) => write!(f, "i/o error: {err}"),
            Error::ReadOnly => write!(f, "database opened read-only"),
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
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(err) => Some(err),
            Error::ReadOnly
            | Error::InvalidFormat { .. }
            | Error::UnsupportedVersion { .. }
            | Error::RecordTooLarge { .. }
            | Error::CorruptRecord { .. } => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::Io(err)
    }
}
