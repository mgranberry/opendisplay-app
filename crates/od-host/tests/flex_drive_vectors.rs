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
    let mut dual_cs_modes = 0usize;
    let mut multi_pass_modes = 0usize;
    let mut compressed_modes = 0usize;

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
        for (fallback_idx, mode) in panel["modes"]
            .as_array()
            .expect("modes array")
            .iter()
            .enumerate()
        {
            let mode_idx =
                u8::try_from(mode["index"].as_u64().unwrap_or(fallback_idx as u64)).unwrap();
            let raw_mode_scheme = u8::try_from(
                mode["color_scheme"]
                    .as_u64()
                    .unwrap_or(u64::from(color_scheme)),
            )
            .unwrap();
            let mode_scheme = if raw_mode_scheme == 0xFF {
                color_scheme
            } else {
                raw_mode_scheme
            };
            let is_partial = mode["window"].as_bool().unwrap_or(false);
            let passes = usize::try_from(mode["passes"].as_u64().unwrap_or(1)).unwrap();
            let disp_cfg = DisplayConfiguration {
                width,
                height,
                color_scheme: mode_scheme,
                supports_partial: is_partial,
            };
            let frame_len = disp_cfg.frame_len().unwrap_or_else(|| {
                panic!(
                    "unsupported frame_len for {panel_id} mode {:?}",
                    mode["name"]
                )
            });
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
            let single_plane_len = if let Some(r) = partial_rect {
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
            let env = FlexEnvelope::parse(blob).unwrap();
            let mode_meta =
                od_proto::drive_modes::ConfiguredDriveMode::from_flex(&env, 0, mode_idx)
                    .unwrap()
                    .unwrap_or_else(|| {
                        panic!("missing ConfiguredDriveMode for {panel_id} mode {mode_idx}")
                    });
            let plane_mult = if mode_meta.requires_old_and_new_planes() {
                2usize
            } else {
                1usize
            };
            let total_send_len = single_plane_len * plane_mult * passes;

            // Check whether single-CS sink accepts this mode; dual-CS panels must reject upfront
            // with UnsupportedEscape(CsSelect) when no secondary SPI bus is attached.
            let mut inflater = od_proto::inflate::BoundedZlibInflater::new();
            let mut single_sink = FlexDisplaySink::new(
                MockSpi::default(),
                MockPin,
                MockPin,
                MockPin,
                &mut stage,
                blob,
            )
            .with_inflater(&mut inflater);
            single_sink.select_drive_mode(Some(mode_idx));
            let single_res = block_on(single_sink.begin_frame(disp_cfg, partial_rect));
            let needs_dual_cs = matches!(
                single_res,
                Err(FlexEpdError::UnsupportedEscape(esc))
                    if esc == od_proto::generated::wire_constants::DriveSeqEscape::CsSelect as u8
            );

            let payload = vec![0x5Au8; total_send_len];
            let mid = payload.len() / 2;
            if passes > 1 {
                multi_pass_modes += 1;
            }
            let is_compressed = env
                .tlvs()
                .iter_of::<od_proto::generated::tlv_schema::DisplayMode<'_>>()
                .filter_map(Result::ok)
                .any(|(_, m)| m.mode_index() == mode_idx && (m.seq_len() & 0x8000) != 0);
            if is_compressed {
                compressed_modes += 1;
            }
            if needs_dual_cs {
                drop(single_sink);
                dual_cs_modes += 1;
                let mut dual_sink = FlexDisplaySink::new(
                    MockSpi::default(),
                    MockPin,
                    MockPin,
                    MockPin,
                    &mut stage,
                    blob,
                )
                .with_secondary_spi(MockSpi::default())
                .with_inflater(&mut inflater);
                dual_sink.select_drive_mode(Some(mode_idx));
                block_on(dual_sink.begin_frame(disp_cfg, partial_rect)).unwrap_or_else(|e| {
                    panic!(
                        "dual-CS begin_frame failed for {panel_id} mode {:?}: {e:?}",
                        mode["name"]
                    )
                });
                block_on(dual_sink.write_chunk(0, &payload[..mid])).unwrap_or_else(|e| {
                    panic!(
                        "dual-CS write_chunk(1) failed for {panel_id} mode {:?}: {e:?}",
                        mode["name"]
                    )
                });
                block_on(dual_sink.write_chunk(mid, &payload[mid..])).unwrap_or_else(|e| {
                    panic!(
                        "dual-CS write_chunk(2) failed for {panel_id} mode {:?}: {e:?}",
                        mode["name"]
                    )
                });
                block_on(dual_sink.refresh(RefreshMode::Full)).unwrap_or_else(|e| {
                    panic!(
                        "dual-CS refresh failed for {panel_id} mode {:?}: {e:?}",
                        mode["name"]
                    )
                });
                executed_modes += 1;
            } else {
                single_res.unwrap_or_else(|e| {
                    panic!(
                        "begin_frame failed for {panel_id} mode {:?}: {e:?}",
                        mode["name"]
                    )
                });
                block_on(single_sink.write_chunk(0, &payload[..mid])).unwrap_or_else(|e| {
                    panic!(
                        "write_chunk(1) failed for {panel_id} mode {:?}: {e:?}",
                        mode["name"]
                    )
                });
                block_on(single_sink.write_chunk(mid, &payload[mid..])).unwrap_or_else(|e| {
                    panic!(
                        "write_chunk(2) failed for {panel_id} mode {:?}: {e:?}",
                        mode["name"]
                    )
                });
                block_on(single_sink.refresh(RefreshMode::Full)).unwrap_or_else(|e| {
                    panic!(
                        "refresh failed for {panel_id} mode {:?}: {e:?}",
                        mode["name"]
                    )
                });
                executed_modes += 1;
            }
        }
    }

    assert_eq!(validated_panels, 31);
    assert_eq!(
        executed_modes, 80,
        "expected all 80 upstream modes to execute"
    );
    assert_eq!(dual_cs_modes, 2, "expected 2 dual-CS panel modes");
    assert_eq!(multi_pass_modes, 8, "expected 8 multi-pass modes");
    assert_eq!(compressed_modes, 4, "expected 4 compressed-sequence modes");
    eprintln!(
        "flex_drive_vectors: validated_panels={validated_panels} executed_modes={executed_modes} dual_cs={dual_cs_modes} multi_pass={multi_pass_modes} compressed={compressed_modes}"
    );
}
