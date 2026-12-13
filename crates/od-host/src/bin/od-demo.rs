//! Small deterministic desktop smoke runner for the OpenDisplay imaging core.
//!
//! Validates pinned indexed rasters through production packing paths.

use od_host::zlib::ZlibRsEncoder;
use od_imaging::{
    pack_plane, ColorProfile, ColorScheme, CompressedFrameStream, FrameLayout, Framebuffer,
    PlanePackOptions, ScanlinePacker, ScanlineRequest, ScanlineShape, ScanlineSource,
};
use od_proto::{
    config::FlexEnvelope,
    config_read::{ConfigReaderStorage, ReadProgress},
    direct::{DirectRefreshMode, DirectSecurity, TransferCapabilities},
    direct_session::{DirectSessionEvent, DirectStart},
    generated::wire_constants as wire,
    pipe::{PipeEvent, PipeRefreshMode, PipeStartConfig},
    pipe_session::PipeSessionEvent,
    session::{Outcome, PollResult, Session, TransportEvent},
};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    process::ExitCode,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    thread,
};
use zlib_rs::{Inflate, InflateFlush, Status};

const FIXTURE_PATH: &str = "crates/od-imaging/tests/fixtures/python_layout.tsv";
const DUAL_FIXTURE_PATH: &str = "crates/od-imaging/tests/fixtures/python_dual_plane.tsv";
const BATCH_PATH: &str = "crates/od-host/fixtures/od26/batch.tsv";
const INVALID_BATCH_PATH: &str = "crates/od-host/fixtures/od26/invalid.tsv";
const MAX_JOBS: usize = 32;

struct Raster {
    width: usize,
    pixels: Vec<u8>,
}
impl ScanlineSource for Raster {
    type Error = ();
    fn render_block(
        &mut self,
        plan: &od_imaging::ScanlinePlan,
        request: ScanlineRequest,
        output: &mut [u8],
    ) -> Result<(), Self::Error> {
        for (offset, pixel) in output.iter_mut().enumerate() {
            *pixel = request
                .source_pixel(plan, offset)
                .map_or(0, |(x, y)| self.pixels[y * self.width + x]);
        }
        Ok(())
    }
}

fn scanline_bytes(
    case: &str,
    width: usize,
    height: usize,
    scheme: ColorScheme,
    layout: FrameLayout,
    pixels: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let mut source = Raster { width, pixels };
    let mut packer = ScanlinePacker::new(width as u16, height as u16, scheme, layout)
        .map_err(|e| format!("{case}: scanline setup: {e:?}"))?;
    let mut scratch = [0; 8];
    let mut output = [0; 1];
    let mut bytes = Vec::new();
    while !packer.is_complete() {
        let count = packer
            .write_next(
                &mut source,
                ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut scratch,
                &mut output,
            )
            .map_err(|e| format!("{case}: scanline: {:?}", e.error))?;
        if count == 0 {
            return Err(format!("{case}: scanline encoder did not advance"));
        }
        bytes.extend_from_slice(&output[..count]);
    }
    Ok(bytes)
}

fn verify_direct_session(case: &str, data: &[u8], one_bit: bool) -> Result<(), String> {
    let mut tx = [0; 256];
    let mut reply = [0; 32];
    let mut scratch = [0; 256];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut direct = session
        .start_direct(
            DirectStart::Uncompressed,
            DirectSecurity::Plaintext,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true,
                supports_partial: true,
                is_1bpp: one_bit,
            },
            &mut scratch,
            0,
            10_000,
        )
        .map_err(|error| format!("{case}: Direct START: {error:?}"))?;
    let operation = direct.operation();
    if !matches!(direct.poll(0), PollResult::Transmit { frame, .. } if frame.get(0..2) == Some(&[0, wire::CMD_DIRECT_WRITE_START as u8]))
    {
        return Err(format!("{case}: Direct START was not transmitted"));
    }
    direct
        .on_event(operation, 0, TransportEvent::Sent)
        .map_err(|e| format!("{case}: {e:?}"))?;
    direct
        .on_event(
            operation,
            1,
            TransportEvent::Notification(&[0, wire::CMD_DIRECT_WRITE_START as u8]),
        )
        .map_err(|e| format!("{case}: {e:?}"))?;
    direct
        .queue_data(2, data, &mut scratch)
        .map_err(|e| format!("{case}: Direct DATA: {e:?}"))?;
    let transmitted = match direct.poll(2) {
        PollResult::Transmit { frame, .. } => frame[2..].to_vec(),
        _ => return Err(format!("{case}: Direct DATA was not transmitted")),
    };
    if transmitted != data {
        return Err(format!("{case}: Direct DATA payload mismatch"));
    }
    direct
        .on_event(operation, 2, TransportEvent::Sent)
        .map_err(|e| format!("{case}: {e:?}"))?;
    direct
        .on_event(
            operation,
            3,
            TransportEvent::Notification(&[0, wire::CMD_DIRECT_WRITE_DATA as u8]),
        )
        .map_err(|e| format!("{case}: {e:?}"))?;
    direct
        .queue_end(4, Some(DirectRefreshMode::Full), None, &mut scratch)
        .map_err(|e| format!("{case}: Direct END: {e:?}"))?;
    if !matches!(direct.poll(4), PollResult::Transmit { frame, .. } if frame.get(0..2) == Some(&[0, wire::CMD_DIRECT_WRITE_END as u8]))
    {
        return Err(format!("{case}: Direct END was not transmitted"));
    }
    direct
        .on_event(operation, 4, TransportEvent::Sent)
        .map_err(|e| format!("{case}: {e:?}"))?;
    let end = direct
        .on_event(
            operation,
            5,
            TransportEvent::Notification(&[0, wire::RESP_DIRECT_WRITE_END_ACK as u8]),
        )
        .map_err(|e| format!("{case}: {e:?}"))?;
    if end != DirectSessionEvent::Direct(od_proto::direct::DirectEvent::EndAcked) {
        return Err(format!("{case}: unexpected Direct END reply {end:?}"));
    }
    direct
        .on_event(
            operation,
            6,
            TransportEvent::Notification(&[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
            ]),
        )
        .map_err(|e| format!("{case}: {e:?}"))?;
    if direct.poll(6)
        != (PollResult::Complete {
            operation,
            outcome: Outcome::Finished,
        })
    {
        return Err(format!("{case}: Direct session did not complete"));
    }
    Ok(())
}

fn verify_pipe_session(
    case: &str,
    width: u16,
    height: u16,
    scheme: ColorScheme,
    layout: FrameLayout,
    pixels: Vec<u8>,
    expected: &[u8],
) -> Result<(), String> {
    let mut source = Raster {
        width: usize::from(width),
        pixels,
    };
    let packer = ScanlinePacker::new(width, height, scheme, layout)
        .map_err(|e| format!("{case}: Pipe scanline setup: {e:?}"))?;
    let mut raw = [0; 8];
    let mut stream = CompressedFrameStream::new(packer, &mut raw)
        .map_err(|e| format!("{case}: Pipe stream setup: {e:?}"))?;
    let total_size = stream.total_size();
    let mut encoder = ZlibRsEncoder::new();
    let mut pixels = [0; 8];
    let mut payload = [0; 60];
    let mut compressed = Vec::new();
    loop {
        let progress = stream
            .next_payload(
                &mut source,
                &mut encoder,
                ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut pixels,
                &mut payload,
            )
            .map_err(|e| format!("{case}: Pipe scanline compression: {e:?}"))?;
        compressed.extend_from_slice(&payload[..progress.written]);
        if progress.finished {
            break;
        }
        if progress.written == 0 {
            return Err(format!("{case}: compression did not advance"));
        }
    }
    let mut tx = [0; 256];
    let mut reply = [0; 32];
    let mut frame = [0; 128];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut pipe = session
        .start_pipe(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size,
                partial: None,
            },
            None,
            &mut frame,
            0,
            10_000,
        )
        .map_err(|error| format!("{case}: Pipe START: {error:?}"))?;
    let operation = pipe.operation();
    if !matches!(pipe.poll(0), PollResult::Transmit { frame, .. } if frame.get(0..2) == Some(&[0, wire::CMD_PIPE_WRITE_START as u8]))
    {
        return Err(format!("{case}: Pipe START was not transmitted"));
    }
    pipe.on_event(operation, 0, TransportEvent::Sent)
        .map_err(|e| format!("{case}: {e:?}"))?;
    pipe.on_event(
        operation,
        1,
        TransportEvent::Notification(&[0, wire::CMD_PIPE_WRITE_START as u8, 1, 4, 1, 64, 0, 1]),
    )
    .map_err(|e| format!("{case}: Pipe START ACK: {e:?}"))?;

    let mut received_compressed = Vec::new();
    let mut now = 2;
    for chunk in compressed.chunks(60) {
        let index = pipe
            .queue_data(now, chunk, &mut frame)
            .map_err(|e| format!("{case}: Pipe DATA: {e:?}"))?;
        let sent = match pipe.poll(now) {
            PollResult::Transmit { frame, .. } => frame.to_vec(),
            other => return Err(format!("{case}: unexpected Pipe poll {other:?}")),
        };
        pipe.on_event(operation, now, TransportEvent::Sent)
            .map_err(|e| format!("{case}: {e:?}"))?;
        if received_compressed.is_empty() {
            let retry = pipe
                .timeout_retransmit()
                .map_err(|e| format!("{case}: timeout recovery: {e:?}"))?
                .iter()
                .next()
                .ok_or_else(|| format!("{case}: missing lost-frame retry"))?;
            pipe.queue_retransmit(now + 1, retry, chunk, &mut frame)
                .map_err(|e| format!("{case}: queue retry: {e:?}"))?;
            let resent = match pipe.poll(now + 1) {
                PollResult::Transmit { frame, .. } => frame.to_vec(),
                other => return Err(format!("{case}: unexpected retry poll {other:?}")),
            };
            if sent != resent {
                return Err(format!("{case}: retransmitted DATA differs"));
            }
            received_compressed.extend_from_slice(&resent[3..]);
            pipe.on_event(operation, now + 1, TransportEvent::Sent)
                .map_err(|e| format!("{case}: retry sent: {e:?}"))?;
            now += 2;
            pipe.on_event(
                operation,
                now,
                TransportEvent::Notification(&[
                    0,
                    wire::CMD_PIPE_WRITE_DATA as u8,
                    retry.sequence(),
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                ]),
            )
            .map_err(|e| format!("{case}: retry ACK: {e:?}"))?;
        } else {
            received_compressed.extend_from_slice(&sent[3..]);
            pipe.on_event(
                operation,
                now,
                TransportEvent::Notification(&[
                    0,
                    wire::CMD_PIPE_WRITE_DATA as u8,
                    index.sequence(),
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                ]),
            )
            .map_err(|e| format!("{case}: Pipe ACK: {e:?}"))?;
            now += 1;
        }
    }
    pipe.finish_input();
    pipe.queue_end(now, PipeRefreshMode::Full, None, &mut frame)
        .map_err(|e| format!("{case}: Pipe END: {e:?}"))?;
    pipe.poll(now);
    pipe.on_event(operation, now, TransportEvent::Sent)
        .map_err(|e| format!("{case}: Pipe END sent: {e:?}"))?;
    pipe.on_event(
        operation,
        now,
        TransportEvent::Notification(&[0, wire::CMD_PIPE_WRITE_END as u8]),
    )
    .map_err(|e| format!("{case}: Pipe END ACK: {e:?}"))?;
    let completion = pipe
        .on_event(
            operation,
            now,
            TransportEvent::Notification(&[0, wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8]),
        )
        .map_err(|e| format!("{case}: Pipe completion: {e:?}"))?;
    if !matches!(
        completion,
        PipeSessionEvent::Pipe(PipeEvent::Complete { .. })
    ) {
        return Err(format!("{case}: unexpected completion {completion:?}"));
    }
    let mut decoded = vec![0; expected.len() + 1];
    let mut inflater = Inflate::new(true, 15);
    if inflater
        .decompress(&received_compressed, &mut decoded, InflateFlush::Finish)
        .map_err(|e| format!("{case}: Pipe inflate: {e:?}"))?
        != Status::StreamEnd
        || inflater.total_out() as usize != expected.len()
        || &decoded[..expected.len()] != expected
    {
        return Err(format!(
            "{case}: decompressed Pipe DATA differs from expected packed bytes"
        ));
    }
    if pipe.poll(now)
        != (PollResult::Complete {
            operation,
            outcome: Outcome::Finished,
        })
    {
        return Err(format!("{case}: Pipe session did not complete"));
    }
    Ok(())
}

fn hex_bytes(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err("hex field has an odd number of digits".to_owned());
    }
    (0..text.len())
        .step_by(2)
        .map(|offset| {
            u8::from_str_radix(&text[offset..offset + 2], 16)
                .map_err(|_| format!("invalid hex at byte {}", offset / 2))
        })
        .collect()
}

fn check_fixture(line: &str) -> Result<String, String> {
    let fields: Vec<_> = line.split('\t').collect();
    if fields.len() != 7 {
        return Err(format!("malformed fixture row: {line}"));
    }
    let case = fields[0];
    let scheme_id: u8 = fields[1]
        .parse()
        .map_err(|_| format!("{case}: bad scheme"))?;
    let scheme = ColorScheme::from_display_config(scheme_id)
        .ok_or_else(|| format!("{case}: unsupported scheme {scheme_id}"))?;
    let width: usize = fields[2]
        .parse()
        .map_err(|_| format!("{case}: bad width"))?;
    let height: usize = fields[3]
        .parse()
        .map_err(|_| format!("{case}: bad height"))?;
    let layout_values: Vec<u16> = fields[4]
        .split(',')
        .map(|value| {
            value
                .parse()
                .map_err(|_| format!("{case}: bad layout value"))
        })
        .collect::<Result<_, _>>()?;
    if layout_values.len() != 7 {
        return Err(format!("{case}: expected seven layout fields"));
    }
    let layout = FrameLayout {
        frame_split: layout_values[0] as u8,
        frame_scan: layout_values[1] as u8,
        part_width: layout_values[2],
        part_stride: layout_values[3],
        plane_invert: layout_values[4] as u8,
        pixel_pack: layout_values[5] as u8,
        row_order: layout_values[6] as u8,
        ..FrameLayout::default()
    };
    let pixels = hex_bytes(fields[5])?;
    let expected = hex_bytes(fields[6])?;
    if pixels.len() != width.checked_mul(height).ok_or("raster size overflow")? {
        return Err(format!("{case}: raster length does not match geometry"));
    }
    let (bits, white) = match scheme {
        ColorScheme::Mono1Bpp => (1, 1),
        ColorScheme::Bwry2Bpp => (2, 1),
        ColorScheme::Spectra6Nibble | ColorScheme::SevenColor => (4, 1),
        ColorScheme::Gray16Bpp4 => (4, 15),
        _ => return Err(format!("{case}: fixture needs a single-plane scheme")),
    };
    let mut panel_codes = pixels.clone();
    if scheme == ColorScheme::Spectra6Nibble {
        for code in &mut panel_codes {
            *code = match *code {
                4 => 5,
                5 => 6,
                other => other,
            };
        }
    }
    let mut actual = vec![0; expected.len()];
    pack_plane(
        &panel_codes,
        width,
        height,
        PlanePackOptions {
            bits,
            layout,
            white_code: white,
            plane: 0,
            plane_count: 1,
        },
        &mut actual,
    )
    .map_err(|error| format!("{case}: pack failed: {error:?}"))?;
    if actual != expected {
        let first = actual
            .iter()
            .zip(&expected)
            .position(|(a, b)| a != b)
            .unwrap_or(actual.len().min(expected.len()));
        return Err(format!(
            "{case}: packed byte {first} differs (actual {}, expected {}, lengths {} and {})",
            actual
                .get(first)
                .map_or_else(|| "<end>".into(), |byte| format!("0x{byte:02x}")),
            expected
                .get(first)
                .map_or_else(|| "<end>".into(), |byte| format!("0x{byte:02x}")),
            actual.len(),
            expected.len(),
        ));
    }
    let required = scheme
        .required_len(width as u16, height as u16)
        .map_err(|_| format!("{case}: framebuffer size overflow"))?;
    let mut storage = vec![0; required];
    let mut framebuffer = Framebuffer::new(&mut storage, width as u16, height as u16, scheme)
        .map_err(|error| format!("{case}: framebuffer: {error:?}"))?;
    for (index, pixel) in pixels.iter().enumerate() {
        framebuffer
            .set_pixel((index % width) as u16, (index / width) as u16, *pixel)
            .map_err(|error| format!("{case}: pixel: {error:?}"))?;
    }
    let mut packed = vec![0; required];
    let written = framebuffer
        .pack_layout(layout, &mut packed)
        .map_err(|error| format!("{case}: layout pack: {error:?}"))?;
    if packed[..written] != expected {
        return Err(format!(
            "{case}: framebuffer/layout output differs from Python bytes"
        ));
    }
    let streamed = scanline_bytes(case, width, height, scheme, layout, pixels.clone())?;
    if streamed != expected {
        return Err(format!("{case}: scanline output differs from pinned bytes"));
    }
    verify_direct_session(case, &expected, scheme == ColorScheme::Mono1Bpp)?;
    verify_pipe_session(
        case,
        width as u16,
        height as u16,
        scheme,
        layout,
        pixels,
        &expected,
    )?;
    Ok(format!(
        "PASS {case} scheme={scheme_id} geometry={width}x{height} bytes={}",
        expected.len()
    ))
}

fn check_dual_fixture(line: &str) -> Result<String, String> {
    let fields: Vec<_> = line.split_whitespace().collect();
    if fields.len() != 7 {
        return Err(format!("malformed dual-plane fixture: {line}"));
    }
    let (case, scheme_id, width, height) = (
        fields[0],
        fields[1]
            .parse::<u8>()
            .map_err(|_| format!("{}: bad scheme", fields[0]))?,
        fields[2]
            .parse::<usize>()
            .map_err(|_| format!("{}: bad width", fields[0]))?,
        fields[3]
            .parse::<usize>()
            .map_err(|_| format!("{}: bad height", fields[0]))?,
    );
    let scheme = ColorScheme::from_display_config(scheme_id)
        .ok_or_else(|| format!("{case}: unsupported scheme"))?;
    let pixels = hex_bytes(fields[4])?;
    let mut expected = hex_bytes(fields[5])?;
    expected.extend(hex_bytes(fields[6])?);
    if pixels.len() != width.checked_mul(height).ok_or("raster size overflow")? {
        return Err(format!("{case}: raster dimensions mismatch"));
    }
    let mut storage = vec![
        0;
        scheme
            .required_len(width as u16, height as u16)
            .map_err(|e| format!("{case}: {e:?}"))?
    ];
    let mut framebuffer = Framebuffer::new(&mut storage, width as u16, height as u16, scheme)
        .map_err(|e| format!("{case}: {e:?}"))?;
    for (i, pixel) in pixels.iter().enumerate() {
        framebuffer
            .set_pixel((i % width) as u16, (i / width) as u16, *pixel)
            .map_err(|e| format!("{case}: {e:?}"))?;
    }
    let mut actual = vec![0; expected.len()];
    let written = framebuffer
        .pack_layout(FrameLayout::default(), &mut actual)
        .map_err(|e| format!("{case}: pack: {e:?}"))?;
    actual.truncate(written);
    if actual != expected {
        let first = actual
            .iter()
            .zip(&expected)
            .position(|(a, b)| a != b)
            .unwrap_or(actual.len().min(expected.len()));
        let plane_len = expected.len() / 2;
        return Err(format!(
            "{case}: framebuffer plane byte {first} (plane {}, offset {}) differs: actual {}, expected {}, lengths {} and {}",
            usize::from(first >= plane_len),
            first % plane_len.max(1),
            actual.get(first).map_or_else(|| "<end>".into(), |b| format!("0x{b:02x}")),
            expected.get(first).map_or_else(|| "<end>".into(), |b| format!("0x{b:02x}")),
            actual.len(), expected.len()
        ));
    }
    if scanline_bytes(
        case,
        width,
        height,
        scheme,
        FrameLayout::default(),
        pixels.clone(),
    )? != expected
    {
        return Err(format!("{case}: scanline plane output mismatch"));
    }
    verify_direct_session(case, &expected, false)?;
    verify_pipe_session(
        case,
        width as u16,
        height as u16,
        scheme,
        FrameLayout::default(),
        pixels,
        &expected,
    )?;
    Ok(format!(
        "PASS {case} scheme={scheme_id} geometry={width}x{height} dual-plane bytes={}",
        expected.len()
    ))
}

fn run_fixtures(jobs: usize) -> Result<usize, String> {
    let text = fs::read_to_string(FIXTURE_PATH)
        .map_err(|error| format!("cannot read {FIXTURE_PATH}: {error}"))?;
    let cases: Vec<_> = text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .collect();
    let dual_text = fs::read_to_string(DUAL_FIXTURE_PATH)
        .map_err(|error| format!("cannot read {DUAL_FIXTURE_PATH}: {error}"))?;
    let dual_cases: Vec<_> = dual_text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .collect();
    let cases: Vec<_> = cases.into_iter().chain(dual_cases).collect();
    if jobs == 0 {
        return Err("--jobs must be greater than zero".into());
    }
    if jobs > MAX_JOBS {
        return Err(format!("--jobs must not exceed {MAX_JOBS}"));
    }
    let next = AtomicUsize::new(0);
    let results = Mutex::new(vec![None; cases.len()]);
    let case_rows = cases.as_slice();
    thread::scope(|scope| {
        for _ in 0..jobs.min(case_rows.len().max(1)) {
            let next = &next;
            let results = &results;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= case_rows.len() {
                    break;
                }
                let result = if case_rows[index].split_whitespace().count() == 7
                    && !case_rows[index].contains('\t')
                {
                    check_dual_fixture(case_rows[index])
                } else {
                    check_fixture(case_rows[index])
                };
                results.lock().unwrap()[index] = Some(result);
            });
        }
    });
    let mut failures = Vec::new();
    for (index, result) in results.into_inner().unwrap().into_iter().enumerate() {
        let case_id = cases[index].split(['\t', ' ']).next().unwrap_or("case");
        match result.expect("worker filled every result slot") {
            Ok(line) => println!("{line}"),
            Err(error) => {
                println!("FAIL {case_id}: {error}");
                failures.push(format!("{case_id}: {error}"));
            }
        }
    }
    if failures.is_empty() {
        Ok(cases.len())
    } else {
        Err(failures.join("\n"))
    }
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn validate_config(
    config: &[u8],
    width: u16,
    height: u16,
    scheme: u8,
    layout: FrameLayout,
    mode: u8,
) -> Result<(), String> {
    let mut storage = ConfigReaderStorage::<512, 8>::new();
    let mut frame = Vec::with_capacity(config.len() + 6);
    frame.extend([wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8]);
    frame.extend(0u16.to_le_bytes());
    frame.extend(
        u16::try_from(config.len())
            .map_err(|_| "config too large")?
            .to_le_bytes(),
    );
    frame.extend(config);
    let mut reader = storage.reader();
    if reader
        .push(&frame)
        .map_err(|e| format!("CONFIG_READ: {e:?}"))?
        != ReadProgress::Complete
    {
        return Err("CONFIG_READ did not complete".into());
    }
    let completed = reader.completed().ok_or("CONFIG_READ produced no config")?;
    let envelope =
        FlexEnvelope::parse_validated(completed).map_err(|e| format!("config envelope: {e:?}"))?;
    let profile =
        ColorProfile::from_flex(&envelope, 0, mode).map_err(|e| format!("profile: {e:?}"))?;
    if profile.width() != width
        || profile.height() != height
        || profile.wire_scheme() != scheme
        || profile.frame_layout() != layout
    {
        return Err(format!(
            "profile mismatch: got {}x{} scheme={} layout={:?}",
            profile.width(),
            profile.height(),
            profile.wire_scheme(),
            profile.frame_layout()
        ));
    }
    Ok(())
}

fn run_batch(path: &str, jobs: usize) -> Result<usize, String> {
    if jobs == 0 || jobs > MAX_JOBS {
        return Err(format!("--jobs must be 1..={MAX_JOBS}"));
    }
    let manifest = fs::read(path).map_err(|e| format!("cannot read manifest {path}: {e}"))?;
    let text = std::str::from_utf8(&manifest).map_err(|e| format!("manifest is not UTF-8: {e}"))?;
    let rows: Vec<_> = text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .collect();
    let manifest_hash = sha256(&manifest);
    let next = AtomicUsize::new(0);
    let results = Mutex::new(vec![None; rows.len()]);
    let row_slice = rows.as_slice();
    let manifest_hash_ref = manifest_hash.as_str();
    thread::scope(|scope| {
        for _ in 0..jobs.min(rows.len().max(1)) {
            let next = &next;
            let results = &results;
            let rows = row_slice;
            let manifest_hash = manifest_hash_ref;
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed); if i >= rows.len() { break; }
                let result = (|| -> Result<String, String> {
                    let f: Vec<_> = rows[i].split_whitespace().collect();
                    if f.len() != 10 { return Err(format!("expected 10 manifest fields, got {}", f.len())); }
                    let (id, fixture_path, fixture_id, config_path) = (f[0], f[1], f[2], f[3]);
                    let width: u16 = f[4].parse().map_err(|_| "bad width")?;
                    let height: u16 = f[5].parse().map_err(|_| "bad height")?;
                    let scheme: u8 = f[6].parse().map_err(|_| "bad scheme")?;
                    let layout_values: Vec<u16> = f[7].split(',').map(|n| n.parse().map_err(|_| "bad layout value")).collect::<Result<_,_>>()?;
                    if layout_values.len()!=7 { return Err("layout requires seven values".into()); }
                    let layout = FrameLayout { frame_split: layout_values[0] as u8, frame_scan: layout_values[1] as u8, part_width: layout_values[2], part_stride: layout_values[3], plane_invert: layout_values[4] as u8, pixel_pack: layout_values[5] as u8, row_order: layout_values[6] as u8, ..FrameLayout::default() };
                    let mode: u8 = f[8].parse().map_err(|_| "bad mode")?;
                    if f[9] != "direct+pipe" { return Err("route must be direct+pipe".into()); }
                    let fixture = fs::read_to_string(fixture_path).map_err(|e| format!("fixture read: {e}"))?;
                    let row = fixture.lines().find(|line| line.split_whitespace().next() == Some(fixture_id)).ok_or("fixture id missing")?;
                    let (pixels, _expected) = if row.contains('\t') {
                        let c: Vec<_> = row.split('\t').collect();
                        if c.len()!=7 { return Err("bad indexed fixture row".into()); }
                        if c[1].parse::<u8>().ok()!=Some(scheme) || c[2].parse::<u16>().ok()!=Some(width) || c[3].parse::<u16>().ok()!=Some(height) { return Err("fixture geometry or scheme mismatch".into()); }
                        if c[4].split(',').filter_map(|v|v.parse::<u16>().ok()).collect::<Vec<_>>() != layout_values { return Err("fixture layout mismatch".into()); }
                        (hex_bytes(c[5])?, hex_bytes(c[6])?)
                    } else {
                        let c: Vec<_> = row.split_whitespace().collect();
                        if c.len()!=7 || c[1].parse::<u8>().ok()!=Some(scheme) || c[2].parse::<u16>().ok()!=Some(width) || c[3].parse::<u16>().ok()!=Some(height) { return Err("dual fixture geometry or scheme mismatch".into()); }
                        if layout != FrameLayout::default() { return Err("dual-plane fixture requires identity layout".into()); }
                        let mut exp=hex_bytes(c[5])?; exp.extend(hex_bytes(c[6])?); (hex_bytes(c[4])?, exp)
                    };
                    let config = fs::read(config_path).map_err(|e| format!("config read: {e}"))?;
                    validate_config(&config,width,height,scheme,layout,mode)?;
                    let envelope = FlexEnvelope::parse_validated(&config).map_err(|e|format!("config: {e:?}"))?;
                    let profile = ColorProfile::from_flex(&envelope,0,mode).map_err(|e|format!("profile: {e:?}"))?;
                    if pixels.iter().any(|&p| profile.pixel_code(p,0).is_none()) { return Err("pixel code invalid for profile".into()); }
                    let outcome = if row.contains('\t') { check_fixture(row) } else { check_dual_fixture(row) };
                    outcome.map_err(|e| format!("image route: {e}"))?;
                    Ok(format!("PASS id={id} manifest_sha256={manifest_hash} fixture_sha256={} config_sha256={} geometry={}x{} scheme={} mode={} layout={:?} route=direct+compressed-pipe auth=plaintext-simulated", sha256(fixture.as_bytes()), sha256(&config),width,height,scheme,mode,layout))
                })();
                results.lock().unwrap()[i]=Some(result);
            });
        }
    });
    let mut failures = Vec::new();
    let mut passed = 0;
    for (i, result) in results.into_inner().unwrap().into_iter().enumerate() {
        match result.expect("worker completed") {
            Ok(line) => {
                println!("{line}");
                passed += 1
            }
            Err(e) => {
                let id = rows[i].split_whitespace().next().unwrap_or("row");
                println!("FAIL id={id}: {e}");
                failures.push(format!("{id}: {e}"));
            }
        }
    }
    if failures.is_empty() {
        Ok(passed)
    } else {
        Err(failures.join("\n"))
    }
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("fixtures") => {
            let jobs = match (args.next().as_deref(), args.next()) {
                (None, None) => 1,
                (Some("--jobs"), Some(value)) if args.next().is_none() => {
                    value.parse().unwrap_or(0)
                }
                _ => {
                    eprintln!("usage: od-demo fixtures [--jobs N]");
                    return ExitCode::from(2);
                }
            };
            match run_fixtures(jobs) {
                Ok(count) => {
                    println!("{count} pinned Python indexed raster fixtures passed");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("FAIL {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("batch") => {
            let first = args.next();
            let (path, jobs) = match first.as_deref() {
                None => (BATCH_PATH.to_owned(), 1),
                Some("--jobs") => match (args.next(), args.next()) {
                    (Some(n), None) => (BATCH_PATH.to_owned(), n.parse().unwrap_or(0)),
                    _ => {
                        eprintln!("usage: od-demo batch [manifest] [--jobs N]");
                        return ExitCode::from(2);
                    }
                },
                Some(path) => match (args.next().as_deref(), args.next()) {
                    (None, None) => (path.to_owned(), 1),
                    (Some("--jobs"), Some(n)) if args.next().is_none() => {
                        (path.to_owned(), n.parse().unwrap_or(0))
                    }
                    _ => {
                        eprintln!("usage: od-demo batch [manifest] [--jobs N]");
                        return ExitCode::from(2);
                    }
                },
            };
            match run_batch(&path, jobs) {
                Ok(n) => {
                    println!("{n} manifest cases passed");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("batch failed:\n{e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("invalid") => match run_batch(INVALID_BATCH_PATH, 1) {
            Err(errors)
                if [
                    "missing_config",
                    "wrong_geometry",
                    "wrong_mode",
                    "invalid_palette",
                    "layout_mismatch",
                ]
                .iter()
                .all(|id| errors.contains(id))
                    && !errors.contains("valid_after_failure") =>
            {
                println!("negative manifest produced the required nonzero aggregate: malformed config, geometry, mode, palette and layout rejected; following valid row passed");
                ExitCode::SUCCESS
            }
            other => {
                eprintln!("negative manifest did not produce expected results: {other:?}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: od-demo fixtures | batch [manifest] [--jobs N] | invalid");
            ExitCode::from(2)
        }
    }
}
