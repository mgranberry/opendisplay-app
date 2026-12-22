//! OpenThread IPv6 address monitoring and SRP (`_opendisplay._tcp` / `_udp`)
//! service registration driver.

use core::net::Ipv6Addr;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_futures::select::{select, select3, Either, Either3};
use embassy_net::{ConfigV6, Ipv6Cidr, Stack, StaticConfigV6};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Instant, Timer};
use od_device::DisplayConfiguration;
use od_device_net::discovery::{
    FormattedTxt, NetDeviceIdentity, NetLinkKind, MAX_TXT_ENTRIES, OPENDISPLAY_TCP_PORT,
};
use od_device_net::discovery_state::{DiscoveryPolicy, DiscoveryPublisherState};
use openthread::enet::{EnetLinkState, EnetStateRunner};
use openthread::{OpenThread, SrpConf, SrpService};

pub(super) struct SrpRegistrar<'a, 'ot> {
    ot: &'a OpenThread<'ot>,
    identity: &'a NetDeviceIdentity,
    display: DisplayConfiguration,
    udp_service_bound: &'a AtomicBool,
}

impl<'a, 'ot> SrpRegistrar<'a, 'ot> {
    pub(super) fn new(
        ot: &'a OpenThread<'ot>,
        identity: &'a NetDeviceIdentity,
        display: DisplayConfiguration,
        udp_service_bound: &'a AtomicBool,
    ) -> Self {
        Self {
            ot,
            identity,
            display,
            udp_service_bound,
        }
    }

    pub(super) fn register(&self, refresh: bool) -> bool {
        if refresh {
            let _ = self.ot.srp_remove_all(true);
        }
        // `srp_remove_all(true)` calls `otSrpClientClearHostAndServices` and resets
        // `srp.conf_taken = false`, wiping hostname and auto-host-address config;
        // always (re-)apply `SrpConf` before adding services so refreshes publish.
        let mut srp_conf = SrpConf::new();
        srp_conf.host_name = self.identity.host();
        if let Err(err) = self.ot.srp_set_conf(&srp_conf) {
            defmt::warn!("thread: srp_set_conf failed: {:?}", err);
            return false;
        }
        let meta = self.identity.canonical_txt_metadata_for_net(
            self.display,
            crate::app::current_msd_bytes(),
            NetLinkKind::Thread,
        );
        let formatted = FormattedTxt::from_metadata(&meta);
        let mut pairs = [("", &[][..]); MAX_TXT_ENTRIES];
        let count = formatted.entries(&mut pairs);
        let services: &[&str] = if self.udp_service_bound.load(Ordering::Acquire) {
            &["_opendisplay._tcp", "_opendisplay._udp"]
        } else {
            &["_opendisplay._tcp"]
        };
        let mut ok = true;
        for &svc_name in services {
            if let Err(err) = self.ot.srp_add_service(&SrpService {
                name: svc_name,
                instance_name: self.identity.instance(),
                subtype_labels: core::iter::empty(),
                txt_entries: pairs[..count].iter().copied(),
                port: OPENDISPLAY_TCP_PORT,
                priority: 0,
                weight: 0,
                lease_secs: 0,
                key_lease_secs: 0,
            }) {
                ok = false;
                defmt::warn!("thread: srp_add_service {} failed: {:?}", svc_name, err);
            }
        }
        ok
    }
}

fn publish_srp(registrar: &SrpRegistrar<'_, '_>, srp_sched: &mut DiscoveryPublisherState) {
    if let Some(tok) = srp_sched.begin_publish() {
        let ok = registrar.register(true);
        let now_ms = Instant::now().as_millis();
        if ok {
            srp_sched.on_publish_ok(tok, now_ms);
        } else {
            srp_sched.on_publish_err(tok, now_ms);
        }
    }
}

/// Tracks OpenThread OMR / mesh-local IPv6 addresses, pushes them into
/// `embassy-net`, and drives SRP publication via [`DiscoveryPublisherState`].
pub(super) async fn run_addr_and_srp(
    ot: &OpenThread<'_>,
    stack: Stack<'_>,
    state_runner: EnetStateRunner<'_>,
    registrar: &SrpRegistrar<'_, '_>,
    initial_srp_ok: bool,
    srp_udp_bound_sig: &Signal<CriticalSectionRawMutex, ()>,
) -> ! {
    let mut last_addr: Option<Ipv6Addr> = None;
    let mut last_role = None;
    let mut srp_sched = DiscoveryPublisherState::new(DiscoveryPolicy::thread_srp_default());
    srp_sched.seed_initial_result(initial_srp_ok, Instant::now().as_millis());

    loop {
        let role = ot.device_role();
        let ml_prefix = ot.mesh_local_prefix();
        let mut omr: Option<(Ipv6Addr, u8)> = None;
        let mut mesh_local: Option<(Ipv6Addr, u8)> = None;
        let _ = ot.ipv6_addrs(|entry| {
            if let Some((addr, prefix)) = entry {
                let octets = addr.octets();
                let is_link_local = octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80;
                if !is_link_local {
                    if octets[..8] != ml_prefix {
                        if omr.is_none() {
                            omr = Some((addr, prefix));
                        }
                    } else if mesh_local.is_none() {
                        mesh_local = Some((addr, prefix));
                    }
                }
            }
            Ok(())
        });

        if let Some((addr, prefix)) = omr.or(mesh_local) {
            if last_addr != Some(addr) {
                let addr_changed_while_up = last_addr.is_some();
                last_addr = Some(addr);
                last_role = Some(role);
                stack.set_config_v6(ConfigV6::Static(StaticConfigV6 {
                    address: Ipv6Cidr::new(addr, prefix),
                    gateway: None,
                    dns_servers: heapless::Vec::new(),
                }));
                state_runner.set_link_state(EnetLinkState::Up);
                srp_sched.on_bind_state(true);
                if addr_changed_while_up {
                    srp_sched.on_endpoint_changed();
                }
                defmt::info!("thread: ipv6 up role={:?}", role);
                crate::usb_println!(
                    "thread: ipv6={}/{} role={:?} omr={}",
                    addr,
                    prefix,
                    role,
                    omr.is_some()
                );
            } else if last_role != Some(role) {
                last_role = Some(role);
                crate::usb_println!("thread: role={:?}", role);
            }
        } else {
            if last_addr.take().is_some() {
                state_runner.set_link_state(EnetLinkState::Down);
                srp_sched.on_bind_state(false);
                crate::usb_println!("thread: ipv6 lost role={:?}", role);
            }
            if last_role != Some(role) {
                last_role = Some(role);
                crate::usb_println!("thread: role={:?}", role);
            }
        }

        // Deadlines, 30s retry floor, and no-address sleep are owned by
        // `DiscoveryPublisherState` (`OD-160`, `T4`).
        let srp_timer_fut = async {
            match srp_sched.next_deadline_ms() {
                Some(due_ms) => Timer::at(Instant::from_millis(due_ms)).await,
                None => core::future::pending().await,
            }
        };
        match select3(
            ot.wait_changed(),
            srp_timer_fut,
            select(crate::app::wait_msd_changed(), srp_udp_bound_sig.wait()),
        )
        .await
        {
            Either3::First(()) => {}
            Either3::Second(()) => publish_srp(registrar, &mut srp_sched),
            Either3::Third(Either::Second(())) => {
                // UDP socket just became bound: republish SRP immediately so
                // `_opendisplay._udp` does not lag until the 240s refresh (R5).
                srp_sched.on_endpoint_changed();
                publish_srp(registrar, &mut srp_sched);
            }
            Either3::Third(Either::First(())) => {
                srp_sched.mark_dirty();
                if srp_sched.should_publish(Instant::now().as_millis()) {
                    publish_srp(registrar, &mut srp_sched);
                }
            }
        }
    }
}
