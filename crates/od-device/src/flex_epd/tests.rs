use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use embedded_hal::digital::ErrorType as DigitalErrorType;
use embedded_hal_async::spi::{ErrorType as SpiErrorType, Operation};
use od_proto::config::encode_config;

use super::*;

extern crate std;
use std::vec::Vec;

fn noop_waker() -> Waker {
    const VTABLE: RawWakerVTable =
        RawWakerVTable::new(|data| RawWaker::new(data, &VTABLE), |_| {}, |_| {}, |_| {});
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
}

fn block_on_ready<F: Future>(fut: F) -> F::Output {
    let mut fut = core::pin::pin!(fut);
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    loop {
        match Pin::as_mut(&mut fut).poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => core::hint::spin_loop(),
        }
    }
}

#[derive(Default)]
struct MockSpi {
    writes: Vec<Vec<u8>>,
}

impl SpiErrorType for MockSpi {
    type Error = core::convert::Infallible;
}

impl SpiDevice for MockSpi {
    async fn transaction(
        &mut self,
        operations: &mut [Operation<'_, u8>],
    ) -> Result<(), Self::Error> {
        for op in operations {
            if let Operation::Write(bytes) = op {
                self.writes.push(bytes.to_vec());
            }
        }
        Ok(())
    }
}

struct MockPin;

impl DigitalErrorType for MockPin {
    type Error = core::convert::Infallible;
}

impl OutputPin for MockPin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl InputPin for MockPin {
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn is_low(&mut self) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

impl Wait for MockPin {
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

fn build_ep426_flex_blob() -> Vec<u8> {
    let mut pkts = Vec::new();
    for pkt in crate::generated::drive_presets::EP426_800X480.packets {
        pkts.push(pkt.number);
        pkts.push(pkt.id);
        pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(pkt.body);
    }
    let mut out = [0u8; 1024];
    let len = encode_config(&pkts, &mut out).unwrap();
    out[..len].to_vec()
}

#[test]
fn t13_power_shutdown_and_preheat_cancellation_safe() {
    struct Gate {
        on: bool,
        pause_on: bool,
        pause_off: bool,
        off_calls: usize,
    }
    impl PanelPowerGate for Gate {
        fn switches_power_rail(&self) -> bool {
            true
        }
        async fn power_on(&mut self) {
            self.on = true;
            if self.pause_on {
                self.pause_on = false;
                core::future::pending::<()>().await;
            }
        }
        async fn power_off(&mut self) {
            self.off_calls += 1;
            if self.pause_off {
                self.pause_off = false;
                core::future::pending::<()>().await;
            }
            self.on = false;
        }
    }

    for pause_off in [false, true] {
        let mut stage = [0u8; 64];
        let mut sink = FlexDisplaySink::with_power_gate(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            Gate {
                on: false,
                pause_on: false,
                pause_off,
                off_calls: 0,
            },
            &mut stage,
            &[],
        );
        block_on_ready(sink.preheat());
        assert!(sink.power_gate.on);
        {
            let mut shutdown = core::pin::pin!(sink.power_off_idle());
            let w = noop_waker();
            assert_eq!(
                shutdown
                    .as_mut()
                    .poll(&mut Context::from_waker(&w))
                    .is_pending(),
                pause_off
            );
        }
        block_on_ready(sink.abort());
        assert!(
            !sink.power_gate.on,
            "rail still on after abort, pause_off={pause_off}"
        );
        assert!(sink.spi.writes.is_empty());
        if !pause_off {
            assert_eq!(sink.power_gate.off_calls, 1);
        }
    }

    // Cancellation during gate activation must still allow abort() to cut power.
    let mut stage = [0u8; 64];
    let mut sink = FlexDisplaySink::with_power_gate(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        Gate {
            on: false,
            pause_on: true,
            pause_off: false,
            off_calls: 0,
        },
        &mut stage,
        &[],
    );
    {
        let mut preheat = core::pin::pin!(sink.preheat());
        let w = noop_waker();
        assert!(preheat
            .as_mut()
            .poll(&mut Context::from_waker(&w))
            .is_pending());
    }
    assert!(sink.power_gate.on);
    block_on_ready(sink.abort());
    assert!(!sink.power_gate.on, "rail still on after cancelled preheat");
    assert_eq!(sink.power_gate.off_calls, 1);
}

#[test]
fn always_powered_panel_releases_reset_while_idle() {
    struct ResetPin(bool);

    impl DigitalErrorType for ResetPin {
        type Error = core::convert::Infallible;
    }

    impl OutputPin for ResetPin {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            self.0 = false;
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), Self::Error> {
            self.0 = true;
            Ok(())
        }
    }

    let mut stage = [];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        ResetPin(false),
        MockPin,
        &mut stage,
        &[],
    );

    block_on_ready(sink.power_off_idle());

    assert!(sink.rst.0, "an always-powered panel must leave reset high");
}

#[test]
fn flex_sink_executes_ep426_full_and_gray4_dual_plane_across_chunk_boundary() {
    let blob = build_ep426_flex_blob();
    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];

    // 1. Test gray4 (96,000 B = 48,000 B Plane 0 + 48,000 B Plane 1) with a straddling chunk.
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &blob,
    );
    let gray4_disp = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Gray4 as u8,
        supports_partial: true,
    };
    block_on_ready(sink.begin_frame(gray4_disp, None)).unwrap();

    // Write 47,900 B (Plane 0), then a 200 B chunk straddling the 48,000 B boundary, then 47,900 B.
    let p0 = std::vec![0xAAu8; 47_900];
    let straddle = {
        let mut v = std::vec![0xAAu8; 100];
        v.extend_from_slice(&[0x55u8; 100]);
        v
    };
    let p1 = std::vec![0x55u8; 47_900];
    block_on_ready(sink.write_chunk(0, &p0)).unwrap();
    block_on_ready(sink.write_chunk(47_900, &straddle)).unwrap();
    block_on_ready(sink.write_chunk(48_100, &p1)).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();

    let writes = &sink.spi.writes;
    // Verify 105-byte LUT (0x32) was sent.
    let lut_pos = writes
        .iter()
        .position(|w| w == &[0x32])
        .expect("0x32 LUT cmd");
    assert_eq!(writes[lut_pos + 1].len(), 105);

    // Verify 0x26 -> 48,000 B of 0xAA -> 0x24 -> 48,000 B of 0x55 -> 0x22 -> 0x20 -> 0x10 sleep.
    let cmd26 = writes
        .iter()
        .rposition(|w| w == &[0x26])
        .expect("0x26 plane 0");
    let cmd24 = writes
        .iter()
        .rposition(|w| w == &[0x24])
        .expect("0x24 plane 1");
    let cmd22 = writes
        .iter()
        .rposition(|w| w == &[0x22])
        .expect("0x22 update ctrl");
    assert!(cmd26 < cmd24 && cmd24 < cmd22);
    let plane0_bytes: usize = writes[cmd26 + 1..cmd24].iter().map(|w| w.len()).sum();
    let plane1_bytes: usize = writes[cmd24 + 1..cmd22].iter().map(|w| w.len()).sum();
    assert_eq!(plane0_bytes, 48_000);
    assert_eq!(plane1_bytes, 48_000);
    assert!(writes[cmd26 + 1..cmd24]
        .iter()
        .all(|w| w.iter().all(|&b| b == 0xAA)));
    assert!(writes[cmd24 + 1..cmd22]
        .iter()
        .all(|w| w.iter().all(|&b| b == 0x55)));
    assert_eq!(writes[cmd22 + 1], std::vec![0xC7]);
    assert!(writes[cmd22 + 2..].contains(&std::vec![0x20]));
    assert!(writes[cmd22 + 2..].contains(&std::vec![0x10]));
}

#[test]
fn flex_sink_handles_full_x4_config_with_fixed_tlvs_and_partial_mode() {
    use od_proto::generated::tlv_schema::{
        BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
    };
    let mut pkts = Vec::new();
    let mut push_fixed = |id: u8, body: &[u8]| {
        pkts.push(0);
        pkts.push(id);
        pkts.extend_from_slice(body);
    };
    let sys = SystemConfig::zeroed();
    push_fixed(SystemConfig::<()>::ID, sys.as_bytes());
    let mfg = ManufacturerData::zeroed();
    push_fixed(ManufacturerData::<()>::ID, mfg.as_bytes());
    let pwr = PowerOption::zeroed();
    push_fixed(PowerOption::<()>::ID, pwr.as_bytes());
    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(800);
    disp.set_pixel_height(480);
    disp.set_color_scheme(wire::ColorScheme::Gray4 as u8);
    push_fixed(DisplayConfig::<()>::ID, disp.as_bytes());
    let bin = BinaryInputs::zeroed();
    push_fixed(BinaryInputs::<()>::ID, bin.as_bytes());

    for pkt in crate::generated::drive_presets::EP426_800X480.packets {
        pkts.push(pkt.number);
        pkts.push(pkt.id);
        pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(pkt.body);
    }
    let mut out = [0u8; 1280];
    let len = encode_config(&pkts, &mut out).unwrap();
    let blob = &out[..len];

    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        blob,
    );
    let gray4_disp = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Gray4 as u8,
        supports_partial: true,
    };
    block_on_ready(sink.begin_frame(gray4_disp, None)).unwrap();
    block_on_ready(sink.abort());
}

#[test]
fn flex_sink_1bpp_partial_uses_full_plane_bytes_per_image_escape() {
    let mut pkts = Vec::new();
    for pkt in crate::generated::drive_presets::EP426_800X480.packets {
        pkts.push(pkt.number);
        pkts.push(pkt.id);
        pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(pkt.body);
    }
    let mut out = [0u8; 1024];
    let len = encode_config(&pkts, &mut out).unwrap();
    let blob = &out[..len];

    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        blob,
    );
    let mono_disp = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 8,
    };
    block_on_ready(sink.begin_frame(mono_disp, Some(rect))).unwrap();
    let old_plane = [0xAAu8; 16];
    let new_plane = [0x55u8; 16];
    block_on_ready(sink.write_chunk(0, &old_plane)).unwrap();
    block_on_ready(sink.write_chunk(16, &new_plane)).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Partial)).unwrap();

    let writes = &sink.spi.writes;
    let cmd26 = writes
        .iter()
        .rposition(|w| w == &[0x26])
        .expect("0x26 old plane");
    let cmd24 = writes
        .iter()
        .rposition(|w| w == &[0x24])
        .expect("0x24 new plane");
    let cmd22 = writes
        .iter()
        .rposition(|w| w == &[0x22])
        .expect("0x22 update ctrl");
    assert!(cmd26 < cmd24 && cmd24 < cmd22);
    assert_eq!(writes[cmd26 + 1], std::vec![0xAAu8; 16]);
    assert_eq!(writes[cmd24 + 1], std::vec![0x55u8; 16]);

    // Verify whole-panel Fill(0x26, 0xFF, 0x00) and Fill(0x24, 0xFF, 0x00) each wrote 48,000 B.
    let fill26 = writes
        .iter()
        .position(|w| w == &[0x26])
        .expect("first 0x26 fill");
    let fill24 = writes
        .iter()
        .position(|w| w == &[0x24])
        .expect("first 0x24 fill");
    assert!(fill26 < fill24 && fill24 < cmd26);
    let fill26_bytes: usize = writes[fill26 + 1..fill24].iter().map(|w| w.len()).sum();
    assert_eq!(fill26_bytes, 48_000);

    // Verify Window(0x44/0x4E/0x45/0x4F) bytes for rect=(0,0,16,8) on 800x480 mirrored X:
    // x0_mirrored = 799 (0x031F), x1_mirrored = 784 (0x0310), y0 = 0, y1 = 7.
    let win44 = writes[..cmd26]
        .iter()
        .rposition(|w| w == &[0x44])
        .expect("0x44 window");
    assert_eq!(writes[win44 + 1], std::vec![0x1F, 0x03, 0x10, 0x03]);
    let win4e = writes[..cmd26]
        .iter()
        .rposition(|w| w == &[0x4E])
        .expect("0x4E window");
    assert_eq!(writes[win4e + 1], std::vec![0x1F, 0x03]);
    let win45 = writes[..cmd26]
        .iter()
        .rposition(|w| w == &[0x45])
        .expect("0x45 window");
    assert_eq!(writes[win45 + 1], std::vec![0x00, 0x00, 0x07, 0x00]);
    let win4f = writes[..cmd26]
        .iter()
        .rposition(|w| w == &[0x4F])
        .expect("0x4F window");
    assert_eq!(writes[win4f + 1], std::vec![0x00, 0x00]);
}

#[test]
fn flex_sink_executes_ep42b_lut_slice_div8_window_and_ep579_inherit_cascade() {
    // 1) EP42B_400x300 partial: exercises Window div8 (0x08/0x09) + LutSlice (0x0B).
    let mut pkts = Vec::new();
    for pkt in crate::generated::drive_presets::EP42B_400X300.packets {
        pkts.push(pkt.number);
        pkts.push(pkt.id);
        pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(pkt.body);
    }
    let mut out = [0u8; 2048];
    let len = encode_config(&pkts, &mut out).unwrap();
    let blob = &out[..len];

    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        blob,
    );
    let ep42b_disp = DisplayConfiguration {
        width: 400,
        height: 300,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let rect = PartialRect {
        x: 0,
        y: 0,
        w: 400,
        h: 8,
    };
    block_on_ready(sink.begin_frame(ep42b_disp, Some(rect))).unwrap();
    // 400x8 1bpp = 400 B per plane (old + new = 800 B total).
    block_on_ready(sink.write_chunk(0, &[0x11u8; 400])).unwrap();
    block_on_ready(sink.write_chunk(400, &[0x22u8; 400])).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Partial)).unwrap();

    let writes = &sink.spi.writes;
    let win44 = writes
        .iter()
        .rposition(|w| w == &[0x44])
        .expect("EP42B 0x44 div8 window");
    // x0/8 = 0, x1/8 = 399/8 = 49 (0x31).
    assert_eq!(writes[win44 + 1], std::vec![0x00, 0x31]);

    // 2) EP579_792x272 full: exercises color_scheme == 0xFF inheritance + 2-slice cascade (frame/2).
    let mut pkts2 = Vec::new();
    for pkt in crate::generated::drive_presets::EP579_792X272.packets {
        pkts2.push(pkt.number);
        pkts2.push(pkt.id);
        pkts2.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts2.extend_from_slice(pkt.body);
    }
    let len2 = encode_config(&pkts2, &mut out).unwrap();
    let blob2 = &out[..len2];

    let mut sink2 = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        blob2,
    );
    let ep579_disp = DisplayConfiguration {
        width: 792,
        height: 272,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let total = ep579_disp.frame_len().unwrap(); // 792*272/8 = 26,928 B
    block_on_ready(sink2.begin_frame(ep579_disp, None)).unwrap();
    block_on_ready(sink2.write_chunk(0, &std::vec![0x33u8; total / 2])).unwrap();
    block_on_ready(sink2.write_chunk(total / 2, &std::vec![0x44u8; total / 2])).unwrap();
    block_on_ready(sink2.refresh(RefreshMode::Full)).unwrap();

    // Requesting partial on a panel without a partial mode must return MissingMode
    // rather than silently falling back to the full-frame sequence.
    let rect2 = PartialRect {
        x: 0,
        y: 0,
        w: 8,
        h: 8,
    };
    assert!(matches!(
        sink2.validate_begin_frame(ep579_disp, Some(rect2)),
        Err(FlexEpdError::MissingMode)
    ));
}

#[test]
fn refresh_mode_fast_switches_to_fast_tail_and_validate_uses_passed_rect() {
    // 1) EP75_800x480_GEN2 defines mode 0 ("full") and mode 1 ("fast", which sends 0xE5 0x5A).
    let mut pkts = Vec::new();
    for pkt in crate::generated::drive_presets::EP75_800X480_GEN2.packets {
        pkts.push(pkt.number);
        pkts.push(pkt.id);
        pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(pkt.body);
    }
    let mut out = [0u8; 4096];
    let len = encode_config(&pkts, &mut out).unwrap();
    let blob = &out[..len];

    let disp = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let frame_bytes = disp.frame_len().unwrap();

    // validate_begin_frame before any begin_frame must validate Window/Fill
    // against the passed display + rect (not zeroed self.active_display).
    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        blob,
    );
    let partial_rect = PartialRect {
        x: 0,
        y: 0,
        w: 80,
        h: 40,
    };
    assert!(sink.validate_begin_frame(disp, Some(partial_rect)).is_ok());

    // Full refresh must NOT send the fast-mode 0xE5 temp override command.
    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    block_on_ready(sink.write_chunk(0, &std::vec![0xAAu8; frame_bytes])).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();
    assert!(
        !sink.spi.writes.iter().any(|w| w == &[0xE5]),
        "Full refresh must not execute fast-mode tail"
    );

    // Fast refresh MUST switch to mode 1's post-Image tail (sends 0xE5 [0x5A]).
    sink.spi.writes.clear();
    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    block_on_ready(sink.write_chunk(0, &std::vec![0x55u8; frame_bytes])).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Fast)).unwrap();
    let e5_pos = sink
        .spi
        .writes
        .iter()
        .position(|w| w == &[0xE5])
        .expect("Fast refresh must switch to fast-mode tail (0xE5)");
    assert_eq!(sink.spi.writes[e5_pos + 1], std::vec![0x5A]);

    // Incompatible fast mode (same LUT slot 0xFF, but mutated pre-Image byte)
    // must NOT switch tails and must safely fall back to the full-mode tail.
    let mut bad_pkts = Vec::new();
    for pkt in crate::generated::drive_presets::EP75_800X480_GEN2.packets {
        bad_pkts.push(pkt.number);
        bad_pkts.push(pkt.id);
        bad_pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        let mut body = pkt.body.to_vec();
        if pkt.id == 0xAE && body[1] == 1 {
            // Mutate one pre-Image init byte in mode 1 ("fast") while keeping lut_slot == 0xFF.
            body[39] ^= 0xFF;
        }
        bad_pkts.extend_from_slice(&body);
    }
    let mut bad_out = [0u8; 4096];
    let bad_len = encode_config(&bad_pkts, &mut bad_out).unwrap();
    let mut bad_sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &bad_out[..bad_len],
    );
    block_on_ready(bad_sink.begin_frame(disp, None)).unwrap();
    block_on_ready(bad_sink.write_chunk(0, &std::vec![0x55u8; frame_bytes])).unwrap();
    block_on_ready(bad_sink.refresh(RefreshMode::Fast)).unwrap();
    assert!(
        !bad_sink.spi.writes.iter().any(|w| w == &[0xE5]),
        "Incompatible fast-mode pre-Image layout must fall back to full tail"
    );
}

#[test]
fn multi_pass_fast_tail_checks_all_pass_lut_slots() {
    use od_proto::config::encode_config;

    fn build_two_pass_config(fast_slots: [u8; 2]) -> ([u8; 512], usize) {
        let mut pkts = Vec::new();
        // Three 1-byte LUTs in slots 0, 1, 2 with distinct payload bytes 0xA1, 0xB2, 0xC3.
        for (slot, byte) in [(0u8, 0xA1u8), (1, 0xB2), (2, 0xC3)] {
            let crc = od_proto::config::crc16_ccitt_false(&[byte]).to_le_bytes();
            pkts.push(slot);
            pkts.push(DisplayLut::ID);
            pkts.extend_from_slice(&5u16.to_le_bytes());
            pkts.extend_from_slice(&[0x00, slot, crc[0], crc[1], byte]);
        }
        let lut_slice = wire::DriveSeqEscape::LutSlice as u8;
        // Shared 2-pass prefix: cmd 0x24 + Image, cmd 0x26 + Image.
        // Full tail: cmd 0x32 + LutSlice(off=0, len=1) + End.
        let full_seq: &[u8] = &[
            0x01, 0x24, 0x00, 0x03, 0x01, 0x26, 0x00, 0x03, 0x01, 0x32, 0x00, lut_slice, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00,
        ];
        // Fast tail: cmd 0xE5 + cmd 0x32 + LutSlice(off=0, len=1) + End.
        let fast_seq: &[u8] = &[
            0x01, 0x24, 0x00, 0x03, 0x01, 0x26, 0x00, 0x03, 0x01, 0xE5, 0x01, 0x32, 0x00,
            lut_slice, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        ];
        let make_mode = |mode_idx: u8, name: &[u8], slots: [u8; 2], seq: &[u8]| -> Vec<u8> {
            let mut body = std::vec![0u8; 37];
            body[0] = 0; // instance 0
            body[1] = mode_idx;
            body[2..2 + name.len()].copy_from_slice(name);
            body[15] = 2; // passes = 2
            body[19..27].fill(0xFF);
            body[19] = slots[0];
            body[20] = slots[1];
            body[35..37].copy_from_slice(&(seq.len() as u16).to_le_bytes());
            body.extend_from_slice(seq);
            body
        };
        for (idx, name, slots, seq) in [
            (0u8, &b"full"[..], [0u8, 1u8], full_seq),
            (1u8, &b"fast"[..], fast_slots, fast_seq),
        ] {
            let body = make_mode(idx, name, slots, seq);
            pkts.push(idx);
            pkts.push(0xAE);
            pkts.extend_from_slice(&(body.len() as u16).to_le_bytes());
            pkts.extend_from_slice(&body);
        }
        let mut out = [0u8; 512];
        let len = encode_config(&pkts, &mut out).unwrap();
        (out, len)
    }

    let disp = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut stage = [0u8; 64];

    // Case 1: full uses [0, 1], fast uses [1, 2]. After pass 1 -> pass 2, active_lut_slot()
    // is 1 == fast.lut_slots[0], so a naive fast.lut_slots[0] check would falsely match.
    // Full-table check must reject and fall back to "full" (no 0xE5).
    let (bad_cfg, bad_len) = build_two_pass_config([1, 2]);
    let mut bad_sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &bad_cfg[..bad_len],
    );
    block_on_ready(bad_sink.begin_frame(disp, None)).unwrap();
    block_on_ready(bad_sink.write_chunk(0, &[0x11; 8])).unwrap();
    block_on_ready(bad_sink.write_chunk(8, &[0x22; 8])).unwrap();
    block_on_ready(bad_sink.refresh(RefreshMode::Fast)).unwrap();
    assert!(
        !bad_sink.spi.writes.iter().any(|w| w == &[0xE5]),
        "Mismatched multi-pass LUT table [0, 1] vs [1, 2] must not substitute fast tail"
    );
    assert!(bad_sink.spi.writes.iter().any(|w| w == &[0xB2]));

    // Case 2: identical multi-pass LUT table [0, 1] == [0, 1] (with slot 0 != slot 1)
    // must succeed and emit the fast tail (0xE5) plus pass-2 LUT byte 0xB2.
    let (ok_cfg, ok_len) = build_two_pass_config([0, 1]);
    let mut ok_sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &ok_cfg[..ok_len],
    );
    block_on_ready(ok_sink.begin_frame(disp, None)).unwrap();
    block_on_ready(ok_sink.write_chunk(0, &[0x11; 8])).unwrap();
    block_on_ready(ok_sink.write_chunk(8, &[0x22; 8])).unwrap();
    block_on_ready(ok_sink.refresh(RefreshMode::Fast)).unwrap();
    assert!(
        ok_sink.spi.writes.iter().any(|w| w == &[0xE5]),
        "Identical multi-pass LUT table [0, 1] must substitute fast tail"
    );
    assert!(ok_sink.spi.writes.iter().any(|w| w == &[0xB2]));
}

#[test]
fn dual_cs_resets_to_cs0_on_pass2_and_routes_secondary_spi_bytes() {
    // Two-pass mode ending on CS(1) (`0x00, 0x08, 0x01`): pass 2 must reset back to CS(0)
    // so its initial command goes to primary SPI, not spi2.
    let mut mode_body = Vec::new();
    mode_body.push(0); // instance_number
    mode_body.push(0); // mode_index
    let mut name = [0u8; 12];
    name[..4].copy_from_slice(b"full");
    mode_body.extend_from_slice(&name);
    mode_body.push(0); // color_scheme = Mono
    mode_body.push(2); // passes = 2
    mode_body.extend_from_slice(&[0u8; 3]); // flags/temp
    mode_body.extend_from_slice(&[0xFF; 8]); // lut_slots
    mode_body.extend_from_slice(&[0u8; 8]); // vsn1
    let seq: &[u8] = &[
        1, 0xA1, // primary cmd 0xA1
        1, 0x24, 0x00, 0x03, // Image on CS 0
        0x00, 0x08, 0x01, // CsSelect(1)
        1, 0xB2, // secondary cmd 0xB2 (stays on CS 1 at pass end)
        0x00, 0x00, // End
    ];
    mode_body.extend_from_slice(&(seq.len() as u16).to_le_bytes());
    mode_body.extend_from_slice(seq);

    let mut pkts = Vec::new();
    pkts.push(0);
    pkts.push(0xAE);
    pkts.extend_from_slice(&(mode_body.len() as u16).to_le_bytes());
    pkts.extend_from_slice(&mode_body);
    let mut cfg = [0u8; 256];
    let cfg_len = encode_config(&pkts, &mut cfg).unwrap();

    let disp = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut stage = [0u8; 64];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &cfg[..cfg_len],
    )
    .with_secondary_spi(MockSpi::default());

    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    // Pass 1 (8 bytes) + Pass 2 (8 bytes)
    block_on_ready(sink.write_chunk(0, &[0x11; 8])).unwrap();
    block_on_ready(sink.write_chunk(8, &[0x22; 8])).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();

    // Both passes must have sent 0xA1 to primary SPI (proving CS reset to 0 on pass 2),
    // and both passes must have sent 0xB2 to secondary SPI2!
    let primary_a1 = sink.spi.writes.iter().filter(|w| *w == &[0xA1]).count();
    let secondary_a1 = sink.spi2.0.writes.iter().filter(|w| *w == &[0xA1]).count();
    let secondary_b2 = sink.spi2.0.writes.iter().filter(|w| *w == &[0xB2]).count();
    assert_eq!(primary_a1, 2);
    assert_eq!(secondary_a1, 0);
    assert_eq!(secondary_b2, 2);
}

#[test]
fn subst_lut_vcom_and_vsn1_patch_and_lut_slot_filtering() {
    // LUT header: [0x10, 0x20, 0x30, 0x40 (patched by vsn1), 0x50, 0x66 (VCOM)].
    let lut_bytes = [0x10u8, 0x20, 0x30, 0x40, 0x50, 0x66];
    let lut_crc = od_proto::config::crc16_ccitt_false(&lut_bytes);
    let make_lut = |inst: u8, slot_byte: u8| {
        let mut body = Vec::new();
        body.push(inst);
        body.push(slot_byte);
        body.extend_from_slice(&lut_crc.to_le_bytes());
        body.extend_from_slice(&lut_bytes);
        body
    };

    // Include an ignored LUT with reserved bits set (0x10 | 0x02) and non-zero instance (inst=1, slot=2),
    // plus the valid LUT (inst=0, slot=2).
    let bad_res_lut = make_lut(0, 0x12);
    let bad_inst_lut = make_lut(1, 0x02);
    let good_lut = make_lut(0, 0x02);

    let mut mode_body = Vec::new();
    mode_body.push(0); // instance
    mode_body.push(0); // mode_index
    let mut name = [0u8; 12];
    name[..4].copy_from_slice(b"full");
    mode_body.extend_from_slice(&name);
    mode_body.push(0); // Mono
    mode_body.push(1); // passes = 1
    mode_body.extend_from_slice(&[0u8; 3]);
    mode_body.extend_from_slice(&[2, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // lut_slots[0]=2
    mode_body.extend_from_slice(&[0x99, 0, 0, 0, 0, 0, 0, 0]); // vsn1[0] = 0x99
    let esc_subst = wire::DriveSeqEscape::Subst as u8;
    let esc_image = wire::DriveSeqEscape::Image as u8;
    let esc_end = wire::DriveSeqEscape::End as u8;
    let seq: &[u8] = &[
        0x00, esc_subst, 2, 0x00, 0x82, 0xFF, 0xFF, // Subst: cmd 0x82 <- VCOM (LUT[5] = 0x66)
        0x00, esc_subst, 2, 0x00, 0x83, 0xFF,
        0x03, // Subst: cmd 0x83 <- LUT[3] patched with vsn1[0] = 0x99
        1, 0x24, 0x00, esc_image, // Image
        0x00, esc_end, // End
    ];
    mode_body.extend_from_slice(&(seq.len() as u16).to_le_bytes());
    mode_body.extend_from_slice(seq);

    let mut pkts = Vec::new();
    for (idx, (id, body)) in [
        (0xAEu8, mode_body),
        (0xAF, bad_res_lut),
        (0xAF, bad_inst_lut),
        (0xAF, good_lut),
    ]
    .into_iter()
    .enumerate()
    {
        pkts.push(idx as u8);
        pkts.push(id);
        pkts.extend_from_slice(&(body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(&body);
    }
    let mut cfg = [0u8; 512];
    let cfg_len = encode_config(&pkts, &mut cfg).unwrap();

    // Slot > 0x0F (e.g., 0xFE native load state or 0x12) must be rejected, not aliased.
    assert!(
        FlexDisplaySink::<MockSpi, MockPin, MockPin, MockPin>::find_lut_span_in(
            &cfg[..cfg_len],
            0xFE
        )
        .is_err()
    );
    assert!(
        FlexDisplaySink::<MockSpi, MockPin, MockPin, MockPin>::find_lut_span_in(
            &cfg[..cfg_len],
            0x12
        )
        .is_err()
    );

    let disp = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut stage = [0u8; 64];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &cfg[..cfg_len],
    );
    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    block_on_ready(sink.write_chunk(0, &[0x55; 8])).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();

    // Verify cmd 0x82 received VCOM 0x66 and cmd 0x83 received vsn1-patched 0x99!
    let pos_82 = sink.spi.writes.iter().position(|w| w == &[0x82]).unwrap();
    assert_eq!(sink.spi.writes[pos_82 + 1], &[0x66]);
    let pos_83 = sink.spi.writes.iter().position(|w| w == &[0x83]).unwrap();
    assert_eq!(sink.spi.writes[pos_83 + 1], &[0x99]);

    // Also check Fill with empty stage returns InvalidSequence instead of panicking.
    let mut empty_stage = [];
    let mut fill_seq = Vec::new();
    fill_seq.extend_from_slice(&[
        0u8,
        wire::DriveSeqEscape::Fill as u8,
        0x24,
        0xFF,
        0x00,
        1,
        0x24,
        0x00,
        esc_image,
        0x00,
        esc_end,
    ]);
    let mut fmode = Vec::new();
    fmode.push(0);
    fmode.push(0);
    fmode.extend_from_slice(&name);
    fmode.push(0);
    fmode.push(1);
    fmode.extend_from_slice(&[0u8; 3]);
    fmode.extend_from_slice(&[0xFF; 8]);
    fmode.extend_from_slice(&[0u8; 8]);
    fmode.extend_from_slice(&(fill_seq.len() as u16).to_le_bytes());
    fmode.extend_from_slice(&fill_seq);
    let mut fpkts = std::vec![0u8, 0xAE];
    fpkts.extend_from_slice(&(fmode.len() as u16).to_le_bytes());
    fpkts.extend_from_slice(&fmode);
    let mut fcfg = [0u8; 256];
    let flen = encode_config(&fpkts, &mut fcfg).unwrap();
    let mut empty_sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut empty_stage,
        &fcfg[..flen],
    );
    assert!(matches!(
        block_on_ready(empty_sink.begin_frame(disp, None)),
        Err(FlexEpdError::InvalidSequence)
    ));
}

#[test]
fn compressed_mode_and_lut_execute_without_clobbering_stage_and_read_scratch_fails_closed() {
    fn raw_deflate_stored(data: &[u8]) -> Vec<u8> {
        let len = data.len() as u16;
        let nlen = !len;
        let mut out = Vec::with_capacity(5 + data.len());
        out.push(0x01); // BFINAL=1, BTYPE=00 (stored)
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    // Compressed LUT (slot 1, LUT_SLOT_FLAG_COMPRESSED = 0x80):
    // bytes [0x11, 0x22, 0x33, 0x44 (vsn1 patch), 0x55, 0x77 (VCOM)]
    let raw_lut = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x77];
    let comp_lut = raw_deflate_stored(&raw_lut);
    let comp_lut_crc = od_proto::config::crc16_ccitt_false(&comp_lut);
    let mut lut_body = Vec::new();
    lut_body.push(0); // instance_number
    lut_body.push(LUT_SLOT_FLAG_COMPRESSED | 0x01);
    lut_body.extend_from_slice(&comp_lut_crc.to_le_bytes());
    lut_body.extend_from_slice(&comp_lut);

    let esc_subst = wire::DriveSeqEscape::Subst as u8;
    let esc_lut = wire::DriveSeqEscape::Lut as u8;
    let esc_lut_slice = wire::DriveSeqEscape::LutSlice as u8;
    let esc_image = wire::DriveSeqEscape::Image as u8;
    let esc_end = wire::DriveSeqEscape::End as u8;
    let raw_seq: &[u8] = &[
        0x00,
        esc_subst,
        2,
        0x00,
        0x82,
        0xFF,
        0xFF, // cmd 0x82 <- VCOM (0x77)
        1,
        0x32,
        0x00,
        esc_lut, // whole compressed LUT with vsn1[0]=0xAA at offset 3
        1,
        0x33,
        0x00,
        esc_lut_slice,
        2,
        0,
        3,
        0, // LUT[2..5] = [0x33, 0xAA, 0x55]
        1,
        0x24,
        0x00,
        esc_image, // Image (streams via front DMA stage)
        1,
        0x20, // Post-image refresh cmd (proves tail sequence wasn't clobbered)
        0x00,
        esc_end,
    ];
    let comp_seq = raw_deflate_stored(raw_seq);

    let mut mode_body = Vec::new();
    mode_body.push(0); // instance
    mode_body.push(0); // mode_index
    let mut name = [0u8; 12];
    name[..4].copy_from_slice(b"full");
    mode_body.extend_from_slice(&name);
    mode_body.push(0); // Mono
    mode_body.push(1); // passes = 1
    mode_body.extend_from_slice(&[0u8; 3]);
    mode_body.extend_from_slice(&[1, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // slot 1
    mode_body.extend_from_slice(&[0xAA, 0, 0, 0, 0, 0, 0, 0]); // vsn1[0] = 0xAA
    const WIRE_MODE_FLAG_COMPRESSED_SEQ: u16 = 0x8000;
    let seq_len_wire = (comp_seq.len() as u16) | WIRE_MODE_FLAG_COMPRESSED_SEQ;
    mode_body.extend_from_slice(&seq_len_wire.to_le_bytes());
    mode_body.extend_from_slice(&comp_seq);

    let mut pkts = Vec::new();
    pkts.push(0);
    pkts.push(0xAF);
    pkts.extend_from_slice(&(lut_body.len() as u16).to_le_bytes());
    pkts.extend_from_slice(&lut_body);
    pkts.push(0);
    pkts.push(0xAE);
    pkts.extend_from_slice(&(mode_body.len() as u16).to_le_bytes());
    pkts.extend_from_slice(&mode_body);

    let mut cfg = [0u8; 256];
    let cfg_len = encode_config(&pkts, &mut cfg).unwrap();
    let disp = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut stage = [0u8; MODE_SEQUENCE_OUTPUT_MAX + MIN_DMA_STAGE_WITH_COMPRESSED_SEQ];
    // Without a borrowed inflater, compressed modes fail closed without stack allocation.
    {
        let mut no_inf_sink = FlexDisplaySink::new(
            MockSpi::default(),
            MockPin,
            MockPin,
            MockPin,
            &mut stage,
            &cfg[..cfg_len],
        );
        assert_eq!(
            block_on_ready(no_inf_sink.begin_frame(disp, None)),
            Err(FlexEpdError::InvalidSequence)
        );
    }
    let mut inflater = BoundedZlibInflater::new();
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &cfg[..cfg_len],
    )
    .with_inflater(&mut inflater);

    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    block_on_ready(sink.write_chunk(0, &[0xCC; 8])).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();

    let pos_82 = sink.spi.writes.iter().position(|w| w == &[0x82]).unwrap();
    assert_eq!(sink.spi.writes[pos_82 + 1], &[0x77]);
    let pos_32 = sink.spi.writes.iter().position(|w| w == &[0x32]).unwrap();
    assert_eq!(
        sink.spi.writes[pos_32 + 1],
        &[0x11, 0x22, 0x33, 0xAA, 0x55, 0x77]
    );
    let pos_33 = sink.spi.writes.iter().position(|w| w == &[0x33]).unwrap();
    assert_eq!(sink.spi.writes[pos_33 + 1], &[0x33, 0xAA, 0x55]);
    assert!(sink.spi.writes.iter().any(|w| w == &[0x20]));

    // ReadScratch must fail closed upfront with UnsupportedEscape(9) without emitting SPI bytes.
    let rs_seq: &[u8] = &[
        0x00,
        wire::DriveSeqEscape::ReadScratch as u8,
        wire::DriveSeqPinRef::Dc as u8,
        2,
        1,
        0x24,
        0x00,
        esc_image,
        0x00,
        esc_end,
    ];
    let mut rs_mode = Vec::new();
    rs_mode.push(0);
    rs_mode.push(0);
    rs_mode.extend_from_slice(&name);
    rs_mode.push(0);
    rs_mode.push(1);
    rs_mode.extend_from_slice(&[0u8; 3]);
    rs_mode.extend_from_slice(&[0xFF; 8]);
    rs_mode.extend_from_slice(&[0u8; 8]);
    rs_mode.extend_from_slice(&(rs_seq.len() as u16).to_le_bytes());
    rs_mode.extend_from_slice(rs_seq);
    let mut rs_pkts = std::vec![0u8, 0xAE];
    rs_pkts.extend_from_slice(&(rs_mode.len() as u16).to_le_bytes());
    rs_pkts.extend_from_slice(&rs_mode);
    let mut rs_cfg = [0u8; 256];
    let rs_len = encode_config(&rs_pkts, &mut rs_cfg).unwrap();
    let mut rs_stage = [0u8; 64];
    let mut rs_sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut rs_stage,
        &rs_cfg[..rs_len],
    );
    assert!(matches!(
        rs_sink.validate_begin_frame(disp, None),
        Err(FlexEpdError::UnsupportedEscape(9))
    ));
    assert!(rs_sink.spi.writes.is_empty());
}

#[test]
fn refresh_rejects_truncated_multi_pass_and_truncated_multi_plane_transfers() {
    let esc_image = wire::DriveSeqEscape::Image as u8;
    let esc_image_slice = wire::DriveSeqEscape::ImageSlice as u8;
    let esc_cs = wire::DriveSeqEscape::CsSelect as u8;
    let esc_end = wire::DriveSeqEscape::End as u8;
    let mut name = [0u8; 12];
    name[..4].copy_from_slice(b"full");
    let disp = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };

    // Case 1: 2-pass mode truncated right at the end of pass 1 (plane_remaining == 0, current_pass == 0).
    let pass_seq: &[u8] = &[1, 0x24, 0x00, esc_image, 1, 0x20, 0x00, esc_end];
    let mut mode1 = Vec::new();
    mode1.push(0);
    mode1.push(0);
    mode1.extend_from_slice(&name);
    mode1.push(0); // Mono
    mode1.push(2); // passes = 2
    mode1.extend_from_slice(&[0u8; 3]);
    mode1.extend_from_slice(&[0xFF; 8]);
    mode1.extend_from_slice(&[0u8; 8]);
    mode1.extend_from_slice(&(pass_seq.len() as u16).to_le_bytes());
    mode1.extend_from_slice(pass_seq);
    let mut pkts1 = std::vec![0u8, 0xAE];
    pkts1.extend_from_slice(&(mode1.len() as u16).to_le_bytes());
    pkts1.extend_from_slice(&mode1);
    let mut cfg1 = [0u8; 256];
    let len1 = encode_config(&pkts1, &mut cfg1).unwrap();
    let mut stage1 = [0u8; 64];
    let mut sink1 = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage1,
        &cfg1[..len1],
    );
    block_on_ready(sink1.begin_frame(disp, None)).unwrap();
    // Write only pass 1 (8 bytes of 16 total), then call refresh().
    block_on_ready(sink1.write_chunk(0, &[0xAA; 8])).unwrap();
    assert!(matches!(
        block_on_ready(sink1.refresh(RefreshMode::Full)),
        Err(FlexEpdError::InvalidSequence)
    ));
    assert!(!sink1.spi.writes.iter().any(|w| w == &[0x20]));

    // Case 2: 2-slice dual-CS mode truncated right after slice 0 (plane_remaining == 0,
    // current_pass + 1 == active_passes, but ImageSlice(1/2) has not been streamed).
    let slice_seq: &[u8] = &[
        1,
        0x24,
        0x00,
        esc_image_slice,
        0,
        2,
        0x00,
        esc_cs,
        1,
        1,
        0x24,
        0x00,
        esc_image_slice,
        1,
        2,
        1,
        0x20, // post-slice-1 refresh cmd must NOT fire when slice 1 is missing
        0x00,
        esc_end,
    ];
    let mut mode2 = Vec::new();
    mode2.push(0);
    mode2.push(0);
    mode2.extend_from_slice(&name);
    mode2.push(0); // Mono
    mode2.push(1); // passes = 1
    mode2.extend_from_slice(&[0u8; 3]);
    mode2.extend_from_slice(&[0xFF; 8]);
    mode2.extend_from_slice(&[0u8; 8]);
    mode2.extend_from_slice(&(slice_seq.len() as u16).to_le_bytes());
    mode2.extend_from_slice(slice_seq);
    let mut pkts2 = std::vec![0u8, 0xAE];
    pkts2.extend_from_slice(&(mode2.len() as u16).to_le_bytes());
    pkts2.extend_from_slice(&mode2);
    let mut cfg2 = [0u8; 256];
    let len2 = encode_config(&pkts2, &mut cfg2).unwrap();
    let mut stage2 = [0u8; 64];
    let mut sink2 = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage2,
        &cfg2[..len2],
    )
    .with_secondary_spi(MockSpi::default());
    block_on_ready(sink2.begin_frame(disp, None)).unwrap();
    // Write only slice 0 (4 bytes of 8 total), then call refresh().
    block_on_ready(sink2.write_chunk(0, &[0xBB; 4])).unwrap();
    assert!(matches!(
        block_on_ready(sink2.refresh(RefreshMode::Full)),
        Err(FlexEpdError::InvalidSequence)
    ));
    assert!(!sink2.spi2.0.writes.iter().any(|w| w == &[0x20]));
}

#[test]
fn validate_config_commit_enforces_mode_cs_lut_and_fallback() {
    use od_proto::config::FlexBuilder;
    use od_proto::generated::tlv_schema::{DisplayConfig, SystemConfig};

    fn build_cfg(mode_name: Option<&[u8]>, lut_slot: u8, seq: &[u8]) -> ([u8; 256], usize) {
        let mut pkts = Vec::new();
        let mut sys = SystemConfig::zeroed();
        sys.set_ic_type(wire::OD_IC_TYPE_ESP32C3 as u16);
        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(8);
        disp.set_pixel_height(8);
        disp.set_color_scheme(wire::ColorScheme::Mono as u8);

        let mut tmp = [0u8; 256];
        let base_len = {
            let mut b = FlexBuilder::new(&mut tmp).unwrap();
            b.push(&sys).unwrap();
            b.push(&disp).unwrap();
            b.finish().unwrap().len()
        };
        // Copy raw TLV records (between 3-byte FlexEnvelope header and 2-byte CRC).
        pkts.extend_from_slice(&tmp[3..base_len - 2]);

        if let Some(name) = mode_name {
            let mut mode = Vec::new();
            mode.push(0); // instance_number
            mode.push(0); // flags
            let mut padded_name = [0u8; 12];
            let n = name.len().min(12);
            padded_name[..n].copy_from_slice(&name[..n]);
            mode.extend_from_slice(&padded_name);
            mode.push(wire::ColorScheme::Mono as u8);
            mode.push(1); // passes = 1
            mode.extend_from_slice(&[lut_slot, 0, 0]);
            mode.extend_from_slice(&[0xFF; 8]); // vsn1
            mode.extend_from_slice(&[0u8; 8]); // reserved
            mode.extend_from_slice(&(seq.len() as u16).to_le_bytes());
            mode.extend_from_slice(seq);
            pkts.extend_from_slice(&[0u8, 0xAE]);
            pkts.extend_from_slice(&(mode.len() as u16).to_le_bytes());
            pkts.extend_from_slice(&mode);
        }

        let mut out = [0u8; 256];
        let len = encode_config(&pkts, &mut out).unwrap();
        (out, len)
    }

    let mut stage = [0u8; 64];
    let mut single_cs = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &[],
    );

    let img_seq = [
        0x00,
        wire::DriveSeqEscape::Image as u8,
        0x00,
        wire::DriveSeqEscape::End as u8,
    ];
    // 1. Geometry-only config (no DisplayMode) is rejected.
    let (no_mode, no_mode_len) = build_cfg(None, 0, &[]);
    assert!(!single_cs.validate_config_commit(&no_mode[..no_mode_len]));
    assert!(single_cs.spi.writes.is_empty());

    // 2. Valid full-refresh mode passes without touching SPI.
    let (valid, valid_len) = build_cfg(Some(b"full"), 0, &img_seq);
    assert!(single_cs.validate_config_commit(&valid[..valid_len]));
    assert!(single_cs.spi.writes.is_empty());

    // 3. Valid fast full-refresh fallback passes when no non-fast mode exists.
    let (fast_fb, fast_fb_len) = build_cfg(Some(b"fast"), 0, &img_seq);
    assert!(single_cs.validate_config_commit(&fast_fb[..fast_fb_len]));
    assert!(single_cs.spi.writes.is_empty());

    // 4. CsSelect(1) fails on single-CS sink and passes on dual-CS sink.
    let cs1_seq = [
        0x00,
        wire::DriveSeqEscape::CsSelect as u8,
        1,
        0x00,
        wire::DriveSeqEscape::Image as u8,
        0x00,
        wire::DriveSeqEscape::End as u8,
    ];
    let (cs1, cs1_len) = build_cfg(Some(b"full"), 0, &cs1_seq);
    assert!(!single_cs.validate_config_commit(&cs1[..cs1_len]));
    assert!(single_cs.spi.writes.is_empty());

    let mut stage2 = [0u8; 64];
    let mut dual_cs = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage2,
        &[],
    )
    .with_secondary_spi(MockSpi::default());
    assert!(dual_cs.validate_config_commit(&cs1[..cs1_len]));
    assert!(dual_cs.spi.writes.is_empty() && dual_cs.spi2.0.writes.is_empty());

    // 5. Missing LUT referenced by DriveSeqEscape::Lut is rejected.
    let lut_seq = [
        0x00,
        wire::DriveSeqEscape::Lut as u8,
        0x00,
        wire::DriveSeqEscape::Image as u8,
        0x00,
        wire::DriveSeqEscape::End as u8,
    ];
    let (missing_lut, missing_lut_len) = build_cfg(Some(b"full"), 3, &lut_seq);
    assert!(!dual_cs.validate_config_commit(&missing_lut[..missing_lut_len]));

    // 6. Zero-image sequence is rejected.
    let zero_img = [0x00, wire::DriveSeqEscape::End as u8];
    let (no_img, no_img_len) = build_cfg(Some(b"full"), 0, &zero_img);
    assert!(!dual_cs.validate_config_commit(&no_img[..no_img_len]));
}

#[test]
fn set_pin_image_slice_and_fast_tail_preflight_fail_closed() {
    use od_proto::config::FlexBuilder;
    use od_proto::generated::tlv_schema::{DisplayConfig, SystemConfig};

    fn encode_mode(name: &[u8], seq: &[u8]) -> Vec<u8> {
        let mut mode = Vec::new();
        mode.push(0); // instance_number
        mode.push(0); // flags
        let mut padded = [0u8; 12];
        let n = name.len().min(12);
        padded[..n].copy_from_slice(&name[..n]);
        mode.extend_from_slice(&padded);
        mode.push(wire::ColorScheme::Mono as u8);
        mode.push(1); // passes = 1
        mode.extend_from_slice(&[0u8; 3]); // lut_slots
        mode.extend_from_slice(&[0xFF; 8]); // vsn1
        mode.extend_from_slice(&[0u8; 8]); // reserved
        mode.extend_from_slice(&(seq.len() as u16).to_le_bytes());
        mode.extend_from_slice(seq);
        let mut rec = std::vec![0u8, 0xAE];
        rec.extend_from_slice(&(mode.len() as u16).to_le_bytes());
        rec.extend_from_slice(&mode);
        rec
    }

    fn build_cfg(modes: &[(&[u8], &[u8])]) -> ([u8; 512], usize) {
        let mut sys = SystemConfig::zeroed();
        sys.set_ic_type(wire::OD_IC_TYPE_ESP32C3 as u16);
        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(8);
        disp.set_pixel_height(8);
        disp.set_color_scheme(wire::ColorScheme::Mono as u8);
        let mut tmp = [0u8; 256];
        let base_len = {
            let mut b = FlexBuilder::new(&mut tmp).unwrap();
            b.push(&sys).unwrap();
            b.push(&disp).unwrap();
            b.finish().unwrap().len()
        };
        let mut pkts = Vec::new();
        pkts.extend_from_slice(&tmp[3..base_len - 2]);
        for &(name, seq) in modes {
            pkts.extend_from_slice(&encode_mode(name, seq));
        }
        let mut out = [0u8; 512];
        let len = encode_config(&pkts, &mut out).unwrap();
        (out, len)
    }

    let esc_set_pin = wire::DriveSeqEscape::SetPin as u8;
    let esc_img = wire::DriveSeqEscape::Image as u8;
    let esc_slice = wire::DriveSeqEscape::ImageSlice as u8;
    let esc_cs = wire::DriveSeqEscape::CsSelect as u8;
    let esc_end = wire::DriveSeqEscape::End as u8;

    let mut stage = [0u8; 64];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &[],
    );

    // 1. SET_PIN: AUX1 high and DC release-to-input (level 2) rejected; RST/DC low/high accepted.
    let aux_seq = [0x00, esc_set_pin, 0x00, 0x01, 0x00, esc_img, 0x00, esc_end];
    let (cfg, len) = build_cfg(&[(b"full", &aux_seq)]);
    assert!(!sink.validate_config_commit(&cfg[..len]));
    let dc_rel_seq = [0x00, esc_set_pin, 0x11, 0x02, 0x00, esc_img, 0x00, esc_end];
    let (cfg, len) = build_cfg(&[(b"full", &dc_rel_seq)]);
    assert!(!sink.validate_config_commit(&cfg[..len]));
    let ok_pin_seq = [
        0x00,
        esc_set_pin,
        0x10,
        0x00,
        0x00,
        esc_set_pin,
        0x11,
        0x01,
        0x00,
        esc_img,
        0x00,
        esc_end,
    ];
    let (cfg, len) = build_cfg(&[(b"full", &ok_pin_seq)]);
    assert!(sink.validate_config_commit(&cfg[..len]));
    assert!(sink.spi.writes.is_empty());

    // 2. IMAGE_SLICE: out-of-order, duplicate, mismatched denom, incomplete rejected; 0/2 then 1/2 accepted.
    let bad_slices: &[&[u8]] = &[
        &[0, esc_slice, 1, 2, 0, esc_slice, 0, 2, 0, esc_end],
        &[0, esc_slice, 0, 2, 0, esc_slice, 0, 2, 0, esc_end],
        &[0, esc_slice, 0, 2, 0, esc_slice, 1, 3, 0, esc_end],
        &[0, esc_slice, 0, 2, 0, esc_end],
    ];
    for seq in bad_slices {
        let (cfg, len) = build_cfg(&[(b"full", seq)]);
        assert!(!sink.validate_config_commit(&cfg[..len]));
    }
    let good_slice = [0, esc_slice, 0, 2, 0, esc_slice, 1, 2, 0, esc_end];
    let (cfg, len) = build_cfg(&[(b"full", &good_slice)]);
    assert!(sink.validate_config_commit(&cfg[..len]));

    // Three ordered slices are structurally valid, but the 8-byte frame
    // cannot be divided into three equal parts.
    let thirds = [
        0, esc_slice, 0, 3, 0, esc_slice, 1, 3, 0, esc_slice, 2, 3, 0, esc_end,
    ];
    let (cfg, len) = build_cfg(&[(b"full", &thirds)]);
    let candidate = &cfg[..len];
    let display = crate::DisplayProfile::validate_for_commit(candidate, 48_000)
        .unwrap()
        .display;
    assert!(!sink.validate_config_commit(candidate));
    let mut scratch = [0u8; 64];
    let mut probe = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut scratch,
        candidate,
    );
    assert!(probe.validate_begin_frame(display, None).is_err());
    assert!(block_on_ready(probe.begin_frame(display, None)).is_err());
    assert!(probe.spi.writes.is_empty());

    // 3. try_switch_to_fast_tail retains validated full tail when fast tail contains CsSelect(1) on single-CS sink.
    let full_seq = [1, 0x10, 0, esc_img, 1, 0x20, 0, esc_end];
    let bad_fast_seq = [1, 0x10, 0, esc_img, 0, esc_cs, 1, 1, 0x22, 0, esc_end];
    let (cfg, len) = build_cfg(&[(b"full", &full_seq), (b"fast", &bad_fast_seq)]);
    let disp = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut stage2 = [0u8; 64];
    let mut sink2 = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage2,
        &cfg[..len],
    );
    block_on_ready(sink2.begin_frame(disp, None)).unwrap();
    block_on_ready(sink2.write_chunk(0, &[0x5A; 8])).unwrap();
    block_on_ready(sink2.refresh(RefreshMode::Fast)).unwrap();
    // Executed full tail (0x20), never fast tail (0x22).
    assert!(sink2.spi.writes.iter().any(|w| w == &[0x20]));
    assert!(!sink2.spi.writes.iter().any(|w| w == &[0x22]));
}

#[test]
#[should_panic(expected = "EpdRefreshGuard dropped without calling complete()")]
fn epd_refresh_guard_drop_bomb_panics_when_unretired() {
    let _guard = EpdRefreshGuard::begin(None);
}

#[test]
#[should_panic(expected = "PanelPowerLease dropped without calling park()")]
fn panel_power_lease_drop_bomb_panics_when_unretired() {
    let _lease = PanelPowerLease::acquire();
}

#[test]
fn cancelled_refresh_future_followed_by_abort_clears_telemetry_and_retires_leases() {
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};

    struct PendingBusyPin;
    impl embedded_hal::digital::ErrorType for PendingBusyPin {
        type Error = core::convert::Infallible;
    }
    impl embedded_hal::digital::InputPin for PendingBusyPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            Ok(false)
        }
        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }
    impl embedded_hal_async::digital::Wait for PendingBusyPin {
        async fn wait_for_high(&mut self) -> Result<(), Self::Error> {
            core::future::pending().await
        }
        async fn wait_for_low(&mut self) -> Result<(), Self::Error> {
            core::future::pending().await
        }
        async fn wait_for_rising_edge(&mut self) -> Result<(), Self::Error> {
            core::future::pending().await
        }
        async fn wait_for_falling_edge(&mut self) -> Result<(), Self::Error> {
            core::future::pending().await
        }
        async fn wait_for_any_edge(&mut self) -> Result<(), Self::Error> {
            core::future::pending().await
        }
    }

    let mut pkts = Vec::new();
    for pkt in crate::generated::drive_presets::EP426_800X480.packets {
        pkts.push(pkt.number);
        pkts.push(pkt.id);
        pkts.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts.extend_from_slice(pkt.body);
    }
    let mut out = [0u8; 1024];
    let len = encode_config(&pkts, &mut out).unwrap();
    let blob = &out[..len];

    let telemetry = crate::power::BoardTelemetry::new();
    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        PendingBusyPin,
        &mut stage,
        blob,
    )
    .with_telemetry(&telemetry);

    let disp = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    block_on_ready(sink.write_chunk(0, &[0xAA; 8])).unwrap();

    // Poll refresh() once so it enters wait_busy and returns Pending, then drop it.
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    {
        let mut fut = pin!(sink.refresh(RefreshMode::Full));
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    }
    assert!(telemetry.is_epd_refresh_active());

    // Aborting retires both refresh_lease and power_lease and clears telemetry.
    block_on_ready(sink.abort());
    assert!(!telemetry.is_epd_refresh_active());
}

#[test]
fn write_chunk_oversized_rejects_without_triggering_refresh_tail() {
    let blob = build_ep426_flex_blob();
    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &blob,
    );
    let disp = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let frame_len = disp.frame_len().unwrap(); // 48,000 B
    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    block_on_ready(sink.write_chunk(0, &std::vec![0xAAu8; frame_len])).unwrap();
    // Streaming even 1 extra byte past the final plane must fail immediately
    // WITHOUT executing the post-Image refresh tail (0x22 / 0x20).
    let extra = block_on_ready(sink.write_chunk(frame_len, &[0xBB]));
    assert!(matches!(extra, Err(FlexEpdError::InvalidSequence)));
    assert!(
        !sink.spi.writes.iter().any(|w| w == &[0x22] || w == &[0x20]),
        "oversized write_chunk must not fire refresh tail (0x22/0x20)"
    );
    block_on_ready(sink.abort());
}

#[test]
fn partial_rect_bounds_and_non_windowed_subrect_rejected_before_reset() {
    let blob = build_ep426_flex_blob();
    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &blob,
    );
    let disp = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };

    let bad_rects = [
        PartialRect {
            x: 0,
            y: 0,
            w: 0,
            h: 8,
        },
        PartialRect {
            x: 0,
            y: 0,
            w: 8,
            h: 0,
        },
        PartialRect {
            x: 792,
            y: 0,
            w: 16,
            h: 8,
        },
        PartialRect {
            x: 0,
            y: 476,
            w: 16,
            h: 8,
        },
        PartialRect {
            x: u16::MAX,
            y: 0,
            w: 2,
            h: 8,
        },
        PartialRect {
            x: 0,
            y: u16::MAX,
            w: 8,
            h: 2,
        },
    ];
    for rect in bad_rects {
        assert!(matches!(
            sink.validate_begin_frame(disp, Some(rect)),
            Err(FlexEpdError::InvalidSequence)
        ));
        assert!(matches!(
            block_on_ready(sink.begin_frame(disp, Some(rect))),
            Err(FlexEpdError::InvalidSequence)
        ));
        assert!(
            sink.spi.writes.is_empty(),
            "out-of-bounds rect {rect:?} must fail before touching SPI"
        );
    }

    // Sub-rect explicitly targeting mode 0 ("full", no Window escape) must be rejected pre-reset.
    let sub_rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 8,
    };
    sink.select_drive_mode(Some(0));
    assert!(matches!(
        sink.validate_begin_frame(disp, Some(sub_rect)),
        Err(FlexEpdError::InvalidSequence)
    ));
    assert!(matches!(
        block_on_ready(sink.begin_frame(disp, Some(sub_rect))),
        Err(FlexEpdError::InvalidSequence)
    ));
    assert!(sink.spi.writes.is_empty());

    // Full-panel rect explicitly targeting mode 0 ("full", no Window escape) is still allowed.
    let full_rect = PartialRect {
        x: 0,
        y: 0,
        w: 800,
        h: 480,
    };
    sink.select_drive_mode(Some(0));
    assert!(sink.validate_begin_frame(disp, Some(full_rect)).is_ok());
    block_on_ready(sink.begin_frame(disp, Some(full_rect))).unwrap();
    block_on_ready(sink.abort());
}

#[test]
fn skip_old_plane_consumed_on_early_error_and_validated_pre_reset() {
    let blob = build_ep426_flex_blob();
    let mut stage = [0u8; crate::epd::WRITE_STAGE_LEN];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &blob,
    );
    let disp = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };

    // 1. skip_old_plane on 1-image mode 0 ("full") must fail pre-reset without touching SPI.
    sink.select_drive_mode(Some(0));
    sink.set_skip_old_plane(true);
    assert!(matches!(
        sink.validate_begin_frame(disp, None),
        Err(FlexEpdError::InvalidSequence)
    ));
    assert!(matches!(
        block_on_ready(sink.begin_frame(disp, None)),
        Err(FlexEpdError::InvalidSequence)
    ));
    assert!(sink.spi.writes.is_empty());

    // 2. The failed begin_frame must have consumed skip_old_plane, so the next normal
    //    begin_frame on mode 0 succeeds without needing an explicit set_skip_old_plane(false).
    sink.select_drive_mode(Some(0));
    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    block_on_ready(sink.abort());

    // 3. skip_old_plane on 2-image differential mode 1 ("partial") streams only NEW plane into 0x24.
    sink.spi.writes.clear();
    let rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 8,
    };
    sink.select_drive_mode(Some(1));
    sink.set_skip_old_plane(true);
    assert!(sink.validate_begin_frame(disp, Some(rect)).is_ok());
    block_on_ready(sink.begin_frame(disp, Some(rect))).unwrap();
    block_on_ready(sink.write_chunk(0, &[0x3Cu8; 16])).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Partial)).unwrap();
    let cmd24 = sink
        .spi
        .writes
        .iter()
        .rposition(|w| w == &[0x24])
        .expect("0x24 new plane");
    assert_eq!(sink.spi.writes[cmd24 + 1], std::vec![0x3Cu8; 16]);
}

#[test]
fn compressed_zero_len_lut_slice_and_empty_stage_fill_preflight() {
    let esc_lut_slice = wire::DriveSeqEscape::LutSlice as u8;
    let esc_fill = wire::DriveSeqEscape::Fill as u8;
    let esc_image = wire::DriveSeqEscape::Image as u8;
    let esc_end = wire::DriveSeqEscape::End as u8;

    let disp = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };

    // 1. Compressed LUT with LutSlice(offset=0, length=0) must not issue a 0-length SPI write.
    let raw_lut: &[u8] = &[0x11, 0x22, 0x33, 0x44];
    let mut comp_lut = Vec::new();
    comp_lut.push(0x01); // final stored deflate block
    comp_lut.extend_from_slice(&(raw_lut.len() as u16).to_le_bytes());
    comp_lut.extend_from_slice(&(!(raw_lut.len() as u16)).to_le_bytes());
    comp_lut.extend_from_slice(raw_lut);
    let crc = od_proto::config::crc16_ccitt_false(&comp_lut).to_le_bytes();

    let mut lut_body = Vec::new();
    lut_body.push(0); // instance 0
    lut_body.push(LUT_SLOT_FLAG_COMPRESSED); // slot 0, compressed
    lut_body.extend_from_slice(&crc);
    lut_body.extend_from_slice(&comp_lut);

    let seq: &[u8] = &[
        1,
        0x32,
        0x00,
        esc_lut_slice,
        0x00,
        0x00,
        0x00,
        0x00,
        1,
        0x24,
        0x00,
        esc_image,
        1,
        0x20,
        0x00,
        esc_end,
    ];
    let mut mode = std::vec![0u8; 37];
    mode[2..6].copy_from_slice(b"full");
    mode[15] = 1; // passes = 1
    mode[19..27].fill(0xFF);
    mode[19] = 0; // slot 0
    mode[35..37].copy_from_slice(&(seq.len() as u16).to_le_bytes());
    mode.extend_from_slice(seq);

    let mut pkts = Vec::new();
    pkts.extend_from_slice(&[0u8, DisplayLut::ID]);
    pkts.extend_from_slice(&(lut_body.len() as u16).to_le_bytes());
    pkts.extend_from_slice(&lut_body);
    pkts.extend_from_slice(&[0u8, 0xAE]);
    pkts.extend_from_slice(&(mode.len() as u16).to_le_bytes());
    pkts.extend_from_slice(&mode);
    let mut cfg = [0u8; 256];
    let cfg_len = encode_config(&pkts, &mut cfg).unwrap();

    let mut stage = [0u8; 64];
    let mut inflater = BoundedZlibInflater::new();
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &cfg[..cfg_len],
    )
    .with_inflater(&mut inflater);
    block_on_ready(sink.begin_frame(disp, None)).unwrap();
    block_on_ready(sink.write_chunk(0, &[0x55; 8])).unwrap();
    block_on_ready(sink.refresh(RefreshMode::Full)).unwrap();
    assert!(
        sink.spi.writes.iter().all(|w| !w.is_empty()),
        "zero-length LutSlice must never emit an empty SPI transfer"
    );

    // 2. Fill with empty stage buffer must fail upfront in validate_begin_frame / begin_frame.
    let fill_seq: &[u8] = &[
        0x00, esc_fill, 0x26, 0xFF, 0x00, 0x00, esc_image, 0x00, esc_end,
    ];
    let mut fmode = std::vec![0u8; 37];
    fmode[2..6].copy_from_slice(b"full");
    fmode[15] = 1;
    fmode[19..27].fill(0xFF);
    fmode[35..37].copy_from_slice(&(fill_seq.len() as u16).to_le_bytes());
    fmode.extend_from_slice(fill_seq);
    let mut fpkts = std::vec![0u8, 0xAE];
    fpkts.extend_from_slice(&(fmode.len() as u16).to_le_bytes());
    fpkts.extend_from_slice(&fmode);
    let mut fcfg = [0u8; 256];
    let fcfg_len = encode_config(&fpkts, &mut fcfg).unwrap();

    let mut empty_stage = [];
    let mut fsink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut empty_stage,
        &fcfg[..fcfg_len],
    );
    assert!(matches!(
        fsink.validate_begin_frame(disp, None),
        Err(FlexEpdError::InvalidSequence)
    ));
    assert!(matches!(
        block_on_ready(fsink.begin_frame(disp, None)),
        Err(FlexEpdError::InvalidSequence)
    ));
    assert!(fsink.spi.writes.is_empty());
}

#[test]
fn find_panel_in_preserves_oversized_zero_length_envelope_sleep_offset() {
    use od_proto::config::{config_crc, CONFIG_FORMAT_VERSION};
    use od_proto::generated::tlv_schema::DisplayPanel;

    // Build a CRC-valid zero-length-header Flex envelope (> 65,535 B) whose
    // DisplayPanel sleep_sequence starts at offset 65,559 — an unchecked
    // `offset as u16` would silently wrap 65,559 -> 23 and execute padding bytes,
    // while rejecting > u16::MAX would silently drop BUSY polarity / timeouts and
    // emit SSD16xx fallback 0x10/0x01 instead of the panel's configured sleep sequence.
    let mut blob = std::vec![0x00, 0x00, CONFIG_FORMAT_VERSION];

    // Opaque extended padding packet (ID 0xF1 >= 0x80, 2-byte LE length).
    // Header (3) + pad header (4) + pad body (65,535) + DisplayPanel header (4) + head (13)
    // = 65,559 -> `65_559u32 as u16 == 23`.
    let pad_len: u16 = 65_535;
    blob.extend_from_slice(&[0x00, 0xF1]);
    blob.extend_from_slice(&pad_len.to_le_bytes());
    let pad_body_start = blob.len();
    blob.resize(pad_body_start + usize::from(pad_len), 0x00);
    // Plant a distinctive command byte at wrapped offset 23 (count=1, cmd=`0xEE`, END)
    // so a silent truncation would unmistakably transmit `0xEE` on SPI.
    blob[23] = 1;
    blob[24] = 0xEE;
    blob[25] = 0x00;
    blob[26] = wire::DriveSeqEscape::End as u8;

    let custom_sleep_seq: &[u8] = &[1, 0xAA, 0x00, wire::DriveSeqEscape::End as u8];
    let mut panel_body = std::vec![0u8; DisplayPanel::HEAD_LEN];
    panel_body[1] = 0x01; // PANEL_FLAG_BUSY_USABLE
    panel_body[2] = 0x01; // busy_idle_level = high
    panel_body[3..5].copy_from_slice(&1234u16.to_le_bytes());
    panel_body[5..7].copy_from_slice(&56u16.to_le_bytes());
    panel_body[12] = custom_sleep_seq.len() as u8;
    panel_body.extend_from_slice(custom_sleep_seq);
    blob.extend_from_slice(&[0x00, DisplayPanel::ID]);
    blob.extend_from_slice(&(panel_body.len() as u16).to_le_bytes());
    let sleep_seq_offset = blob.len() + DisplayPanel::HEAD_LEN;
    assert_eq!(sleep_seq_offset, 65_559);
    assert_eq!(sleep_seq_offset as u16, 23);
    blob.extend_from_slice(&panel_body);

    let crc = config_crc(&blob).unwrap();
    blob.extend_from_slice(&crc.to_le_bytes());

    // Envelope parses cleanly with zero outer length and valid CRC.
    assert!(od_proto::config::FlexEnvelope::parse(&blob).is_ok());

    // `PanelInfo` retains full `usize` offset/len and all panel settings.
    let panel = sequence::find_panel_in(&blob).expect("oversized zero-length envelope panel");
    assert!(panel.busy_usable);
    assert!(panel.busy_idle_high);
    assert_eq!(panel.busy_timeout_ms, 1234);
    assert_eq!(panel.busy_fixed_delay_ms, 56);
    assert_eq!(panel.sleep_offset, 65_559);
    assert_eq!(panel.sleep_len, custom_sleep_seq.len());

    // FlexDisplaySink::run_sleep_sequence() must execute the actual `[0xAA]` sequence
    // rather than wrapped offset-23 `[0xEE]` or SSD16xx fallback `[0x10], [0x01]`.
    let mut stage = [0u8; 64];
    let mut sink = FlexDisplaySink::new(
        MockSpi::default(),
        MockPin,
        MockPin,
        MockPin,
        &mut stage,
        &blob,
    );
    block_on_ready(sink.run_sleep_sequence());
    assert_eq!(sink.spi.writes, std::vec![std::vec![0xAA]]);
}
