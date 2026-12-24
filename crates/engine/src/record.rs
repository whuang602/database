//! Binary framing for the database file header and append-only log records.
//!
//! Every database file begins with a fixed 8-byte header at offset `0`:
//!
//! ```text
//! +---------+---------+-----------+
//! | magic   | version | reserved  |
//! | 4 B     | 1 B     | 3 B (0x0) |
//! +---------+---------+-----------+
//! ```
//!
//! - `magic`: ASCII `"DBKV"`
//! - `version`: format version (`1`)
//! - `reserved`: three zero bytes reserved for future format flags
//!
//! Immediately following the header (starting at byte offset `8`), each record
//! is laid out sequentially on disk with little-endian length prefixes:
//!
//! ```text
//! +------+------------+------------+-----------+-------------+
//! | op   | key_len    | val_len    | key       | value       |
//! | 1 B  | 4 B (LE)   | 4 B (LE)   | key_len B | val_len B   |
//! +------+------------+------------+-----------+-------------+
//! ```
//!
//! - `op = 0x01`: `Set` — stores `value` for `key`.
//! - `op = 0x02`: `Delete` — tombstone removing `key` (`val_len` must be `0`).

use std::io::{self, Read};

use crate::error::{Error, Result};

/// Four-byte file magic identifying a `db-engine` database file.
pub(crate) const FILE_MAGIC: &[u8; 4] = b"DBKV";

/// Current on-disk file format version.
pub(crate) const FORMAT_VERSION: u8 = 1;

/// Fixed byte length of the file header at offset 0.
pub(crate) const FILE_HEADER_LEN: usize = 8;

/// Encoded 8-byte header written at offset 0 of every newly initialized database file.
pub(crate) const FILE_HEADER: [u8; FILE_HEADER_LEN] = [
    FILE_MAGIC[0],
    FILE_MAGIC[1],
    FILE_MAGIC[2],
    FILE_MAGIC[3],
    FORMAT_VERSION,
    0,
    0,
    0,
];

const OP_SET: u8 = 0x01;
const OP_DELETE: u8 = 0x02;

/// Fixed byte length of a record header: 1-byte op + 4-byte key_len + 4-byte val_len.
const HEADER_LEN: usize = 1 + 4 + 4;

/// Cap initial buffer pre-allocation when decoding untrusted on-disk lengths so a
/// corrupted length field cannot trigger an immediate OOM abort before hitting EOF.
const MAX_INITIAL_ALLOC: usize = 64 * 1024;

/// Reads and validates the 8-byte file header from `reader`.
pub(crate) fn read_file_header<R: Read>(reader: &mut R) -> Result<()> {
    let mut header = [0u8; FILE_HEADER_LEN];
    if let Err(err) = reader.read_exact(&mut header) {
        return if err.kind() == io::ErrorKind::UnexpectedEof {
            Err(Error::InvalidFormat {
                detail: "truncated file header",
            })
        } else {
            Err(Error::Io(err))
        };
    }
    validate_file_header(&header)
}

/// Validates an 8-byte file header buffer.
pub(crate) fn validate_file_header(header: &[u8; FILE_HEADER_LEN]) -> Result<()> {
    if &header[..4] != FILE_MAGIC {
        return Err(Error::InvalidFormat {
            detail: "invalid file magic",
        });
    }
    let version = header[4];
    if version != FORMAT_VERSION {
        return Err(Error::UnsupportedVersion { version });
    }
    if header[5..8] != [0, 0, 0] {
        return Err(Error::InvalidFormat {
            detail: "non-zero reserved header bytes",
        });
    }
    Ok(())
}

/// A single decoded log entry.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Record {
    Set { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

impl Record {
    /// Encodes a `Set` record into a single contiguous byte buffer.
    pub(crate) fn encode_set(key: &[u8], value: &[u8]) -> Result<Vec<u8>> {
        encode_raw(OP_SET, key, value)
    }

    /// Encodes a `Delete` tombstone record into a single contiguous byte buffer.
    pub(crate) fn encode_delete(key: &[u8]) -> Result<Vec<u8>> {
        encode_raw(OP_DELETE, key, &[])
    }

    /// Decodes the next record from `reader`, returning the record and its total
    /// on-disk byte length.
    ///
    /// Returns `Ok(None)` only on a clean EOF at a record boundary. Any partial
    /// header, partial payload, unknown op tag, or invalid tombstone fails with
    /// [`Error::CorruptRecord`] pointing at `offset`.
    pub(crate) fn decode<R: Read>(reader: &mut R, offset: u64) -> Result<Option<(Self, u64)>> {
        // Read the first byte separately so we can distinguish clean EOF between
        // records from a truncated header mid-record.
        let op = match read_first_byte(reader)? {
            Some(byte) => byte,
            None => return Ok(None),
        };

        let mut lens = [0u8; HEADER_LEN - 1];
        if let Err(err) = reader.read_exact(&mut lens) {
            return if err.kind() == io::ErrorKind::UnexpectedEof {
                Err(Error::CorruptRecord {
                    offset,
                    detail: "truncated header",
                })
            } else {
                Err(Error::Io(err))
            };
        }

        let key_len = u32::from_le_bytes([lens[0], lens[1], lens[2], lens[3]]) as usize;
        let val_len = u32::from_le_bytes([lens[4], lens[5], lens[6], lens[7]]) as usize;

        let record = match op {
            OP_SET => {
                let key = read_exact_bounded(reader, key_len, offset, "truncated key")?;
                let value = read_exact_bounded(reader, val_len, offset, "truncated value")?;
                Record::Set { key, value }
            }
            OP_DELETE => {
                if val_len != 0 {
                    return Err(Error::CorruptRecord {
                        offset,
                        detail: "delete record has non-zero value length",
                    });
                }
                let key = read_exact_bounded(reader, key_len, offset, "truncated key")?;
                Record::Delete { key }
            }
            _ => {
                return Err(Error::CorruptRecord {
                    offset,
                    detail: "unknown operation tag",
                });
            }
        };

        let total_bytes = HEADER_LEN as u64 + key_len as u64 + val_len as u64;
        Ok(Some((record, total_bytes)))
    }
}

fn encode_raw(op: u8, key: &[u8], value: &[u8]) -> Result<Vec<u8>> {
    let key_len = u32::try_from(key.len()).map_err(|_| Error::RecordTooLarge {
        field: "key",
        len: key.len(),
    })?;
    let val_len = u32::try_from(value.len()).map_err(|_| Error::RecordTooLarge {
        field: "value",
        len: value.len(),
    })?;

    let total_len = HEADER_LEN
        .checked_add(key.len())
        .and_then(|n| n.checked_add(value.len()))
        .ok_or(Error::RecordTooLarge {
            field: "record",
            len: usize::MAX,
        })?;
    let mut buf = Vec::with_capacity(total_len);
    buf.push(op);
    buf.extend_from_slice(&key_len.to_le_bytes());
    buf.extend_from_slice(&val_len.to_le_bytes());
    buf.extend_from_slice(key);
    buf.extend_from_slice(value);
    Ok(buf)
}

/// Reads a single byte, retrying on `EINTR`. Returns `Ok(None)` at EOF.
fn read_first_byte<R: Read>(reader: &mut R) -> io::Result<Option<u8>> {
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Reads exactly `len` bytes without trusting `len` to pre-allocate arbitrary memory.
fn read_exact_bounded<R: Read>(
    reader: &mut R,
    len: usize,
    offset: u64,
    detail: &'static str,
) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(len.min(MAX_INITIAL_ALLOC));
    let n = reader.take(len as u64).read_to_end(&mut buf)?;
    if n != len {
        return Err(Error::CorruptRecord { offset, detail });
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn validates_file_header_and_rejects_invalid_variants() {
        read_file_header(&mut Cursor::new(FILE_HEADER)).unwrap();

        let err = read_file_header(&mut Cursor::new(&b""[..])).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidFormat {
                detail: "truncated file header"
            }
        ));

        let err = read_file_header(&mut Cursor::new(&b"DBKV\x01"[..])).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidFormat {
                detail: "truncated file header"
            }
        ));

        let err = read_file_header(&mut Cursor::new(*b"NOPE\x01\x00\x00\x00")).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidFormat {
                detail: "invalid file magic"
            }
        ));

        let err = read_file_header(&mut Cursor::new(*b"DBKV\x02\x00\x00\x00")).unwrap_err();
        assert!(matches!(err, Error::UnsupportedVersion { version: 2 }));

        let err = read_file_header(&mut Cursor::new(*b"DBKV\x01\x00\x01\x00")).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidFormat {
                detail: "non-zero reserved header bytes"
            }
        ));
    }

    #[test]
    fn round_trip_set_and_delete() {
        let mut stream = Vec::new();
        let r1 = Record::encode_set(b"alpha", b"one\ntwo\0three").unwrap();
        let r2 = Record::encode_set(b"", b"").unwrap();
        let r3 = Record::encode_delete(b"alpha").unwrap();
        stream.extend_from_slice(&r1);
        stream.extend_from_slice(&r2);
        stream.extend_from_slice(&r3);

        let mut cursor = Cursor::new(stream);
        let mut offset = FILE_HEADER_LEN as u64;

        let (rec, len) = Record::decode(&mut cursor, offset).unwrap().unwrap();
        assert_eq!(
            rec,
            Record::Set {
                key: b"alpha".to_vec(),
                value: b"one\ntwo\0three".to_vec(),
            }
        );
        assert_eq!(len, r1.len() as u64);
        offset += len;

        let (rec, len) = Record::decode(&mut cursor, offset).unwrap().unwrap();
        assert_eq!(
            rec,
            Record::Set {
                key: Vec::new(),
                value: Vec::new(),
            }
        );
        assert_eq!(len, r2.len() as u64);
        offset += len;

        let (rec, len) = Record::decode(&mut cursor, offset).unwrap().unwrap();
        assert_eq!(
            rec,
            Record::Delete {
                key: b"alpha".to_vec(),
            }
        );
        assert_eq!(len, r3.len() as u64);
        offset += len;

        assert!(Record::decode(&mut cursor, offset).unwrap().is_none());
    }

    #[test]
    fn rejects_truncated_header() {
        let mut cursor = Cursor::new(vec![OP_SET, 1, 0, 0]);
        let err = Record::decode(&mut cursor, 42).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 42,
                detail: "truncated header"
            }
        ));
    }

    #[test]
    fn rejects_truncated_payload_and_huge_length() {
        // Claims key_len = u32::MAX in a tiny buffer; must fail cleanly without OOM.
        let mut bytes = vec![OP_SET];
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"short");

        let mut cursor = Cursor::new(bytes);
        let err = Record::decode(&mut cursor, 8).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 8,
                detail: "truncated key"
            }
        ));
    }

    #[test]
    fn rejects_truncated_set_value_and_delete_key() {
        let mut set_bytes = vec![OP_SET];
        set_bytes.extend_from_slice(&2u32.to_le_bytes());
        set_bytes.extend_from_slice(&5u32.to_le_bytes());
        set_bytes.extend_from_slice(b"okab");
        let err = Record::decode(&mut Cursor::new(set_bytes), 8).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 8,
                detail: "truncated value"
            }
        ));

        let mut del_bytes = vec![OP_DELETE];
        del_bytes.extend_from_slice(&4u32.to_le_bytes());
        del_bytes.extend_from_slice(&0u32.to_le_bytes());
        del_bytes.extend_from_slice(b"ab");
        let err = Record::decode(&mut Cursor::new(del_bytes), 16).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 16,
                detail: "truncated key"
            }
        ));
    }

    #[test]
    fn rejects_unknown_op_and_nonzero_delete_value() {
        let mut unknown = vec![0xFF];
        unknown.extend_from_slice(&0u32.to_le_bytes());
        unknown.extend_from_slice(&0u32.to_le_bytes());
        let err = Record::decode(&mut Cursor::new(unknown), 17).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 17,
                detail: "unknown operation tag"
            }
        ));

        let mut bad_delete = vec![OP_DELETE];
        bad_delete.extend_from_slice(&1u32.to_le_bytes());
        bad_delete.extend_from_slice(&4u32.to_le_bytes());
        bad_delete.extend_from_slice(b"kval!");
        let err = Record::decode(&mut Cursor::new(bad_delete), 26).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 26,
                detail: "delete record has non-zero value length"
            }
        ));
    }
}
