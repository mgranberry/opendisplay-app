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
    use crate::progress::{
        upload_progress_phase, JobProgressGuard, STAGE_CONNECTING_FRACTION,
        STAGE_DITHERING_FRACTION, STAGE_READING_CONFIG_FRACTION, UPLOAD_PROGRESS_START,
    };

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

    struct LanSessionCore {
        coord: Coordinator<MemoryStorage>,
        dev: DeviceId,
        auth: VaultAuthenticator,
        transport: VaultAuthTransport<LanTransport>,
        clock: SystemAsyncClock,
    }

    fn init_lan_session_core(
        host: &str,
        port: u16,
        device_key: &str,
        panel_hint: Option<(u16, u16)>,
    ) -> Result<LanSessionCore, String> {
        let clock = SystemAsyncClock::new();
        let max_payload = effective_lan_max_payload(host);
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
                        max_payload,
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
        let auth = crate::cache::build_bridge_authenticator(dev, device_key);
        let endpoint = format!("{host}:{port}");
        let raw_transport = LanTransport::new(&endpoint, clock.clone());
        let transport = VaultAuthTransport::new(raw_transport, auth.auth_handle(), max_payload);
        Ok(LanSessionCore {
            coord,
            dev,
            auth,
            transport,
            clock,
        })
    }

    fn check_lan_probe_completions(
        coord: &mut Coordinator<MemoryStorage>,
        now_ms: u64,
        caller: &CallerId,
        ident_job: od_host::coordinator::types::JobId,
        cfg_job: od_host::coordinator::types::JobId,
        ident_done: &mut Option<TerminalOutcome>,
        cfg_done: &mut Option<TerminalOutcome>,
    ) -> Result<bool, String> {
        if ident_done.is_none() {
            if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, caller, ident_job) {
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
                    let _ = coord.cancel_job(now_ms, caller, cfg_job);
                    return Err(format!("LAN connect failed: {out:?}"));
                }
                *ident_done = Some(out);
            }
        }
        if cfg_done.is_none() {
            if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, caller, cfg_job) {
                *cfg_done = Some(out);
            }
        }
        Ok(ident_done.is_some() && cfg_done.is_some())
    }

    async fn run_lan_probe_phase(
        host: &str,
        port: u16,
        device_key: &str,
        panel_hint: Option<(u16, u16)>,
        cancel_flag: &AtomicBool,
        mut on_reading_config: Option<&mut dyn FnMut()>,
    ) -> Result<ConnectedLanSession, String> {
        let mut core = init_lan_session_core(host, port, device_key, panel_hint)?;
        let connected_observed = core.transport.inner().connected_flag();
        let mut reading_emitted = false;
        let permissions = CallerPermissions {
            require_auth: core.auth.device_requires_auth(core.dev),
            ..CallerPermissions::default()
        };
        let caller = CallerId::new("od-bridge-lan");
        let now_ms = core.clock.now_ms();
        let ident_job = core
            .coord
            .submit_job(
                now_ms,
                caller.clone(),
                permissions,
                core.dev,
                RouteSelection::Automatic,
                JobSpec::ReadIdent,
            )
            .map_err(|e| format!("ReadIdent submit failed: {e:?}"))?;
        let cfg_job = core
            .coord
            .submit_job(
                now_ms,
                caller.clone(),
                permissions,
                core.dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .map_err(|e| format!("ReadConfig submit failed: {e:?}"))?;

        let mut ident_done: Option<TerminalOutcome> = None;
        let mut cfg_done: Option<TerminalOutcome> = None;
        let mut pending_event: Option<od_host::coordinator::CoordinatorEvent> = None;
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                core.transport.inner().cancel_pending_connect();
                return Err("cancelled".to_owned());
            }
            if !reading_emitted && connected_observed.load(Ordering::Acquire) {
                reading_emitted = true;
                if let Some(cb) = on_reading_config.as_deref_mut() {
                    cb();
                }
            }
            let now_ms = core.clock.now_ms();
            let turn = core
                .coord
                .step_turn(now_ms, pending_event.take(), &mut core.auth);
            let eff = turn.effects.into_vec();
            if !eff.is_empty() {
                core.transport.dispatch(eff, now_ms).await;
            }
            if check_lan_probe_completions(
                &mut core.coord,
                now_ms,
                &caller,
                ident_job,
                cfg_job,
                &mut ident_done,
                &mut cfg_done,
            )? {
                break;
            }
            let sleep_fut = match turn.next_wake {
                od_host::coordinator::WakePlan::Ready => continue,
                od_host::coordinator::WakePlan::WaitUntil(d) => Some(core.clock.sleep_until(d)),
                od_host::coordinator::WakePlan::Parked => None,
            };
            match select2(core.transport.next_event(), sleep_fut).await {
                Select2::First(Some(ev)) => pending_event = Some(ev),
                Select2::First(None) => {
                    if cancel_flag.load(Ordering::SeqCst) {
                        return Err("cancelled".to_owned());
                    }
                    return Err("LAN transport closed during probe".to_owned());
                }
                Select2::Second(()) => {}
            }
        }

        let snap = core
            .coord
            .snapshot()
            .devices
            .into_iter()
            .find(|d| d.device_id == core.dev)
            .ok_or_else(|| "probed LAN device missing from coordinator".to_owned())?;
        let ident_read_ok = matches!(ident_done, Some(TerminalOutcome::Completed(_)));
        let config_read_ok = matches!(cfg_done, Some(TerminalOutcome::Completed(_)));
        if !ident_read_ok && !config_read_ok && snap.panel.is_none() && panel_hint.is_none() {
            if cancel_flag.load(Ordering::SeqCst) {
                return Err("cancelled".to_owned());
            }
            return Err(format!(
                "LAN probe failed: ident={ident_done:?}, config={cfg_done:?}"
            ));
        }
        Ok(ConnectedLanSession {
            coord: core.coord,
            dev: core.dev,
            auth: core.auth,
            transport: core.transport,
            clock: core.clock,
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
            run_lan_probe_phase(&host, port, &device_key, None, &cancel_flag, None),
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

    type LanSendRequest = SendRequest<crate::prepare::PreparedUploadRequest>;

    struct LanPreparedUpload {
        session: ConnectedLanSession,
        send_req: LanSendRequest,
        snap_opt: Option<DeviceSnapshot>,
        config_read_ok: bool,
        panel_w: u16,
        panel_h: u16,
    }

    fn open_lan_upload_session(
        req: &LanUploadRequest,
        progress: &mut JobProgressGuard,
        cancel_flag: &AtomicBool,
    ) -> Result<ConnectedLanSession, String> {
        let panel_hint = (req.width > 0 && req.height > 0).then_some((req.width, req.height));
        let Some((panel_w, panel_h)) = panel_hint else {
            let mut emit_reading = || {
                progress.emit("reading_config", STAGE_READING_CONFIG_FRACTION, 0, 0, 0);
            };
            return block_on_cancellable(
                run_lan_probe_phase(
                    &req.host,
                    req.port,
                    &req.device_key,
                    panel_hint,
                    cancel_flag,
                    Some(&mut emit_reading),
                ),
                cancel_flag,
            )?;
        };

        let mut core = init_lan_session_core(
            &req.host,
            req.port,
            &req.device_key,
            Some((panel_w, panel_h)),
        )?;
        let route_alias = RouteAlias::new(&req.device_key);
        let target_id = PhysicalTargetId::canonicalize(&route_alias);
        let cached_snap = device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_snapshot(&target_id);
        let probe_state = if let Some(snap) = cached_snap {
            core.coord.seed_cached_snapshot(core.dev, &snap);
            LanProbeState::Probed {
                snap: Box::new(snap),
                config_read_ok: true,
            }
        } else {
            LanProbeState::FastPath { panel_w, panel_h }
        };
        Ok(ConnectedLanSession {
            coord: core.coord,
            dev: core.dev,
            auth: core.auth,
            transport: core.transport,
            clock: core.clock,
            probe_state,
        })
    }

    fn build_lan_prep_input(
        req: &LanUploadRequest,
        route_alias: RouteAlias,
    ) -> UploadPreparationInput {
        UploadPreparationInput {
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
        }
    }

    fn validate_and_prepare_lan_upload(
        req: &LanUploadRequest,
        mut session: ConnectedLanSession,
        progress: &mut JobProgressGuard,
    ) -> Result<LanPreparedUpload, String> {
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

        let prep_input = build_lan_prep_input(req, route_alias);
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
                progress.emit("dithering", STAGE_DITHERING_FRACTION, 0, 0, 0);
                dither_upload_source(pw, ph, scheme, &palette, source, settings)
            },
        )?;

        // Resolve live LAN route budget strictly at send time (`OD-170`).
        let live_budget =
            RouteBudget::resolve(RouteKindTag::LanTcp, effective_lan_max_payload(&req.host))?;
        let send_req = SendRequest::bind_route(prepared.target_id().clone(), prepared, live_budget);
        let frame = send_req.prepared().frame();
        progress.panel_width = frame.width;
        progress.panel_height = frame.height;
        progress.color_scheme_wire = frame.scheme as u8;

        if !config_read_ok {
            session.coord.set_transfer_capabilities(
                session.dev,
                od_proto::direct::TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: frame.scheme == ColorScheme::Mono1Bpp,
                },
            );
        }

        Ok(LanPreparedUpload {
            session,
            send_req,
            snap_opt,
            config_read_ok,
            panel_w,
            panel_h,
        })
    }

    async fn execute_partial_with_fallback(
        display: &Display,
        send_req: &LanSendRequest,
        before: &od_host::update::IndexedFrame,
        drive_mode: Option<u8>,
        fallback_drive_mode: Option<u8>,
        supports_partial: bool,
    ) -> Result<od_host::update::UpdateOutcome, UpdateError> {
        let frame = send_req.prepared().frame();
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

    async fn execute_lan_upload_plan(
        display: &Display,
        send_req: &LanSendRequest,
    ) -> Result<od_host::update::UpdateOutcome, UpdateError> {
        let frame = send_req.prepared().frame();
        match *send_req.prepared().upload_plan() {
            BridgeUploadPlan::PartialWithFallback {
                ref before,
                drive_mode,
                fallback_drive_mode,
                supports_partial,
                ..
            } => {
                execute_partial_with_fallback(
                    display,
                    send_req,
                    before,
                    drive_mode,
                    fallback_drive_mode,
                    supports_partial,
                )
                .await
            }
            BridgeUploadPlan::Single {
                kind,
                drive_mode,
                establish_baseline,
            } => {
                let options = UpdateOptions {
                    drive_mode,
                    establish_baseline,
                    ..UpdateOptions::default()
                };
                if let Some(encoding) = send_req.prepared().multipass().cloned() {
                    let multipass = od_host::update::MultipassFrame {
                        frame: frame.clone(),
                        encoding,
                    };
                    display.update_with_options(kind, multipass, options).await
                } else {
                    display.update_with_options(kind, frame, options).await
                }
            }
        }
    }

    fn drain_lan_upload_progress(
        display: &Display,
        connected_observed: &AtomicBool,
        uploading_emitted: &mut bool,
        refreshed_emitted: &mut bool,
        progress: &mut JobProgressGuard,
        raw_bytes: u64,
    ) {
        if !*uploading_emitted && connected_observed.load(Ordering::Acquire) {
            *uploading_emitted = true;
            progress.emit("uploading", UPLOAD_PROGRESS_START, 0, 0, raw_bytes);
        }
        for ev in display.drain_events() {
            let UpdateEventKind::Progress {
                units: od_host::update::UpdateProgressUnits::Bytes,
                sent,
                completed,
                total,
            } = ev.kind
            else {
                continue;
            };
            if !connected_observed.load(Ordering::Acquire) && sent == 0 && completed == 0 {
                continue;
            }
            *uploading_emitted = true;
            let (stage, frac, s, a, denom) =
                upload_progress_phase(sent, completed, total.unwrap_or(raw_bytes));
            if stage == "refreshing" && !*refreshed_emitted {
                *refreshed_emitted = true;
                progress.emit(stage, frac, s, a, denom);
            } else if !*refreshed_emitted {
                progress.emit(stage, frac, s, a, denom);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_lan_transfer_report(
        req: &LanUploadRequest,
        send_req: &LanSendRequest,
        config_read_ok: bool,
        panel_w: u16,
        panel_h: u16,
        snap_opt: Option<&DeviceSnapshot>,
        started: Instant,
        outcome: &str,
        retransmissions: u64,
        error: Option<String>,
    ) -> TransferSessionReport {
        let raw_bytes = send_req.prepared().raw_bytes();
        let max_payload = send_req.route_budget().max_payload_bytes() as u32;
        let e2e_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        TransferSessionReport {
            job_id: req.job_id,
            connection_id: 0,
            device_key: req.device_key.clone(),
            simulated: false,
            att_mtu: None,
            max_write_value: max_payload,
            max_write_nr_value: max_payload,
            config_read_ok,
            panel_width: panel_w,
            panel_height: panel_h,
            color_scheme_wire: send_req.prepared().frame().scheme as u8,
            compressed_upload: snap_opt
                .is_some_and(|s| s.transfer_capabilities.supports_compression),
            outcome: outcome.to_owned(),
            writes: 0,
            retransmissions,
            raw_bytes,
            encoded_bytes: raw_bytes,
            transfer_us: e2e_us,
            refresh_us: 0,
            e2e_us,
            error,
        }
    }

    fn cancelled_lan_report_early(
        req: &LanUploadRequest,
        started: Instant,
    ) -> TransferSessionReport {
        let max_payload = effective_lan_max_payload(&req.host) as u32;
        let e2e_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        TransferSessionReport {
            job_id: req.job_id,
            connection_id: 0,
            device_key: req.device_key.clone(),
            simulated: false,
            att_mtu: None,
            max_write_value: max_payload,
            max_write_nr_value: max_payload,
            config_read_ok: false,
            panel_width: req.width,
            panel_height: req.height,
            color_scheme_wire: req.color_scheme_wire,
            compressed_upload: false,
            outcome: "cancelled".to_owned(),
            writes: 0,
            retransmissions: 0,
            raw_bytes: 0,
            encoded_bytes: 0,
            transfer_us: e2e_us,
            refresh_us: 0,
            e2e_us,
            error: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_lan_upload_result(
        req: &LanUploadRequest,
        send_req: &LanSendRequest,
        config_read_ok: bool,
        panel_w: u16,
        panel_h: u16,
        snap_opt: Option<&DeviceSnapshot>,
        started: Instant,
        progress: &mut JobProgressGuard,
        transport_cancel: &LanTransport,
        cancel_flag: &AtomicBool,
        refreshed_emitted: bool,
        run_res: Result<Result<od_host::update::UpdateOutcome, UpdateError>, String>,
    ) -> Result<TransferSessionReport, String> {
        let raw_bytes = send_req.prepared().raw_bytes();
        let out = match run_res {
            Ok(Ok(out)) => out,
            Ok(Err(UpdateError::UncertainOutcome(reason))) => {
                transport_cancel.cancel_pending_connect();
                device_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .invalidate_baseline(send_req.target_id());
                progress.emit(
                    "uncertain",
                    progress.last_fraction,
                    progress.last_sent,
                    progress.last_acked,
                    raw_bytes,
                );
                return Ok(build_lan_transfer_report(
                    req,
                    send_req,
                    config_read_ok,
                    panel_w,
                    panel_h,
                    snap_opt,
                    started,
                    "uncertain",
                    0,
                    Some(reason),
                ));
            }
            Ok(Err(UpdateError::Cancelled)) => {
                transport_cancel.cancel_pending_connect();
                if refreshed_emitted {
                    device_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .invalidate_baseline(send_req.target_id());
                    progress.emit(
                        "uncertain",
                        progress.last_fraction,
                        progress.last_sent,
                        progress.last_acked,
                        raw_bytes,
                    );
                    return Ok(build_lan_transfer_report(
                        req,
                        send_req,
                        config_read_ok,
                        panel_w,
                        panel_h,
                        snap_opt,
                        started,
                        "uncertain",
                        0,
                        Some("cancelled during e-paper refresh after payload commit".to_owned()),
                    ));
                }
                progress.emit(
                    "cancelled",
                    progress.last_fraction,
                    progress.last_sent,
                    progress.last_acked,
                    raw_bytes,
                );
                return Ok(build_lan_transfer_report(
                    req,
                    send_req,
                    config_read_ok,
                    panel_w,
                    panel_h,
                    snap_opt,
                    started,
                    "cancelled",
                    0,
                    None,
                ));
            }
            Err(ref e) if e == "cancelled" => {
                transport_cancel.cancel_pending_connect();
                if refreshed_emitted {
                    device_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .invalidate_baseline(send_req.target_id());
                    progress.emit(
                        "uncertain",
                        progress.last_fraction,
                        progress.last_sent,
                        progress.last_acked,
                        raw_bytes,
                    );
                    return Ok(build_lan_transfer_report(
                        req,
                        send_req,
                        config_read_ok,
                        panel_w,
                        panel_h,
                        snap_opt,
                        started,
                        "uncertain",
                        0,
                        Some("cancelled during e-paper refresh after payload commit".to_owned()),
                    ));
                }
                progress.emit(
                    "cancelled",
                    progress.last_fraction,
                    progress.last_sent,
                    progress.last_acked,
                    raw_bytes,
                );
                return Ok(build_lan_transfer_report(
                    req,
                    send_req,
                    config_read_ok,
                    panel_w,
                    panel_h,
                    snap_opt,
                    started,
                    "cancelled",
                    0,
                    None,
                ));
            }
            Ok(Err(_)) | Err(_) if cancel_flag.load(Ordering::SeqCst) => {
                transport_cancel.cancel_pending_connect();
                if refreshed_emitted {
                    device_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .invalidate_baseline(send_req.target_id());
                    progress.emit(
                        "uncertain",
                        progress.last_fraction,
                        progress.last_sent,
                        progress.last_acked,
                        raw_bytes,
                    );
                    return Ok(build_lan_transfer_report(
                        req,
                        send_req,
                        config_read_ok,
                        panel_w,
                        panel_h,
                        snap_opt,
                        started,
                        "uncertain",
                        0,
                        Some("cancelled during e-paper refresh after payload commit".to_owned()),
                    ));
                }
                progress.emit(
                    "cancelled",
                    progress.last_fraction,
                    progress.last_sent,
                    progress.last_acked,
                    raw_bytes,
                );
                return Ok(build_lan_transfer_report(
                    req,
                    send_req,
                    config_read_ok,
                    panel_w,
                    panel_h,
                    snap_opt,
                    started,
                    "cancelled",
                    0,
                    None,
                ));
            }
            Ok(Err(e)) => {
                transport_cancel.cancel_pending_connect();
                if crate::cache::should_invalidate_cache_for_upload_error(&e) {
                    device_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .invalidate_for_reboot(send_req.target_id());
                }
                progress.emit(
                    "error",
                    progress.last_fraction,
                    progress.last_sent,
                    progress.last_acked,
                    raw_bytes,
                );
                return Err(format!("LAN upload failed: {e:?}"));
            }
            Err(e) => {
                transport_cancel.cancel_pending_connect();
                progress.emit(
                    "error",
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
            .record_upload_outcome(send_req.target_id(), send_req.prepared().frame(), &out);
        Ok(build_lan_transfer_report(
            req,
            send_req,
            config_read_ok,
            panel_w,
            panel_h,
            snap_opt,
            started,
            "completed",
            u64::from(out.retransmissions),
            None,
        ))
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
        progress.emit("connecting", STAGE_CONNECTING_FRACTION, 0, 0, 0);

        let session = match open_lan_upload_session(&req, &mut progress, &cancel_flag) {
            Ok(s) => s,
            Err(e) if e == "cancelled" || cancel_flag.load(Ordering::SeqCst) => {
                progress.emit(
                    "cancelled",
                    progress.last_fraction,
                    progress.last_sent,
                    progress.last_acked,
                    0,
                );
                return Ok(cancelled_lan_report_early(&req, started));
            }
            Err(e) => return Err(e),
        };
        let prepared = validate_and_prepare_lan_upload(&req, session, &mut progress)?;
        let LanPreparedUpload {
            session,
            send_req,
            snap_opt,
            config_read_ok,
            panel_w,
            panel_h,
        } = prepared;
        let raw_bytes = send_req.prepared().raw_bytes();
        if cancel_flag.load(Ordering::SeqCst) {
            progress.emit(
                "cancelled",
                progress.last_fraction,
                progress.last_sent,
                progress.last_acked,
                raw_bytes,
            );
            return Ok(build_lan_transfer_report(
                &req,
                &send_req,
                config_read_ok,
                panel_w,
                panel_h,
                snap_opt.as_ref(),
                started,
                "cancelled",
                0,
                None,
            ));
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
        } = *send_req.prepared().upload_plan()
        {
            driver.seed_verified_baseline(etag, before.clone());
        }

        // Keep progress honestly in `connecting` (or `dithering` if already prepared)
        // until TCP `Connected` is observed (`OD-183` / `OD-197`), never regressing fraction.
        let mut uploading_emitted = connected_observed.load(Ordering::Acquire);
        if uploading_emitted {
            progress.emit("uploading", UPLOAD_PROGRESS_START, 0, 0, raw_bytes);
        }
        let mut refreshed_emitted = false;
        let run_res = block_on_pair(
            driver.run(),
            execute_lan_upload_plan(&display, &send_req),
            &cancel_flag,
            || {
                drain_lan_upload_progress(
                    &display,
                    &connected_observed,
                    &mut uploading_emitted,
                    &mut refreshed_emitted,
                    &mut progress,
                    raw_bytes,
                );
            },
        );

        finalize_lan_upload_result(
            &req,
            &send_req,
            config_read_ok,
            panel_w,
            panel_h,
            snap_opt.as_ref(),
            started,
            &mut progress,
            &transport_cancel,
            &cancel_flag,
            refreshed_emitted,
            run_res,
        )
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
    mod tests;
}

pub use imp::{lan_claim_device_sec2, lan_discover_tags, lan_probe_tag, lan_run_upload_session};
