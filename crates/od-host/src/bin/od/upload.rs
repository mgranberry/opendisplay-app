//! `od upload`: render fixtures/patterns/photos and execute scripted, LAN TCP, or BLE uploads.

use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use od_host::auth::VaultAuthTransport;
#[cfg(feature = "ble-btleplug")]
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::MemoryStorage;
use od_host::coordinator::types::{CallerId, CoordinatorConfig, DeviceSnapshot};
#[cfg(feature = "ble-btleplug")]
use od_host::coordinator::types::{RouteCapabilities, RouteKind};
use od_host::coordinator::Coordinator;
use od_host::lan::{SystemAsyncClock, TcpTransport, LAN_MAX_PAYLOAD};
use od_host::report::{
    hex_encode, ClockKind, DiscoveryReportInfo, ReportOutcome, TransportBackend, TransportMetrics,
    UploadAttemptReport,
};
use od_host::scripted::{
    build_scripted_display, drive_with_clock, find_scripted_device, load_named_fixture,
};
use od_host::update::{
    Diff, Display, IndexedFrame, PartialRect, Region, Regions, UpdateError, UpdateKind,
    UpdateOptions, UpdateOutcome,
};
use od_imaging::{ColorScheme, FrameLayout};

use super::cli::{
    emit_report, exit_code_for_error, parse_upload_args, CliTransportChoice, UploadArgs,
    EXIT_CANCELLED, EXIT_OK, EXIT_RUNTIME, EXIT_UNSUPPORTED, EXIT_USAGE,
};
use super::lan_target::{self, CliResolvedLanTarget};
use super::transport::{
    block_on_pair, block_on_single, build_cli_authenticator_for_keys,
    configured_cli_protection_overhead_for_keys, effective_cli_payload, probe_device,
    resolve_transport_choice, select2, ProbeError, Select2,
};
#[cfg(feature = "ble-btleplug")]
use super::transport::{
    build_cli_authenticator, configured_cli_protection_overhead, BleDisconnectGuard,
};
use super::{interrupt, render_only};

struct LoadedFixtures {
    fixture_owned: String,
    is_image_file: bool,
    named_frame: Option<IndexedFrame>,
    before_frame: Option<IndexedFrame>,
    seed_frame: Option<IndexedFrame>,
}

#[allow(clippy::too_many_arguments)]
fn fail_pre_error(
    opts: &UploadArgs,
    transport: TransportBackend,
    clock_kind: ClockKind,
    device: &str,
    fixture: Option<&str>,
    code: u8,
    err_code: &str,
    msg: String,
    discovery: Option<DiscoveryReportInfo>,
) -> u8 {
    eprintln!("error: {msg}");
    if opts.jsonl {
        let mut r = UploadAttemptReport::from_pre_error(
            "od-cli",
            transport,
            clock_kind,
            device,
            fixture.map(str::to_owned),
            opts.refresh_mode,
            err_code,
            msg,
        );
        if let Some(disc) = discovery {
            r = r.with_discovery(disc);
        }
        if err_code == "cancelled" {
            r.outcome = ReportOutcome::Cancelled;
        }
        emit_report(&r, true);
    }
    code
}

fn load_upload_fixtures(opts: &UploadArgs, device_hint: &str) -> Result<LoadedFixtures, u8> {
    let Some(fixture_owned) = opts.fixture.clone() else {
        return Err(fail_pre_error(
            opts,
            opts.transport,
            ClockKind::Simulated,
            device_hint,
            None,
            EXIT_USAGE,
            "missing_fixture",
            "<FIXTURE> argument is required".into(),
            None,
        ));
    };
    if !opts.render_only && opts.device.is_none() {
        return Err(fail_pre_error(
            opts,
            opts.transport,
            ClockKind::Simulated,
            "",
            Some(&fixture_owned),
            EXIT_USAGE,
            "invalid_device",
            "--device <ID> is required".into(),
            None,
        ));
    }

    let is_pattern = is_pattern_spec(&fixture_owned);
    let is_image_file = !is_pattern && std::path::Path::new(&fixture_owned).is_file();
    let named_frame = if is_pattern {
        if let Err(msg) = validate_pattern_spec(&fixture_owned) {
            return Err(fail_pre_error(
                opts,
                opts.transport,
                ClockKind::Simulated,
                device_hint,
                Some(&fixture_owned),
                EXIT_USAGE,
                "unknown_fixture",
                msg,
                None,
            ));
        }
        None
    } else if is_image_file {
        None
    } else {
        match load_named_fixture(&fixture_owned) {
            Ok(f) => Some(f),
            Err(msg) => {
                return Err(fail_pre_error(
                    opts,
                    opts.transport,
                    ClockKind::Simulated,
                    device_hint,
                    Some(&fixture_owned),
                    EXIT_USAGE,
                    "unknown_fixture",
                    msg,
                    None,
                ));
            }
        }
    };

    let before_frame = match opts.before.as_deref() {
        Some(name) => match load_named_fixture(name) {
            Ok(f) => Some(f),
            Err(msg) => {
                return Err(fail_pre_error(
                    opts,
                    opts.transport,
                    ClockKind::Simulated,
                    device_hint,
                    Some(&fixture_owned),
                    EXIT_USAGE,
                    "unknown_before_fixture",
                    msg,
                    None,
                ));
            }
        },
        None => None,
    };

    let seed_frame = match opts.seed.as_deref() {
        Some(name) => match load_named_fixture(name) {
            Ok(f) => Some(f),
            Err(msg) => {
                return Err(fail_pre_error(
                    opts,
                    opts.transport,
                    ClockKind::Simulated,
                    device_hint,
                    Some(&fixture_owned),
                    EXIT_USAGE,
                    "unknown_seed_fixture",
                    msg,
                    None,
                ));
            }
        },
        None => None,
    };

    Ok(LoadedFixtures {
        fixture_owned,
        is_image_file,
        named_frame,
        before_frame,
        seed_frame,
    })
}

pub(crate) fn run(args: &[String]) -> u8 {
    let jsonl_hint = args.iter().any(|a| a == "--jsonl");
    let mut opts = match parse_upload_args(args) {
        Ok(o) => o,
        Err((code, msg)) => {
            eprintln!("error: {msg}");
            if jsonl_hint {
                let r = UploadAttemptReport::from_pre_error(
                    "od-cli",
                    TransportBackend::Scripted,
                    ClockKind::Simulated,
                    "",
                    None,
                    UpdateKind::Full,
                    "invalid_argument",
                    msg,
                );
                emit_report(&r, true);
            }
            return code;
        }
    };

    let device_id = opts.device.clone().unwrap_or_default();
    let fixtures = match load_upload_fixtures(&opts, &device_id) {
        Ok(f) => f,
        Err(code) => return code,
    };
    if opts.render_only {
        return render_only::run_render_only(
            &opts,
            &fixtures.fixture_owned,
            fixtures.named_frame,
            fixtures.is_image_file,
            fixtures.before_frame.as_ref(),
        );
    }

    let choice = if opts.transport_auto {
        CliTransportChoice::Auto
    } else {
        CliTransportChoice::Explicit(opts.transport)
    };
    let pre_resolved_lan = match resolve_transport_choice(choice, &device_id, opts.timeout_ms) {
        Ok((t, lan)) => {
            opts.transport = t;
            lan
        }
        Err(err) => {
            return fail_pre_error(
                &opts,
                TransportBackend::Tcp,
                ClockKind::Hardware,
                &device_id,
                Some(&fixtures.fixture_owned),
                err.exit_code,
                err.error_code,
                err.message,
                None,
            );
        }
    };

    match opts.transport {
        TransportBackend::Scripted => run_upload_scripted(&opts, &device_id, fixtures),
        TransportBackend::Tcp => run_upload_tcp(&opts, &device_id, fixtures, pre_resolved_lan),
        TransportBackend::Ble => run_upload_ble(
            &opts,
            &device_id,
            &fixtures.fixture_owned,
            fixtures.named_frame,
            fixtures.before_frame.as_ref(),
            fixtures.seed_frame.as_ref(),
        ),
    }
}

fn run_upload_scripted(opts: &UploadArgs, device_id: &str, fixtures: LoadedFixtures) -> u8 {
    let fixture_name = fixtures.fixture_owned.as_str();
    let Some(profile) = find_scripted_device(device_id) else {
        return fail_pre_error(
            opts,
            opts.transport,
            ClockKind::Simulated,
            device_id,
            Some(fixture_name),
            EXIT_USAGE,
            "unknown_device",
            format!("unknown scripted device '{device_id}'"),
            None,
        );
    };
    let scheme = if profile.caps.is_1bpp {
        ColorScheme::Mono1Bpp
    } else {
        ColorScheme::BwrDualPlane
    };
    let (frame, photo_preview) = match fixtures.named_frame {
        Some(f) => (f, None),
        None if fixtures.is_image_file => {
            match render_image_file(fixture_name, profile.width, profile.height, scheme, opts) {
                Ok(r) => (r.frame, r.preview_rgb),
                Err((code, err_code, msg)) => {
                    return fail_pre_error(
                        opts,
                        opts.transport,
                        ClockKind::Simulated,
                        device_id,
                        Some(fixture_name),
                        code,
                        err_code,
                        msg,
                        None,
                    );
                }
            }
        }
        None => (
            synthesize_pattern(fixture_name, profile.width, profile.height, scheme)
                .expect("validated pattern"),
            None,
        ),
    };
    if let Some(preview_path) = opts.preview_out.as_deref() {
        if let Err(msg) =
            render_only::write_preview_png(preview_path, &frame, photo_preview.as_deref())
        {
            return fail_pre_error(
                opts,
                opts.transport,
                ClockKind::Simulated,
                device_id,
                Some(fixture_name),
                EXIT_RUNTIME,
                "preview_write_failed",
                msg,
                None,
            );
        }
    }
    let (display, driver, transport, clock) = build_scripted_display(profile, opts.timeout_ms);
    drive_with_clock(driver, &clock, async {
        run_upload_session(
            &display,
            || transport.metrics_snapshot(),
            || transport.reset_attempt_metrics(),
            ClockKind::Simulated,
            opts,
            device_id,
            None,
            fixture_name,
            &frame,
            fixtures.before_frame.as_ref(),
            fixtures.seed_frame.as_ref(),
            None,
            None,
        )
        .await
    })
}

fn run_upload_tcp(
    opts: &UploadArgs,
    device_id: &str,
    fixtures: LoadedFixtures,
    pre_resolved_lan: Option<CliResolvedLanTarget>,
) -> u8 {
    let fixture_name = fixtures.fixture_owned.as_str();
    let lan = match pre_resolved_lan {
        Some(l) => l,
        None => match lan_target::resolve_cli_lan_target(device_id, opts.timeout_ms) {
            Ok(l) => l,
            Err(err) => {
                return fail_pre_error(
                    opts,
                    opts.transport,
                    ClockKind::Hardware,
                    device_id,
                    Some(fixture_name),
                    err.exit_code,
                    err.error_code,
                    err.message,
                    None,
                );
            }
        },
    };
    let clock_kind = lan.clock_kind;
    let lookup_keys = lan.vault_lookup_keys(device_id);
    let max_payload = opts.mtu.unwrap_or(LAN_MAX_PAYLOAD).min(LAN_MAX_PAYLOAD);
    let configured_overhead =
        configured_cli_protection_overhead_for_keys(&lookup_keys, opts.encryption_key.as_ref());
    let effective_payload = match effective_cli_payload(max_payload, configured_overhead) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };
    let upload_timeout_ms = opts.timeout_ms.unwrap_or(10_000);
    let cfg = CoordinatorConfig {
        connect_timeout_ms: upload_timeout_ms,
        refresh_timeout_ms: upload_timeout_ms,
        upload_inactivity_timeout_ms: upload_timeout_ms,
        pipe_req_ack_every: opts
            .pipe_ack_every
            .unwrap_or(CoordinatorConfig::default().pipe_req_ack_every),
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            lan.to_discovery_observation(
                effective_payload,
                fixtures.named_frame.as_ref().map(|f| (f.width, f.height)),
            ),
        )
        .expect("lan discovery");
    let mut clock = SystemAsyncClock::new();
    let mut auth = build_cli_authenticator_for_keys(dev, &lookup_keys, opts.encryption_key);
    let raw_transport = TcpTransport::new(lan.endpoint.clone(), clock.clone())
        .with_connect_timeout(Duration::from_millis(upload_timeout_ms));
    let mut transport =
        VaultAuthTransport::new(raw_transport.clone(), auth.auth_handle(), max_payload);
    let snap = match block_on_single(probe_device(
        &mut coord,
        dev,
        &mut transport,
        &mut clock,
        &mut auth,
        false,
    )) {
        Ok(s) => s,
        Err(ProbeError::Cancelled) => {
            return fail_pre_error(
                opts,
                TransportBackend::Tcp,
                clock_kind,
                device_id,
                Some(fixture_name),
                EXIT_CANCELLED,
                "cancelled",
                "upload cancelled during device probe".into(),
                Some(lan.report_info),
            );
        }
        Err(ProbeError::Failed(msg)) => {
            return fail_pre_error(
                opts,
                TransportBackend::Tcp,
                clock_kind,
                device_id,
                Some(fixture_name),
                EXIT_RUNTIME,
                "probe_failed",
                msg,
                Some(lan.report_info),
            );
        }
    };
    if let Ok(negotiated_payload) =
        effective_cli_payload(max_payload, transport.negotiated_protection_overhead())
    {
        let _ = coord.update_device_max_payload(dev, negotiated_payload);
    }
    let ResolvedUploadFrame {
        frame,
        drive_mode: resolved_drive_mode,
        multipass,
        preview_rgb: photo_preview,
    } = match resolve_upload_frame(fixture_name, fixtures.named_frame, &snap, opts) {
        Ok(f) => f,
        Err((code, err_code, msg)) => {
            return fail_pre_error(
                opts,
                TransportBackend::Tcp,
                clock_kind,
                device_id,
                Some(fixture_name),
                code,
                err_code,
                msg,
                Some(lan.report_info),
            );
        }
    };
    if let Some(preview_path) = opts.preview_out.as_deref() {
        if let Err(msg) =
            render_only::write_preview_png(preview_path, &frame, photo_preview.as_deref())
        {
            return fail_pre_error(
                opts,
                TransportBackend::Tcp,
                clock_kind,
                device_id,
                Some(fixture_name),
                EXIT_RUNTIME,
                "preview_write_failed",
                msg,
                Some(lan.report_info),
            );
        }
    }
    let require_auth = auth.device_requires_auth(dev);
    let (display, mut driver) =
        Display::new(dev, CallerId::new("od-cli"), coord, auth, transport, clock);
    driver.set_require_auth(require_auth);
    block_on_pair(driver.run(), async {
        run_upload_session(
            &display,
            || raw_transport.metrics_snapshot(),
            || raw_transport.reset_attempt_metrics(),
            clock_kind,
            opts,
            device_id,
            Some(&lan.report_info),
            fixture_name,
            &frame,
            fixtures.before_frame.as_ref(),
            fixtures.seed_frame.as_ref(),
            resolved_drive_mode,
            multipass.as_ref(),
        )
        .await
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_upload_session(
    display: &Display,
    get_metrics: impl Fn() -> TransportMetrics,
    reset_metrics: impl Fn(),
    clock_kind: ClockKind,
    opts: &UploadArgs,
    device_id: &str,
    discovery_info: Option<&DiscoveryReportInfo>,
    fixture_name: &str,
    frame: &IndexedFrame,
    before_frame: Option<&IndexedFrame>,
    seed_frame: Option<&IndexedFrame>,
    drive_mode: Option<u8>,
    multipass: Option<&od_host::update::MultipassEncoding>,
) -> u8 {
    let mut seed_run_id = None;
    if let (Some(seed_name), Some(sf)) = (opts.seed.as_deref(), seed_frame) {
        let raw_bytes = sf.pack_full().unwrap_or_default().len();
        let seed_res = execute_interruptible_update(
            display,
            UpdateKind::Full,
            sf,
            UpdateOptions {
                fixture_id: Some(seed_name.to_string()),
                compression: opts.compression,
                establish_baseline: true,
                ..UpdateOptions::default()
            },
        )
        .await;
        let metrics = get_metrics();
        let events = display.events();
        let mut report = UploadAttemptReport::from_update_result(
            "od-cli",
            opts.transport,
            clock_kind,
            device_id,
            Some(seed_name.to_string()),
            None,
            UpdateKind::Full,
            raw_bytes,
            &seed_res,
            &events,
            &metrics,
        );
        if let Some(disc) = discovery_info {
            report = report.with_discovery(disc.clone());
        }
        emit_report(&report, opts.jsonl);
        match seed_res {
            Ok(out) => {
                seed_run_id = Some(out.run_id.0);
                reset_metrics();
            }
            Err(err) => {
                eprintln!("error: seed upload failed: {err}");
                return exit_code_for_error(&err);
            }
        }
    }

    let update_opts = UpdateOptions {
        fixture_id: Some(fixture_name.to_string()),
        compression: opts.compression,
        establish_baseline: opts.establish_baseline,
        drive_mode,
        ..UpdateOptions::default()
    };
    let (raw_bytes, res) = execute_single_update(
        display,
        opts.refresh_mode,
        frame,
        before_frame,
        &opts.regions,
        update_opts,
        multipass,
    )
    .await;

    let metrics = get_metrics();
    let events = display.events();
    let mut report = UploadAttemptReport::from_update_result(
        "od-cli",
        opts.transport,
        clock_kind,
        device_id,
        Some(fixture_name.to_string()),
        seed_run_id,
        opts.refresh_mode,
        raw_bytes,
        &res,
        &events,
        &metrics,
    );
    if let Some(disc) = discovery_info {
        report = report.with_discovery(disc.clone());
    }
    emit_report(&report, opts.jsonl);

    match res {
        Ok(_) => EXIT_OK,
        Err(err) => {
            eprintln!("error: {err}");
            exit_code_for_error(&err)
        }
    }
}

async fn execute_interruptible_update<Src: od_host::update::UpdateSource>(
    display: &Display,
    kind: UpdateKind,
    source: Src,
    update_opts: UpdateOptions,
) -> Result<UpdateOutcome, UpdateError> {
    if interrupt::is_interrupted() {
        return Err(UpdateError::Cancelled);
    }
    let job = display.submit(kind, source, update_opts).await?;
    let mut wait_fut = pin!(display.wait_outcome(job));
    match select2(wait_fut.as_mut(), Some(interrupt::wait_for_interrupt())).await {
        Select2::First(res) => res,
        Select2::Second(()) => {
            let _ = display.cancel(job).await;
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let timeout_fut = std::future::poll_fn(|_cx| {
                if std::time::Instant::now() >= deadline {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            match select2(wait_fut.as_mut(), Some(timeout_fut)).await {
                Select2::First(res) => res,
                Select2::Second(()) => Err(UpdateError::Cancelled),
            }
        }
    }
}

async fn execute_single_update(
    display: &Display,
    kind: UpdateKind,
    frame: &IndexedFrame,
    before_frame: Option<&IndexedFrame>,
    regions: &[PartialRect],
    update_opts: UpdateOptions,
    multipass: Option<&od_host::update::MultipassEncoding>,
) -> (usize, Result<UpdateOutcome, UpdateError>) {
    if let Some(before) = before_frame {
        return match Diff::between(before, frame) {
            Ok(diff) => {
                let raw = frame.pack_full().unwrap_or_default().len();
                (
                    raw,
                    execute_interruptible_update(display, kind, diff, update_opts).await,
                )
            }
            Err(err) => (0, Err(err)),
        };
    }
    if regions.len() == 1 {
        return match Region::new(regions[0], frame) {
            Ok(reg) => {
                let raw = frame
                    .pack_partial_1bpp(regions[0])
                    .unwrap_or_default()
                    .len();
                (
                    raw,
                    execute_interruptible_update(display, kind, reg, update_opts).await,
                )
            }
            Err(err) => (0, Err(err)),
        };
    }
    if regions.len() > 1 {
        return match Regions::new(regions, frame) {
            Ok(regs) => {
                let raw = frame.pack_full().unwrap_or_default().len();
                (
                    raw,
                    execute_interruptible_update(display, kind, regs, update_opts).await,
                )
            }
            Err(err) => (0, Err(err)),
        };
    }
    if let Some(encoding) = multipass {
        let mp = od_host::update::MultipassFrame {
            frame: frame.clone(),
            encoding: encoding.clone(),
        };
        let raw = mp.pack_full().unwrap_or_default().len();
        return (
            raw,
            execute_interruptible_update(display, kind, mp, update_opts).await,
        );
    }
    let raw = frame.pack_full().unwrap_or_default().len();
    (
        raw,
        execute_interruptible_update(display, kind, frame, update_opts).await,
    )
}

pub(crate) fn is_pattern_spec(spec: &str) -> bool {
    spec.starts_with("pattern:")
}

fn validate_pattern_spec(spec: &str) -> Result<(), String> {
    match spec {
        "pattern:checker"
        | "pattern:stripes"
        | "pattern:bars"
        | "pattern:solid"
        | "pattern:orientation" => Ok(()),
        other => Err(format!(
            "unknown pattern '{other}' (expected pattern:checker, pattern:stripes, pattern:bars, pattern:solid, or pattern:orientation)"
        )),
    }
}

fn draw_rect(pixels: &mut [u8], dims: (usize, usize), rect: [usize; 4], val: u8) {
    let (w, h) = dims;
    let [x0, y0, x1, y1] = rect;
    for y in y0..y1.min(h) {
        let row = y * w;
        for x in x0..x1.min(w) {
            pixels[row + x] = val;
        }
    }
}

fn draw_orientation_pattern(pixels: &mut [u8], w: usize, h: usize, fg: u8, bg: u8) {
    pixels.fill(bg);
    let border = (w.min(h) / 100).max(2);
    draw_rect(pixels, (w, h), [0, 0, w, border], fg);
    draw_rect(pixels, (w, h), [0, h.saturating_sub(border), w, h], fg);
    draw_rect(pixels, (w, h), [0, 0, border, h], fg);
    draw_rect(pixels, (w, h), [w.saturating_sub(border), 0, w, h], fg);

    let scale = (w.min(h) / 60).max(1);
    let glyph = |ch: char| -> [u8; 7] {
        match ch {
            'T' => [
                0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
            ],
            'L' => [
                0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
            ],
            'R' => [
                0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
            ],
            'B' => [
                0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
            ],
            'O' => [
                0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
            ],
            'D' => [
                0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
            ],
            _ => [0; 7],
        }
    };
    let mut draw_text = |x: usize, y: usize, text: &str| {
        for (ci, ch) in text.chars().enumerate() {
            let gx = x + ci * 6 * scale;
            for (ry, row_bits) in glyph(ch).into_iter().enumerate() {
                for rx in 0..5 {
                    if (row_bits >> (4 - rx)) & 1 != 0 {
                        draw_rect(
                            pixels,
                            (w, h),
                            [
                                gx + rx * scale,
                                y + ry * scale,
                                gx + (rx + 1) * scale,
                                y + (ry + 1) * scale,
                            ],
                            fg,
                        );
                    }
                }
            }
        }
    };

    let pad = border * 3;
    let label_w = 11 * scale;
    let label_h = 7 * scale;
    draw_text(pad, pad, "TL");
    draw_text(w.saturating_sub(pad + label_w), pad, "TR");
    draw_text(pad, h.saturating_sub(pad + label_h), "BL");
    draw_text(
        w.saturating_sub(pad + label_w),
        h.saturating_sub(pad + label_h),
        "BR",
    );
    draw_text(
        w.saturating_sub(label_w) / 2,
        h.saturating_sub(label_h) / 2,
        "OD",
    );
    // Asymmetric solid black square near TL so orientation/mirroring is unmistakable.
    let sq = 6 * scale;
    draw_rect(
        pixels,
        (w, h),
        [pad + label_w + pad, pad, pad + label_w + pad + sq, pad + sq],
        fg,
    );
}

pub(crate) fn synthesize_pattern(
    spec: &str,
    width: u16,
    height: u16,
    scheme: ColorScheme,
) -> Result<IndexedFrame, String> {
    validate_pattern_spec(spec)?;
    if width == 0 || height == 0 {
        return Err("cannot synthesize pattern for 0x0 panel".into());
    }
    let palette: &[u8] = match scheme {
        ColorScheme::Mono1Bpp => &[0, 1],
        ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane => &[0, 1, 2],
        ColorScheme::Bwry2Bpp => &[0, 1, 2, 3],
        ColorScheme::Spectra6Nibble => &[0, 1, 2, 3, 4, 5],
        ColorScheme::Gray4Bpp2 => &[0, 1, 2, 3],
        ColorScheme::Gray16Bpp4 => &[0, 4, 8, 12, 15],
        ColorScheme::SevenColor => &[0, 1, 2, 3, 4, 5, 6],
    };
    let w = width as usize;
    let h = height as usize;
    let mut pixels = vec![0u8; w * h];
    if spec == "pattern:orientation" {
        draw_orientation_pattern(&mut pixels, w, h, palette[0], palette[1]);
    } else {
        for y in 0..h {
            for x in 0..w {
                let val = match spec {
                    "pattern:checker" => palette[((x / 8) + (y / 8)) % 2],
                    "pattern:stripes" => palette[(y / 8) % 2],
                    "pattern:bars" => palette[(x * palette.len() / w) % palette.len()],
                    "pattern:solid" => palette[1],
                    _ => palette[0],
                };
                pixels[y * w + x] = val;
            }
        }
    }
    Ok(IndexedFrame {
        width,
        height,
        scheme,
        layout: FrameLayout::default(),
        pixels,
    })
}

fn resolve_drive_mode(
    spec: &str,
    modes: &[od_host::coordinator::types::DriveModeSummary],
) -> Result<(u8, u8), String> {
    if modes.is_empty() {
        return Err(format!(
            "device did not advertise any Flex DisplayMode entries for --drive-mode '{spec}'"
        ));
    }
    if let Ok(idx) = spec.parse::<u8>() {
        if let Some(m) = modes.iter().find(|m| m.mode_index == idx) {
            return Ok((m.mode_index, m.color_scheme));
        }
    }
    if let Some(m) = modes.iter().find(|m| m.name.eq_ignore_ascii_case(spec)) {
        return Ok((m.mode_index, m.color_scheme));
    }
    let avail = modes
        .iter()
        .map(|m| format!("{}:{}", m.mode_index, m.name))
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "unknown drive mode '{spec}'; available modes: [{avail}]"
    ))
}

struct ResolvedUploadFrame {
    frame: IndexedFrame,
    drive_mode: Option<u8>,
    multipass: Option<od_host::update::MultipassEncoding>,
    preview_rgb: Option<Vec<u8>>,
}

fn resolve_upload_frame(
    fixture_name: &str,
    named_frame: Option<IndexedFrame>,
    snap: &DeviceSnapshot,
    opts: &UploadArgs,
) -> Result<ResolvedUploadFrame, (u8, &'static str, String)> {
    let resolved_drive = match opts.drive_mode.as_deref() {
        Some(spec) => Some(
            resolve_drive_mode(spec, &snap.drive_modes)
                .map_err(|e| (EXIT_USAGE, "invalid_drive_mode", e))?,
        ),
        None => None,
    };
    let multipass = resolved_drive
        .and_then(|(idx, _)| od_host::update::MultipassEncoding::from_snapshot(snap, idx))
        .map(|(_, enc)| enc);
    if let Some(f) = named_frame {
        return Ok(ResolvedUploadFrame {
            frame: f,
            drive_mode: resolved_drive.map(|(idx, _)| idx),
            multipass,
            preview_rgb: None,
        });
    }
    let (w, h) = snap.panel.ok_or_else(|| {
        (
            EXIT_RUNTIME,
            "panel_unknown",
            "device did not report panel dimensions in ReadIdent/ReadConfig".to_string(),
        )
    })?;
    let scheme = resolved_drive
        .and_then(|(idx, _)| {
            od_host::update::MultipassEncoding::from_snapshot(snap, idx).map(|(s, _)| s)
        })
        .or_else(|| resolved_drive.and_then(|(_, cs)| ColorScheme::from_display_config(cs)))
        .or_else(|| {
            snap.drive_capabilities
                .and_then(|d| ColorScheme::from_display_config(d.color_scheme()))
        })
        .unwrap_or(if snap.transfer_capabilities.is_1bpp {
            ColorScheme::Mono1Bpp
        } else {
            ColorScheme::BwrDualPlane
        });
    if is_pattern_spec(fixture_name) {
        let frame = synthesize_pattern(fixture_name, w, h, scheme)
            .map_err(|e| (EXIT_USAGE, "invalid_pattern", e))?;
        Ok(ResolvedUploadFrame {
            frame,
            drive_mode: resolved_drive.map(|(idx, _)| idx),
            multipass,
            preview_rgb: None,
        })
    } else {
        let rendered = render_image_file(fixture_name, w, h, scheme, opts)?;
        Ok(ResolvedUploadFrame {
            frame: rendered.frame,
            drive_mode: resolved_drive.map(|(idx, _)| idx),
            multipass,
            preview_rgb: rendered.preview_rgb,
        })
    }
}

#[cfg(feature = "photo-decode")]
pub(crate) fn render_image_file(
    path_str: &str,
    width: u16,
    height: u16,
    scheme: ColorScheme,
    opts: &UploadArgs,
) -> Result<render_only::PreparedPhotoRender, (u8, &'static str, String)> {
    use od_photo::{
        dither_image_file_with, DecodeLimits, DisplayPalette, DitherAlgorithm, FitMode,
        RenderSettings, Rotation, SourceTransform,
    };

    let algorithm = opts
        .dither
        .parse::<DitherAlgorithm>()
        .map_err(|e| (EXIT_USAGE, "invalid_dither", e.to_string()))?;
    let fit = opts
        .fit
        .parse::<FitMode>()
        .map_err(|e| (EXIT_USAGE, "invalid_fit", e.to_string()))?;
    let user_rotation = opts
        .rotate
        .parse::<Rotation>()
        .map_err(|e| (EXIT_USAGE, "invalid_rotate", e.to_string()))?;
    let palette = match opts.palette.as_deref() {
        Some(spec) if std::path::Path::new(spec).is_file() => {
            let json = std::fs::read_to_string(spec).map_err(|e| {
                (
                    EXIT_USAGE,
                    "invalid_palette",
                    format!("failed to read palette '{spec}': {e}"),
                )
            })?;
            DisplayPalette::from_json(spec, scheme, &json).map_err(|e| match e {
                od_photo::PhotoError::IncompatiblePalette { .. } => {
                    (EXIT_UNSUPPORTED, "incompatible_palette", e.to_string())
                }
                other => (EXIT_USAGE, "invalid_palette", other.to_string()),
            })?
        }
        Some(name) => {
            let pal = DisplayPalette::builtin_by_name(name)
                .map_err(|e| (EXIT_USAGE, "invalid_palette", e.to_string()))?;
            if pal.provenance().scheme != scheme {
                return Err((
                    EXIT_UNSUPPORTED,
                    "incompatible_palette",
                    format!(
                        "builtin palette '{name}' targets {:?}, which is incompatible with target panel scheme {scheme:?}",
                        pal.provenance().scheme
                    ),
                ));
            }
            pal
        }
        None => DisplayPalette::builtin(scheme)
            .map_err(|e| (EXIT_USAGE, "invalid_palette", e.to_string()))?,
    };
    let mut settings = RenderSettings {
        algorithm,
        auto_contrast: opts.auto_contrast,
        refine_dithering: opts.refine,
        ..Default::default()
    };
    if let Some(c) = opts.contrast {
        settings.contrast = c;
    }
    if let Some(e) = opts.exposure {
        settings.exposure = e;
    }
    if let Some(s) = opts.saturation {
        settings.saturation = s;
    }
    if let Some(t) = opts.tone {
        settings.tone = t;
    }
    let transform = SourceTransform {
        user_rotation,
        fit,
        ..SourceTransform::default()
    };
    let (_norm, result) = dither_image_file_with(
        std::path::Path::new(path_str),
        width,
        height,
        transform,
        DecodeLimits::default(),
        &palette,
        &settings,
    )
    .map_err(|e| (EXIT_USAGE, "image_decode_failed", e.to_string()))?;
    let _ = hex_encode;
    Ok(render_only::PreparedPhotoRender {
        frame: IndexedFrame {
            width,
            height,
            scheme,
            layout: FrameLayout::default(),
            pixels: result.canonical_pixels,
        },
        palette_id: result.palette_id,
        palette_sha256: Some(hex_encode(&result.palette_sha256)),
        preview_rgb: Some(result.preview_rgb),
        fingerprint_hex: Some(hex_encode(&result.fingerprint)),
    })
}

#[cfg(not(feature = "photo-decode"))]
pub(crate) fn render_image_file(
    path_str: &str,
    _width: u16,
    _height: u16,
    _scheme: ColorScheme,
    _opts: &UploadArgs,
) -> Result<render_only::PreparedPhotoRender, (u8, &'static str, String)> {
    let _ = hex_encode;
    Err((
        EXIT_UNSUPPORTED,
        "unsupported_feature",
        format!(
            "cannot decode image file '{path_str}': od-host built without 'photo-decode' feature"
        ),
    ))
}

#[cfg(feature = "ble-btleplug")]
fn run_upload_ble(
    opts: &UploadArgs,
    device_id: &str,
    fixture_name: &str,
    named_frame: Option<IndexedFrame>,
    before_frame: Option<&IndexedFrame>,
    seed_frame: Option<&IndexedFrame>,
) -> u8 {
    let mut clock = SystemAsyncClock::new();
    let timeout_ms = opts.timeout_ms.unwrap_or(30_000);
    let max_payload = opts.mtu.unwrap_or(244);
    let raw_transport = match od_host::ble::btleplug_backend::BtleplugTransport::new(
        device_id,
        opts.adapter.clone(),
        timeout_ms,
        max_payload,
        clock.clone(),
    ) {
        Ok(t) => t,
        Err(msg) => {
            return fail_pre_error(
                opts,
                TransportBackend::Ble,
                ClockKind::Hardware,
                device_id,
                Some(fixture_name),
                EXIT_RUNTIME,
                "ble_init_failed",
                msg,
                None,
            );
        }
    };
    let _ble_guard = BleDisconnectGuard(raw_transport.clone());
    let raw_payload = raw_transport.max_payload();
    let effective_payload = match effective_cli_payload(
        raw_payload,
        configured_cli_protection_overhead(device_id, opts.encryption_key.as_ref()),
    ) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };
    let cfg = CoordinatorConfig {
        connect_timeout_ms: timeout_ms,
        refresh_timeout_ms: timeout_ms,
        upload_inactivity_timeout_ms: timeout_ms,
        pipe_req_ack_every: opts
            .pipe_ack_every
            .unwrap_or(CoordinatorConfig::default().pipe_req_ack_every),
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: device_id.to_string(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: effective_payload,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some(device_id.to_string()),
                hardware_key: Some(HardwareKey::Serial(device_id.to_string())),
                target_hint: None,
                panel_hint: named_frame.as_ref().map(|f| (f.width, f.height)),
                payload: DiscoveryPayload::None,
            },
        )
        .expect("ble discovery");

    let mut auth = build_cli_authenticator(dev, device_id, opts.encryption_key);
    let mut transport =
        VaultAuthTransport::new(raw_transport.clone(), auth.auth_handle(), raw_payload);
    let snap = match block_on_single(probe_device(
        &mut coord,
        dev,
        &mut transport,
        &mut clock,
        &mut auth,
        false,
    )) {
        Ok(s) => s,
        Err(ProbeError::Cancelled) => {
            raw_transport.disconnect_blocking();
            return fail_pre_error(
                opts,
                TransportBackend::Ble,
                ClockKind::Hardware,
                device_id,
                Some(fixture_name),
                EXIT_CANCELLED,
                "cancelled",
                "upload cancelled during device probe".into(),
                None,
            );
        }
        Err(ProbeError::Failed(msg)) => {
            raw_transport.disconnect_blocking();
            return fail_pre_error(
                opts,
                TransportBackend::Ble,
                ClockKind::Hardware,
                device_id,
                Some(fixture_name),
                EXIT_RUNTIME,
                "probe_failed",
                msg,
                None,
            );
        }
    };
    if let Ok(negotiated_payload) =
        effective_cli_payload(raw_payload, transport.negotiated_protection_overhead())
    {
        let _ = coord.update_device_max_payload(dev, negotiated_payload);
    }
    let ResolvedUploadFrame {
        frame,
        drive_mode: resolved_drive_mode,
        multipass,
        preview_rgb: photo_preview,
    } = match resolve_upload_frame(fixture_name, named_frame, &snap, opts) {
        Ok(f) => f,
        Err((code, err_code, msg)) => {
            raw_transport.disconnect_blocking();
            return fail_pre_error(
                opts,
                TransportBackend::Ble,
                ClockKind::Hardware,
                device_id,
                Some(fixture_name),
                code,
                err_code,
                msg,
                None,
            );
        }
    };
    if let Some(preview_path) = opts.preview_out.as_deref() {
        if let Err(msg) =
            render_only::write_preview_png(preview_path, &frame, photo_preview.as_deref())
        {
            raw_transport.disconnect_blocking();
            return fail_pre_error(
                opts,
                TransportBackend::Ble,
                ClockKind::Hardware,
                device_id,
                Some(fixture_name),
                EXIT_RUNTIME,
                "preview_write_failed",
                msg,
                None,
            );
        }
    }

    raw_transport.reset_attempt_metrics();
    let require_auth = auth.device_requires_auth(dev);
    let (display, mut driver) =
        Display::new(dev, CallerId::new("od-cli"), coord, auth, transport, clock);
    driver.set_require_auth(require_auth);
    let code = block_on_pair(driver.run(), async {
        run_upload_session(
            &display,
            || raw_transport.metrics_snapshot(),
            || raw_transport.reset_attempt_metrics(),
            ClockKind::Hardware,
            opts,
            device_id,
            None,
            fixture_name,
            &frame,
            before_frame,
            seed_frame,
            resolved_drive_mode,
            multipass.as_ref(),
        )
        .await
    });
    raw_transport.disconnect_blocking();
    code
}

#[cfg(not(feature = "ble-btleplug"))]
fn run_upload_ble(
    opts: &UploadArgs,
    device_id: &str,
    fixture_name: &str,
    _named_frame: Option<IndexedFrame>,
    _before_frame: Option<&IndexedFrame>,
    _seed_frame: Option<&IndexedFrame>,
) -> u8 {
    fail_pre_error(
        opts,
        TransportBackend::Ble,
        ClockKind::Hardware,
        device_id,
        Some(fixture_name),
        EXIT_UNSUPPORTED,
        "unsupported_transport",
        "BLE transport requires building od with --features ble-btleplug".into(),
        None,
    )
}
