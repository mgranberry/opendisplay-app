//! OD-43 + OD-32: Native LAN discovery (`_opendisplay._tcp.local.`) and
//! framed TCP probe/upload bridge over `od_host::lan`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CallerPermissions, DeviceId, DeviceSnapshot, FailureReason, JobSpec, ResultLookup,
    RouteCapabilities, RouteKind, RouteSelection, TerminalOutcome, TimeoutPhase,
};
use od_host::coordinator::Coordinator;
use od_host::lan::{
    discover_mdns_once, discover_mdns_udp_once, SystemAsyncClock, TcpTransport, UdpTransport,
    LAN_MAX_PAYLOAD, UDP_THREAD_MAX_PAYLOAD,
};
use od_host::update::{
    AsyncClock, AsyncTransport, Diff, Display, IndexedFrame, UpdateError, UpdateEventKind,
    UpdateKind, UpdateOptions,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_photo::{
    dither_image_bytes, DecodeLimits, DitherAlgorithm, FitMode, Rotation, SourceTransform,
};

use crate::api::resolve_render_settings;
use crate::ble::{
    build_probed_tag_config, device_cache, plan_bridge_upload, remap_gray4_pixels,
    resolve_device_palette, resolve_probed_scheme, resolve_upload_scheme_and_mode,
    BridgeUploadPlan, ProbedDisplayConfig, TransferSessionReport, BLE_TIMEOUT_BUDGET,
};
use crate::lease::check_or_acquire_route_lease;
use crate::progress::{upload_progress_phase, JobProgressGuard, UPLOAD_PROGRESS_START};

enum Select2<A, B> {
    First(A),
    Second(B),
}

async fn select2<A, B>(
    a: impl Future<Output = A>,
    b: Option<impl Future<Output = B>>,
) -> Select2<A, B> {
    let mut a = Box::pin(a);
    let mut b = b.map(Box::pin);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(v) = a.as_mut().poll(cx) {
            return Poll::Ready(Select2::First(v));
        }
        if let Some(b_fut) = b.as_mut() {
            if let Poll::Ready(v) = b_fut.as_mut().poll(cx) {
                return Poll::Ready(Select2::Second(v));
            }
        }
        Poll::Pending
    })
    .await
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanDiscoveredTag {
    pub device_key: String,
    pub instance_name: String,
    pub host: String,
    pub port: u16,
    pub mac: String,
    pub tls: bool,
    pub has_msd: bool,
    pub battery_mv: Option<u16>,
    pub temperature_c: Option<i8>,
    pub supports_udp: bool,
}

#[derive(Clone, Debug)]
pub struct LanUploadRequest {
    pub job_id: u64,
    pub host: String,
    pub port: u16,
    pub device_key: String,
    pub encoded_image: Vec<u8>,
    pub width: u16,
    pub height: u16,
    pub color_scheme_wire: u8,
    pub drive_mode: Option<u8>,
    pub rotation_deg: u16,
    pub fit_mode: String,
    pub contrast: f64,
    pub auto_contrast: bool,
    pub algorithm: String,
    pub refresh_mode: String,
    pub use_udp: bool,
}

#[derive(Clone)]
enum LanTransport {
    Tcp(TcpTransport),
    Udp(UdpTransport),
}

impl LanTransport {
    fn new(endpoint: &str, clock: SystemAsyncClock, use_udp: bool) -> Self {
        if use_udp {
            Self::Udp(UdpTransport::new(endpoint, clock))
        } else {
            Self::Tcp(TcpTransport::new(endpoint, clock))
        }
    }
}

impl AsyncTransport for LanTransport {
    async fn dispatch(
        &mut self,
        effects: Vec<od_host::coordinator::types::CoordinatorEffect>,
        now_ms: u64,
    ) {
        match self {
            Self::Tcp(t) => t.dispatch(effects, now_ms).await,
            Self::Udp(u) => u.dispatch(effects, now_ms).await,
        }
    }

    async fn next_event(&mut self) -> Option<od_host::coordinator::types::CoordinatorEvent> {
        match self {
            Self::Tcp(t) => t.next_event().await,
            Self::Udp(u) => u.next_event().await,
        }
    }
}

/// Thread (802.15.4 / 6LoWPAN) TCP payload cap chosen from live Bedroom Mono
/// sweeps: 1024 B Direct completed 20% faster than 4094 B Direct (8.0s vs 10.0s
/// for 48 KB incompressible noise) with smoother per-chunk progress updates.
const THREAD_TCP_MAX_PAYLOAD: usize = 1024;

fn effective_lan_max_payload(host: &str, use_udp: bool) -> usize {
    if use_udp {
        return UDP_THREAD_MAX_PAYLOAD;
    }
    let lower = host.trim().to_ascii_lowercase();
    let unbracketed = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&lower);
    let is_thread_ula = unbracketed.starts_with("fd") || unbracketed.starts_with("fc");
    if is_thread_ula || unbracketed.starts_with("od-") {
        THREAD_TCP_MAX_PAYLOAD.min(LAN_MAX_PAYLOAD)
    } else {
        LAN_MAX_PAYLOAD
    }
}

fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

pub fn lan_discover_tags(timeout_ms: u64) -> Result<Vec<LanDiscoveredTag>, String> {
    let clamped = timeout_ms.clamp(250, 10_000);
    let records =
        discover_mdns_once(clamped).map_err(|e| format!("LAN mDNS discovery failed: {e}"))?;
    let udp_timeout = (clamped / 2).clamp(250, 1_500);
    let udp_macs: std::collections::HashSet<[u8; 6]> = discover_mdns_udp_once(udp_timeout)
        .unwrap_or_default()
        .into_iter()
        .map(|rec| rec.mac)
        .collect();
    Ok(records
        .into_iter()
        .map(|rec| {
            let mac_str = format_mac(rec.mac);
            let supports_udp = rec.supports_udp || udp_macs.contains(&rec.mac);
            let (has_msd, battery_mv, temperature_c) = match rec.msd {
                Some(msd) => {
                    let temp_c = (msd.temperature_half_c / 2)
                        .clamp(i16::from(i8::MIN), i16::from(i8::MAX))
                        as i8;
                    (true, Some(msd.battery_mv), Some(temp_c))
                }
                None => (false, None, None),
            };
            LanDiscoveredTag {
                device_key: format!("lan:{mac_str}"),
                instance_name: rec.instance_name,
                host: rec.host,
                port: rec.port,
                mac: mac_str,
                tls: rec.tls,
                has_msd,
                battery_mv,
                temperature_c,
                supports_udp,
            }
        })
        .collect())
}

fn block_on_cancellable<F: Future>(fut: F, cancel_flag: &AtomicBool) -> Result<F::Output, String> {
    let mut pinned: Pin<Box<F>> = Box::pin(fut);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err("cancelled".to_owned());
        }
        if let Poll::Ready(out) = pinned.as_mut().poll(&mut cx) {
            return Ok(out);
        }
        thread::sleep(Duration::from_millis(2));
    }
}

enum LanProbeState {
    Probed {
        snap: Box<DeviceSnapshot>,
        config_read_ok: bool,
    },
    FastPath {
        panel_w: u16,
        panel_h: u16,
    },
}

struct ConnectedLanSession {
    coord: Coordinator<MemoryStorage>,
    dev: DeviceId,
    transport: LanTransport,
    clock: SystemAsyncClock,
    probe_state: LanProbeState,
}

fn block_on_pair<D: Future, F: Future>(
    driver_fut: D,
    client_fut: F,
    cancel_flag: &AtomicBool,
    mut on_tick: impl FnMut(),
) -> Result<F::Output, String> {
    let mut drv = Box::pin(driver_fut);
    let mut cli = Box::pin(client_fut);
    let mut cx = Context::from_waker(Waker::noop());
    let mut drv_done = false;
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err("cancelled".to_owned());
        }
        if let Poll::Ready(out) = cli.as_mut().poll(&mut cx) {
            on_tick();
            return Ok(out);
        }
        if !drv_done && drv.as_mut().poll(&mut cx).is_ready() {
            drv_done = true;
        }
        on_tick();
        if let Poll::Ready(out) = cli.as_mut().poll(&mut cx) {
            return Ok(out);
        }
        if drv_done {
            return Err("LAN transport driver exited unexpectedly".to_owned());
        }
        thread::sleep(Duration::from_millis(2));
    }
}

async fn run_lan_probe_phase(
    host: &str,
    port: u16,
    device_key: &str,
    panel_hint: Option<(u16, u16)>,
    use_udp: bool,
    cancel_flag: &AtomicBool,
) -> Result<ConnectedLanSession, String> {
    let endpoint = format!("{host}:{port}");
    let mut clock = SystemAsyncClock::new();
    let cfg = BLE_TIMEOUT_BUDGET.coordinator_config();
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            clock.now_ms(),
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: host.to_owned(),
                    port,
                },
                route_caps: RouteCapabilities {
                    max_payload: effective_lan_max_payload(host, use_udp),
                    supports_encryption: false,
                    ..RouteCapabilities::default()
                },
                display_name: Some(device_key.to_owned()),
                hardware_key: Some(HardwareKey::Serial(device_key.to_owned())),
                target_hint: None,
                panel_hint,
                payload: DiscoveryPayload::None,
            },
        )
        .map_err(|e| format!("LAN discovery failed: {e:?}"))?;

    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("od-bridge-lan");
    let ident_job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .map_err(|e| format!("ReadIdent submit failed: {e:?}"))?;
    let cfg_job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .map_err(|e| format!("ReadConfig submit failed: {e:?}"))?;

    let mut transport = LanTransport::new(&endpoint, clock.clone(), use_udp);
    let mut ident_done: Option<TerminalOutcome> = None;
    let mut cfg_done: Option<TerminalOutcome> = None;

    let mut pending_event: Option<od_host::coordinator::CoordinatorEvent> = None;
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err("cancelled".to_owned());
        }
        let now_ms = clock.now_ms();
        let turn = coord.step_turn(now_ms, pending_event.take(), &mut auth);
        let eff = turn.effects.into_vec();
        if !eff.is_empty() {
            transport.dispatch(eff, now_ms).await;
        }
        if ident_done.is_none() {
            if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, &caller, ident_job) {
                let connect_failed = matches!(
                    out,
                    TerminalOutcome::TimedOut {
                        phase: TimeoutPhase::Connect,
                        ..
                    } | TerminalOutcome::Failed {
                        reason: FailureReason::Transport(_),
                        ..
                    }
                );
                if connect_failed {
                    let _ = coord.cancel_job(now_ms, &caller, cfg_job);
                    return Err(format!("LAN connect failed: {out:?}"));
                }
                ident_done = Some(out);
            }
        }
        if cfg_done.is_none() {
            if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, &caller, cfg_job) {
                cfg_done = Some(out);
            }
        }
        if ident_done.is_some() && cfg_done.is_some() {
            break;
        }
        let sleep_fut = match turn.next_wake {
            od_host::coordinator::WakePlan::Ready => continue,
            od_host::coordinator::WakePlan::WaitUntil(d) => Some(clock.sleep_until(d)),
            od_host::coordinator::WakePlan::Parked => None,
        };
        match select2(transport.next_event(), sleep_fut).await {
            Select2::First(Some(ev)) => {
                pending_event = Some(ev);
            }
            Select2::First(None) => return Err("LAN transport closed during probe".to_owned()),
            Select2::Second(()) => {}
        }
    }

    let snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .ok_or_else(|| "probed LAN device missing from coordinator".to_owned())?;
    let config_read_ok = matches!(cfg_done, Some(TerminalOutcome::Completed(_)));
    Ok(ConnectedLanSession {
        coord,
        dev,
        transport,
        clock,
        probe_state: LanProbeState::Probed {
            snap: Box::new(snap),
            config_read_ok,
        },
    })
}

pub fn lan_probe_tag(
    job_id: u64,
    host: String,
    port: u16,
    device_key: String,
    cancel_flag: Arc<AtomicBool>,
) -> Result<ProbedDisplayConfig, String> {
    let _lease = check_or_acquire_route_lease(&device_key, job_id, "lan")?;
    let session = block_on_cancellable(
        run_lan_probe_phase(&host, port, &device_key, None, false, &cancel_flag),
        &cancel_flag,
    )??;
    let LanProbeState::Probed {
        snap,
        config_read_ok,
    } = session.probe_state
    else {
        return Err("probe did not produce probed state".to_owned());
    };

    let (panel_w, panel_h) = snap.panel.unwrap_or((0, 0));
    let probed_scheme = resolve_probed_scheme(&snap, 0xFF);
    let probed_cfg = build_probed_tag_config(
        &device_key,
        config_read_ok,
        panel_w,
        panel_h,
        probed_scheme,
        &snap,
    );

    if panel_w > 0 && panel_h > 0 {
        let palette = resolve_device_palette(&device_key, probed_scheme, None, &snap.calibrations)?;
        let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache
            .known_panels
            .insert(device_key.clone(), (panel_w, panel_h, probed_scheme));
        cache
            .known_palettes
            .insert((device_key.clone(), probed_scheme as u8, None), palette);
        cache
            .known_configs
            .insert(device_key.clone(), probed_cfg.clone());
        if config_read_ok {
            cache
                .known_snapshots
                .insert(device_key, snap.as_ref().clone());
        }
    }

    Ok(probed_cfg)
}

pub fn lan_run_upload_session(
    req: LanUploadRequest,
    cancel_flag: Arc<AtomicBool>,
) -> Result<TransferSessionReport, String> {
    let _lease = check_or_acquire_route_lease(&req.device_key, req.job_id, "lan")?;
    let started = Instant::now();
    let mut progress = JobProgressGuard::new(
        req.job_id,
        started,
        req.width,
        req.height,
        req.color_scheme_wire,
    );
    progress.emit("connecting", 0.08, 0, 0, 0);

    let panel_hint = (req.width > 0 && req.height > 0).then_some((req.width, req.height));
    let mut session = if let Some((panel_w, panel_h)) = panel_hint {
        let clock = SystemAsyncClock::new();
        let cfg = BLE_TIMEOUT_BUDGET.coordinator_config();
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let dev = coord
            .ingest_discovery_at(
                clock.now_ms(),
                DiscoveryObservation {
                    route_kind: RouteKind::Lan {
                        host: req.host.clone(),
                        port: req.port,
                    },
                    route_caps: RouteCapabilities {
                        max_payload: effective_lan_max_payload(&req.host, req.use_udp),
                        supports_encryption: false,
                        ..RouteCapabilities::default()
                    },
                    display_name: Some(req.device_key.clone()),
                    hardware_key: Some(HardwareKey::Serial(req.device_key.clone())),
                    target_hint: None,
                    panel_hint: Some((panel_w, panel_h)),
                    payload: DiscoveryPayload::None,
                },
            )
            .map_err(|e| format!("LAN discovery failed: {e:?}"))?;
        let endpoint = format!("{}:{}", req.host, req.port);
        let transport = LanTransport::new(&endpoint, clock.clone(), req.use_udp);
        let cached_snap = {
            let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache
                .known_snapshots
                .get(&req.device_key)
                .or_else(|| {
                    let stripped = req
                        .device_key
                        .strip_prefix("lan:")
                        .or_else(|| req.device_key.strip_prefix("ble:"))
                        .unwrap_or(&req.device_key);
                    cache
                        .known_snapshots
                        .get(&stripped.to_ascii_lowercase())
                        .or_else(|| cache.known_snapshots.get(&stripped.to_ascii_uppercase()))
                        .or_else(|| {
                            cache
                                .known_snapshots
                                .get(&format!("lan:{}", stripped.to_ascii_uppercase()))
                        })
                })
                .cloned()
        };
        let probe_state = if let Some(snap) = cached_snap {
            coord.seed_cached_snapshot(dev, &snap);
            LanProbeState::Probed {
                snap: Box::new(snap),
                config_read_ok: true,
            }
        } else {
            LanProbeState::FastPath { panel_w, panel_h }
        };
        ConnectedLanSession {
            coord,
            dev,
            transport,
            clock,
            probe_state,
        }
    } else {
        progress.emit("probing", 0.15, 0, 0, 0);
        block_on_cancellable(
            run_lan_probe_phase(
                &req.host,
                req.port,
                &req.device_key,
                panel_hint,
                req.use_udp,
                &cancel_flag,
            ),
            &cancel_flag,
        )??
    };

    let (panel_w, panel_h, snap_opt, config_read_ok) = match &session.probe_state {
        LanProbeState::Probed {
            snap,
            config_read_ok,
        } => {
            let (pw, ph) = snap.panel.unwrap_or((req.width, req.height));
            (pw, ph, Some(snap.as_ref().clone()), *config_read_ok)
        }
        LanProbeState::FastPath { panel_w, panel_h } => (*panel_w, *panel_h, None, false),
    };
    if panel_w == 0 || panel_h == 0 {
        return Err("panel dimensions unknown after LAN ReadConfig".to_owned());
    }
    let probed_scheme = snap_opt
        .as_ref()
        .map(|s| resolve_probed_scheme(s, req.color_scheme_wire))
        .unwrap_or_else(|| {
            ColorScheme::from_display_config(req.color_scheme_wire).unwrap_or(ColorScheme::Mono1Bpp)
        });
    let (scheme, resolved_drive_mode) = resolve_upload_scheme_and_mode(
        snap_opt.as_ref(),
        probed_scheme,
        req.color_scheme_wire,
        req.drive_mode,
    )?;

    if let LanProbeState::Probed {
        snap,
        config_read_ok,
    } = &session.probe_state
    {
        let probed_cfg = build_probed_tag_config(
            &req.device_key,
            *config_read_ok,
            panel_w,
            panel_h,
            probed_scheme,
            snap,
        );
        let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache
            .known_configs
            .insert(req.device_key.clone(), probed_cfg);
        if *config_read_ok {
            cache
                .known_snapshots
                .insert(req.device_key.clone(), snap.as_ref().clone());
        }
    }

    progress.panel_width = panel_w;
    progress.panel_height = panel_h;
    progress.color_scheme_wire = scheme as u8;
    progress.emit("dithering", 0.22, 0, 0, 0);

    let calibrations = snap_opt
        .as_ref()
        .map(|s| s.calibrations.as_slice())
        .unwrap_or(&[]);
    let palette =
        resolve_device_palette(&req.device_key, scheme, resolved_drive_mode, calibrations)?;
    let algorithm = req
        .algorithm
        .parse::<DitherAlgorithm>()
        .unwrap_or(DitherAlgorithm::Burkes);
    let contrast = if req.contrast.is_finite() && req.contrast >= 0.0 {
        req.contrast
    } else {
        1.0
    };
    let settings =
        resolve_render_settings(scheme, algorithm, contrast, 1.0, 1.0, req.auto_contrast);
    let user_rotation = match req.rotation_deg % 360 {
        90 => Rotation::Deg90,
        180 => Rotation::Deg180,
        270 => Rotation::Deg270,
        _ => Rotation::Deg0,
    };
    let fit = req.fit_mode.parse::<FitMode>().unwrap_or(FitMode::Cover);
    let transform = SourceTransform {
        device_rotation: Rotation::Deg0,
        user_rotation,
        fit,
        background_rgb: [255, 255, 255],
    };
    let (_norm, rendered) = dither_image_bytes(
        &req.encoded_image,
        panel_w,
        panel_h,
        transform,
        DecodeLimits::default(),
        &palette,
        &settings,
    )
    .map_err(|e| format!("{e:?}"))?;

    let mut pixels = rendered.canonical_pixels;
    if scheme == ColorScheme::Gray4Bpp2 {
        if let Some(target_map) = snap_opt.as_ref().and_then(|s| s.gray4_code_map) {
            remap_gray4_pixels(&mut pixels, target_map);
        }
    }
    let raw_bytes = scheme
        .required_len(panel_w, panel_h)
        .map_err(|e| format!("invalid frame dimensions: {e:?}"))? as u64;

    if !config_read_ok {
        session.coord.set_transfer_capabilities(
            session.dev,
            od_proto::direct::TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: scheme == ColorScheme::Mono1Bpp,
            },
        );
    }

    let caller = CallerId::new(format!("lan-upload-{}", req.job_id));
    let kind = match req.refresh_mode.as_str() {
        "fast" => UpdateKind::Fast,
        "partial" => UpdateKind::Partial,
        _ => UpdateKind::Full,
    };
    let frame = IndexedFrame {
        width: panel_w,
        height: panel_h,
        scheme,
        layout: FrameLayout::default(),
        pixels,
    };
    let upload_plan = plan_bridge_upload(
        &req.device_key,
        snap_opt.as_ref(),
        kind,
        &frame,
        resolved_drive_mode,
    );

    let (display, mut driver) = Display::new(
        session.dev,
        caller,
        session.coord,
        FakeAuthenticator::always_succeed(None),
        session.transport,
        session.clock,
    );
    if let BridgeUploadPlan::PartialWithFallback {
        etag, ref before, ..
    } = upload_plan
    {
        driver.seed_verified_baseline(etag, before.clone());
    }

    progress.emit("uploading", UPLOAD_PROGRESS_START, 0, 0, raw_bytes);
    let mut refreshed_emitted = false;
    let out = match block_on_pair(
        driver.run(),
        async {
            match upload_plan {
                BridgeUploadPlan::PartialWithFallback {
                    ref before,
                    drive_mode,
                    fallback_drive_mode,
                    supports_partial,
                    ..
                } => {
                    let partial_res = match Diff::between(before, &frame) {
                        Ok(diff) => {
                            display
                                .update_with_options(
                                    UpdateKind::Partial,
                                    diff,
                                    UpdateOptions {
                                        drive_mode,
                                        ..UpdateOptions::default()
                                    },
                                )
                                .await
                        }
                        Err(e) => Err(e),
                    };
                    match partial_res {
                        Ok(out) => Ok(out),
                        Err(UpdateError::Cancelled) => Err(UpdateError::Cancelled),
                        Err(_) => {
                            device_cache()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .invalidate_baseline(&req.device_key);
                            display
                                .update_with_options(
                                    UpdateKind::Full,
                                    &frame,
                                    UpdateOptions {
                                        drive_mode: fallback_drive_mode,
                                        establish_baseline: supports_partial,
                                        ..UpdateOptions::default()
                                    },
                                )
                                .await
                        }
                    }
                }
                BridgeUploadPlan::Single {
                    kind,
                    drive_mode,
                    establish_baseline,
                } => {
                    display
                        .update_with_options(
                            kind,
                            &frame,
                            UpdateOptions {
                                drive_mode,
                                establish_baseline,
                                ..UpdateOptions::default()
                            },
                        )
                        .await
                }
            }
        },
        &cancel_flag,
        || {
            for ev in display.drain_events() {
                if let UpdateEventKind::Progress {
                    units: od_host::update::UpdateProgressUnits::Bytes,
                    sent,
                    completed,
                    total,
                } = ev.kind
                {
                    let (stage, frac, s, a, denom) =
                        upload_progress_phase(sent, completed, total.unwrap_or(raw_bytes));
                    if stage == "refreshing" && !refreshed_emitted {
                        refreshed_emitted = true;
                        progress.emit(stage, frac, s, a, denom);
                    } else if !refreshed_emitted {
                        progress.emit(stage, frac, s, a, denom);
                    }
                }
            }
        },
    ) {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            let stage = if matches!(e, UpdateError::Cancelled) {
                "cancelled"
            } else {
                "error"
            };
            progress.emit(
                stage,
                progress.last_fraction,
                progress.last_sent,
                progress.last_acked,
                raw_bytes,
            );
            return Err(format!("LAN upload failed: {e:?}"));
        }
        Err(e) => {
            let stage = if e == "cancelled" {
                "cancelled"
            } else {
                "error"
            };
            progress.emit(
                stage,
                progress.last_fraction,
                progress.last_sent,
                progress.last_acked,
                raw_bytes,
            );
            return Err(e);
        }
    };

    progress.emit("completed", 1.0, raw_bytes, raw_bytes, raw_bytes);
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_upload_outcome(&req.device_key, &frame, &out);
    let e2e_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    Ok(TransferSessionReport {
        job_id: req.job_id,
        connection_id: 0,
        device_key: req.device_key,
        simulated: false,
        att_mtu: None,
        max_write_value: LAN_MAX_PAYLOAD as u32,
        max_write_nr_value: LAN_MAX_PAYLOAD as u32,
        config_read_ok,
        panel_width: panel_w,
        panel_height: panel_h,
        color_scheme_wire: scheme as u8,
        compressed_upload: snap_opt
            .as_ref()
            .is_some_and(|s| s.transfer_capabilities.supports_compression),
        outcome: "completed".to_owned(),
        writes: 0,
        retransmissions: u64::from(out.retransmissions),
        raw_bytes,
        encoded_bytes: raw_bytes,
        transfer_us: e2e_us,
        refresh_us: 0,
        e2e_us,
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_host::lan::LoopbackLanServer;
    use od_proto::direct::TransferCapabilities;

    #[test]
    fn lan_bridge_upload_over_loopback_tcp() {
        let caps = TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        };
        let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
        let endpoint = srv.endpoint();
        let (host, port_str) = endpoint.split_once(':').unwrap();
        let port: u16 = port_str.parse().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        let tiny_png = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59,
            0xE7, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let report = lan_run_upload_session(
            LanUploadRequest {
                job_id: 101,
                host: host.to_owned(),
                port,
                device_key: "lan:LOOPBACK".to_owned(),
                encoded_image: tiny_png,
                width: 24,
                height: 8,
                color_scheme_wire: 0,
                drive_mode: None,
                rotation_deg: 0,
                fit_mode: "cover".to_owned(),
                contrast: 1.0,
                auto_contrast: false,
                algorithm: "burkes".to_owned(),
                refresh_mode: "full".to_owned(),
                use_udp: false,
            },
            cancel,
        )
        .unwrap();
        assert_eq!(report.outcome, "completed");
        assert_eq!(report.panel_width, 24);
        assert_eq!(report.panel_height, 8);
    }

    #[test]
    fn wire_data_header_len_and_write_start_ops_match_protocol() {
        use od_proto::generated::wire_constants as wire;
        assert_eq!(
            crate::ble::wire_data_header_len(wire::CMD_PIPE_WRITE_DATA),
            3
        );
        assert_eq!(
            crate::ble::wire_data_header_len(wire::CMD_DIRECT_WRITE_DATA),
            2
        );
        assert!(crate::ble::is_write_start_op(wire::CMD_DIRECT_WRITE_START));
        assert!(crate::ble::is_write_start_op(wire::CMD_PARTIAL_WRITE_START));
        assert!(crate::ble::is_write_start_op(wire::CMD_PIPE_WRITE_START));
        assert!(crate::ble::is_write_start_op(wire::CMD_DRIVE_WRITE_START));
        assert!(!crate::ble::is_write_start_op(wire::CMD_PIPE_WRITE_DATA));
    }

    #[test]
    fn plan_bridge_upload_routes_mono_partial_via_verified_baseline_and_invalidates_on_gray4() {
        use od_host::coordinator::types::DriveModeSummary;
        use od_host::update::{UpdateOutcome, UpdateRunId};

        let key = "test:PARTIAL_PLAN";
        let mono_frame = IndexedFrame {
            width: 24,
            height: 8,
            scheme: ColorScheme::Mono1Bpp,
            layout: FrameLayout::default(),
            pixels: vec![0u8; 24 * 8],
        };
        let mut coord = Coordinator::new(
            BLE_TIMEOUT_BUDGET.coordinator_config(),
            MemoryStorage::default(),
        );
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: RouteKind::Lan {
                        host: "127.0.0.1".to_owned(),
                        port: 2446,
                    },
                    route_caps: RouteCapabilities::default(),
                    display_name: Some(key.to_owned()),
                    hardware_key: Some(HardwareKey::Serial(key.to_owned())),
                    target_hint: None,
                    panel_hint: Some((24, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let mut snap = coord
            .snapshot()
            .devices
            .into_iter()
            .find(|d| d.device_id == dev)
            .unwrap();
        snap.transfer_capabilities = TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
        };
        snap.drive_modes = vec![
            DriveModeSummary {
                mode_index: 0,
                name: "full".to_owned(),
                color_scheme: 0,
                passes: 1,
                requires_old_and_new_planes: false,
                supports_rectangle: false,
                rectangle_requires_full_frame: false,
            },
            DriveModeSummary {
                mode_index: 1,
                name: "partial".to_owned(),
                color_scheme: 0,
                passes: 1,
                requires_old_and_new_planes: true,
                supports_rectangle: true,
                rectangle_requires_full_frame: false,
            },
        ];

        // 1) Selecting 2-plane partial mode with no baseline falls back to Full + establish_baseline.
        device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_baseline(key);
        let plan1 = plan_bridge_upload(key, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
        assert!(matches!(
            plan1,
            BridgeUploadPlan::Single {
                kind: UpdateKind::Full,
                drive_mode: None,
                establish_baseline: true
            }
        ));

        // 2) Recording a completed Full upload with committed_etag seeds the baseline.
        let outcome = UpdateOutcome {
            run_id: UpdateRunId(1),
            confirmed_kind: UpdateKind::Full,
            affected_bounds: None,
            committed_etag: Some(42),
            unchanged: false,
            retransmissions: 0,
        };
        device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_upload_outcome(key, &mono_frame, &outcome);

        let plan2 = plan_bridge_upload(key, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
        assert!(matches!(
            plan2,
            BridgeUploadPlan::PartialWithFallback {
                etag: 42,
                supports_partial: true,
                ..
            }
        ));

        // 3) Recording a Gray4 upload invalidates the 1bpp baseline.
        let gray4_frame = IndexedFrame {
            width: 24,
            height: 8,
            scheme: ColorScheme::Gray4Bpp2,
            layout: FrameLayout::default(),
            pixels: vec![0u8; 24 * 8],
        };
        device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_upload_outcome(key, &gray4_frame, &outcome);
        snap.drive_modes[1].requires_old_and_new_planes = true;
        let plan3 = plan_bridge_upload(key, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
        assert!(matches!(
            plan3,
            BridgeUploadPlan::Single {
                kind: UpdateKind::Full,
                drive_mode: None,
                establish_baseline: true
            }
        ));

        // 4) Non-1bpp primary panel (e.g. Solum Newton 2.6" BWRY) with 1bpp mono partial drive mode:
        // keeps drive_mode on baseline establishment and PartialWithFallback instead of dropping to BWRY.
        let bwry_key = "test-plan-bwry-mono-partial";
        let mut bwry_snap = snap.clone();
        bwry_snap.transfer_capabilities = TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: false,
        };
        bwry_snap.drive_modes = vec![
            DriveModeSummary {
                mode_index: 0,
                name: "bwry".to_owned(),
                color_scheme: 3, // BWRY
                passes: 1,
                requires_old_and_new_planes: false,
                supports_rectangle: false,
                rectangle_requires_full_frame: false,
            },
            DriveModeSummary {
                mode_index: 1,
                name: "mono_partial".to_owned(),
                color_scheme: 0, // Mono 1bpp
                passes: 1,
                requires_old_and_new_planes: true,
                supports_rectangle: false,
                rectangle_requires_full_frame: false,
            },
        ];
        device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_baseline(bwry_key);
        let bwry_p1 = plan_bridge_upload(
            bwry_key,
            Some(&bwry_snap),
            UpdateKind::Partial,
            &mono_frame,
            Some(1),
        );
        assert!(matches!(
            bwry_p1,
            BridgeUploadPlan::Single {
                kind: UpdateKind::Full,
                drive_mode: Some(1),
                establish_baseline: true
            }
        ));
        device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_upload_outcome(bwry_key, &mono_frame, &outcome);
        let bwry_p2 = plan_bridge_upload(
            bwry_key,
            Some(&bwry_snap),
            UpdateKind::Partial,
            &mono_frame,
            Some(1),
        );
        assert!(matches!(
            bwry_p2,
            BridgeUploadPlan::PartialWithFallback {
                etag: 42,
                drive_mode: Some(1),
                fallback_drive_mode: Some(1),
                supports_partial: true,
                ..
            }
        ));
        // Adding an explicit 1bpp full mode prefers it for fallback/baseline while keeping mode 1 for partial.
        bwry_snap.drive_modes.push(DriveModeSummary {
            mode_index: 2,
            name: "mono_full".to_owned(),
            color_scheme: 0,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: false,
            rectangle_requires_full_frame: false,
        });
        let bwry_p3 = plan_bridge_upload(
            bwry_key,
            Some(&bwry_snap),
            UpdateKind::Partial,
            &mono_frame,
            Some(1),
        );
        assert!(matches!(
            bwry_p3,
            BridgeUploadPlan::PartialWithFallback {
                etag: 42,
                drive_mode: Some(1),
                fallback_drive_mode: Some(2),
                supports_partial: true,
                ..
            }
        ));
    }

    #[test]
    fn lan_fast_path_preserves_cached_known_config() {
        let caps = TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        };
        let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
        let endpoint = srv.endpoint();
        let (host, port_str) = endpoint.split_once(':').unwrap();
        let port: u16 = port_str.parse().unwrap();
        let key = "lan:FASTPATH".to_owned();
        {
            let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.known_configs.insert(
                key.clone(),
                ProbedDisplayConfig {
                    device_key: key.clone(),
                    config_read_ok: true,
                    panel_width: 24,
                    panel_height: 8,
                    color_scheme_wire: 0,
                    has_calibration: false,
                    drive_modes: Vec::new(),
                    friendly_name: Some("Kitchen".to_owned()),
                    model_name: None,
                    manufacturer_name: None,
                    device_location: None,
                    active_width_mm: 0,
                    active_height_mm: 0,
                    screen_diagonal_tenths_inch: 0,
                    display_count: 1,
                },
            );
        }
        let tiny_png = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59,
            0xE7, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let report = lan_run_upload_session(
            LanUploadRequest {
                job_id: 102,
                host: host.to_owned(),
                port,
                device_key: key.clone(),
                encoded_image: tiny_png,
                width: 24,
                height: 8,
                color_scheme_wire: 0,
                drive_mode: None,
                rotation_deg: 0,
                fit_mode: "cover".to_owned(),
                contrast: 1.0,
                auto_contrast: false,
                algorithm: "burkes".to_owned(),
                refresh_mode: "full".to_owned(),
                use_udp: false,
            },
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(report.outcome, "completed");
        let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        let cached = cache.known_configs.get(&key).unwrap();
        assert!(cached.config_read_ok);
        assert_eq!(cached.friendly_name.as_deref(), Some("Kitchen"));
    }

    #[test]
    fn lan_probe_then_upload_reuses_session_over_loopback() {
        let caps = TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        };
        let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
        let endpoint = srv.endpoint();
        let (host, port_str) = endpoint.split_once(':').unwrap();
        let port: u16 = port_str.parse().unwrap();
        let tiny_png = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59,
            0xE7, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let report = lan_run_upload_session(
            LanUploadRequest {
                job_id: 103,
                host: host.to_owned(),
                port,
                device_key: "lan:PROBE_REUSE".to_owned(),
                encoded_image: tiny_png,
                width: 0,
                height: 0,
                color_scheme_wire: 0xFF,
                drive_mode: None,
                rotation_deg: 0,
                fit_mode: "cover".to_owned(),
                contrast: 1.0,
                auto_contrast: false,
                algorithm: "burkes".to_owned(),
                refresh_mode: "full".to_owned(),
                use_udp: false,
            },
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(report.outcome, "completed");
        assert!(report.config_read_ok);
        assert_eq!(report.panel_width, 24);
        assert_eq!(report.panel_height, 8);
    }
}
