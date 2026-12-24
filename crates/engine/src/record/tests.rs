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
