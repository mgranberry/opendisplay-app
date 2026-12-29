use super::*;
use embedded_hal::digital::ErrorType as DigitalErrorType;
use embedded_hal_async::spi::{ErrorType as SpiErrorType, Operation};
use od_proto::drive_modes::sequence::FlexSeqError;

struct DummySpi;
impl SpiErrorType for DummySpi {
    type Error = embedded_hal::spi::ErrorKind;
}
impl SpiDevice for DummySpi {
    async fn transaction(&mut self, _: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        Ok(())
    }
}

struct DummyPin;
impl DigitalErrorType for DummyPin {
    type Error = embedded_hal::digital::ErrorKind;
}
impl OutputPin for DummyPin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}
impl InputPin for DummyPin {
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn is_low(&mut self) -> Result<bool, Self::Error> {
        Ok(true)
    }
}
impl Wait for DummyPin {
    async fn wait_for_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn wait_for_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn wait_for_rising_edge(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn wait_for_falling_edge(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn wait_for_any_edge(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[kani::proof]
#[kani::unwind(5)]
fn flex_sequence_scanner_handles_arbitrary_bytecode_without_panic() {
    let seq: [u8; 8] = kani::any();
    let mut cursor = FlexSeqCursor::new(&seq);
    let res = cursor.next_step();
    if let Ok(Some(_)) = res {
        // Inductive progress & bounds invariant: every step strictly advances within seq.
        assert!(cursor.position() >= 2 && cursor.position() <= seq.len());
    } else if let Ok(None) = res {
        assert!(cursor.position() == seq.len());
    } else {
        assert!(cursor.position() == 0);
    }
}

#[kani::proof]
fn flex_window_pair_eval_never_overflows() {
    let kind: u8 = kani::any();
    let value: u8 = kani::any();
    let display = DisplayConfiguration {
        width: kani::any(),
        height: kani::any(),
        color_scheme: kani::any(),
        supports_partial: kani::any(),
    };
    let rect = PartialRect {
        x: kani::any(),
        y: kani::any(),
        w: kani::any(),
        h: kani::any(),
    };
    let seq = [0x00, 0x0c, 0x01, kind, value];
    let mut cur = FlexSeqCursor::new(&seq);
    let res = cur.next_step();
    if kind > 1 {
        assert!(res.is_err());
    } else if kind == 0 {
        let Ok(Some(FlexSeqStep::Window(pairs))) = res else {
            panic!("literal window pair must decode");
        };
        assert!(pairs.eval(0, display.width, display.height, rect) == Some(value));
    } else {
        let reserved = (value & 0xC0) != 0;
        let invalid_mirror = (value & 0x10) != 0 && (value & 0x07) >= 6;
        if reserved || invalid_mirror {
            assert!(res.is_err());
        } else {
            let Ok(Some(FlexSeqStep::Window(pairs))) = res else {
                panic!("valid geometry window pair must decode");
            };
            assert!(pairs.eval(0, display.width, display.height, rect).is_some());
        }
    }
    kani::cover!(kind == 1 && (value & 0xC0) != 0);
    kani::cover!(kind == 1 && (value & 0x10) != 0 && (value & 0x07) >= 6);
    kani::cover!(kind == 1 && value == 0x30 && display.width == 800 && rect.x == 0);
}

#[kani::proof]
fn flex_fill_bytes_checks_flags_and_bounds() {
    let flags: u8 = kani::any();
    let display = DisplayConfiguration {
        width: kani::any(),
        height: kani::any(),
        color_scheme: 0,
        supports_partial: true,
    };
    let rect = PartialRect {
        x: 0,
        y: 0,
        w: kani::any(),
        h: kani::any(),
    };
    let seq = [0x00, 0x0d, 0x24, 0xff, flags];
    let mut cur = FlexSeqCursor::new(&seq);
    let res = cur.next_step();
    let invalid = (flags & 0x7C) != 0 || (flags & 0x03) == 3;
    if invalid {
        assert!(res.is_err());
    } else {
        let Ok(Some(FlexSeqStep::Fill(spec))) = res else {
            panic!("valid fill escape must decode");
        };
        let got = spec.byte_count(display.width, display.height, rect);
        let bpp: usize = match flags & 0x03 {
            0 => 1,
            1 => 2,
            2 => 4,
            _ => unreachable!(),
        };
        let (w, h) = if (flags & 0x80) != 0 {
            (usize::from(rect.w), usize::from(rect.h))
        } else {
            (usize::from(display.width), usize::from(display.height))
        };
        let expected = w
            .checked_mul(bpp)
            .map(|bits| bits.div_ceil(8))
            .and_then(|row| row.checked_mul(h));
        assert!(got == expected);
    }
    kani::cover!(invalid);
    kani::cover!(flags == 0x00 && display.width == 800 && display.height == 480);
    kani::cover!(flags == 0x80 && rect.w == 16 && rect.h == 8);
}

#[kani::proof]
#[kani::unwind(4)]
fn prove_find_post_image_offset_bounds() {
    let raw: [u8; 4] = kani::any();
    let res = super::sequence::find_post_image_offset(&raw);
    if let Some(pos) = res {
        assert!(pos >= 2);
        assert!(pos <= raw.len());
    }
    kani::cover!(res.is_some());
    kani::cover!(res.is_none());
}

#[kani::proof]
fn prove_active_lut_slot_clamps_safely() {
    let mut stage = [0u8; 4];
    let mut sink = FlexDisplaySink::new(DummySpi, DummyPin, DummyPin, DummyPin, &mut stage, &[]);
    let slots: [u8; 8] = kani::any();
    let pass: u8 = kani::any();
    sink.active_lut_slots = slots;
    sink.current_pass = pass;
    let got = sink.active_lut_slot();
    if pass < 8 {
        assert_eq!(got, slots[usize::from(pass)]);
    } else {
        assert_eq!(got, slots[7]);
    }
    kani::cover!(pass == 0);
    kani::cover!(pass == 7);
    kani::cover!(pass >= 8);
}

#[kani::proof]
fn prove_frame_len_monotonic_for_in_bounds_rect() {
    let width: u16 = kani::any();
    let height: u16 = kani::any();
    let color_scheme: u8 = kani::any();
    let x: u16 = kani::any();
    let y: u16 = kani::any();
    let w: u16 = kani::any();
    let h: u16 = kani::any();
    // Inductive width/height domain (0..=128) covers all byte-rounding residues
    // (mod 8) and keeps CBMC well under 1s.
    kani::assume(width <= 128 && height <= 128);
    kani::assume(w > 0 && h > 0);
    kani::assume(x.checked_add(w).is_some_and(|e| e <= width));
    kani::assume(y.checked_add(h).is_some_and(|e| e <= height));

    let full = DisplayConfiguration {
        width,
        height,
        color_scheme,
        supports_partial: true,
    };
    let sub = DisplayConfiguration {
        width: w,
        height: h,
        color_scheme,
        supports_partial: true,
    };
    if let Some(full_len) = full.frame_len() {
        let Some(sub_len) = sub.frame_len() else {
            panic!("in-bounds rect must not overflow");
        };
        assert!(sub_len > 0);
        assert!(sub_len <= full_len);
        kani::cover!(color_scheme == 0);
        kani::cover!(color_scheme == 8);
        kani::cover!(color_scheme == 10);
        kani::cover!(color_scheme == 100);
    } else {
        kani::cover!(true);
    }
}

/// Prove that when a compressed `DisplayMode` sequence occupies the top
/// [`MODE_SEQUENCE_OUTPUT_MAX`] bytes of `stage`, `FlexDisplaySink::dma_stage_cap()`
/// and `plan_staged_write` stay strictly disjoint from `[seq_start..stage.len())`.
#[kani::proof]
fn prove_compressed_stage_partition_never_aliases_mode_sequence() {
    const TOTAL_STAGE_LEN: usize = MODE_SEQUENCE_OUTPUT_MAX + MIN_DMA_STAGE_WITH_COMPRESSED_SEQ;
    let mut stage = [0u8; TOTAL_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(DummySpi, DummyPin, DummyPin, DummyPin, &mut stage, &[]);
    let Some(seq_start) = compressed_stage_partition(TOTAL_STAGE_LEN) else {
        panic!("minimum compressed stage length must partition");
    };
    sink.active_mode_in_stage = true;
    sink.active_mode_stage_start = seq_start;
    let cap = sink.dma_stage_cap();
    assert_eq!(cap, seq_start);
    assert_eq!(cap, MIN_DMA_STAGE_WITH_COMPRESSED_SEQ);
    assert_eq!(seq_start + MODE_SEQUENCE_OUTPUT_MAX, TOTAL_STAGE_LEN);

    // One byte shorter must be rejected by compressed_stage_partition.
    assert_eq!(compressed_stage_partition(TOTAL_STAGE_LEN - 1), None);

    let stage_used: usize = kani::any();
    let incoming: usize = kani::any();
    kani::assume(stage_used <= cap);
    kani::assume(incoming <= 4096);

    let plan = plan_staged_write(stage_used, cap, DIRECT_WRITE_MIN_LEN, incoming);
    let post_flush_used = if plan.flush_staged_first {
        0
    } else {
        stage_used
    };
    if !plan.write_packed_direct {
        let new_end = post_flush_used + incoming;
        assert!(new_end <= seq_start);
    }
    kani::cover!(plan.flush_staged_first);
    kani::cover!(plan.write_packed_direct);
    kani::cover!(!plan.write_packed_direct && !plan.flush_staged_first);
}

/// Prove upfront `CsSelect` validation across single-CS and dual-CS sinks using
/// independent wire literals (`0x08` = CsSelect, `0x00` = End), plus safe clamping
/// of `active_vsn1_byte()` for arbitrary pass indices.
#[kani::proof]
fn prove_cs_select_validation_and_vsn1_clamping() {
    const WIRE_ESC_CS_SELECT: u8 = 0x08;
    const WIRE_ESC_END: u8 = 0x00;

    let has_secondary_spi: bool = kani::any();
    let sel: u8 = kani::any();
    let res = FlexDisplaySink::<DummySpi, DummyPin, DummyPin, DummyPin>::validate_cs_select(
        sel,
        has_secondary_spi,
    );
    match (sel, has_secondary_spi) {
        (0, _) => assert_eq!(res, Ok(0)),
        (1, true) => assert_eq!(res, Ok(1)),
        (1, false) => assert_eq!(
            res,
            Err(FlexEpdError::UnsupportedEscape(WIRE_ESC_CS_SELECT))
        ),
        _ => assert_eq!(res, Err(FlexEpdError::InvalidSequence)),
    }

    let seq = [0x00, WIRE_ESC_CS_SELECT, sel, 0x00, WIRE_ESC_END];
    let mut cur = FlexSeqCursor::new(&seq);
    let scan = cur.next_step();
    if sel <= 1 {
        assert!(matches!(scan, Ok(Some(FlexSeqStep::CsSelect(s))) if s == sel));
        assert!(cur.position() == 3);
    } else {
        assert!(matches!(scan, Err(FlexSeqError::InvalidSequence)));
    }

    let mut stage = [0u8; 4];
    let mut sink = FlexDisplaySink::new(DummySpi, DummyPin, DummyPin, DummyPin, &mut stage, &[]);
    let vsn1: [u8; 8] = kani::any();
    let pass: u8 = kani::any();
    sink.active_vsn1 = vsn1;
    sink.current_pass = pass;
    let got = sink.active_vsn1_byte();
    let expected_idx = if pass < 8 { usize::from(pass) } else { 7 };
    assert_eq!(got, vsn1[expected_idx]);
    kani::cover!(sel == 0);
    kani::cover!(sel == 1 && has_secondary_spi);
    kani::cover!(sel == 1 && !has_secondary_spi);
    kani::cover!(sel > 1);
}

/// Prove `validate_partial_rect` rejects zero-area, out-of-bounds, and
/// `u16`-overflowing rectangles, accepts all in-bounds non-empty rectangles,
/// and sets `is_sub_rect` iff the rectangle differs from the full display.
#[kani::proof]
fn prove_validate_partial_rect_bounds_overflow_and_subrect() {
    let display = DisplayConfiguration {
        width: kani::any(),
        height: kani::any(),
        color_scheme: 0,
        supports_partial: true,
    };
    let has_rect: bool = kani::any();
    let rect = PartialRect {
        x: kani::any(),
        y: kani::any(),
        w: kani::any(),
        h: kani::any(),
    };
    let partial = if has_rect { Some(rect) } else { None };
    let res = types::validate_partial_rect(display, partial);
    if !has_rect {
        let Some((resolved, is_sub)) = res else {
            panic!("None partial_rect must resolve to full display");
        };
        assert!(resolved.x == 0 && resolved.y == 0);
        assert!(resolved.w == display.width && resolved.h == display.height);
        assert!(!is_sub);
    } else {
        let x_end = u32::from(rect.x) + u32::from(rect.w);
        let y_end = u32::from(rect.y) + u32::from(rect.h);
        let expect_valid = rect.w > 0
            && rect.h > 0
            && x_end <= u32::from(display.width)
            && y_end <= u32::from(display.height);
        if expect_valid {
            let Some((resolved, is_sub)) = res else {
                panic!("in-bounds non-empty rect must validate");
            };
            assert!(resolved == rect);
            let expect_sub =
                rect.x != 0 || rect.y != 0 || rect.w != display.width || rect.h != display.height;
            assert!(is_sub == expect_sub);
        } else {
            assert!(res.is_none());
        }
    }
    kani::cover!(!has_rect);
    kani::cover!(has_rect && res.is_none());
    kani::cover!(has_rect && matches!(res, Some((_, false))));
    kani::cover!(has_rect && matches!(res, Some((_, true))));
}
