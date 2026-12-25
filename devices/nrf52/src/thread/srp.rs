//! OpenThread IPv6 address monitoring and SRP (`_opendisplay._tcp`)
//! service registration driver.

use core::net::Ipv6Addr;

use embassy_futures::select::{select3, Either3};
use embassy_net::{ConfigV6, Ipv6Cidr, Stack, StaticConfigV6};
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
}

impl<'a, 'ot> SrpRegistrar<'a, 'ot> {
    pub(super) fn new(
        ot: &'a OpenThread<'ot>,
        identity: &'a NetDeviceIdentity,
        display: DisplayConfiguration,
    ) -> Self {
        Self {
            ot,
            identity,
            display,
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
        if let Err(err) = self.ot.srp_add_service(&SrpService {
            name: "_opendisplay._tcp",
            instance_name: self.identity.instance(),
            subtype_labels: core::iter::empty(),
            txt_entries: pairs[..count].iter().copied(),
            port: OPENDISPLAY_TCP_PORT,
            priority: 0,
            weight: 0,
            lease_secs: 0,
            key_lease_secs: 0,
        }) {
            defmt::warn!(
                "thread: srp_add_service _opendisplay._tcp failed: {:?}",
                err
            );
            return false;
        }
        true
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
    idle_ms: u16,
) -> ! {
    let mut last_addr: Option<Ipv6Addr> = None;
    let mut last_role = None;
    let mut last_csl_supported: Option<bool> = None;
    let mut srp_sched = DiscoveryPublisherState::new(DiscoveryPolicy::thread_srp_default());
    srp_sched.seed_initial_result(initial_srp_ok, Instant::now().as_millis());

    loop {
        let role = ot.device_role();
        if !crate::app::TELEMETRY.is_ip_transfer_active()
            && matches!(role, openthread::DeviceRole::Child)
        {
            let csl_supported = ot.is_csl_supported();
            if last_csl_supported != Some(csl_supported) {
                last_csl_supported = Some(csl_supported);
                let csl_active = super::apply_sleepy_mode(ot, idle_ms, csl_supported);
                crate::usb_println!(
                    "thread: idle mode -> {} (parent_csl={})",
                    if csl_active { "SSED(CSL 2s)" } else { "SED" },
                    csl_supported
                );
            }
        }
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
            crate::app::wait_msd_changed(),
        )
        .await
        {
            Either3::First(()) => {}
            Either3::Second(()) => publish_srp(registrar, &mut srp_sched),
            Either3::Third(()) => {
                srp_sched.mark_dirty();
                if srp_sched.should_publish(Instant::now().as_millis()) {
                    publish_srp(registrar, &mut srp_sched);
                }
            }
        }
    }
}
