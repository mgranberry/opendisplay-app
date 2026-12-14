use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use embedded_hal::digital::{ErrorType as DigitalErrorType, InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{ErrorType as SpiErrorType, Operation, SpiDevice};
use od_device::flex_epd::{FlexDisplaySink, FlexEpdError};
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};
use od_proto::config::{encode_config, FlexEnvelope};
use od_proto::generated::tlv_schema::DisplayConfig;
use serde_json::Value;

fn noop_waker() -> Waker {
    const VTABLE: RawWakerVTable =
        RawWakerVTable::new(|data| RawWaker::new(data, &VTABLE), |_| {}, |_| {}, |_| {});
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
}

fn block_on<F: Future>(fut: F) -> F::Output {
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

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u8::from_str_radix(core::str::from_utf8(c).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn all_upstream_drive_presets_validate_and_exercise_flex_sink() {
    let json_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../upstream/opendisplay.org/httpdocs/firmware/toolbox/drive-presets.json");
    let raw = std::fs::read_to_string(&json_path).expect("read drive-presets.json");
    let doc: Value = serde_json::from_str(&raw).expect("parse drive-presets.json");
    let panels = doc["panels"].as_object().expect("panels map");
    assert_eq!(panels.len(), 31, "expected 31 upstream panels");

    let mut validated_panels = 0usize;
    let mut executed_modes = 0usize;
    let mut deferred_modes = 0usize;

    for (panel_id, panel) in panels {
        let width = u16::try_from(panel["width"].as_u64().expect("width")).unwrap();
        let height = u16::try_from(panel["height"].as_u64().expect("height")).unwrap();
        let color_scheme =
            u8::try_from(panel["color_scheme"].as_u64().expect("color_scheme")).unwrap();
        let packets = panel["packets"].as_array().expect("packets array");

        let mut pkts = Vec::new();
        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(width);
        disp.set_pixel_height(height);
        disp.set_color_scheme(color_scheme);
        pkts.push(0);
        pkts.push(DisplayConfig::<()>::ID);
        pkts.extend_from_slice(disp.as_bytes());

        for pkt in packets {
            let id = u8::try_from(pkt["id"].as_u64().expect("pkt id")).unwrap();
            let num = u8::try_from(pkt["number"].as_u64().expect("pkt num")).unwrap();
            let body = hex_to_bytes(pkt["body_hex"].as_str().expect("body_hex"));
            pkts.push(num);
            pkts.push(id);
            if id >= 0xA0 {
                pkts.extend_from_slice(&(body.len() as u16).to_le_bytes());
            }
            pkts.extend_from_slice(&body);
        }

        let mut config_buf = [0u8; 4096];
        let cfg_len = encode_config(&pkts, &mut config_buf)
            .unwrap_or_else(|e| panic!("encode_config failed for {panel_id}: {e:?}"));
        let blob = &config_buf[..cfg_len];
        FlexEnvelope::parse_validated(blob)
            .unwrap_or_else(|e| panic!("parse_validated failed for {panel_id}: {e:?}"));
        validated_panels += 1;

        let mut stage = [0u8; od_device::epd::WRITE_STAGE_LEN];
        for mode in panel["modes"].as_array().expect("modes array") {
            let mode_scheme = u8::try_from(
                mode["color_scheme"]
                    .as_u64()
                    .unwrap_or(u64::from(color_scheme)),
            )
            .unwrap();
            let is_partial = mode["window"].as_bool().unwrap_or(false);
            let passes = mode["passes"].as_u64().unwrap_or(1);
            let disp_cfg = DisplayConfiguration {
                width,
                height,
                color_scheme: mode_scheme,
                supports_partial: is_partial,
            };
            let Some(frame_len) = disp_cfg.frame_len() else {
                deferred_modes += 1;
                continue;
            };
            if passes != 1 {
                deferred_modes += 1;
                continue;
            }

            let mut sink = FlexDisplaySink::new(
                MockSpi::default(),
                MockPin,
                MockPin,
                MockPin,
                &mut stage,
                blob,
            );
            let partial_rect = if is_partial {
                Some(PartialRect {
                    x: 0,
                    y: 0,
                    w: width.min(16),
                    h: height.min(16),
                })
            } else {
                None
            };

            match block_on(sink.begin_frame(disp_cfg, partial_rect)) {
                Ok(()) => {
                    let send_len = if let Some(r) = partial_rect {
                        DisplayConfiguration {
                            width: r.w,
                            height: r.h,
                            ..disp_cfg
                        }
                        .frame_len()
                        .unwrap()
                    } else {
                        frame_len
                    };
                    let payload = vec![0x5Au8; send_len];
                    // Split into two chunks to exercise staging + plane boundaries.
                    let mid = payload.len() / 2;
                    let w1 = block_on(sink.write_chunk(0, &payload[..mid]));
                    let w2 = w1.and_then(|()| block_on(sink.write_chunk(mid, &payload[mid..])));
                    match w2 {
                        Ok(()) => match block_on(sink.refresh(RefreshMode::Full)) {
                            Ok(()) => executed_modes += 1,
                            Err(
                                FlexEpdError::UnsupportedEscape(_) | FlexEpdError::InvalidSequence,
                            ) => {
                                deferred_modes += 1;
                            }
                            Err(e) => {
                                panic!(
                                    "refresh failed for {panel_id} mode {:?}: {e:?}",
                                    mode["name"]
                                );
                            }
                        },
                        Err(FlexEpdError::UnsupportedEscape(_) | FlexEpdError::InvalidSequence) => {
                            deferred_modes += 1;
                        }
                        Err(e) => {
                            panic!(
                                "write_chunk failed for {panel_id} mode {:?}: {e:?}",
                                mode["name"]
                            );
                        }
                    }
                }
                Err(
                    FlexEpdError::MissingMode
                    | FlexEpdError::UnsupportedEscape(_)
                    | FlexEpdError::InvalidSequence,
                ) => {
                    // Modes deferred to OD-133 (compressed sequences, dual-CS, Subst/Scratch)
                    // must fail cleanly without panicking.
                    deferred_modes += 1;
                }
                Err(other) => {
                    panic!(
                        "unexpected FlexDisplaySink error for {panel_id} mode {:?}: {other:?}",
                        mode["name"]
                    );
                }
            }
        }
    }

    assert_eq!(validated_panels, 31);
    assert!(
        executed_modes >= 10,
        "expected >= 10 executed modes, got {executed_modes}"
    );
    eprintln!(
        "flex_drive_vectors: validated_panels={validated_panels} executed_modes={executed_modes} deferred_modes={deferred_modes}"
    );
}
