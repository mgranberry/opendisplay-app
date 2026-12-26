//! OD-43 + OD-32: Native LAN discovery (`_opendisplay._tcp.local.`) and
//! framed TCP probe/upload bridge over `od_host::lan`.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::ble::{ProbedDisplayConfig, TransferSessionReport};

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
    /// Optional `net=` DNS-SD/SRP TXT link class (`"wifi"` or `"thread"`, `OD-183`).
    pub link_class: Option<String>,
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
    pub exposure: f32,
    pub saturation: f32,
    pub tone_map_knee: f32,
    pub auto_contrast: bool,
    pub gamma: Option<f64>,
    pub shadow_boost: Option<f64>,
    pub highlight_compress: Option<f64>,
    pub vibrance: Option<f64>,
    pub sharpen: Option<f64>,
    pub matte_px: Option<u16>,
    pub algorithm: String,
    pub refresh_mode: String,
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use super::*;

    const WASM_UNSUPPORTED: &str = "native LAN TCP/mDNS is unavailable on wasm32";

    pub fn lan_discover_tags(_timeout_ms: u64) -> Result<Vec<LanDiscoveredTag>, String> {
        Err(WASM_UNSUPPORTED.to_owned())
    }

    pub fn lan_probe_tag(
        _job_id: u64,
        _host: String,
        _port: u16,
        _device_key: String,
        _cancel_flag: Arc<AtomicBool>,
    ) -> Result<ProbedDisplayConfig, String> {
        Err(WASM_UNSUPPORTED.to_owned())
    }

    pub fn lan_run_upload_session(
        _req: LanUploadRequest,
        _cancel_flag: Arc<AtomicBool>,
    ) -> Result<TransferSessionReport, String> {
        Err(WASM_UNSUPPORTED.to_owned())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn lan_claim_device_sec2(
        _job_id: u64,
        _host: String,
        _port: u16,
        _device_key: String,
        _display_name: Option<String>,
        _firmware_version: Option<String>,
        _route_kind: String,
        _session_ttl_ms: Option<u64>,
        _now_ms: u64,
        _cancel_flag: Arc<AtomicBool>,
    ) -> Result<crate::fleet::FleetClaimActionResult, String> {
        Err(WASM_UNSUPPORTED.to_owned())
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use super::*;

    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::Ordering;
    use std::task::{Context, Poll, Waker};
    use std::thread;
    use std::time::{Duration, Instant};

    use od_host::auth::{VaultAuthTransport, VaultAuthenticator};
    use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
    use od_host::coordinator::ports::MemoryStorage;
    use od_host::coordinator::types::{
        CallerId, CallerPermissions, DeviceId, DeviceSnapshot, FailureReason, JobSpec,
        ResultLookup, RouteCapabilities, RouteKind, RouteSelection, TerminalOutcome, TimeoutPhase,
    };
    use od_host::coordinator::Coordinator;
    use od_host::lan::{discover_mdns_once, SystemAsyncClock, TcpTransport, LAN_MAX_PAYLOAD};
    use od_host::update::{
        AsyncClock, AsyncTransport, Diff, Display, UpdateError, UpdateEventKind, UpdateKind,
        UpdateOptions,
    };
    use od_imaging::ColorScheme;

    use crate::ble::{device_cache, resolve_probed_scheme, BridgeUploadPlan, BLE_TIMEOUT_BUDGET};
    use crate::cache::{PhysicalTargetId, RouteAlias, RouteBudget, RouteKindTag, SendRequest};
    use crate::lease::check_or_acquire_route_lease;
    use crate::prepare::{
        assemble_and_cache_probe_result, cache_session_probe_result, dither_upload_source,
        prepare_upload_request, UploadImageSettings, UploadImageSource, UploadPreparationInput,
    };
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

    #[derive(Clone)]
    struct LanTransport {
        inner: TcpTransport,
        connected_observed: Arc<AtomicBool>,
    }

    impl LanTransport {
        fn new(endpoint: &str, clock: SystemAsyncClock) -> Self {
            Self {
                inner: TcpTransport::new(endpoint, clock),
                connected_observed: Arc::new(AtomicBool::new(false)),
            }
        }

        fn connected_flag(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.connected_observed)
        }

        fn cancel_pending_connect(&self) {
            self.inner.cancel_pending_connect();
        }
    }

    impl AsyncTransport for LanTransport {
        async fn dispatch(
            &mut self,
            effects: Vec<od_host::coordinator::types::CoordinatorEffect>,
            now_ms: u64,
        ) {
            self.inner.dispatch(effects, now_ms).await;
        }

        async fn next_event(&mut self) -> Option<od_host::coordinator::types::CoordinatorEvent> {
            let ev = self.inner.next_event().await;
            if matches!(
                ev,
                Some(od_host::coordinator::types::CoordinatorEvent::Connected { .. })
            ) {
                self.connected_observed.store(true, Ordering::Release);
            }
            ev
        }
    }

    /// Thread (802.15.4 / 6LoWPAN) TCP payload cap chosen from live Bedroom Mono
    /// sweeps: 1024 B Direct completed 20% faster than 4094 B Direct (8.0s vs 10.0s
    /// for 48 KB incompressible noise) with smoother per-chunk progress updates.
    const THREAD_TCP_MAX_PAYLOAD: usize = 1024;

    pub(super) fn effective_lan_max_payload(host: &str) -> usize {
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
        Ok(records
            .into_iter()
            .map(|rec| {
                let mac_str = format_mac(rec.mac);
                let (has_msd, battery_mv, temperature_c) = match rec.msd {
                    Some(msd) => {
                        let temp_c = (msd.temperature_half_c / 2)
                            .clamp(i16::from(i8::MIN), i16::from(i8::MAX))
                            as i8;
                        (true, Some(msd.battery_mv), Some(temp_c))
                    }
                    None => (false, None, None),
                };
                let tag = LanDiscoveredTag {
                    device_key: format!("lan:{mac_str}"),
                    instance_name: rec.instance_name,
                    host: rec.host,
                    port: rec.port,
                    mac: mac_str,
                    tls: rec.tls,
                    has_msd,
                    battery_mv,
                    temperature_c,
                    link_class: rec.link_class.map(|c| c.as_str().to_owned()),
                };
                crate::fleet::record_telemetry_from_lan_discovery(&tag);
                tag
            })
            .collect())
    }

    fn block_on_cancellable<F: Future>(
        fut: F,
        cancel_flag: &AtomicBool,
    ) -> Result<F::Output, String> {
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
        auth: VaultAuthenticator,
        transport: VaultAuthTransport<LanTransport>,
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
                        max_payload: effective_lan_max_payload(host),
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

        let mut auth = crate::cache::build_bridge_authenticator(dev, device_key);
        let permissions = CallerPermissions {
            require_auth: auth.device_requires_auth(dev),
            ..CallerPermissions::default()
        };
        let caller = CallerId::new("od-bridge-lan");
        let ident_job = coord
            .submit_job(
                clock.now_ms(),
                caller.clone(),
                permissions,
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadIdent,
            )
            .map_err(|e| format!("ReadIdent submit failed: {e:?}"))?;
        let cfg_job = coord
            .submit_job(
                clock.now_ms(),
                caller.clone(),
                permissions,
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .map_err(|e| format!("ReadConfig submit failed: {e:?}"))?;

        let raw_transport = LanTransport::new(&endpoint, clock.clone());
        let max_payload = effective_lan_max_payload(host);
        let mut transport = VaultAuthTransport::new(raw_transport, auth.auth_handle(), max_payload);
        let mut ident_done: Option<TerminalOutcome> = None;
        let mut cfg_done: Option<TerminalOutcome> = None;

        let mut pending_event: Option<od_host::coordinator::CoordinatorEvent> = None;
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                transport.inner().cancel_pending_connect();
                return Err("cancelled".to_owned());
            }
            let now_ms = clock.now_ms();
            let turn = coord.step_turn(now_ms, pending_event.take(), &mut auth);
            let eff = turn.effects.into_vec();
            if !eff.is_empty() {
                transport.dispatch(eff, now_ms).await;
            }
            if ident_done.is_none() {
                if let ResultLookup::Completed(out) =
                    coord.lookup_result(now_ms, &caller, ident_job)
                {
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
                if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, &caller, cfg_job)
                {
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
        let ident_read_ok = matches!(ident_done, Some(TerminalOutcome::Completed(_)));
        let config_read_ok = matches!(cfg_done, Some(TerminalOutcome::Completed(_)));
        if !ident_read_ok && !config_read_ok && snap.panel.is_none() && panel_hint.is_none() {
            return Err(format!(
                "LAN probe failed: ident={ident_done:?}, config={cfg_done:?}"
            ));
        }
        Ok(ConnectedLanSession {
            coord,
            dev,
            auth,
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
            run_lan_probe_phase(&host, port, &device_key, None, &cancel_flag),
            &cancel_flag,
        )??;
        let LanProbeState::Probed {
            snap,
            config_read_ok,
        } = session.probe_state
        else {
            return Err("probe did not produce probed state".to_owned());
        };

        let probed = assemble_and_cache_probe_result(
            &RouteAlias::new(&device_key),
            config_read_ok,
            &snap,
            false,
        )?;
        crate::fleet::record_telemetry_from_lan_probe(&device_key, &host, &snap);
        Ok(probed)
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
                            max_payload: effective_lan_max_payload(&req.host),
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
            let auth = crate::cache::build_bridge_authenticator(dev, &req.device_key);
            let max_payload = effective_lan_max_payload(&req.host);
            let raw_transport = LanTransport::new(&endpoint, clock.clone());
            let transport = VaultAuthTransport::new(raw_transport, auth.auth_handle(), max_payload);
            let route_alias = RouteAlias::new(&req.device_key);
            let target_id = PhysicalTargetId::canonicalize(&route_alias);
            let cached_snap = device_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .lookup_snapshot(&target_id);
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
                auth,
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
        let route_alias = RouteAlias::new(&req.device_key);
        let probed_scheme = snap_opt
            .as_ref()
            .map(|s| resolve_probed_scheme(s, req.color_scheme_wire))
            .unwrap_or_else(|| {
                ColorScheme::from_display_config(req.color_scheme_wire)
                    .unwrap_or(ColorScheme::Mono1Bpp)
            });

        if let LanProbeState::Probed {
            snap,
            config_read_ok,
        } = &session.probe_state
        {
            cache_session_probe_result(
                &route_alias,
                *config_read_ok,
                (panel_w, panel_h),
                probed_scheme,
                snap,
                false,
            );
            crate::fleet::record_telemetry_from_lan_probe(&req.device_key, &req.host, snap);
        }

        let prep_input = UploadPreparationInput {
            job_id: req.job_id,
            route_alias,
            width_hint: req.width,
            height_hint: req.height,
            color_scheme_wire: req.color_scheme_wire,
            drive_mode: req.drive_mode,
            source: UploadImageSource::from_parts(None, Vec::new(), req.encoded_image.clone()),
            settings: UploadImageSettings {
                rotation_deg: req.rotation_deg,
                fit_mode: req.fit_mode.clone(),
                contrast: req.contrast,
                exposure: req.exposure,
                saturation: req.saturation,
                tone_map_knee: req.tone_map_knee,
                auto_contrast: req.auto_contrast,
                gamma: req.gamma,
                shadow_boost: req.shadow_boost,
                highlight_compress: req.highlight_compress,
                vibrance: req.vibrance,
                sharpen: req.sharpen,
                matte_px: req.matte_px,
                algorithm: req.algorithm.clone(),
                refresh_mode: req.refresh_mode.clone(),
            },
        };
        let prepared = prepare_upload_request(
            &prep_input,
            snap_opt.as_ref(),
            (panel_w, panel_h),
            probed_scheme,
            config_read_ok,
            |pw, ph, scheme, palette, source, settings| {
                progress.panel_width = pw;
                progress.panel_height = ph;
                progress.color_scheme_wire = scheme as u8;
                progress.emit("dithering", 0.22, 0, 0, 0);
                dither_upload_source(pw, ph, scheme, &palette, source, settings)
            },
        )?;

        // Resolve live LAN route budget strictly at send time (`OD-170`).
        let live_budget =
            RouteBudget::resolve(RouteKindTag::LanTcp, effective_lan_max_payload(&req.host))?;
        let send_req = SendRequest::bind_route(prepared.target_id().clone(), prepared, live_budget);
        let frame = send_req.prepared().frame();
        let scheme = frame.scheme;
        let raw_bytes = send_req.prepared().raw_bytes();
        let upload_plan = send_req.prepared().upload_plan();

        progress.panel_width = frame.width;
        progress.panel_height = frame.height;
        progress.color_scheme_wire = scheme as u8;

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
        let connected_observed = session.transport.inner().connected_flag();
        let transport_cancel = session.transport.inner().clone();
        let require_auth = session.auth.device_requires_auth(session.dev);

        let (display, mut driver) = Display::new(
            session.dev,
            caller,
            session.coord,
            session.auth,
            session.transport,
            session.clock,
        );
        driver.set_require_auth(require_auth);
        if let BridgeUploadPlan::PartialWithFallback {
            etag, ref before, ..
        } = *upload_plan
        {
            driver.seed_verified_baseline(etag, before.clone());
        }

        // Keep progress honestly in `connecting` until TCP `Connected` is observed (`OD-183`).
        let mut uploading_emitted = connected_observed.load(Ordering::Acquire);
        if uploading_emitted {
            progress.emit("uploading", UPLOAD_PROGRESS_START, 0, 0, raw_bytes);
        } else {
            progress.emit("connecting", 0.12, 0, 0, raw_bytes);
        }
        let mut refreshed_emitted = false;
        let out = match block_on_pair(
            driver.run(),
            async {
                match *upload_plan {
                    BridgeUploadPlan::PartialWithFallback {
                        ref before,
                        drive_mode,
                        fallback_drive_mode,
                        supports_partial,
                        ..
                    } => {
                        let partial_res = match Diff::between(before, frame) {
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
                                    .invalidate_baseline(send_req.target_id());
                                display
                                    .update_with_options(
                                        UpdateKind::Full,
                                        frame,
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
                        if let Some(encoding) = send_req.prepared().multipass().cloned() {
                            display
                                .update_with_options(
                                    kind,
                                    od_host::update::MultipassFrame {
                                        frame: frame.clone(),
                                        encoding,
                                    },
                                    UpdateOptions {
                                        drive_mode,
                                        establish_baseline,
                                        ..UpdateOptions::default()
                                    },
                                )
                                .await
                        } else {
                            display
                                .update_with_options(
                                    kind,
                                    frame,
                                    UpdateOptions {
                                        drive_mode,
                                        establish_baseline,
                                        ..UpdateOptions::default()
                                    },
                                )
                                .await
                        }
                    }
                }
            },
            &cancel_flag,
            || {
                if !uploading_emitted && connected_observed.load(Ordering::Acquire) {
                    uploading_emitted = true;
                    progress.emit("uploading", UPLOAD_PROGRESS_START, 0, 0, raw_bytes);
                }
                for ev in display.drain_events() {
                    if let UpdateEventKind::Progress {
                        units: od_host::update::UpdateProgressUnits::Bytes,
                        sent,
                        completed,
                        total,
                    } = ev.kind
                    {
                        if !connected_observed.load(Ordering::Acquire)
                            && sent == 0
                            && completed == 0
                        {
                            continue;
                        }
                        uploading_emitted = true;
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
            Ok(Err(UpdateError::UncertainOutcome(reason))) => {
                transport_cancel.cancel_pending_connect();
                progress.emit(
                    "uncertain",
                    progress.last_fraction,
                    progress.last_sent,
                    progress.last_acked,
                    raw_bytes,
                );
                let e2e_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                return Ok(TransferSessionReport {
                    job_id: req.job_id,
                    connection_id: 0,
                    device_key: req.device_key,
                    simulated: false,
                    att_mtu: None,
                    max_write_value: send_req.route_budget().max_payload_bytes() as u32,
                    max_write_nr_value: send_req.route_budget().max_payload_bytes() as u32,
                    config_read_ok,
                    panel_width: panel_w,
                    panel_height: panel_h,
                    color_scheme_wire: scheme as u8,
                    compressed_upload: snap_opt
                        .as_ref()
                        .is_some_and(|s| s.transfer_capabilities.supports_compression),
                    outcome: "uncertain".to_owned(),
                    writes: 0,
                    retransmissions: 0,
                    raw_bytes,
                    encoded_bytes: raw_bytes,
                    transfer_us: e2e_us,
                    refresh_us: 0,
                    e2e_us,
                    error: Some(reason),
                });
            }
            Ok(Err(e)) => {
                transport_cancel.cancel_pending_connect();
                if crate::cache::should_invalidate_cache_for_upload_error(&e) {
                    device_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .invalidate_for_reboot(send_req.target_id());
                }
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
                transport_cancel.cancel_pending_connect();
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
            .record_upload_outcome(send_req.target_id(), frame, &out);
        let e2e_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        Ok(TransferSessionReport {
            job_id: req.job_id,
            connection_id: 0,
            device_key: req.device_key,
            simulated: false,
            att_mtu: None,
            max_write_value: send_req.route_budget().max_payload_bytes() as u32,
            max_write_nr_value: send_req.route_budget().max_payload_bytes() as u32,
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

    struct TcpSec2FrameLink {
        host: String,
        port: u16,
        stream: Option<std::net::TcpStream>,
        decoder: od_host::lan::LanFrameDecoder,
        rx_queue: std::collections::VecDeque<Vec<u8>>,
        cancel_flag: Arc<AtomicBool>,
    }

    impl TcpSec2FrameLink {
        fn new(host: String, port: u16, cancel_flag: Arc<AtomicBool>) -> Self {
            Self {
                host,
                port,
                stream: None,
                decoder: od_host::lan::LanFrameDecoder::new(),
                rx_queue: std::collections::VecDeque::new(),
                cancel_flag,
            }
        }

        fn ensure_connected(&mut self) -> Result<&mut std::net::TcpStream, String> {
            if self.cancel_flag.load(Ordering::SeqCst) {
                return Err("cancelled".to_owned());
            }
            if self.stream.is_none() {
                use std::net::ToSocketAddrs as _;
                let endpoint = format!("{}:{}", self.host, self.port);
                let mut addrs = endpoint
                    .to_socket_addrs()
                    .map_err(|e| format!("LAN resolve {endpoint} failed: {e}"))?;
                let addr = addrs
                    .next()
                    .ok_or_else(|| format!("LAN resolve {endpoint} returned no addresses"))?;
                let timeout =
                    Duration::from_millis(BLE_TIMEOUT_BUDGET.connect_timeout_ms.min(5_000));
                let stream = std::net::TcpStream::connect_timeout(&addr, timeout)
                    .map_err(|e| format!("LAN connect to {endpoint} failed: {e}"))?;
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                self.stream = Some(stream);
            }
            Ok(self.stream.as_mut().expect("tcp stream connected"))
        }
    }

    impl od_host::sec2_client::Sec2FrameLink for TcpSec2FrameLink {
        async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
            use std::io::Write as _;
            let encoded = od_host::lan::encode_lan_frame(frame)
                .map_err(|e| format!("LAN frame encode failed: {e}"))?;
            let stream = self.ensure_connected()?;
            stream
                .write_all(&encoded)
                .map_err(|e| format!("LAN write failed during SEC2 claim: {e}"))?;
            stream
                .flush()
                .map_err(|e| format!("LAN flush failed during SEC2 claim: {e}"))?;
            Ok(())
        }

        async fn recv_frame(&mut self) -> Result<Vec<u8>, String> {
            use std::io::Read as _;
            if let Some(frame) = self.rx_queue.pop_front() {
                return Ok(frame);
            }
            let deadline = Instant::now()
                + Duration::from_millis(BLE_TIMEOUT_BUDGET.upload_inactivity_timeout_ms);
            let mut buf = [0u8; 1024];
            loop {
                if self.cancel_flag.load(Ordering::SeqCst) {
                    return Err("cancelled".to_owned());
                }
                if Instant::now() >= deadline {
                    return Err("LAN SEC2 claim timed out waiting for tag response.".to_owned());
                }
                let read_res = {
                    let stream = self.ensure_connected()?;
                    stream.read(&mut buf)
                };
                match read_res {
                    Ok(0) => {
                        return Err("LAN tag closed connection during SEC2 claim.".to_owned());
                    }
                    Ok(n) => {
                        let frames = self.decoder.push(&buf[..n]).map_err(|e| {
                            format!("LAN frame decode error during SEC2 claim: {e}")
                        })?;
                        self.rx_queue.extend(frames);
                        if let Some(frame) = self.rx_queue.pop_front() {
                            return Ok(frame);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => {
                        return Err(format!("LAN read failed during SEC2 claim: {e}"));
                    }
                }
            }
        }
    }

    /// Connects to an OpenDisplay tag over framed LAN TCP, runs the live FW 3.0
    /// SEC2 P-256 ECDH claim handshake (`0x0054`/`0x0055`), and persists the
    /// device-committed 16-byte master key into the `OD-33` SQLite vault only after
    /// the device commits and proves possession (`tag_d`).
    #[allow(clippy::too_many_arguments)]
    pub fn lan_claim_device_sec2(
        job_id: u64,
        host: String,
        port: u16,
        device_key: String,
        display_name: Option<String>,
        firmware_version: Option<String>,
        route_kind: String,
        session_ttl_ms: Option<u64>,
        now_ms: u64,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<crate::fleet::FleetClaimActionResult, String> {
        let _lease = check_or_acquire_route_lease(&device_key, job_id, "lan")?;
        let frag_max = effective_lan_max_payload(&host);
        let mut link = TcpSec2FrameLink::new(host, port, Arc::clone(&cancel_flag));
        block_on_cancellable(
            crate::fleet::claim_device_sec2_over_link(
                device_key,
                display_name,
                firmware_version,
                if route_kind.trim().is_empty() {
                    "lan".to_owned()
                } else {
                    route_kind
                },
                session_ttl_ms,
                Some(job_id),
                now_ms,
                frag_max,
                &mut link,
            ),
            &cancel_flag,
        )?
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
                    exposure: 1.0,
                    saturation: 1.0,
                    tone_map_knee: 0.0,
                    auto_contrast: false,
                    gamma: None,
                    shadow_boost: None,
                    highlight_compress: None,
                    vibrance: None,
                    sharpen: None,
                    matte_px: None,
                    algorithm: "burkes".to_owned(),
                    refresh_mode: "full".to_owned(),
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
            use crate::prepare::plan_bridge_upload;
            use od_host::coordinator::types::DriveModeSummary;
            use od_host::update::{IndexedFrame, UpdateOutcome, UpdateRunId};
            use od_imaging::FrameLayout;

            let key = "test:PARTIAL_PLAN";
            let target = PhysicalTargetId::canonicalize(&RouteAlias::new(key));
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
                .invalidate_baseline(&target);
            let plan1 =
                plan_bridge_upload(&target, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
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
                .record_upload_outcome(&target, &mono_frame, &outcome);

            let plan2 =
                plan_bridge_upload(&target, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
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
                .record_upload_outcome(&target, &gray4_frame, &outcome);
            snap.drive_modes[1].requires_old_and_new_planes = true;
            let plan3 =
                plan_bridge_upload(&target, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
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
            let bwry_target =
                PhysicalTargetId::canonicalize(&RouteAlias::new("test-plan-bwry-mono-partial"));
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
                .invalidate_baseline(&bwry_target);
            let bwry_p1 = plan_bridge_upload(
                &bwry_target,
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
                .record_upload_outcome(&bwry_target, &mono_frame, &outcome);
            let bwry_p2 = plan_bridge_upload(
                &bwry_target,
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
                &bwry_target,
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
            let target = PhysicalTargetId::canonicalize(&RouteAlias::new(&key));
            {
                let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
                cache.seed_config_for_test(
                    &target,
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
                        capacity_estimator_wire: None,
                        power_mode_wire: None,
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
                    exposure: 1.0,
                    saturation: 1.0,
                    tone_map_knee: 0.0,
                    auto_contrast: false,
                    gamma: None,
                    shadow_boost: None,
                    highlight_compress: None,
                    vibrance: None,
                    sharpen: None,
                    matte_px: None,
                    algorithm: "burkes".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
            assert_eq!(report.outcome, "completed");
            let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            let cached = cache.lookup_config(&target).unwrap();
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
                    exposure: 1.0,
                    saturation: 1.0,
                    tone_map_knee: 0.0,
                    auto_contrast: false,
                    gamma: None,
                    shadow_boost: None,
                    highlight_compress: None,
                    vibrance: None,
                    sharpen: None,
                    matte_px: None,
                    algorithm: "burkes".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
            assert_eq!(report.outcome, "completed");
            assert!(report.config_read_ok);
            assert_eq!(report.panel_width, 24);
            assert_eq!(report.panel_height, 8);
        }

        #[test]
        fn lan_upload_cancel_during_blackholed_connect_returns_promptly_and_stays_in_connecting() {
            let job_id = 104;
            let stages = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let stages_cb = Arc::clone(&stages);
            crate::progress::register_test_progress_sink(job_id, move |ev| {
                stages_cb.lock().unwrap().push(ev.stage);
            });

            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_bg = Arc::clone(&cancel);
            let trigger = thread::spawn(move || {
                thread::sleep(Duration::from_millis(60));
                cancel_bg.store(true, Ordering::SeqCst);
            });

            let tiny_png = vec![
                0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
                0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
                0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
                0xD7, 0x63, 0xF8, 0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59,
                0xE7, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
            ];

            let started = Instant::now();
            let err = lan_run_upload_session(
                LanUploadRequest {
                    job_id,
                    host: "192.0.2.1".to_owned(),
                    port: 2446,
                    device_key: "lan:BLACKHOLE_CANCEL".to_owned(),
                    encoded_image: tiny_png,
                    width: 24,
                    height: 8,
                    color_scheme_wire: 0,
                    drive_mode: None,
                    rotation_deg: 0,
                    fit_mode: "cover".to_owned(),
                    contrast: 1.0,
                    exposure: 1.0,
                    saturation: 1.0,
                    tone_map_knee: 0.0,
                    auto_contrast: false,
                    gamma: None,
                    shadow_boost: None,
                    highlight_compress: None,
                    vibrance: None,
                    sharpen: None,
                    matte_px: None,
                    algorithm: "burkes".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                cancel,
            )
            .expect_err("blackholed connect must cancel");
            let elapsed = started.elapsed();
            trigger.join().expect("cancel trigger");

            assert_eq!(err, "cancelled");
            assert!(
                elapsed < Duration::from_millis(600),
                "blackholed LAN connect cancel took too long: {elapsed:?}"
            );
            let seen = stages.lock().unwrap().clone();
            assert!(
                seen.iter().any(|s| s == "connecting"),
                "expected connecting stage, got {seen:?}"
            );
            assert!(
                !seen.iter().any(|s| s == "uploading"),
                "must not emit uploading before TCP Connected, got {seen:?}"
            );
            assert_eq!(seen.last().map(String::as_str), Some("cancelled"));
        }
    }
}

pub use imp::{lan_claim_device_sec2, lan_discover_tags, lan_probe_tag, lan_run_upload_session};
