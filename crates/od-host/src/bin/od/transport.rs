//! Shared CLI transport wiring: vault auth, frame budgets, async executors, and device probing.

use std::env;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use od_host::auth::VaultAuthenticator;
use od_host::coordinator::ports::MemoryStorage;
use od_host::coordinator::types::{
    CallerId, CallerPermissions, ConnectionStateSnapshot, CoordinatorEffect, DeviceId,
    DeviceSnapshot, FailureReason, JobSpec, ResultLookup, RouteSelection, TerminalOutcome,
    TimeoutPhase,
};
use od_host::coordinator::{Coordinator, CoordinatorEvent, WakePlan};
use od_host::lan::LanTargetResolveError;
use od_host::report::TransportBackend;
use od_host::scripted::find_scripted_device;
use od_host::update::{AsyncClock, AsyncTransport};
use od_host::vault::{AuthProtocol, KeyMaterial, SharedDeviceVault};

use super::lan_target::{self, CliLanResolveError, CliResolvedLanTarget};
use super::{interrupt, CliTransportChoice};

/// Selects the initial [`od_proto::budget::ProtectionOverhead`] for a CLI
/// transport session from an explicit `--encryption-key` / `OD_ENCRYPTION_KEY`
/// or a claimed SEC2 record in [`open_cli_vault`] (`OD-165` / `OD-33`).
#[cfg_attr(not(feature = "ble-btleplug"), allow(dead_code))]
pub(crate) fn configured_cli_protection_overhead(
    device_key: &str,
    encryption_key: Option<&[u8; 16]>,
) -> od_proto::budget::ProtectionOverhead {
    configured_cli_protection_overhead_for_keys(&[device_key.to_string()], encryption_key)
}

pub(crate) fn configured_cli_protection_overhead_for_keys(
    device_keys: &[String],
    encryption_key: Option<&[u8; 16]>,
) -> od_proto::budget::ProtectionOverhead {
    if encryption_key.is_some() {
        return od_proto::budget::ProtectionOverhead::Sec2H2d;
    }
    let probe_id = DeviceId(1);
    let auth = build_cli_authenticator_for_keys(probe_id, device_keys, None);
    auth.configured_protection_overhead(probe_id)
}

/// Record-sealing byte expansion added on top of an unsealed `[cmd_hi, cmd_lo, ...]`
/// command frame (`OD_SEC2_SEALED_OVERHEAD_H2D = 18` includes the 2-byte command
/// opcode already counted in `Coordinator`'s frame budget, so sealing adds `4 B ctr + 12 B tag = 16 B`).
const fn record_expansion_bytes(overhead: od_proto::budget::ProtectionOverhead) -> usize {
    match overhead {
        od_proto::budget::ProtectionOverhead::Plain => 0,
        od_proto::budget::ProtectionOverhead::Sec2H2d => {
            (od_proto::generated::wire_constants::OD_SEC2_SEALED_OVERHEAD_H2D as usize)
                .saturating_sub(2)
        }
        other => other.bytes(),
    }
}

/// Checked CLI plaintext command-frame budget after accounting for session
/// [`od_proto::budget::ProtectionOverhead`] (`OD-165` / `OD-172`). Rejects routes
/// too small to carry even a 2-byte command header instead of clamping upward to 20 bytes.
pub(crate) fn effective_cli_payload(
    raw_payload: usize,
    overhead: od_proto::budget::ProtectionOverhead,
) -> Result<usize, String> {
    let overhead_bytes = record_expansion_bytes(overhead);
    od_proto::budget::effective_plaintext_budget(
        raw_payload,
        overhead_bytes,
        od_host::coordinator::types::MIN_VIABLE_ROUTE_PAYLOAD,
    )
    .map(|cap| cap.0)
    .map_err(|err| {
        format!(
            "route payload budget too small (raw={raw_payload} B, overhead={overhead_bytes} B): {err:?}"
        )
    })
}

pub(crate) fn resolve_transport_choice(
    choice: CliTransportChoice,
    device_id: &str,
    timeout_ms: Option<u64>,
) -> Result<(TransportBackend, Option<CliResolvedLanTarget>), CliLanResolveError> {
    let CliTransportChoice::Auto = choice else {
        let CliTransportChoice::Explicit(t) = choice else {
            unreachable!();
        };
        return Ok((t, None));
    };
    if find_scripted_device(device_id).is_some() {
        return Ok((TransportBackend::Scripted, None));
    }
    match lan_target::resolve_cli_lan_target(device_id, timeout_ms) {
        Ok(lan) => Ok((TransportBackend::Tcp, Some(lan))),
        Err(err)
            if matches!(
                err.kind,
                LanTargetResolveError::Ambiguous(_)
                    | LanTargetResolveError::UnsupportedTransport(_)
                    | LanTargetResolveError::InvalidQuery(_)
            ) =>
        {
            Err(err)
        }
        Err(err) => {
            if cfg!(feature = "ble-btleplug") {
                Ok((TransportBackend::Ble, None))
            } else {
                Err(err)
            }
        }
    }
}

pub(crate) fn block_on_pair<F: Future, D: Future>(driver_fut: D, client_fut: F) -> F::Output {
    let mut drv = pin!(driver_fut);
    let mut cli = pin!(client_fut);
    let mut cx = Context::from_waker(Waker::noop());
    let mut drv_done = false;
    loop {
        if let Poll::Ready(out) = cli.as_mut().poll(&mut cx) {
            return out;
        }
        if !drv_done && drv.as_mut().poll(&mut cx).is_ready() {
            drv_done = true;
        }
        if let Poll::Ready(out) = cli.as_mut().poll(&mut cx) {
            return out;
        }
        if drv_done {
            panic!("display driver exited before client future resolved");
        }
        thread::sleep(Duration::from_millis(1));
    }
}

pub(crate) fn block_on_single<F: Future>(fut: F) -> F::Output {
    let mut pinned = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(out) = pinned.as_mut().poll(&mut cx) {
            return out;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

pub(crate) enum Select2<A, B> {
    First(A),
    Second(B),
}

pub(crate) async fn select2<A, B, FA: Future<Output = A>, FB: Future<Output = B>>(
    fa: FA,
    fb: Option<FB>,
) -> Select2<A, B> {
    let mut fa = pin!(fa);
    let mut fb = pin!(fb);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(a) = fa.as_mut().poll(cx) {
            return Poll::Ready(Select2::First(a));
        }
        if let Some(b_fut) = fb.as_mut().as_pin_mut() {
            if let Poll::Ready(b) = b_fut.poll(cx) {
                return Poll::Ready(Select2::Second(b));
            }
        }
        Poll::Pending
    })
    .await
}

pub(crate) fn open_cli_vault() -> Option<SharedDeviceVault> {
    if let Ok(path) = env::var("OD_VAULT_PATH") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return SharedDeviceVault::open_protected(trimmed).ok();
        }
    }
    let home = env::var_os("HOME")?;
    let path = std::path::PathBuf::from(home)
        .join(".config")
        .join("opendisplay")
        .join("device_vault.sqlite3");
    SharedDeviceVault::open_protected(path).ok()
}

#[cfg_attr(not(feature = "ble-btleplug"), allow(dead_code))]
pub(crate) fn build_cli_authenticator(
    dev: DeviceId,
    device_key: &str,
    encryption_key: Option<[u8; 16]>,
) -> VaultAuthenticator {
    build_cli_authenticator_for_keys(dev, &[device_key.to_string()], encryption_key)
}

pub(crate) fn build_cli_authenticator_for_keys(
    dev: DeviceId,
    device_keys: &[String],
    encryption_key: Option<[u8; 16]>,
) -> VaultAuthenticator {
    let vault = open_cli_vault();
    let mut auth = match vault.clone() {
        Some(v) => VaultAuthenticator::with_vault(v),
        None => VaultAuthenticator::unclaimed_only(),
    };
    let selected_key = device_keys
        .iter()
        .find(|candidate| {
            let Some(v) = vault.as_ref() else {
                return false;
            };
            let mut probe = VaultAuthenticator::with_vault(v.clone());
            probe.bind_device(dev, candidate.as_str());
            probe.device_requires_auth(dev)
                || probe.configured_protection_overhead(dev)
                    != od_proto::budget::ProtectionOverhead::Plain
        })
        .or_else(|| device_keys.first());
    if let Some(k) = selected_key {
        auth.bind_device(dev, k.as_str());
    }
    if let Some(key) = encryption_key {
        auth = auth.with_override_key(AuthProtocol::Sec2Ecdh, KeyMaterial::from_bytes(key), None);
    }
    auth
}

#[derive(Debug)]
pub(crate) enum ProbeError {
    Cancelled,
    Failed(String),
}

async fn cancel_probe_jobs<T: AsyncTransport>(
    coord: &mut Coordinator<MemoryStorage>,
    transport: &mut T,
    now_ms: u64,
    caller: &CallerId,
    jobs: &[(bool, od_host::coordinator::types::JobId)],
) {
    for &(done, job) in jobs {
        if done {
            continue;
        }
        if let Ok(eff) = coord.cancel_job(now_ms, caller, job) {
            if !eff.is_empty() {
                transport.dispatch(eff, now_ms).await;
            }
        }
    }
}

struct ProbeProgress {
    ident_job: od_host::coordinator::types::JobId,
    cfg_job: od_host::coordinator::types::JobId,
    ident_done: Option<TerminalOutcome>,
    cfg_done: Option<TerminalOutcome>,
    cancelling: bool,
}

fn check_probe_completions(
    coord: &mut Coordinator<MemoryStorage>,
    now_ms: u64,
    caller: &CallerId,
    state: &mut ProbeProgress,
) -> Result<(), ProbeError> {
    if state.ident_done.is_none() {
        if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, caller, state.ident_job) {
            let connect_failed = !state.cancelling
                && matches!(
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
                let _ = coord.cancel_job(now_ms, caller, state.cfg_job);
                return Err(ProbeError::Failed(format!(
                    "device probe failed: ident={out:?}"
                )));
            }
            state.ident_done = Some(out);
        }
    }
    if state.cfg_done.is_none() {
        if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, caller, state.cfg_job) {
            state.cfg_done = Some(out);
        }
    }
    Ok(())
}

async fn finalize_probe_snapshot<T: AsyncTransport, C: AsyncClock>(
    coord: &Coordinator<MemoryStorage>,
    dev: DeviceId,
    transport: &mut T,
    clock: &mut C,
    disconnect_after: bool,
    id_out: &TerminalOutcome,
    cfg_out: &TerminalOutcome,
) -> Result<DeviceSnapshot, ProbeError> {
    let snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .ok_or_else(|| ProbeError::Failed("probed device missing from snapshot".to_string()))?;
    if disconnect_after {
        if let ConnectionStateSnapshot::Connected {
            handle, generation, ..
        } = snap.connection
        {
            transport
                .dispatch(
                    vec![CoordinatorEffect::Disconnect {
                        device_id: dev,
                        handle,
                        generation,
                    }],
                    clock.now_ms(),
                )
                .await;
        }
    }
    let cfg_ok = matches!(cfg_out, TerminalOutcome::Completed(_));
    let id_ok = matches!(id_out, TerminalOutcome::Completed(_));
    if !cfg_ok && !id_ok {
        return Err(ProbeError::Failed(format!(
            "device probe failed: ident={id_out:?}, config={cfg_out:?}"
        )));
    }
    Ok(snap)
}

pub(crate) async fn probe_device<T: AsyncTransport, C: AsyncClock>(
    coord: &mut Coordinator<MemoryStorage>,
    dev: DeviceId,
    transport: &mut T,
    clock: &mut C,
    auth: &mut VaultAuthenticator,
    disconnect_after: bool,
) -> Result<DeviceSnapshot, ProbeError> {
    if interrupt::is_interrupted() {
        return Err(ProbeError::Cancelled);
    }
    let caller = CallerId::new("od-cli-probe");
    let now = clock.now_ms();
    let permissions = CallerPermissions {
        require_auth: auth.device_requires_auth(dev),
        ..CallerPermissions::default()
    };
    let ident_job = coord
        .submit_job(
            now,
            caller.clone(),
            permissions,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .map_err(|e| ProbeError::Failed(format!("submit ReadIdent failed: {e:?}")))?;
    let cfg_job = coord
        .submit_job(
            now,
            caller.clone(),
            permissions,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .map_err(|e| ProbeError::Failed(format!("submit ReadConfig failed: {e:?}")))?;

    let mut state = ProbeProgress {
        ident_job,
        cfg_job,
        ident_done: None,
        cfg_done: None,
        cancelling: false,
    };
    let mut cancel_deadline: Option<std::time::Instant> = None;
    let mut pending_event: Option<CoordinatorEvent> = None;

    loop {
        let now_ms = clock.now_ms();
        if interrupt::is_interrupted() && !state.cancelling {
            state.cancelling = true;
            cancel_deadline = Some(std::time::Instant::now() + Duration::from_secs(3));
            let jobs = [
                (state.ident_done.is_some(), state.ident_job),
                (state.cfg_done.is_some(), state.cfg_job),
            ];
            cancel_probe_jobs(coord, transport, now_ms, &caller, &jobs).await;
        }
        let turn = coord.step_turn(now_ms, pending_event.take(), auth);
        let eff = turn.effects.into_vec();
        if !eff.is_empty() {
            transport.dispatch(eff, now_ms).await;
        }
        check_probe_completions(coord, now_ms, &caller, &mut state)?;
        if state.cancelling {
            let finished = state.ident_done.is_some() && state.cfg_done.is_some();
            if finished || cancel_deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                return Err(ProbeError::Cancelled);
            }
        } else if let (Some(id_out), Some(cfg_out)) = (&state.ident_done, &state.cfg_done) {
            return finalize_probe_snapshot(
                coord,
                dev,
                transport,
                clock,
                disconnect_after,
                id_out,
                cfg_out,
            )
            .await;
        }

        let sleep_fut = match turn.next_wake {
            WakePlan::Ready => continue,
            WakePlan::WaitUntil(d) => Some(clock.sleep_until(d)),
            WakePlan::Parked => None,
        };
        let wait_fut = async {
            match select2(transport.next_event(), sleep_fut).await {
                Select2::First(ev) => Some(ev),
                Select2::Second(()) => None,
            }
        };
        let intr_fut = (!state.cancelling).then(interrupt::wait_for_interrupt);
        match select2(wait_fut, intr_fut).await {
            Select2::First(Some(Some(ev))) => pending_event = Some(ev),
            Select2::First(Some(None)) if state.cancelling => return Err(ProbeError::Cancelled),
            Select2::First(Some(None)) => {
                return Err(ProbeError::Failed(
                    "transport closed before probe completed".into(),
                ));
            }
            Select2::First(None) | Select2::Second(()) => {}
        }
    }
}

#[cfg(feature = "ble-btleplug")]
pub(crate) fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

#[cfg(feature = "ble-btleplug")]
pub(crate) struct BleDisconnectGuard(pub(crate) od_host::ble::btleplug_backend::BtleplugTransport);

#[cfg(feature = "ble-btleplug")]
impl Drop for BleDisconnectGuard {
    fn drop(&mut self) {
        self.0.disconnect_blocking();
    }
}
