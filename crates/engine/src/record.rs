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

/// Fixed stack buffer size for skipping or comparing key/value bytes without heap allocation.
const SKIP_BUF_LEN: usize = 8 * 1024;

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

/// Outcome of scanning one record while searching for a specific target key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyMatch {
    /// The record was for a different key; its payload bytes were verified and skipped.
    Unmatched,
    /// A `Set` record matched the target key.
    Set(Vec<u8>),
    /// A `Delete` tombstone matched the target key.
    Delete,
}

/// Encodes a `Set` record into a single contiguous byte buffer.
pub(crate) fn encode_set(key: &[u8], value: &[u8]) -> Result<Vec<u8>> {
    encode_raw(OP_SET, key, value)
}

/// Encodes a `Delete` tombstone record into a single contiguous byte buffer.
pub(crate) fn encode_delete(key: &[u8]) -> Result<Vec<u8>> {
    encode_raw(OP_DELETE, key, &[])
}

/// Scans the next record from `reader` against `target_key`, returning a [`KeyMatch`]
/// and the record's total on-disk byte length.
///
/// Non-matching keys and values are skipped via a fixed stack buffer with zero heap
/// allocation while still verifying that all claimed bytes exist before EOF. When
/// `remaining` is `Some`, a header whose claimed length exceeds `remaining` fails
/// immediately with [`Error::CorruptRecord`] before reading or allocating.
pub(crate) fn scan_for_key<R: Read>(
    reader: &mut R,
    target_key: &[u8],
    offset: u64,
    remaining: Option<u64>,
) -> Result<Option<(KeyMatch, u64)>> {
    let header = match read_record_header(reader, offset, remaining)? {
        Some(header) => header,
        None => return Ok(None),
    };

    let key_len_u64 = u64::from(header.key_len);
    let val_len_u64 = u64::from(header.val_len);

    if key_len_u64 != target_key.len() as u64 {
        skip_exact(reader, key_len_u64, offset, "truncated key")?;
        skip_exact(reader, val_len_u64, offset, "truncated value")?;
        return Ok(Some((KeyMatch::Unmatched, header.total_bytes)));
    }

    let matched = read_and_eq(reader, target_key, offset, "truncated key")?;
    if !matched {
        skip_exact(reader, val_len_u64, offset, "truncated value")?;
        return Ok(Some((KeyMatch::Unmatched, header.total_bytes)));
    }

    let outcome = match header.op {
        OP_SET => {
            let val_len = checked_alloc_len(header.val_len, offset, "truncated value")?;
            let value = read_exact_bounded(reader, val_len, offset, "truncated value")?;
            KeyMatch::Set(value)
        }
        OP_DELETE => KeyMatch::Delete,
        _ => unreachable!("read_record_header only returns valid op tags"),
    };

    Ok(Some((outcome, header.total_bytes)))
}

struct RecordHeader {
    op: u8,
    key_len: u32,
    val_len: u32,
    total_bytes: u64,
}

fn read_record_header<R: Read>(
    reader: &mut R,
    offset: u64,
    remaining: Option<u64>,
) -> Result<Option<RecordHeader>> {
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

    let key_len = u32::from_le_bytes([lens[0], lens[1], lens[2], lens[3]]);
    let val_len = u32::from_le_bytes([lens[4], lens[5], lens[6], lens[7]]);

    match op {
        OP_SET => {}
        OP_DELETE => {
            if val_len != 0 {
                return Err(Error::CorruptRecord {
                    offset,
                    detail: "delete record has non-zero value length",
                });
            }
        }
        _ => {
            return Err(Error::CorruptRecord {
                offset,
                detail: "unknown operation tag",
            });
        }
    }

    let header_and_key = HEADER_LEN as u64 + u64::from(key_len);
    let total_bytes = header_and_key + u64::from(val_len);
    if let Some(rem) = remaining {
        if header_and_key > rem {
            return Err(Error::CorruptRecord {
                offset,
                detail: "truncated key",
            });
        }
        if total_bytes > rem {
            return Err(Error::CorruptRecord {
                offset,
                detail: "truncated value",
            });
        }
    }

    Ok(Some(RecordHeader {
        op,
        key_len,
        val_len,
        total_bytes,
    }))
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

/// Converts a 32-bit wire length to `usize` and ensures it fits in a `Vec<u8>`
/// allocation (`<= isize::MAX`) on 32-bit targets.
fn checked_alloc_len(len: u32, offset: u64, detail: &'static str) -> Result<usize> {
    let len = usize::try_from(len).map_err(|_| Error::CorruptRecord { offset, detail })?;
    if len > isize::MAX as usize {
        return Err(Error::CorruptRecord { offset, detail });
    }
    Ok(len)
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

/// Discards exactly `len` bytes from `reader` through a stack buffer while still
/// verifying that all bytes are present before EOF.
fn skip_exact<R: Read>(
    reader: &mut R,
    mut len: u64,
    offset: u64,
    detail: &'static str,
) -> Result<()> {
    let mut buf = [0u8; SKIP_BUF_LEN];
    while len > 0 {
        let chunk = usize::try_from(len.min(buf.len() as u64)).unwrap_or(buf.len());
        match reader.read(&mut buf[..chunk]) {
            Ok(0) => return Err(Error::CorruptRecord { offset, detail }),
            Ok(n) => len -= n as u64,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::Io(err)),
        }
    }
    Ok(())
}

/// Compares the next `expected.len()` bytes of `reader` against `expected` using
/// a stack buffer. Always consumes all `expected.len()` bytes so truncation is
/// detected and the reader ends at the exact start of the following field.
fn read_and_eq<R: Read>(
    reader: &mut R,
    expected: &[u8],
    offset: u64,
    detail: &'static str,
) -> Result<bool> {
    let mut buf = [0u8; SKIP_BUF_LEN];
    let mut pos = 0;
    let mut matched = true;

    while pos < expected.len() {
        let chunk = (expected.len() - pos).min(buf.len());
        match reader.read(&mut buf[..chunk]) {
            Ok(0) => return Err(Error::CorruptRecord { offset, detail }),
            Ok(n) => {
                if matched && buf[..n] != expected[pos..pos + n] {
                    matched = false;
                }
                pos += n;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::Io(err)),
        }
    }

    Ok(matched)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// Full decoded record used in unit tests to verify framing round-trips.
    #[derive(Debug, PartialEq, Eq)]
    enum DecodedRecord {
        Set { key: Vec<u8>, value: Vec<u8> },
        Delete { key: Vec<u8> },
    }

    fn decode_record<R: Read>(
        reader: &mut R,
        offset: u64,
        remaining: Option<u64>,
    ) -> Result<Option<(DecodedRecord, u64)>> {
        let header = match read_record_header(reader, offset, remaining)? {
            Some(header) => header,
            None => return Ok(None),
        };
        let key_len = checked_alloc_len(header.key_len, offset, "truncated key")?;
        let record = match header.op {
            OP_SET => {
                let val_len = checked_alloc_len(header.val_len, offset, "truncated value")?;
                let key = read_exact_bounded(reader, key_len, offset, "truncated key")?;
                let value = read_exact_bounded(reader, val_len, offset, "truncated value")?;
                DecodedRecord::Set { key, value }
            }
            OP_DELETE => {
                let key = read_exact_bounded(reader, key_len, offset, "truncated key")?;
                DecodedRecord::Delete { key }
            }
            _ => unreachable!("read_record_header validates op"),
        };
        Ok(Some((record, header.total_bytes)))
    }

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
        let r1 = encode_set(b"alpha", b"one\ntwo\0three").unwrap();
        let r2 = encode_set(b"", b"").unwrap();
        let r3 = encode_delete(b"alpha").unwrap();
        stream.extend_from_slice(&r1);
        stream.extend_from_slice(&r2);
        stream.extend_from_slice(&r3);

        let mut cursor = Cursor::new(stream);
        let mut offset = FILE_HEADER_LEN as u64;

        let (rec, len) = decode_record(&mut cursor, offset, None).unwrap().unwrap();
        assert_eq!(
            rec,
            DecodedRecord::Set {
                key: b"alpha".to_vec(),
                value: b"one\ntwo\0three".to_vec(),
            }
        );
        assert_eq!(len, r1.len() as u64);
        offset += len;

        let (rec, len) = decode_record(&mut cursor, offset, None).unwrap().unwrap();
        assert_eq!(
            rec,
            DecodedRecord::Set {
                key: Vec::new(),
                value: Vec::new(),
            }
        );
        assert_eq!(len, r2.len() as u64);
        offset += len;

        let (rec, len) = decode_record(&mut cursor, offset, None).unwrap().unwrap();
        assert_eq!(
            rec,
            DecodedRecord::Delete {
                key: b"alpha".to_vec(),
            }
        );
        assert_eq!(len, r3.len() as u64);
        offset += len;

        assert!(decode_record(&mut cursor, offset, None).unwrap().is_none());
    }

    #[test]
    fn rejects_truncated_header() {
        let mut cursor = Cursor::new(vec![OP_SET, 1, 0, 0]);
        let err = decode_record(&mut cursor, 42, None).unwrap_err();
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

        let len = bytes.len() as u64;

        // Without remaining bound (streaming EOF).
        let err = decode_record(&mut Cursor::new(&bytes), 8, None).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 8,
                detail: "truncated key"
            }
        ));

        // With remaining bound (upfront rejection before reading payload).
        let mut cursor = Cursor::new(&bytes);
        let err = scan_for_key(&mut cursor, b"k", 8, Some(len)).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 8,
                detail: "truncated key"
            }
        ));
        assert_eq!(cursor.position(), HEADER_LEN as u64);
    }

    #[test]
    fn rejects_truncated_set_value_and_delete_key() {
        let mut set_bytes = vec![OP_SET];
        set_bytes.extend_from_slice(&2u32.to_le_bytes());
        set_bytes.extend_from_slice(&5u32.to_le_bytes());
        set_bytes.extend_from_slice(b"okab");
        let err = decode_record(&mut Cursor::new(&set_bytes), 8, None).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 8,
                detail: "truncated value"
            }
        ));
        let err = scan_for_key(
            &mut Cursor::new(&set_bytes),
            b"ok",
            8,
            Some(set_bytes.len() as u64),
        )
        .unwrap_err();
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
        let err = decode_record(&mut Cursor::new(&del_bytes), 16, None).unwrap_err();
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
        let err = decode_record(&mut Cursor::new(unknown), 17, None).unwrap_err();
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
        let err = decode_record(&mut Cursor::new(bad_delete), 26, None).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 26,
                detail: "delete record has non-zero value length"
            }
        ));
    }

    #[test]
    fn payload_above_64kib_round_trips_and_detects_truncation() {
        let large_val: Vec<u8> = (0..(MAX_INITIAL_ALLOC + 37_000))
            .map(|i| (i % 251) as u8)
            .collect();
        let encoded = encode_set(b"big", &large_val).unwrap();
        let total = encoded.len() as u64;

        let (hit, len) = scan_for_key(&mut Cursor::new(&encoded), b"big", 8, Some(total))
            .unwrap()
            .unwrap();
        assert_eq!(hit, KeyMatch::Set(large_val));
        assert_eq!(len, total);

        // Drop the final byte and verify both streaming and remaining-bounded paths fail.
        let truncated = &encoded[..encoded.len() - 1];
        let err = scan_for_key(&mut Cursor::new(truncated), b"big", 8, None).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 8,
                detail: "truncated value"
            }
        ));
        let err = scan_for_key(
            &mut Cursor::new(truncated),
            b"big",
            8,
            Some(truncated.len() as u64),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 8,
                detail: "truncated value"
            }
        ));
    }

    #[test]
    fn scan_for_key_skips_unmatched_records_and_catches_skipped_truncation() {
        let large_unmatched = vec![0xAB; MAX_INITIAL_ALLOC + 4096];
        let mut stream = Vec::new();
        // Different key length + large value.
        let r1 = encode_set(b"other-key", &large_unmatched).unwrap();
        // Same key length as "target" + large value.
        let r2 = encode_set(b"targeX", &large_unmatched).unwrap();
        // Matching Set and Delete.
        let r3 = encode_set(b"target", b"hit").unwrap();
        let r4 = encode_delete(b"target").unwrap();
        stream.extend_from_slice(&r1);
        stream.extend_from_slice(&r2);
        stream.extend_from_slice(&r3);
        stream.extend_from_slice(&r4);

        let total = stream.len() as u64;
        let mut cursor = Cursor::new(&stream);
        let mut consumed = 0u64;

        let (m1, n1) = scan_for_key(&mut cursor, b"target", 8 + consumed, Some(total - consumed))
            .unwrap()
            .unwrap();
        assert_eq!(m1, KeyMatch::Unmatched);
        assert_eq!(n1, r1.len() as u64);
        consumed += n1;

        let (m2, n2) = scan_for_key(&mut cursor, b"target", 8 + consumed, Some(total - consumed))
            .unwrap()
            .unwrap();
        assert_eq!(m2, KeyMatch::Unmatched);
        assert_eq!(n2, r2.len() as u64);
        consumed += n2;

        let (m3, n3) = scan_for_key(&mut cursor, b"target", 8 + consumed, Some(total - consumed))
            .unwrap()
            .unwrap();
        assert_eq!(m3, KeyMatch::Set(b"hit".to_vec()));
        assert_eq!(n3, r3.len() as u64);
        consumed += n3;

        let (m4, n4) = scan_for_key(&mut cursor, b"target", 8 + consumed, Some(total - consumed))
            .unwrap()
            .unwrap();
        assert_eq!(m4, KeyMatch::Delete);
        assert_eq!(n4, r4.len() as u64);
        consumed += n4;

        assert!(
            scan_for_key(&mut cursor, b"target", 8 + consumed, Some(total - consumed))
                .unwrap()
                .is_none()
        );

        // Truncated skipped value (even without `remaining` hint) must still error.
        let trunc_r2 = &r2[..r2.len() - 10];
        let err = scan_for_key(&mut Cursor::new(trunc_r2), b"target", 8, None).unwrap_err();
        assert!(matches!(
            err,
            Error::CorruptRecord {
                offset: 8,
                detail: "truncated value"
            }
        ));
    }
}
