use super::*;

/// Proves 8-byte SMP header decode/encode round-trip against independent wire
/// bitmasks/offsets and proves rejection of reserved bits, invalid versions,
/// invalid opcodes, and short buffers.
#[kani::proof]
fn proof_smp_header_roundtrip_and_rejections() {
    let raw: [u8; 8] = kani::any();
    let res_bits = raw[0] & 0xE0;
    let ver_bits = (raw[0] >> 3) & 0x03;
    let op_bits = raw[0] & 0x07;
    let valid_wire = res_bits == 0 && ver_bits <= 1 && op_bits <= 3;

    match SmpHeader::decode(&raw) {
        Ok(hdr) => {
            assert!(valid_wire);
            assert!(hdr.ver == ver_bits);
            assert!((hdr.op as u8) == op_bits);
            assert!(hdr.flags == raw[1]);
            assert!(hdr.len == u16::from_be_bytes([raw[2], raw[3]]));
            assert!(hdr.group == u16::from_be_bytes([raw[4], raw[5]]));
            assert!(hdr.seq == raw[6]);
            assert!(hdr.id == raw[7]);

            let mut reencoded = [0u8; 8];
            let Ok(n) = hdr.encode(&mut reencoded) else {
                panic!("valid header must encode into 8 bytes");
            };
            assert!(n == 8);
            assert!(reencoded == raw);

            let mut short = [0u8; 7];
            assert!(matches!(
                hdr.encode(&mut short),
                Err(SmpWireError::BufferTooSmall)
            ));

            kani::cover!(ver_bits == 0 && op_bits == 0);
            kani::cover!(ver_bits == 1 && op_bits == 2);
            kani::cover!(op_bits == 1 || op_bits == 3);
        }
        Err(SmpWireError::InvalidHeader) => {
            assert!(!valid_wire);
            kani::cover!(res_bits != 0);
            kani::cover!(res_bits == 0 && ver_bits > 1);
            kani::cover!(res_bits == 0 && ver_bits <= 1 && op_bits > 3);
        }
        Err(_) => panic!("unexpected error variant for 8-byte header"),
    }

    let short_in: [u8; 7] = kani::any();
    assert!(matches!(
        SmpHeader::decode(&short_in),
        Err(SmpWireError::TooShort)
    ));
}

/// Proves bounded CBOR `uint` reader/writer round-trip across all 4 CBOR width
/// encodings (inline `0..=23`, `u8`, `u16`, `u32`).
#[kani::proof]
fn proof_smp_cbor_uint_roundtrip() {
    let v_inline: u8 = kani::any();
    kani::assume(v_inline <= 23);
    let mut b1 = [0u8; 1];
    let mut w1 = CborWriter::new(&mut b1);
    assert!(w1.write_uint(u64::from(v_inline)).is_ok());
    assert!(w1.written() == 1);
    let mut r1 = CborReader::new(&b1);
    assert!(r1.read_u32() == Ok(u32::from(v_inline)));
    assert!(r1.is_eof());

    let v_u8: u8 = kani::any();
    kani::assume(v_u8 > 23);
    let mut b2 = [0u8; 2];
    let mut w2 = CborWriter::new(&mut b2);
    assert!(w2.write_uint(u64::from(v_u8)).is_ok());
    assert!(w2.written() == 2);
    let mut r2 = CborReader::new(&b2);
    assert!(r2.read_u32() == Ok(u32::from(v_u8)));
    assert!(r2.is_eof());

    let v_u16: u16 = kani::any();
    kani::assume(v_u16 > u16::from(u8::MAX));
    let mut b3 = [0u8; 3];
    let mut w3 = CborWriter::new(&mut b3);
    assert!(w3.write_uint(u64::from(v_u16)).is_ok());
    assert!(w3.written() == 3);
    let mut r3 = CborReader::new(&b3);
    assert!(r3.read_u32() == Ok(u32::from(v_u16)));
    assert!(r3.is_eof());

    let v_u32: u32 = kani::any();
    kani::assume(v_u32 > u32::from(u16::MAX));
    let mut b5 = [0u8; 5];
    let mut w5 = CborWriter::new(&mut b5);
    assert!(w5.write_uint(u64::from(v_u32)).is_ok());
    assert!(w5.written() == 5);
    let mut r5 = CborReader::new(&b5);
    assert!(r5.read_u32() == Ok(v_u32));
    assert!(r5.is_eof());

    kani::cover!(v_inline == 0);
    kani::cover!(v_inline == 23);
    kani::cover!(v_u8 == u8::MAX);
    kani::cover!(v_u16 == u16::MAX);
    kani::cover!(v_u32 == u32::MAX);
}

/// Proves `IMG_MGMT_ID_UPLOAD` rejects maps missing required `"data"` or `"off"`.
#[kani::proof]
#[kani::unwind(2)]
fn proof_smp_upload_missing_field_rejected() {
    let ver: u8 = if kani::any() { 0 } else { 1 };
    let seq: u8 = kani::any();
    let drop_data: bool = kani::any();

    if drop_data {
        // CBOR: { "off": 0 } = A1 63 'o' 'f' 'f' 00
        let missing_data: [u8; 14] = [
            (ver << 3) | 2,
            0,
            0,
            6,
            0,
            1,
            seq,
            1,
            0xA1,
            0x63,
            b'o',
            b'f',
            b'f',
            0x00,
        ];
        assert!(matches!(
            decode_smp_request(&missing_data),
            Err(SmpWireError::MissingField)
        ));
        kani::cover!(true);
    } else {
        // CBOR: { "data": h'AA' } = A1 64 'd' 'a' 't' 'a' 41 AA
        let missing_off: [u8; 16] = [
            (ver << 3) | 2,
            0,
            0,
            8,
            0,
            1,
            seq,
            1,
            0xA1,
            0x64,
            b'd',
            b'a',
            b't',
            b'a',
            0x41,
            0xAA,
        ];
        assert!(matches!(
            decode_smp_request(&missing_off),
            Err(SmpWireError::MissingField)
        ));
        kani::cover!(true);
    }
}

/// Proves `encode_upload_response` and `encode_error_response` wire framing,
/// exact capacity, and one-byte-short rejection across inline and u32 offsets.
#[kani::proof]
fn proof_smp_response_encoding_and_capacity() {
    let ver: u8 = if kani::any() { 0 } else { 1 };
    let seq: u8 = kani::any();
    let req = SmpHeader {
        ver,
        op: SmpOp::Write,
        flags: 0,
        len: 0,
        group: 1,
        seq,
        id: 1,
    };

    // Small inline offset (0..=23): 8 B header + 10 B CBOR = 18 B exact.
    let small_off: u8 = kani::any();
    kani::assume(small_off <= 23);
    let mut small_rsp = [0u8; 18];
    let Ok(sn) = encode_upload_response(&req, u32::from(small_off), None, &mut small_rsp) else {
        panic!("small upload response must fit in 18 bytes");
    };
    assert!(sn == 18);
    assert!(small_rsp[0] == ((ver << 3) | 3));
    assert!(u16::from_be_bytes([small_rsp[2], small_rsp[3]]) == 10);
    assert!(small_rsp[6] == seq);
    assert!(small_rsp[17] == small_off);
    let mut short_small = [0u8; 17];
    assert!(matches!(
        encode_upload_response(&req, u32::from(small_off), None, &mut short_small),
        Err(SmpWireError::BufferTooSmall)
    ));

    // Large u32 offset (> 65535): 8 B header + 14 B CBOR = 22 B exact.
    let big_off: u32 = kani::any();
    kani::assume(big_off > u32::from(u16::MAX));
    let mut big_rsp = [0u8; 22];
    let Ok(bn) = encode_upload_response(&req, big_off, None, &mut big_rsp) else {
        panic!("large upload response must fit in 22 bytes");
    };
    assert!(bn == 22);
    assert!(u16::from_be_bytes([big_rsp[2], big_rsp[3]]) == 14);
    assert!(big_rsp[17] == 0x1A); // CBOR uint32 prefix
    assert!(u32::from_be_bytes([big_rsp[18], big_rsp[19], big_rsp[20], big_rsp[21]]) == big_off);
    let mut short_big = [0u8; 21];
    assert!(matches!(
        encode_upload_response(&req, big_off, None, &mut short_big),
        Err(SmpWireError::BufferTooSmall)
    ));

    // Error response for all valid SmpErrorCode wire values: 8 B header + 5 B CBOR = 13 B.
    let rc_wire: u8 = kani::any();
    if let Some(rc) = SmpErrorCode::from_wire(rc_wire) {
        let mut err_rsp = [0u8; 13];
        let Ok(en) = encode_error_response(&req, rc, &mut err_rsp) else {
            panic!("error response must fit in 13 bytes");
        };
        assert!(en == 13);
        assert!(err_rsp[12] == rc_wire);
        let mut short_err = [0u8; 12];
        assert!(matches!(
            encode_error_response(&req, rc, &mut short_err),
            Err(SmpWireError::BufferTooSmall)
        ));
        kani::cover!(rc_wire == 10); // MGMT_ERR_EBUSY
        kani::cover!(rc_wire == 9); // MGMT_ERR_ECORRUPT
    } else {
        kani::cover!(rc_wire > 11);
    }

    kani::cover!(small_off == 0);
    kani::cover!(big_off == u32::MAX);
}

/// Proves `SmpReassembler` reconstructs arbitrary 2-way splits of a valid SMP
/// packet and rejects oversized headers and trailing overflow chunks cleanly.
#[kani::proof]
fn proof_smp_reassembler_splits_and_rejections() {
    const CAP: usize = 24;
    // Fixed 12-byte valid SMP packet: 8-byte header (len = 4) + 4 payload bytes.
    let payload: [u8; 4] = kani::any();
    let mut pkt = [0u8; 12];
    pkt[0] = 0x0A; // ver = 1, op = Write (2)
    pkt[3] = 4; // len = 4
    pkt[5] = 1; // group = 1
    pkt[7] = 0; // id = 0
    pkt[8..12].copy_from_slice(&payload);

    let split: usize = kani::any();
    kani::assume(split <= 12);

    let mut rx = SmpReassembler::<CAP>::new();
    if split == 0 || split == 12 {
        assert!(rx.push_chunk(&pkt) == SmpReassemblyStatus::Complete(12));
        assert!(rx.as_slice() == &pkt);
        kani::cover!(split == 0);
    } else {
        assert!(rx.push_chunk(&pkt[..split]) == SmpReassemblyStatus::Incomplete);
        assert!(rx.push_chunk(&pkt[split..]) == SmpReassemblyStatus::Complete(12));
        assert!(rx.as_slice() == &pkt);
        kani::cover!(split < 8);
        kani::cover!(split >= 8);
    }

    // Oversized header (len = 20 => total 28 > CAP 24) must reject & reset.
    rx.reset();
    let oversized: [u8; 8] = [0x02, 0, 0, 20, 0, 1, 0, 1];
    assert!(rx.push_chunk(&oversized) == SmpReassemblyStatus::Invalid);
    assert!(!rx.is_active());

    // Overflow chunk (expected 12, push 8 then 5) must reject & reset.
    assert!(rx.push_chunk(&pkt[..8]) == SmpReassemblyStatus::Incomplete);
    let extra = [0u8; 5];
    assert!(rx.push_chunk(&extra) == SmpReassemblyStatus::Invalid);
    assert!(!rx.is_active());
}
