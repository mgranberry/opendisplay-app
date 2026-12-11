use crate::config::{
    config_crc, crc16_update, ConfigError, DisplayLutWrite, FlexBuilder, FlexEnvelope, FlexFraming,
    TlvEncode, TlvFraming, TlvView,
};
use crate::generated::tlv_schema::*;

const CRC_POLYNOMIAL: u16 = 0x1021;
const CRC_TOP_BIT: u16 = 0x8000;
const BITS_PER_BYTE: u32 = 8;
const OUTER_HEADER_LEN: usize = 3;
const OUTER_CRC_LEN: usize = 2;
const LEGACY_HEADER_LEN: usize = 2;
const EXTENDED_HEADER_LEN: usize = 4;
const FIRST_EXTENDED_ID: u8 = 0x80;
const SYSTEM_CONFIG_BODY_LEN: usize = 22;
const DISPLAY_CONFIG_BODY_LEN: usize = 46;
const LUT_HEAD_LEN: usize = 4;
const LUT_CRC_BODY_OFFSET: usize = 2;
const LUT_SLOT_RESERVED_BITS: u8 = !0x8f;
const MAX_LUT_BYTES: usize = 8;

#[kani::proof]
fn proof_crc16_algebraic_equivalence() {
    let crc: u16 = kani::any();
    let byte: u8 = kani::any();
    // Bitwise definition of CRC-16/CCITT-FALSE, written without the production step.
    let mut expected = crc ^ (u16::from(byte) << 8);
    let mut bit = 0;
    while bit < BITS_PER_BYTE {
        expected = if expected & CRC_TOP_BIT != 0 {
            (expected << 1) ^ CRC_POLYNOMIAL
        } else {
            expected << 1
        };
        bit += 1;
    }
    assert!(crc16_update(crc, byte) == expected);
}

/// Outer envelope around one opaque length-prefixed record with a two-byte
/// body: `[0, 0x80, 2, 0, a, b]` is the packet region. Small enough that the
/// CRC over a symbolic bit flip stays fast; the CRC step itself is proved for
/// every input by `proof_crc16_algebraic_equivalence`.
const OPAQUE_RECORD_ID: u8 = 0x80;
const OPAQUE_BODY_LEN: usize = 2;
const ENVELOPE_LEN: usize =
    OUTER_HEADER_LEN + EXTENDED_HEADER_LEN + OPAQUE_BODY_LEN + OUTER_CRC_LEN;

#[kani::proof]
#[kani::unwind(12)]
fn proof_outer_crc_zeroed_length_invariance_and_corruption() {
    let packets = [
        0,
        OPAQUE_RECORD_ID,
        OPAQUE_BODY_LEN as u8,
        0,
        kani::any(),
        kani::any(),
    ];
    let mut frame = [0; ENVELOPE_LEN];
    assert!(crate::config::encode_config(&packets, &mut frame) == Ok(ENVELOPE_LEN));
    assert!(FlexEnvelope::parse(&frame).is_ok());

    // The CRC ignores the two length bytes.
    let mut relabeled = frame;
    relabeled[0] = kani::any();
    relabeled[1] = kani::any();
    let crc_offset = ENVELOPE_LEN - OUTER_CRC_LEN;
    assert!(config_crc(&frame[..crc_offset]) == config_crc(&relabeled[..crc_offset]));

    // Any single-bit flip after the length bytes is detected.
    let index: usize = kani::any();
    kani::assume(index >= 2 && index < ENVELOPE_LEN);
    let bit: u8 = kani::any();
    kani::assume(bit < 8);
    let mut flipped = frame;
    flipped[index] ^= 1 << bit;
    let error = FlexEnvelope::parse(&flipped).err();
    // The version byte is checked before the CRC.
    let expected = if index == 2 {
        ConfigError::UnsupportedVersion
    } else {
        ConfigError::InvalidCrc
    };
    assert!(error == Some(expected));

    // A non-zero length that is not the frame length is rejected.
    let wrong: u16 = kani::any();
    kani::assume(wrong != 0 && usize::from(wrong) != ENVELOPE_LEN);
    let mut relength = frame;
    relength[..2].copy_from_slice(&wrong.to_le_bytes());
    assert!(FlexEnvelope::parse(&relength).err() == Some(ConfigError::InvalidLength));
}

#[kani::proof]
#[kani::unwind(20)]
fn proof_display_lut_write_inner_crc_and_corruption() {
    let lut: [u8; MAX_LUT_BYTES] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX_LUT_BYTES);
    let instance_number: u8 = kani::any();
    let lut_slot: u8 = kani::any();
    let record = DisplayLutWrite {
        instance_number,
        lut_slot,
        lut_bytes: &lut[..len],
    };
    let mut output = [0; EXTENDED_HEADER_LEN + LUT_HEAD_LEN + MAX_LUT_BYTES];
    let written = FlexFraming::write_record(&mut output, 0, &record);
    if lut_slot & LUT_SLOT_RESERVED_BITS != 0 {
        assert!(written == Err(ConfigError::ReservedBits));
        return;
    }
    let total = EXTENDED_HEADER_LEN + LUT_HEAD_LEN + len;
    assert!(written == Ok(total));
    let body = &output[EXTENDED_HEADER_LEN..total];
    let decoded = DisplayLut::decode(body).unwrap();
    assert!(decoded.tail() == &lut[..len]);

    // Flip one bit in the stored CRC or the LUT bytes.
    let index: usize = kani::any();
    kani::assume(index >= LUT_CRC_BODY_OFFSET && index < body.len());
    let bit: u8 = kani::any();
    kani::assume(bit < 8);
    let mut damaged = [0; LUT_HEAD_LEN + MAX_LUT_BYTES];
    damaged[..body.len()].copy_from_slice(body);
    damaged[index] ^= 1 << bit;
    assert!(DisplayLut::decode(&damaged[..body.len()]).err() == Some(ConfigError::InvalidBody));
}

#[kani::proof]
fn proof_tlv_display_ref_zero_copy_bijection() {
    let raw: [u8; DISPLAY_CONFIG_BODY_LEN] = kani::any();
    let view = DisplayConfigRef::decode_ref(&raw);
    assert!(view.is_ok() == DisplayConfig::decode(&raw).is_ok());
    if let Ok(view) = view {
        assert!(view.as_array().as_ptr() == raw.as_ptr());
        let mut out = [0; DISPLAY_CONFIG_BODY_LEN];
        assert!(view.encode(&mut out) == Ok(DISPLAY_CONFIG_BODY_LEN));
        let index: usize = kani::any();
        kani::assume(index < DISPLAY_CONFIG_BODY_LEN);
        assert!(out[index] == raw[index]);
    }
}

#[kani::proof]
#[kani::unwind(3)]
fn proof_flex_framing_step_termination_and_rollback() {
    const MAX_INPUT: usize = 40;
    let input: [u8; MAX_INPUT] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX_INPUT);
    let start = &input[..len];
    let mut cursor = start;
    match FlexFraming::take_next(&mut cursor) {
        Ok(None) => assert!(len == 0),
        Ok(Some(packet)) => {
            let header = if packet.id >= FIRST_EXTENDED_ID {
                EXTENDED_HEADER_LEN
            } else {
                LEGACY_HEADER_LEN
            };
            assert!(cursor.len() + header + packet.body.len() == len);
            // The body is the slice immediately after the header: zero-copy.
            assert!(packet.body.as_ptr() == start[header..].as_ptr());
        }
        Err(_) => {
            assert!(cursor.len() == len);
            assert!(cursor.as_ptr() == start.as_ptr());
        }
    }
}

/// Builder step: one symbolic record takes the builder from empty to a finished
/// envelope whose stored CRC is the running CRC and whose bytes are the record
/// behind its legacy header. Several records are covered by
/// `proof_flex_builder_sequence_and_order`, so no harness hashes more than one
/// symbolic record. The builder's CRC equals the batch CRC of `parse`
/// (`proof_outer_crc_zeroed_length_invariance_and_corruption` checks the batch
/// side symbolically; the integration tests compare builder and batch output).
#[kani::proof]
#[kani::unwind(52)]
fn proof_flex_builder_and_view_roundtrip() {
    const TOTAL: usize =
        OUTER_HEADER_LEN + LEGACY_HEADER_LEN + DISPLAY_CONFIG_BODY_LEN + OUTER_CRC_LEN;
    let display = DisplayConfig::symbolic();
    let mut storage = [0; TOTAL];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    assert!(builder.push(&display) == Ok(0));
    let running = builder.running_crc();
    let bytes = builder.finish().unwrap();
    assert!(bytes.len() == TOTAL);
    assert!(u16::from_le_bytes([bytes[TOTAL - 2], bytes[TOTAL - 1]]) == running);
    let body_start = OUTER_HEADER_LEN + LEGACY_HEADER_LEN;
    assert!(&bytes[body_start..TOTAL - OUTER_CRC_LEN] == display.as_bytes());
}

/// Views over a symbolic record: lookup yields the packet number and borrows
/// the body from the input. Kept apart from the CRC proofs so a small unwind
/// bound covers the lookup loop.
#[kani::proof]
#[kani::unwind(5)]
fn proof_tlv_view_zero_copy_lookup() {
    const PACKETS_LEN: usize = LEGACY_HEADER_LEN + DISPLAY_CONFIG_BODY_LEN;
    let seq: u8 = kani::any();
    let body: [u8; DISPLAY_CONFIG_BODY_LEN] = kani::any();
    let mut packets = [0; PACKETS_LEN];
    packets[0] = seq;
    packets[1] = DisplayConfig::<()>::ID;
    packets[LEGACY_HEADER_LEN..].copy_from_slice(&body);
    let found = TlvView::<FlexFraming>::new(&packets)
        .iter_of::<DisplayConfigRef<'_>>()
        .next();
    match found {
        Some(Ok((number, record))) => {
            assert!(DisplayConfig::decode(&body).is_ok());
            assert!(number == seq);
            assert!(record.as_array().as_ptr() == packets[LEGACY_HEADER_LEN..].as_ptr());
        }
        Some(Err(_)) => assert!(DisplayConfig::decode(&body).is_err()),
        None => assert!(false),
    }
}

#[kani::proof]
#[kani::unwind(130)]
fn proof_flex_builder_sequence_and_order() {
    const TOTAL: usize = OUTER_HEADER_LEN
        + LEGACY_HEADER_LEN
        + SYSTEM_CONFIG_BODY_LEN
        + 2 * (LEGACY_HEADER_LEN + DISPLAY_CONFIG_BODY_LEN)
        + OUTER_CRC_LEN;
    let mut storage = [0; TOTAL];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    assert!(builder.push(&SystemConfig::zeroed()) == Ok(0));
    assert!(builder.push(&DisplayConfig::zeroed()) == Ok(1));
    assert!(builder.push(&DisplayConfig::zeroed()) == Ok(2));
    assert!(builder.finish().unwrap().len() == TOTAL);

    // A legacy record after a length-prefixed one is out of order.
    let mut small = [0; 64];
    let mut ordered = FlexBuilder::new(&mut small).unwrap();
    let lut = DisplayLutWrite {
        instance_number: 0,
        lut_slot: 0,
        lut_bytes: &[],
    };
    assert!(ordered.push(&lut) == Ok(0));
    assert!(ordered.push(&SystemConfig::zeroed()) == Err(ConfigError::InvalidPacketOrder));
}

/// Preflight capacity includes the trailing CRC: one byte short rejects without writes, while
/// exact capacity admits and validates the complete envelope.
#[kani::proof]
#[kani::unwind(52)]
fn proof_flex_builder_crc_capacity_boundary() {
    const SHORT_CAPACITY: usize = 12;
    const EXACT_CAPACITY: usize = 13;
    const EMPTY_LUT_BODY_LEN: usize = 4;
    const EXTENDED_PACKET_HEADER_LEN: usize = 4;

    assert!(
        OUTER_HEADER_LEN + OUTER_CRC_LEN + EMPTY_LUT_BODY_LEN + EXTENDED_PACKET_HEADER_LEN
            == EXACT_CAPACITY
    );
    let lut = DisplayLutWrite {
        instance_number: 0,
        lut_slot: 0,
        lut_bytes: &[],
    };
    let mut short_storage = [0xa5; SHORT_CAPACITY];
    let mut short_builder = FlexBuilder::new(&mut short_storage).unwrap();
    let crc_before_rejection = short_builder.running_crc();
    assert!(short_builder.push(&lut) == Err(ConfigError::BufferTooShort));
    assert!(short_builder.running_crc() == crc_before_rejection);
    drop(short_builder);
    assert!(short_storage == [0xa5; SHORT_CAPACITY]);

    let mut exact_storage = [0; EXACT_CAPACITY];
    let mut exact_builder = FlexBuilder::new(&mut exact_storage).unwrap();
    assert!(exact_builder.push(&lut) == Ok(0));
    let frame = exact_builder.finish().unwrap();
    assert!(frame.len() == EXACT_CAPACITY);
    assert!(FlexEnvelope::parse_validated(frame).is_ok());
}

/// An unrepresentable extended body is rejected before the encoder callback or output writes.
#[kani::proof]
fn proof_flex_builder_rejects_overflowing_encoded_length() {
    const EXTENDED_PACKET_ID: u8 = 0x80;
    struct OversizedRecord;
    impl TlvEncode<u8> for OversizedRecord {
        const ID: u8 = EXTENDED_PACKET_ID;

        fn encoded_len(&self) -> usize {
            usize::MAX
        }

        fn encode_tlv(&self, _output: &mut [u8]) -> Result<usize, ConfigError> {
            Err(ConfigError::InvalidBody)
        }
    }

    let mut storage = [0xa5; 32];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    let crc_before_rejection = builder.running_crc();
    assert!(builder.push(&OversizedRecord) == Err(ConfigError::TooLarge));
    assert!(builder.running_crc() == crc_before_rejection);
    drop(builder);
    assert!(storage == [0xa5; 32]);
}
