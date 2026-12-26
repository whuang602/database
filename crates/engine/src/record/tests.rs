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

    let err = read_file_header(&mut Cursor::new(&b"DBKV\x02"[..])).unwrap_err();
    assert!(matches!(
        err,
        Error::InvalidFormat {
            detail: "truncated file header"
        }
    ));

    let err = read_file_header(&mut Cursor::new(*b"NOPE\x02\x00\x00\x00")).unwrap_err();
    assert!(matches!(
        err,
        Error::InvalidFormat {
            detail: "invalid file magic"
        }
    ));

    let err = read_file_header(&mut Cursor::new(*b"DBKV\x01\x00\x00\x00")).unwrap_err();
    assert!(matches!(err, Error::UnsupportedVersion { version: 1 }));

    let err = read_file_header(&mut Cursor::new(*b"DBKV\x03\x00\x00\x00")).unwrap_err();
    assert!(matches!(err, Error::UnsupportedVersion { version: 3 }));

    let err = read_file_header(&mut Cursor::new(*b"DBKV\x02\x00\x01\x00")).unwrap_err();
    assert!(matches!(
        err,
        Error::InvalidFormat {
            detail: "non-zero reserved header bytes"
        }
    ));
}

#[test]
fn round_trip_set_delete_and_batch_frames() {
    let mut stream = Vec::new();
    let s1 = encode_set(b"alpha", b"one\ntwo\0three", 1).unwrap();
    let s2 = encode_set(b"", b"", 2).unwrap();
    let d1 = encode_delete(b"alpha").unwrap();
    let b1 = encode_batch(&[
        BatchEncodeOp::Set {
            key: b"k1",
            value: b"v1",
            version: 3,
        },
        BatchEncodeOp::Delete { key: b"" },
        BatchEncodeOp::Set {
            key: b"k2",
            value: b"value-two",
            version: 4,
        },
    ])
    .unwrap();

    let vf1 = encode_version_floor(42);

    stream.extend_from_slice(&s1.bytes);
    stream.extend_from_slice(&s2.bytes);
    stream.extend_from_slice(&d1);
    stream.extend_from_slice(&b1.bytes);
    stream.extend_from_slice(&vf1);

    let total = stream.len() as u64;
    let mut cursor = Cursor::new(&stream);
    let mut offset = FILE_HEADER_LEN as u64;
    let mut consumed = 0u64;

    let FrameScan::Frame { ops, bytes_read } =
        scan_frame(&mut cursor, offset, total - consumed).unwrap()
    else {
        panic!("expected valid set frame");
    };
    assert_eq!(bytes_read, s1.bytes.len() as u64);
    assert_eq!(
        ops,
        vec![ScannedOp::Set {
            key: b"alpha".to_vec(),
            val_offset: offset + s1.val_rel_offset,
            val_len: 13,
            version: 1,
            live_frame_bytes: s1.live_frame_bytes,
        }]
    );
    offset += bytes_read;
    consumed += bytes_read;

    let FrameScan::Frame { ops, bytes_read } =
        scan_frame(&mut cursor, offset, total - consumed).unwrap()
    else {
        panic!("expected valid empty set frame");
    };
    assert_eq!(bytes_read, s2.bytes.len() as u64);
    assert_eq!(
        ops,
        vec![ScannedOp::Set {
            key: Vec::new(),
            val_offset: offset + s2.val_rel_offset,
            val_len: 0,
            version: 2,
            live_frame_bytes: s2.live_frame_bytes,
        }]
    );
    offset += bytes_read;
    consumed += bytes_read;

    let FrameScan::Frame { ops, bytes_read } =
        scan_frame(&mut cursor, offset, total - consumed).unwrap()
    else {
        panic!("expected valid delete frame");
    };
    assert_eq!(bytes_read, d1.len() as u64);
    assert_eq!(
        ops,
        vec![ScannedOp::Delete {
            key: b"alpha".to_vec()
        }]
    );
    offset += bytes_read;
    consumed += bytes_read;

    let FrameScan::Frame { ops, bytes_read } =
        scan_frame(&mut cursor, offset, total - consumed).unwrap()
    else {
        panic!("expected valid batch frame");
    };
    assert_eq!(bytes_read, b1.bytes.len() as u64);
    assert_eq!(ops.len(), 3);
    for (scanned, applied) in ops.iter().zip(b1.applied.iter()) {
        match (scanned, applied) {
            (
                ScannedOp::Set {
                    key: sk,
                    val_offset,
                    val_len,
                    version,
                    live_frame_bytes,
                },
                EncodedBatchApplied::Set {
                    key: ak,
                    val_rel_offset,
                    val_len: av_len,
                    version: aver,
                    live_frame_bytes: alive,
                },
            ) => {
                assert_eq!(sk, ak);
                assert_eq!(*val_offset, offset + *val_rel_offset);
                assert_eq!(val_len, av_len);
                assert_eq!(version, aver);
                assert_eq!(live_frame_bytes, alive);
            }
            (ScannedOp::Delete { key: sk }, EncodedBatchApplied::Delete { key: ak }) => {
                assert_eq!(sk, ak);
            }
            _ => panic!("mismatched batch op"),
        }
    }
    offset += bytes_read;
    consumed += bytes_read;

    let FrameScan::Frame { ops, bytes_read } =
        scan_frame(&mut cursor, offset, total - consumed).unwrap()
    else {
        panic!("expected valid version floor frame");
    };
    assert_eq!(bytes_read, VERSION_FLOOR_FRAME_BYTES);
    assert_eq!(ops, vec![ScannedOp::VersionFloor { next_version: 42 }]);
    offset += bytes_read;
    consumed += bytes_read;

    assert_eq!(
        scan_frame(&mut cursor, offset, total - consumed).unwrap(),
        FrameScan::Eof
    );
}

#[test]
fn detects_torn_tail_variants() {
    // 1. Truncated frame header (both <5B and 8B < 9B)
    for truncated_hdr in [
        vec![FRAME_SET, 1, 0],
        vec![FRAME_SET, 1, 0, 0, 0, 0xaa, 0xbb, 0xcc],
    ] {
        let res = scan_frame(
            &mut Cursor::new(&truncated_hdr),
            8,
            truncated_hdr.len() as u64,
        )
        .unwrap();
        assert!(matches!(
            res,
            FrameScan::TornTail {
                detail: "truncated frame header"
            }
        ));
    }

    // 2. Truncated payload with valid header_crc32 / huge claimed length (no OOM)
    let mut huge = Vec::new();
    push_frame_header(&mut huge, FRAME_SET, u32::MAX);
    huge.extend_from_slice(b"short");
    let res = scan_frame(&mut Cursor::new(&huge), 8, huge.len() as u64).unwrap();
    assert!(matches!(
        res,
        FrameScan::TornTail {
            detail: "truncated frame payload"
        }
    ));

    // 3. Truncated CRC (missing last byte of a real frame)
    let valid = encode_set(b"k", b"value", 1).unwrap().bytes;
    let short = &valid[..valid.len() - 1];
    let res = scan_frame(&mut Cursor::new(short), 8, short.len() as u64).unwrap();
    assert!(matches!(
        res,
        FrameScan::TornTail {
            detail: "truncated frame payload"
        }
    ));

    // 4. Bit-flip on the final frame's payload (header valid, reaches exact EOF) -> torn tail
    let mut flipped = valid.clone();
    flipped[FRAME_HEADER_LEN + 2] ^= 0x01;
    let res = scan_frame(&mut Cursor::new(&flipped), 8, flipped.len() as u64).unwrap();
    assert!(matches!(
        res,
        FrameScan::TornTail {
            detail: "checksum mismatch at end of log"
        }
    ));

    // 5. All-zero tail (ext4/SD power-loss zero-filled allocation)
    let zeros = vec![0u8; 4096];
    let res = scan_frame(&mut Cursor::new(&zeros), 8, zeros.len() as u64).unwrap();
    assert!(matches!(
        res,
        FrameScan::TornTail {
            detail: "zero-filled trailing bytes"
        }
    ));
}

#[test]
fn rejects_mid_file_corruption_and_unknown_tags() {
    let f1_orig = encode_set(b"k1", b"v1", 1).unwrap().bytes;
    let f2 = encode_set(b"k2", b"v2", 2).unwrap().bytes;

    // 1. Flip a payload byte in f1 while f2 follows it -> mid-file corruption.
    let mut f1 = f1_orig.clone();
    f1[FRAME_HEADER_LEN + 1] ^= 0x80;
    let mut stream = Vec::new();
    stream.extend_from_slice(&f1);
    stream.extend_from_slice(&f2);

    let err = scan_frame(&mut Cursor::new(&stream), 8, stream.len() as u64).unwrap_err();
    assert!(matches!(
        err,
        Error::CorruptRecord {
            offset: 8,
            detail: "checksum mismatch"
        }
    ));

    // 2. Flip a bit in mid-file f1's `payload_len` (making claimed length > remaining)
    //    MUST fail header_crc32 as CorruptRecord and NEVER masquerade as TornTail.
    let mut f1_bad_len = f1_orig.clone();
    f1_bad_len[3] ^= 0x01;
    let mut stream_bad_len = Vec::new();
    stream_bad_len.extend_from_slice(&f1_bad_len);
    stream_bad_len.extend_from_slice(&f2);
    let err = scan_frame(
        &mut Cursor::new(&stream_bad_len),
        8,
        stream_bad_len.len() as u64,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        Error::CorruptRecord {
            offset: 8,
            detail: "frame header checksum mismatch"
        }
    ));

    // 3. Flip a bit in f1's `header_crc32` (even as the sole/last frame) -> CorruptRecord.
    let mut f1_bad_hcrc = f1_orig.clone();
    f1_bad_hcrc[6] ^= 0x10;
    let err = scan_frame(&mut Cursor::new(&f1_bad_hcrc), 8, f1_bad_hcrc.len() as u64).unwrap_err();
    assert!(matches!(
        err,
        Error::CorruptRecord {
            offset: 8,
            detail: "frame header checksum mismatch"
        }
    ));

    // 4. Unknown non-zero frame tag -> immediate hard error.
    let unknown = vec![0xFF, 0, 0, 0, 0, 0, 0, 0, 0];
    let err = scan_frame(&mut Cursor::new(&unknown), 17, unknown.len() as u64).unwrap_err();
    assert!(matches!(
        err,
        Error::CorruptRecord {
            offset: 17,
            detail: "unknown frame tag"
        }
    ));

    // 5. Zero byte followed by non-zero data -> hard error (not an all-zero tail).
    let mut zero_then_data = vec![0u8; 16];
    zero_then_data[10] = 0x42;
    let err = scan_frame(
        &mut Cursor::new(&zero_then_data),
        24,
        zero_then_data.len() as u64,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        Error::CorruptRecord {
            offset: 24,
            detail: "unknown frame tag"
        }
    ));

    // 6. Valid header & payload CRCs over structurally malformed payload (version == 0)
    //    -> hard error even at EOF.
    let mut bad_ver = Vec::new();
    let payload_len = (SET_SUBHEADER_LEN + 1 + 1) as u32;
    push_frame_header(&mut bad_ver, FRAME_SET, payload_len);
    bad_ver.extend_from_slice(&0u64.to_le_bytes()); // invalid version 0
    bad_ver.extend_from_slice(&1u32.to_le_bytes());
    bad_ver.extend_from_slice(&1u32.to_le_bytes());
    bad_ver.extend_from_slice(b"kv");
    let c = crc32(&bad_ver);
    bad_ver.extend_from_slice(&c.to_le_bytes());
    let err = scan_frame(&mut Cursor::new(&bad_ver), 8, bad_ver.len() as u64).unwrap_err();
    assert!(matches!(
        err,
        Error::CorruptRecord {
            offset: 8,
            detail: "invalid zero version in set record"
        }
    ));

    // 7. Valid CRCs over VersionFloor(0) -> hard error.
    let mut bad_floor = Vec::new();
    push_frame_header(&mut bad_floor, FRAME_VERSION_FLOOR, 8);
    bad_floor.extend_from_slice(&0u64.to_le_bytes());
    let c = crc32(&bad_floor);
    bad_floor.extend_from_slice(&c.to_le_bytes());
    let err = scan_frame(&mut Cursor::new(&bad_floor), 8, bad_floor.len() as u64).unwrap_err();
    assert!(matches!(
        err,
        Error::CorruptRecord {
            offset: 8,
            detail: "invalid zero version floor"
        }
    ));
}

#[test]
fn large_payload_above_64kib_streams_without_oom() {
    let large_val: Vec<u8> = (0..(MAX_INITIAL_ALLOC + 37_000))
        .map(|i| (i % 251) as u8)
        .collect();
    let encoded = encode_set(b"big", &large_val, 7).unwrap();
    let total = encoded.bytes.len() as u64;

    let FrameScan::Frame { ops, bytes_read } =
        scan_frame(&mut Cursor::new(&encoded.bytes), 8, total).unwrap()
    else {
        panic!("expected valid large frame");
    };
    assert_eq!(bytes_read, total);
    assert_eq!(
        ops,
        vec![ScannedOp::Set {
            key: b"big".to_vec(),
            val_offset: 8 + encoded.val_rel_offset,
            val_len: large_val.len() as u32,
            version: 7,
            live_frame_bytes: encoded.live_frame_bytes,
        }]
    );
}
