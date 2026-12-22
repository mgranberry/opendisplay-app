//! Multicast DNS (`_opendisplay._tcp` / `_udp`) responder and scheduler backed
//! by [`DiscoveryPublisherState`].

use core::net::Ipv4Addr;

use embassy_net::udp::UdpSocket;
use embassy_net::IpEndpoint;
use embassy_time::{Duration, Instant};
use od_device::DisplayConfiguration;
use od_device_net::discovery::{NetDeviceIdentity, NetLinkKind, OPENDISPLAY_TCP_PORT};
use od_device_net::discovery_state::{DiscoveryPolicy, DiscoveryPublisherState};
use od_device_net::mdns::{
    encode_mdns_service_announcement, is_relevant_mdns_query, MDNS_MULTICAST_V4, MDNS_PORT,
};

pub(super) struct MdnsDriver<'a> {
    identity: &'a NetDeviceIdentity,
    display: DisplayConfiguration,
    udp_bound: bool,
    mdns_dest: IpEndpoint,
    sched: DiscoveryPublisherState,
}

impl<'a> MdnsDriver<'a> {
    pub(super) fn new(
        identity: &'a NetDeviceIdentity,
        display: DisplayConfiguration,
        udp_bound: bool,
    ) -> Self {
        Self {
            identity,
            display,
            udp_bound,
            mdns_dest: IpEndpoint::new(Ipv4Addr::from(MDNS_MULTICAST_V4).into(), MDNS_PORT),
            sched: DiscoveryPublisherState::new(DiscoveryPolicy::mdns_default()),
        }
    }

    pub(super) fn on_bind_state(&mut self, ready: bool) {
        self.sched.on_bind_state(ready);
    }

    pub(super) fn on_endpoint_changed(&mut self) {
        self.sched.on_endpoint_changed();
    }

    pub(super) fn next_deadline_ms(&self) -> Option<u64> {
        self.sched.next_deadline_ms()
    }

    async fn send_announcement(
        &self,
        sock: &mut UdpSocket<'_>,
        pkt: &mut [u8],
        ip: Ipv4Addr,
    ) -> bool {
        let meta = self.identity.canonical_txt_metadata_for_net(
            self.display,
            crate::app::current_msd_bytes(),
            NetLinkKind::Wifi,
        );
        let protos: &[&str] = if self.udp_bound {
            &["_tcp", "_udp"]
        } else {
            &["_tcp"]
        };
        let mut all_ok = true;
        for &proto in protos {
            match encode_mdns_service_announcement(
                self.identity.host(),
                self.identity.instance(),
                proto,
                ip.octets(),
                OPENDISPLAY_TCP_PORT,
                300,
                &meta,
                pkt,
            ) {
                Ok(n) => {
                    // Bound multicast sends so a full mDNS TX queue cannot starve TCP accept,
                    // UDP session expiry, or idle power transitions (R4).
                    let sent = embassy_time::with_timeout(
                        Duration::from_millis(50),
                        sock.send_to(&pkt[..n], self.mdns_dest),
                    )
                    .await;
                    if !matches!(sent, Ok(Ok(()))) {
                        all_ok = false;
                    }
                }
                Err(_) => {
                    // Treat encoding failure as incomplete publication so dirty state
                    // is retained for retry rather than silently dropped (R8).
                    all_ok = false;
                }
            }
        }
        all_ok
    }

    pub(super) async fn publish_now(
        &mut self,
        sock: &mut UdpSocket<'_>,
        pkt: &mut [u8],
        ip: Ipv4Addr,
    ) {
        if let Some(tok) = self.sched.begin_publish() {
            let ok = self.send_announcement(sock, pkt, ip).await;
            let now_ms = Instant::now().as_millis();
            if ok {
                self.sched.on_publish_ok(tok, now_ms);
            } else {
                self.sched.on_publish_err(tok, now_ms);
            }
        }
    }

    pub(super) async fn on_msd_changed(
        &mut self,
        sock: &mut UdpSocket<'_>,
        pkt: &mut [u8],
        ip: Option<Ipv4Addr>,
    ) {
        self.sched.mark_dirty();
        let now_ms = Instant::now().as_millis();
        if self.sched.should_publish(now_ms) {
            if let Some(ip) = ip {
                self.publish_now(sock, pkt, ip).await;
            }
        }
    }

    pub(super) async fn handle_query(
        &self,
        query: &[u8],
        sock: &mut UdpSocket<'_>,
        pkt: &mut [u8],
        ip: Option<Ipv4Addr>,
    ) {
        if let Some(ip) = ip {
            if is_relevant_mdns_query(query, self.identity.host()) {
                let _ = self.send_announcement(sock, pkt, ip).await;
            }
        }
    }
}
