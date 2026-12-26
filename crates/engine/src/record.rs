//! Binary framing (Format v2) for the database file header and append-only log frames.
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
//! - `version`: format version (`2`)
//! - `reserved`: three zero bytes reserved for future format flags
//!
//! Immediately following the header (starting at byte offset `8`), each log
//! entry is wrapped in a doubly-checksummed frame:
//!
//! ```text
//! +-----------+---------------+----------------+---------------------+---------------+
//! | frame_tag | payload_len   | header_crc32   | payload             | payload_crc32 |
//! | 1 B       | 4 B (u32 LE)  | 4 B (u32 LE)   | payload_len B       | 4 B (u32 LE)  |
//! +-----------+---------------+----------------+---------------------+---------------+
//! ```
//!
//! - `header_crc32`: IEEE 802.3 CRC-32 over `[frame_tag || payload_len]`.
//!   Validated before `payload_len` is trusted so a mid-file bit-flip in
//!   `payload_len` is always rejected as corruption rather than mistaken for a
//!   truncated trailing write.
//! - `payload_crc32`: IEEE 802.3 CRC-32 over
//!   `[frame_tag || payload_len || header_crc32 || payload]`.
//!
//! Frame payload layouts:
//! - `frame_tag = 0x01` (`Set`):
//!   `[version: u64 LE][key_len: u32 LE][val_len: u32 LE][key][value]`
//! - `frame_tag = 0x02` (`Delete`):
//!   `[key_len: u32 LE][key]`
//! - `frame_tag = 0x03` (`Batch`):
//!   `[op_count: u32 LE]` followed by `op_count` sub-operations:
//!   - `0x01` (`Set`): `[0x01][version: u64 LE][key_len: u32 LE][val_len: u32 LE][key][value]`
//!   - `0x02` (`Delete`): `[0x02][key_len: u32 LE][key]`
//! - `frame_tag = 0x04` (`VersionFloor`):
//!   `[next_version: u64 LE]` — emitted by compaction when `next_version`
//!   exceeds `max_live_version + 1`, preserving monotonic version allocation
//!   across delete + compact + reopen cycles.

use std::io::{self, Read};

use crate::crc32::{Crc32, crc32};
use crate::error::{Error, Result};

/// Four-byte file magic identifying a `db-engine` database file.
pub(crate) const FILE_MAGIC: &[u8; 4] = b"DBKV";

/// Current on-disk file format version.
pub(crate) const FORMAT_VERSION: u8 = 2;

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

pub(crate) const FRAME_SET: u8 = 0x01;
pub(crate) const FRAME_DELETE: u8 = 0x02;
pub(crate) const FRAME_BATCH: u8 = 0x03;
pub(crate) const FRAME_VERSION_FLOOR: u8 = 0x04;

const SUBOP_SET: u8 = 0x01;
const SUBOP_DELETE: u8 = 0x02;

/// Fixed byte length of the header prefix covered by `header_crc32`:
/// 1-byte tag + 4-byte `payload_len`.
const FRAME_HEADER_PREFIX_LEN: usize = 1 + 4;
/// Fixed byte length of a frame header: 1-byte tag + 4-byte `payload_len` + 4-byte `header_crc32`.
pub(crate) const FRAME_HEADER_LEN: usize = FRAME_HEADER_PREFIX_LEN + CRC_LEN;
/// Fixed byte length of each IEEE CRC-32 checksum field.
pub(crate) const CRC_LEN: usize = 4;
/// Fixed byte length of a `Set` subheader: 8-byte version + 4-byte key_len + 4-byte val_len.
const SET_SUBHEADER_LEN: usize = 8 + 4 + 4;
/// Fixed byte length of a `Delete` subheader: 4-byte key_len.
const DELETE_SUBHEADER_LEN: usize = 4;
/// Fixed byte length of a `Batch` op count prefix: 4-byte op_count.
const BATCH_COUNT_LEN: usize = 4;
/// Fixed byte length of a `VersionFloor` payload: 8-byte `next_version`.
const VERSION_FLOOR_PAYLOAD_LEN: usize = 8;
/// Exact total on-disk byte length of a `FRAME_VERSION_FLOOR` frame.
pub(crate) const VERSION_FLOOR_FRAME_BYTES: u64 =
    (FRAME_HEADER_LEN + VERSION_FLOOR_PAYLOAD_LEN + CRC_LEN) as u64;

/// Cap initial buffer pre-allocation when decoding untrusted on-disk lengths so a
/// corrupted length field cannot trigger an immediate OOM abort.
const MAX_INITIAL_ALLOC: usize = 64 * 1024;

/// Fixed stack buffer size for streaming values and checking zero-filled tails.
const STREAM_BUF_LEN: usize = 8 * 1024;

/// Exact byte length of a standalone `FRAME_SET` for a key and value of the given lengths.
pub(crate) fn standalone_set_frame_bytes(key_len: usize, val_len: usize) -> u64 {
    (FRAME_HEADER_LEN + SET_SUBHEADER_LEN + CRC_LEN) as u64 + key_len as u64 + val_len as u64
}

/// Appends the 9-byte checksummed frame header `[tag][payload_len LE][header_crc32 LE]`.
fn push_frame_header(buf: &mut Vec<u8>, tag: u8, payload_len: u32) {
    let mut prefix = [0u8; FRAME_HEADER_PREFIX_LEN];
    prefix[0] = tag;
    prefix[1..5].copy_from_slice(&payload_len.to_le_bytes());
    let header_crc = crc32(&prefix);
    buf.extend_from_slice(&prefix);
    buf.extend_from_slice(&header_crc.to_le_bytes());
}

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

/// Encoded standalone `Set` frame together with the value's relative byte offset.
pub(crate) struct EncodedSet {
    pub(crate) bytes: Vec<u8>,
    pub(crate) val_rel_offset: u64,
    pub(crate) val_len: u32,
    pub(crate) live_frame_bytes: u64,
}

/// Input operation for [`encode_batch`].
pub(crate) enum BatchEncodeOp<'a> {
    Set {
        key: &'a [u8],
        value: &'a [u8],
        version: u64,
    },
    Delete {
        key: &'a [u8],
    },
}

/// Metadata for a single operation inside an [`EncodedBatch`].
pub(crate) enum EncodedBatchApplied {
    Set {
        key: Vec<u8>,
        val_rel_offset: u64,
        val_len: u32,
        version: u64,
        live_frame_bytes: u64,
    },
    Delete {
        key: Vec<u8>,
    },
}

/// Encoded `Batch` frame together with per-operation index update metadata.
pub(crate) struct EncodedBatch {
    pub(crate) bytes: Vec<u8>,
    pub(crate) applied: Vec<EncodedBatchApplied>,
}

/// Encodes a standalone `Set` frame into a single contiguous buffer with trailing CRC-32.
pub(crate) fn encode_set(key: &[u8], value: &[u8], version: u64) -> Result<EncodedSet> {
    debug_assert!(version >= 1, "key versions must be >= 1");

    let key_len = u32::try_from(key.len()).map_err(|_| Error::RecordTooLarge {
        field: "key",
        len: key.len(),
    })?;
    let val_len = u32::try_from(value.len()).map_err(|_| Error::RecordTooLarge {
        field: "value",
        len: value.len(),
    })?;

    let payload_len_usize = SET_SUBHEADER_LEN
        .checked_add(key.len())
        .and_then(|n| n.checked_add(value.len()))
        .ok_or(Error::RecordTooLarge {
            field: "record",
            len: usize::MAX,
        })?;
    let payload_len = u32::try_from(payload_len_usize).map_err(|_| Error::RecordTooLarge {
        field: "record",
        len: payload_len_usize,
    })?;
    let total_len = FRAME_HEADER_LEN
        .checked_add(payload_len_usize)
        .and_then(|n| n.checked_add(CRC_LEN))
        .ok_or(Error::RecordTooLarge {
            field: "record",
            len: usize::MAX,
        })?;

    let mut buf = Vec::with_capacity(total_len);
    push_frame_header(&mut buf, FRAME_SET, payload_len);
    buf.extend_from_slice(&version.to_le_bytes());
    buf.extend_from_slice(&key_len.to_le_bytes());
    buf.extend_from_slice(&val_len.to_le_bytes());
    buf.extend_from_slice(key);
    let val_rel_offset = buf.len() as u64;
    buf.extend_from_slice(value);
    let checksum = crc32(&buf);
    buf.extend_from_slice(&checksum.to_le_bytes());

    let live_frame_bytes = buf.len() as u64;
    Ok(EncodedSet {
        bytes: buf,
        val_rel_offset,
        val_len,
        live_frame_bytes,
    })
}

/// Encodes a standalone `Delete` tombstone frame with header and payload CRC-32.
pub(crate) fn encode_delete(key: &[u8]) -> Result<Vec<u8>> {
    let key_len = u32::try_from(key.len()).map_err(|_| Error::RecordTooLarge {
        field: "key",
        len: key.len(),
    })?;

    let payload_len_usize =
        DELETE_SUBHEADER_LEN
            .checked_add(key.len())
            .ok_or(Error::RecordTooLarge {
                field: "record",
                len: usize::MAX,
            })?;
    let payload_len = u32::try_from(payload_len_usize).map_err(|_| Error::RecordTooLarge {
        field: "record",
        len: payload_len_usize,
    })?;
    let total_len = FRAME_HEADER_LEN
        .checked_add(payload_len_usize)
        .and_then(|n| n.checked_add(CRC_LEN))
        .ok_or(Error::RecordTooLarge {
            field: "record",
            len: usize::MAX,
        })?;

    let mut buf = Vec::with_capacity(total_len);
    push_frame_header(&mut buf, FRAME_DELETE, payload_len);
    buf.extend_from_slice(&key_len.to_le_bytes());
    buf.extend_from_slice(key);
    let checksum = crc32(&buf);
    buf.extend_from_slice(&checksum.to_le_bytes());
    Ok(buf)
}

/// Encodes a `VersionFloor` frame recording `next_version` after compaction.
pub(crate) fn encode_version_floor(next_version: u64) -> Vec<u8> {
    debug_assert!(next_version >= 1, "version floor must be >= 1");

    let mut buf = Vec::with_capacity(VERSION_FLOOR_FRAME_BYTES as usize);
    push_frame_header(
        &mut buf,
        FRAME_VERSION_FLOOR,
        VERSION_FLOOR_PAYLOAD_LEN as u32,
    );
    buf.extend_from_slice(&next_version.to_le_bytes());
    let checksum = crc32(&buf);
    buf.extend_from_slice(&checksum.to_le_bytes());
    buf
}

/// Encodes a non-empty multi-key batch into a single atomic, CRC-32-protected frame.
pub(crate) fn encode_batch(ops: &[BatchEncodeOp<'_>]) -> Result<EncodedBatch> {
    debug_assert!(!ops.is_empty(), "batch must contain at least one op");

    let op_count = u32::try_from(ops.len()).map_err(|_| Error::RecordTooLarge {
        field: "record",
        len: ops.len(),
    })?;

    let mut payload_len_usize = BATCH_COUNT_LEN;
    for op in ops {
        let entry_len = match op {
            BatchEncodeOp::Set { key, value, .. } => {
                let _ = u32::try_from(key.len()).map_err(|_| Error::RecordTooLarge {
                    field: "key",
                    len: key.len(),
                })?;
                let _ = u32::try_from(value.len()).map_err(|_| Error::RecordTooLarge {
                    field: "value",
                    len: value.len(),
                })?;
                1usize
                    .checked_add(SET_SUBHEADER_LEN)
                    .and_then(|n| n.checked_add(key.len()))
                    .and_then(|n| n.checked_add(value.len()))
            }
            BatchEncodeOp::Delete { key } => {
                let _ = u32::try_from(key.len()).map_err(|_| Error::RecordTooLarge {
                    field: "key",
                    len: key.len(),
                })?;
                1usize
                    .checked_add(DELETE_SUBHEADER_LEN)
                    .and_then(|n| n.checked_add(key.len()))
            }
        }
        .ok_or(Error::RecordTooLarge {
            field: "record",
            len: usize::MAX,
        })?;
        payload_len_usize =
            payload_len_usize
                .checked_add(entry_len)
                .ok_or(Error::RecordTooLarge {
                    field: "record",
                    len: usize::MAX,
                })?;
    }

    let payload_len = u32::try_from(payload_len_usize).map_err(|_| Error::RecordTooLarge {
        field: "record",
        len: payload_len_usize,
    })?;
    let total_len = FRAME_HEADER_LEN
        .checked_add(payload_len_usize)
        .and_then(|n| n.checked_add(CRC_LEN))
        .ok_or(Error::RecordTooLarge {
            field: "record",
            len: usize::MAX,
        })?;

    let mut buf = Vec::with_capacity(total_len);
    push_frame_header(&mut buf, FRAME_BATCH, payload_len);
    buf.extend_from_slice(&op_count.to_le_bytes());

    let mut applied = Vec::with_capacity(ops.len());
    for op in ops {
        match *op {
            BatchEncodeOp::Set {
                key,
                value,
                version,
            } => {
                debug_assert!(version >= 1, "key versions must be >= 1");
                let key_len = key.len() as u32;
                let val_len = value.len() as u32;
                buf.push(SUBOP_SET);
                buf.extend_from_slice(&version.to_le_bytes());
                buf.extend_from_slice(&key_len.to_le_bytes());
                buf.extend_from_slice(&val_len.to_le_bytes());
                buf.extend_from_slice(key);
                let val_rel_offset = buf.len() as u64;
                buf.extend_from_slice(value);
                applied.push(EncodedBatchApplied::Set {
                    key: key.to_vec(),
                    val_rel_offset,
                    val_len,
                    version,
                    live_frame_bytes: standalone_set_frame_bytes(key.len(), value.len()),
                });
            }
            BatchEncodeOp::Delete { key } => {
                let key_len = key.len() as u32;
                buf.push(SUBOP_DELETE);
                buf.extend_from_slice(&key_len.to_le_bytes());
                buf.extend_from_slice(key);
                applied.push(EncodedBatchApplied::Delete { key: key.to_vec() });
            }
        }
    }

    let checksum = crc32(&buf);
    buf.extend_from_slice(&checksum.to_le_bytes());

    Ok(EncodedBatch {
        bytes: buf,
        applied,
    })
}

/// Operation extracted from a CRC-verified frame during startup index building.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScannedOp {
    Set {
        key: Vec<u8>,
        val_offset: u64,
        val_len: u32,
        version: u64,
        live_frame_bytes: u64,
    },
    Delete {
        key: Vec<u8>,
    },
    VersionFloor {
        next_version: u64,
    },
}

/// Result of scanning the next frame at `offset` in a log stream.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FrameScan {
    /// Clean EOF between frames.
    Eof,
    /// A complete, CRC-verified frame and its total on-disk byte length.
    Frame {
        ops: Vec<ScannedOp>,
        bytes_read: u64,
    },
    /// A recoverable torn write at the very end of the file.
    TornTail { detail: &'static str },
}

/// Scans and verifies the next frame starting at `offset` with `remaining` bytes
/// left in the file.
///
/// Value bytes are streamed through a fixed stack buffer into the CRC-32 hasher
/// without allocating heap memory for values.
pub(crate) fn scan_frame<R: Read>(
    reader: &mut R,
    offset: u64,
    remaining: u64,
) -> Result<FrameScan> {
    if remaining == 0 {
        return Ok(FrameScan::Eof);
    }

    let frame_tag = match read_first_byte(reader)? {
        Some(b) => b,
        None => return Ok(FrameScan::Eof),
    };

    // An all-zero trailing region (common on ext4 / SD-card power loss when block
    // allocation metadata persisted before data pages flushed) is treated as a
    // recoverable torn tail. Non-zero bytes after a 0x00 tag indicate mid-file
    // corruption.
    if frame_tag == 0x00 {
        if rest_is_all_zeros(reader, remaining - 1)? {
            return Ok(FrameScan::TornTail {
                detail: "zero-filled trailing bytes",
            });
        }
        return Err(Error::CorruptRecord {
            offset,
            detail: "unknown frame tag",
        });
    }

    if !matches!(
        frame_tag,
        FRAME_SET | FRAME_DELETE | FRAME_BATCH | FRAME_VERSION_FLOOR
    ) {
        return Err(Error::CorruptRecord {
            offset,
            detail: "unknown frame tag",
        });
    }

    if remaining < FRAME_HEADER_LEN as u64 {
        return Ok(FrameScan::TornTail {
            detail: "truncated frame header",
        });
    }

    let mut hdr_rest = [0u8; FRAME_HEADER_LEN - 1];
    if let Err(err) = reader.read_exact(&mut hdr_rest) {
        return if err.kind() == io::ErrorKind::UnexpectedEof {
            Ok(FrameScan::TornTail {
                detail: "truncated frame header",
            })
        } else {
            Err(Error::Io(err))
        };
    }

    let header_prefix = [
        frame_tag,
        hdr_rest[0],
        hdr_rest[1],
        hdr_rest[2],
        hdr_rest[3],
    ];
    let stored_header_crc =
        u32::from_le_bytes([hdr_rest[4], hdr_rest[5], hdr_rest[6], hdr_rest[7]]);
    // Validate `header_crc32` BEFORE trusting `payload_len` so a mid-file
    // bit-flip in `payload_len` can never impersonate a truncated torn tail.
    if crc32(&header_prefix) != stored_header_crc {
        return Err(Error::CorruptRecord {
            offset,
            detail: "frame header checksum mismatch",
        });
    }

    let payload_len = u32::from_le_bytes([hdr_rest[0], hdr_rest[1], hdr_rest[2], hdr_rest[3]]);
    let frame_total = FRAME_HEADER_LEN as u64 + u64::from(payload_len) + CRC_LEN as u64;
    if frame_total > remaining {
        return Ok(FrameScan::TornTail {
            detail: "truncated frame payload",
        });
    }

    let is_last_frame = frame_total == remaining;

    let mut crc = Crc32::new();
    crc.update(&header_prefix);
    crc.update(&hdr_rest[4..8]);

    let payload_start = offset + FRAME_HEADER_LEN as u64;
    let mut hr = HashingReader {
        inner: reader,
        crc,
        offset: payload_start,
        remaining: u64::from(payload_len),
    };

    let parsed = parse_frame_payload(&mut hr, frame_tag);

    // Drain any unread payload bytes so we always reach and validate the CRC-32
    // trailer before classifying an error as torn-tail vs mid-file corruption.
    let trailing_payload = hr.remaining;
    if trailing_payload > 0 {
        hr.skip_exact(trailing_payload).map_err(|err| match err {
            PayloadError::Io(io_err) => Error::Io(io_err),
            PayloadError::Format(detail) => Error::CorruptRecord { offset, detail },
        })?;
    }

    let computed_crc = hr.crc.finalize();
    let mut crc_bytes = [0u8; CRC_LEN];
    if let Err(err) = hr.inner.read_exact(&mut crc_bytes) {
        return if err.kind() == io::ErrorKind::UnexpectedEof {
            Ok(FrameScan::TornTail {
                detail: "truncated frame checksum",
            })
        } else {
            Err(Error::Io(err))
        };
    }
    let stored_crc = u32::from_le_bytes(crc_bytes);

    if computed_crc != stored_crc {
        return if is_last_frame {
            Ok(FrameScan::TornTail {
                detail: "checksum mismatch at end of log",
            })
        } else {
            Err(Error::CorruptRecord {
                offset,
                detail: "checksum mismatch",
            })
        };
    }

    // CRC matched: any structural defect inside the payload is genuine corruption.
    let ops = match parsed {
        Ok(ops) => {
            if trailing_payload != 0 {
                return Err(Error::CorruptRecord {
                    offset,
                    detail: "trailing bytes in frame payload",
                });
            }
            ops
        }
        Err(PayloadError::Io(io_err)) => return Err(Error::Io(io_err)),
        Err(PayloadError::Format(detail)) => return Err(Error::CorruptRecord { offset, detail }),
    };

    Ok(FrameScan::Frame {
        ops,
        bytes_read: frame_total,
    })
}

enum PayloadError {
    Io(io::Error),
    Format(&'static str),
}

struct HashingReader<'a, R> {
    inner: &'a mut R,
    crc: Crc32,
    offset: u64,
    remaining: u64,
}

impl<R: Read> HashingReader<'_, R> {
    fn read_exact_array<const N: usize>(
        &mut self,
        eof_detail: &'static str,
    ) -> std::result::Result<[u8; N], PayloadError> {
        if (N as u64) > self.remaining {
            return Err(PayloadError::Format(eof_detail));
        }
        let mut buf = [0u8; N];
        self.read_exact_slice(&mut buf, eof_detail)?;
        Ok(buf)
    }

    fn read_exact_slice(
        &mut self,
        buf: &mut [u8],
        eof_detail: &'static str,
    ) -> std::result::Result<(), PayloadError> {
        let len = buf.len() as u64;
        if len > self.remaining {
            return Err(PayloadError::Format(eof_detail));
        }
        let mut pos = 0;
        while pos < buf.len() {
            match self.inner.read(&mut buf[pos..]) {
                Ok(0) => return Err(PayloadError::Format(eof_detail)),
                Ok(n) => {
                    self.crc.update(&buf[pos..pos + n]);
                    pos += n;
                    self.offset += n as u64;
                    self.remaining -= n as u64;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(PayloadError::Io(err)),
            }
        }
        Ok(())
    }

    fn read_exact_vec(
        &mut self,
        len: u32,
        eof_detail: &'static str,
    ) -> std::result::Result<Vec<u8>, PayloadError> {
        let len_u64 = u64::from(len);
        if len_u64 > self.remaining {
            return Err(PayloadError::Format(eof_detail));
        }
        let len_usize = usize::try_from(len).map_err(|_| PayloadError::Format(eof_detail))?;
        if len_usize > isize::MAX as usize {
            return Err(PayloadError::Format(eof_detail));
        }
        let mut out = Vec::with_capacity(len_usize.min(MAX_INITIAL_ALLOC));
        let mut buf = [0u8; STREAM_BUF_LEN];
        let mut left = len_usize;
        while left > 0 {
            let chunk = left.min(buf.len());
            self.read_exact_slice(&mut buf[..chunk], eof_detail)?;
            out.extend_from_slice(&buf[..chunk]);
            left -= chunk;
        }
        Ok(out)
    }

    fn skip_exact(&mut self, mut len: u64) -> std::result::Result<(), PayloadError> {
        if len > self.remaining {
            return Err(PayloadError::Format("truncated frame payload"));
        }
        let mut buf = [0u8; STREAM_BUF_LEN];
        while len > 0 {
            let chunk = usize::try_from(len.min(buf.len() as u64)).unwrap_or(buf.len());
            self.read_exact_slice(&mut buf[..chunk], "truncated frame payload")?;
            len -= chunk as u64;
        }
        Ok(())
    }
}

fn parse_frame_payload<R: Read>(
    hr: &mut HashingReader<'_, R>,
    frame_tag: u8,
) -> std::result::Result<Vec<ScannedOp>, PayloadError> {
    match frame_tag {
        FRAME_SET => Ok(vec![parse_set_op(hr)?]),
        FRAME_DELETE => Ok(vec![parse_delete_op(hr)?]),
        FRAME_BATCH => {
            let count_bytes = hr.read_exact_array::<4>("truncated batch header")?;
            let op_count = u32::from_le_bytes(count_bytes);
            if op_count == 0 {
                return Err(PayloadError::Format("empty batch frame"));
            }
            let cap = usize::try_from(op_count)
                .unwrap_or(0)
                .min(MAX_INITIAL_ALLOC / 32);
            let mut ops = Vec::with_capacity(cap);
            for _ in 0..op_count {
                let tag = hr.read_exact_array::<1>("truncated batch op")?[0];
                match tag {
                    SUBOP_SET => ops.push(parse_set_op(hr)?),
                    SUBOP_DELETE => ops.push(parse_delete_op(hr)?),
                    _ => return Err(PayloadError::Format("unknown batch operation tag")),
                }
            }
            Ok(ops)
        }
        FRAME_VERSION_FLOOR => {
            let ver_bytes =
                hr.read_exact_array::<VERSION_FLOOR_PAYLOAD_LEN>("truncated version floor")?;
            let next_version = u64::from_le_bytes(ver_bytes);
            if next_version == 0 {
                return Err(PayloadError::Format("invalid zero version floor"));
            }
            Ok(vec![ScannedOp::VersionFloor { next_version }])
        }
        _ => unreachable!("frame_tag validated by caller"),
    }
}

fn parse_set_op<R: Read>(
    hr: &mut HashingReader<'_, R>,
) -> std::result::Result<ScannedOp, PayloadError> {
    let hdr = hr.read_exact_array::<SET_SUBHEADER_LEN>("truncated set record")?;
    let version = u64::from_le_bytes(hdr[0..8].try_into().unwrap());
    if version == 0 {
        return Err(PayloadError::Format("invalid zero version in set record"));
    }
    let key_len = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    let val_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap());

    let key = hr.read_exact_vec(key_len, "truncated key")?;
    let val_offset = hr.offset;
    hr.skip_exact(u64::from(val_len))?;

    Ok(ScannedOp::Set {
        live_frame_bytes: standalone_set_frame_bytes(key.len(), val_len as usize),
        key,
        val_offset,
        val_len,
        version,
    })
}

fn parse_delete_op<R: Read>(
    hr: &mut HashingReader<'_, R>,
) -> std::result::Result<ScannedOp, PayloadError> {
    let hdr = hr.read_exact_array::<DELETE_SUBHEADER_LEN>("truncated delete record")?;
    let key_len = u32::from_le_bytes(hdr);
    let key = hr.read_exact_vec(key_len, "truncated key")?;
    Ok(ScannedOp::Delete { key })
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

/// Returns `true` if all `len` remaining bytes read from `reader` are `0x00`.
fn rest_is_all_zeros<R: Read>(reader: &mut R, mut len: u64) -> io::Result<bool> {
    let mut buf = [0u8; STREAM_BUF_LEN];
    while len > 0 {
        let chunk = usize::try_from(len.min(buf.len() as u64)).unwrap_or(buf.len());
        match reader.read(&mut buf[..chunk]) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                if buf[..n].iter().any(|&b| b != 0) {
                    return Ok(false);
                }
                len -= n as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
