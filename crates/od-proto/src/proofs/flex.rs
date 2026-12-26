use crate::config::{
    ConfigError, DisplayLutWrite, FlexBuilder, FlexEnvelope, FlexFraming,
    PacketMultiplicityTracker, TlvEncode, TlvFraming, TlvView,
};
use crate::generated::tlv_schema::*;

const OUTER_HEADER_LEN: usize = 3;
const OUTER_CRC_LEN: usize = 2;
const LEGACY_HEADER_LEN: usize = 2;
const EXTENDED_HEADER_LEN: usize = 4;
const FIRST_EXTENDED_ID: u8 = 0x80;
const SYSTEM_CONFIG_BODY_LEN: usize = 22;
const DISPLAY_CONFIG_BODY_LEN: usize = 46;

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
            assert_eq!(packet.number, start[0]);
            assert_eq!(packet.id, start[1]);
            if header == EXTENDED_HEADER_LEN {
                assert_eq!(
                    packet.body.len(),
                    usize::from(u16::from_le_bytes([start[2], start[3]]))
                );
            }
            assert_eq!(
                cursor.as_ptr(),
                start[header + packet.body.len()..].as_ptr()
            );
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
/// symbolic record. Integration tests independently check the builder and batch CRCs.
#[kani::proof]
#[kani::unwind(52)]
fn proof_flex_builder_and_view_roundtrip() {
    const TOTAL: usize =
        OUTER_HEADER_LEN + LEGACY_HEADER_LEN + DISPLAY_CONFIG_BODY_LEN + OUTER_CRC_LEN;
    let display = DisplayConfig::symbolic();
    let mut storage = [0; TOTAL];
    let Ok(mut builder) = FlexBuilder::new(&mut storage) else {
        panic!("FlexBuilder::new must succeed");
    };
    assert!(builder.push(&display) == Ok(0));
    let running = builder.running_crc();
    let Ok(bytes) = builder.finish() else {
        panic!("FlexBuilder::finish must succeed");
    };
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
    let Ok(mut builder) = FlexBuilder::new(&mut storage) else {
        panic!("FlexBuilder::new must succeed");
    };
    assert!(builder.push(&SystemConfig::zeroed()) == Ok(0));
    assert!(builder.push(&DisplayConfig::zeroed()) == Ok(1));
    assert!(builder.push(&DisplayConfig::zeroed()) == Ok(2));
    let Ok(finished) = builder.finish() else {
        panic!("FlexBuilder::finish must succeed");
    };
    assert!(finished.len() == TOTAL);

    // A legacy record after a length-prefixed one is out of order.
    let mut small = [0; 64];
    let Ok(mut ordered) = FlexBuilder::new(&mut small) else {
        panic!("FlexBuilder::new must succeed");
    };
    let lut = DisplayLutWrite {
        instance_number: 0,
        lut_slot: 0,
        lut_bytes: &[],
    };
    assert!(ordered.push(&lut) == Ok(0));
    assert!(ordered.push(&SystemConfig::zeroed()) == Err(ConfigError::InvalidPacketOrder));
    assert!(ordered.push(&lut) == Ok(1));
    let Ok(ordered_frame) = ordered.finish() else {
        panic!("FlexBuilder::finish must succeed");
    };
    assert!(FlexEnvelope::parse_validated(ordered_frame).is_ok());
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
    let Ok(mut short_builder) = FlexBuilder::new(&mut short_storage) else {
        panic!("FlexBuilder::new must succeed for short_storage");
    };
    let crc_before_rejection = short_builder.running_crc();
    assert!(short_builder.push(&lut) == Err(ConfigError::BufferTooShort));
    assert!(short_builder.running_crc() == crc_before_rejection);
    drop(short_builder);
    assert!(short_storage == [0xa5; SHORT_CAPACITY]);

    let mut exact_storage = [0; EXACT_CAPACITY];
    let Ok(mut exact_builder) = FlexBuilder::new(&mut exact_storage) else {
        panic!("FlexBuilder::new must succeed for exact_storage");
    };
    assert!(exact_builder.push(&lut) == Ok(0));
    let Ok(frame) = exact_builder.finish() else {
        panic!("FlexBuilder::finish must succeed for exact_storage");
    };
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

    let mut storage = [0xa5; 64];
    let Ok(mut builder) = FlexBuilder::new(&mut storage) else {
        panic!("FlexBuilder::new must succeed");
    };
    let crc_before_rejection = builder.running_crc();
    assert!(builder.push(&OversizedRecord) == Err(ConfigError::TooLarge));
    assert!(builder.running_crc() == crc_before_rejection);
    drop(builder);
    assert!(storage == [0xa5; 64]);

    let Ok(mut builder) = FlexBuilder::new(&mut storage) else {
        panic!("FlexBuilder::new must succeed");
    };
    assert!(builder.push(&OversizedRecord) == Err(ConfigError::TooLarge));
    assert!(builder.push(&SystemConfig::zeroed()) == Ok(0));
    let Ok(frame) = builder.finish() else {
        panic!("FlexBuilder::finish must succeed");
    };
    assert!(FlexEnvelope::parse_validated(frame).is_ok());
}

#[kani::proof]
#[kani::unwind(52)]
fn proof_flex_builder_rejects_each_length_overflow_before_encoding() {
    const EXTENDED_PACKET_ID: u8 = 0x80;
    struct ReportedLength(usize);
    impl TlvEncode<u8> for ReportedLength {
        const ID: u8 = EXTENDED_PACKET_ID;
        fn encoded_len(&self) -> usize {
            self.0
        }
        fn encode_tlv(&self, _: &mut [u8]) -> Result<usize, ConfigError> {
            panic!("overflow must be rejected before encoding")
        }
    }
    // Extended header = 4, initial cursor = 3 and trailing CRC = 2 bytes.
    let overflow_stage: u8 = kani::any();
    kani::assume(overflow_stage < 3);
    let length = match overflow_stage {
        0 => usize::MAX,
        1 => usize::MAX - 4,
        _ => usize::MAX - 7,
    };
    let mut storage = [0xa5; 64];
    let Ok(mut builder) = FlexBuilder::new(&mut storage) else {
        panic!("FlexBuilder::new must succeed");
    };
    assert_eq!(
        builder.push(&ReportedLength(length)),
        Err(ConfigError::TooLarge)
    );
    drop(builder);
    let witness = usize::from(kani::any::<u8>());
    kani::assume(witness < 64);
    assert_eq!(storage[witness], 0xa5);
    let Ok(mut builder) = FlexBuilder::new(&mut storage) else {
        panic!("FlexBuilder::new must succeed");
    };
    assert_eq!(
        builder.push(&ReportedLength(length)),
        Err(ConfigError::TooLarge)
    );
    assert_eq!(builder.push(&SystemConfig::zeroed()), Ok(0));
    let Ok(frame) = builder.finish() else {
        panic!("FlexBuilder::finish must succeed");
    };
    assert!(FlexEnvelope::parse_validated(frame).is_ok());
    kani::cover!(overflow_stage == 0);
    kani::cover!(overflow_stage == 1);
    kani::cover!(overflow_stage == 2);
}

/// Prove that the generated `PACKET_MULTIPLICITY` table is bijective with
/// `packet_multiplicity_index`, every generated limit is in `1..=32`, and
/// `PacketMultiplicityTracker` never overflows or exceeds any configured bound
/// while leaving unknown/burned IDs opaque and accurately checking required records.
#[kani::proof]
fn proof_packet_multiplicity_tracker_bounds_and_no_overflow() {
    let table_index: usize = kani::any();
    kani::assume(table_index < KNOWN_PACKET_COUNT);
    let entry = PACKET_MULTIPLICITY[table_index];
    assert_eq!(packet_multiplicity_index(entry.id), Some(table_index));
    assert!(entry.max_instances >= 1 && entry.max_instances <= 32);

    let id: u8 = kani::any();
    let initial_count: u8 = kani::any();
    let mut tracker = PacketMultiplicityTracker::new();
    if let Some(idx) = packet_multiplicity_index(id) {
        assert_eq!(PACKET_MULTIPLICITY[idx].id, id);
        let limit = PACKET_MULTIPLICITY[idx].max_instances;
        tracker.set_count_for_proof(idx, initial_count);
        let preflight = tracker.can_record(id);
        let result = tracker.record(id);
        assert_eq!(preflight, result);
        if initial_count < limit {
            assert_eq!(result, Ok(()));
            assert_eq!(tracker.count_of(id), initial_count + 1);
            assert!(tracker.count_of(id) <= limit);
        } else {
            assert_eq!(result, Err(ConfigError::TooManyPackets));
            assert_eq!(tracker.count_of(id), initial_count);
        }
        kani::cover!(limit == 1 && initial_count == 0);
        kani::cover!(limit == 1 && initial_count == 1);
        kani::cover!(limit > 1 && initial_count == limit - 1);
        kani::cover!(limit > 1 && initial_count == limit);
        kani::cover!(initial_count == u8::MAX);
    } else {
        assert_eq!(tracker.can_record(id), Ok(()));
        assert_eq!(tracker.record(id), Ok(()));
        assert_eq!(tracker.count_of(id), 0);
        kani::cover!(id >= FIRST_EXTENDED_ID);
        kani::cover!(id < FIRST_EXTENDED_ID);
    }

    // Independent verification of check_required() against the 3 pinned @required IDs (0x01, 0x02, 0x04).
    let has_sys: bool = kani::any();
    let has_mfg: bool = kani::any();
    let has_pwr: bool = kani::any();
    let mut req_tracker = PacketMultiplicityTracker::new();
    if has_sys {
        assert_eq!(req_tracker.record(0x01), Ok(()));
    }
    if has_mfg {
        assert_eq!(req_tracker.record(0x02), Ok(()));
    }
    if has_pwr {
        assert_eq!(req_tracker.record(0x04), Ok(()));
    }
    if has_sys && has_mfg && has_pwr {
        assert_eq!(req_tracker.check_required(), Ok(()));
    } else {
        assert_eq!(
            req_tracker.check_required(),
            Err(ConfigError::MissingRequiredPacket)
        );
    }
}

/// Inductive proof that rejecting a duplicate singleton or an excess repeatable record in
/// `FlexBuilder::push` never invokes `encode_tlv`, leaves `running_crc` and EVERY byte at
/// or past `cursor` untouched (checked before `finish()`), and still allows finishing a
/// valid envelope without unrolling long CRC loops.
#[kani::proof]
#[kani::unwind(36)]
fn proof_flex_builder_multiplicity_rejection_leaves_output_unchanged() {
    struct PanicSingleton;
    impl TlvEncode<u8> for PanicSingleton {
        const ID: u8 = SystemConfig::<()>::ID;
        fn encoded_len(&self) -> usize {
            SYSTEM_CONFIG_BODY_LEN
        }
        fn encode_tlv(&self, _output: &mut [u8]) -> Result<usize, ConfigError> {
            panic!("encode_tlv must not run when multiplicity preflight rejects")
        }
    }

    struct PanicRepeatableNfc;
    impl TlvEncode<u8> for PanicRepeatableNfc {
        const ID: u8 = NfcConfig::<()>::ID;
        fn encoded_len(&self) -> usize {
            NfcConfig::<()>::HEAD_LEN
        }
        fn encode_tlv(&self, _output: &mut [u8]) -> Result<usize, ConfigError> {
            panic!("encode_tlv must not run when repeatable limit rejects")
        }
    }

    // 1. Inductive boundary: pre-set count to MAX_INSTANCES on an empty builder and verify
    //    both singleton (SystemConfig, max=1) and repeatable (NfcConfig, max=2) reject in
    //    preflight without touching ANY byte of storage (including the 2-byte header slot).
    const STORAGE_LEN: usize = 64;
    let test_repeatable: bool = kani::any();
    let mut storage = [0xa5; STORAGE_LEN];
    {
        let Ok(mut builder) = FlexBuilder::new(&mut storage) else {
            panic!("FlexBuilder::new must succeed");
        };
        let crc_before = builder.running_crc();
        if test_repeatable {
            builder.set_multiplicity_for_proof(NfcConfig::<()>::ID, NfcConfig::<()>::MAX_INSTANCES);
            assert_eq!(
                builder.push(&PanicRepeatableNfc),
                Err(ConfigError::TooManyPackets)
            );
        } else {
            builder.set_multiplicity_for_proof(
                SystemConfig::<()>::ID,
                SystemConfig::<()>::MAX_INSTANCES,
            );
            assert_eq!(
                builder.push(&PanicSingleton),
                Err(ConfigError::TooManyPackets)
            );
        }
        assert_eq!(builder.running_crc(), crc_before);
    }
    let witness: usize = kani::any();
    kani::assume(witness < STORAGE_LEN);
    assert_eq!(storage[witness], 0xa5);

    // 2. End-to-end singleton push + rejected duplicate checked BEFORE finish(), then valid finish().
    const FIRST_RECORD_END: usize = OUTER_HEADER_LEN + LEGACY_HEADER_LEN + SYSTEM_CONFIG_BODY_LEN;
    let mut live_storage = [0xa5; STORAGE_LEN];
    {
        let Ok(mut builder) = FlexBuilder::new(&mut live_storage) else {
            panic!("FlexBuilder::new must succeed");
        };
        assert_eq!(builder.push(&SystemConfig::zeroed()), Ok(0));
        let crc_before = builder.running_crc();
        assert_eq!(
            builder.push(&PanicSingleton),
            Err(ConfigError::TooManyPackets)
        );
        assert_eq!(builder.running_crc(), crc_before);
    }
    let tail_witness: usize = kani::any();
    kani::assume(tail_witness >= FIRST_RECORD_END && tail_witness < STORAGE_LEN);
    assert_eq!(live_storage[tail_witness], 0xa5);

    let mut finish_storage = [0xa5; STORAGE_LEN];
    let Ok(mut builder) = FlexBuilder::new(&mut finish_storage) else {
        panic!("FlexBuilder::new must succeed");
    };
    assert_eq!(builder.push(&SystemConfig::zeroed()), Ok(0));
    assert_eq!(
        builder.push(&PanicSingleton),
        Err(ConfigError::TooManyPackets)
    );
    let Ok(frame) = builder.finish() else {
        panic!("FlexBuilder::finish must succeed");
    };
    assert_eq!(frame.len(), FIRST_RECORD_END + OUTER_CRC_LEN);
    assert!(FlexEnvelope::parse_validated(frame).is_ok());

    kani::cover!(test_repeatable);
    kani::cover!(!test_repeatable);
}
