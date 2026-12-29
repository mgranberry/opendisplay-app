use super::*;

#[test]
fn smp_header_roundtrip_and_invalid_rejections() {
    for ver in [SMP_VERSION_1, SMP_VERSION_2] {
        for op in [SmpOp::Read, SmpOp::ReadRsp, SmpOp::Write, SmpOp::WriteRsp] {
            let hdr = SmpHeader {
                ver,
                op,
                flags: 0,
                len: 0x0123,
                group: MGMT_GROUP_ID_IMAGE,
                seq: 0x42,
                id: IMG_MGMT_ID_UPLOAD,
            };
            let mut buf = [0u8; 8];
            assert_eq!(hdr.encode(&mut buf), Ok(8));
            assert_eq!(SmpHeader::decode(&buf), Ok(hdr));
        }
    }
    // Reserved bits non-zero
    assert_eq!(
        SmpHeader::decode(&[0x20, 0, 0, 0, 0, 1, 0, 0]),
        Err(SmpWireError::InvalidHeader)
    );
    // Invalid version (2)
    assert_eq!(
        SmpHeader::decode(&[0x10, 0, 0, 0, 0, 1, 0, 0]),
        Err(SmpWireError::InvalidHeader)
    );
    // Invalid op (4)
    assert_eq!(
        SmpHeader::decode(&[0x04, 0, 0, 0, 0, 1, 0, 0]),
        Err(SmpWireError::InvalidHeader)
    );
    // Too short
    assert_eq!(SmpHeader::decode(&[0u8; 7]), Err(SmpWireError::TooShort));
}

#[test]
fn upload_request_and_response_roundtrip() {
    let sha = [0xABu8; 32];
    let data = b"hello firmware";
    let req = SmpUploadRequest {
        image: 0,
        off: 0,
        data,
        len: Some(4096),
        sha: Some(&sha),
        upgrade: true,
        match_requested: true,
    };
    let mut buf = [0u8; 128];
    let n = encode_upload_request(SMP_VERSION_2, 7, &req, &mut buf).unwrap();
    let (hdr, cmd) = decode_smp_request(&buf[..n]).unwrap();
    assert_eq!(hdr.ver, SMP_VERSION_2);
    assert_eq!(hdr.seq, 7);
    assert_eq!(cmd, SmpCommand::ImageUpload(req));

    let mut rsp = [0u8; 64];
    let rn = encode_upload_response(&hdr, 14, Some(true), &mut rsp).unwrap();
    // Exact capacity succeeds; one byte short fails.
    let mut exact = [0u8; 64];
    assert_eq!(
        encode_upload_response(&hdr, 14, Some(true), &mut exact[..rn]),
        Ok(rn)
    );
    assert_eq!(
        encode_upload_response(&hdr, 14, Some(true), &mut exact[..rn - 1]),
        Err(SmpWireError::BufferTooSmall)
    );
    let rsp_hdr = SmpHeader::decode(&rsp[..8]).unwrap();
    assert_eq!(rsp_hdr.ver, SMP_VERSION_2);
    assert_eq!(rsp_hdr.op, SmpOp::WriteRsp);
    assert_eq!(rsp_hdr.seq, 7);
    assert_eq!(usize::from(rsp_hdr.len) + 8, rn);
}

#[test]
fn indefinite_map_and_unknown_keys_decoded() {
    // Indefinite-length CBOR map: { "extra": [1, 2], "confirm": true, "hash": h'0102' }
    let mut frame = [0u8; 64];
    let cbor: &[u8] = &[
        0xBF, // map(*)
        0x65, b'e', b'x', b't', b'r', b'a', // "extra"
        0x82, 0x01, 0x02, // [1, 2]
        0x67, b'c', b'o', b'n', b'f', b'i', b'r', b'm', // "confirm"
        0xF5, // true
        0x64, b'h', b'a', b's', b'h', // "hash"
        0x42, 0x01, 0x02, // h'0102'
        0xFF, // break
    ];
    let hdr = SmpHeader {
        ver: SMP_VERSION_1,
        op: SmpOp::Write,
        flags: 0,
        len: cbor.len() as u16,
        group: MGMT_GROUP_ID_IMAGE,
        seq: 3,
        id: IMG_MGMT_ID_STATE,
    };
    hdr.encode(&mut frame).unwrap();
    frame[8..8 + cbor.len()].copy_from_slice(cbor);
    let (decoded_hdr, cmd) = decode_smp_request(&frame[..8 + cbor.len()]).unwrap();
    assert_eq!(decoded_hdr, hdr);
    assert_eq!(
        cmd,
        SmpCommand::ImageStateWrite(SmpStateWriteRequest {
            confirm: true,
            hash: Some(&[0x01, 0x02]),
        })
    );
}

#[test]
fn state_response_encodes_two_slots_and_checks_capacity() {
    let req = SmpHeader {
        ver: SMP_VERSION_1,
        op: SmpOp::Read,
        flags: 0,
        len: 1,
        group: MGMT_GROUP_ID_IMAGE,
        seq: 1,
        id: IMG_MGMT_ID_STATE,
    };
    let slots = [
        SmpImageSlotInfo {
            slot: 0,
            version: "0.1.0",
            hash: [0x11u8; 32],
            bootable: true,
            pending: false,
            confirmed: true,
            active: true,
            permanent: true,
        },
        SmpImageSlotInfo {
            slot: 1,
            version: "staged",
            hash: [0x22u8; 32],
            bootable: true,
            pending: true,
            confirmed: false,
            active: false,
            permanent: false,
        },
    ];
    let mut out = [0u8; 300];
    let n = encode_state_response(&req, &slots, &mut out).unwrap();
    assert!(n <= 260);
    assert_eq!(
        encode_state_response(&req, &slots, &mut out[..n - 1]),
        Err(SmpWireError::BufferTooSmall)
    );
}

#[test]
fn reassembler_handles_splits_and_rejects_overflow() {
    let mut frame = [0u8; 64];
    let n =
        encode_state_write_request(SMP_VERSION_2, 9, false, Some(&[0xAA; 16]), &mut frame).unwrap();
    let mut rx = SmpReassembler::<64>::new();
    assert_eq!(rx.push_chunk(&frame[..4]), SmpReassemblyStatus::Incomplete);
    assert_eq!(
        rx.push_chunk(&frame[4..12]),
        SmpReassemblyStatus::Incomplete
    );
    assert_eq!(
        rx.push_chunk(&frame[12..n]),
        SmpReassemblyStatus::Complete(n)
    );
    assert_eq!(rx.as_slice(), &frame[..n]);
    rx.reset();
    assert!(!rx.is_active());

    // Oversized payload length in header rejected and reset
    let mut bad = [0u8; 8];
    let bad_hdr = SmpHeader {
        ver: SMP_VERSION_1,
        op: SmpOp::Write,
        flags: 0,
        len: 100,
        group: MGMT_GROUP_ID_IMAGE,
        seq: 1,
        id: IMG_MGMT_ID_UPLOAD,
    };
    bad_hdr.encode(&mut bad).unwrap();
    assert_eq!(rx.push_chunk(&bad), SmpReassemblyStatus::Invalid);
    assert!(!rx.is_active());
}
