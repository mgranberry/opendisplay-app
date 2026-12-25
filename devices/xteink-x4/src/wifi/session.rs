//! Wi-Fi IPv4 TCP + mDNS server loop with static in-place buffer pools.

use core::net::Ipv4Addr;

use embassy_futures::select::{select, select3, Either, Either3};
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::Stack;
use embassy_time::{Duration, Instant, Timer};
use od_device::control::DeviceControl;
use od_device::ota::OtaSink;
use od_device::{DisplayConfiguration, DisplaySink, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::discovery::{NetDeviceIdentity, OPENDISPLAY_TCP_PORT};
use od_device_net::mdns::{MDNS_MULTICAST_V4, MDNS_PORT};
use od_device_net::session::{
    serve_tcp_connection_with_energy, DEFAULT_TCP_IDLE_TIMEOUT_MS, DEFAULT_TCP_PIPE_LIMITS,
};
use od_proto::generated::wire_constants as wire;
use static_cell::StaticCell;

use super::mdns::MdnsDriver;
use super::WifiActivityTracker;

const TCP_RX_BUF_LEN: usize = 4096;
const TCP_TX_BUF_LEN: usize = 1024;
const FRAME_RX_BUF_LEN: usize = wire::OD_LAN_MAX_PAYLOAD as usize;
const CHUNK_BUF_LEN: usize = 256;
const MDNS_BUF_LEN: usize = 512;

#[repr(align(4))]
struct WifiServerBuffers {
    tcp_rx: [u8; TCP_RX_BUF_LEN],
    tcp_tx: [u8; TCP_TX_BUF_LEN],
    rx_buf: [u8; FRAME_RX_BUF_LEN],
    chunk_buf: [u8; CHUNK_BUF_LEN],
    config_scratch: [u8; 4096],
    mdns_rx: [u8; MDNS_BUF_LEN],
    mdns_tx: [u8; MDNS_BUF_LEN],
}

fn init_server_buffers() -> &'static mut WifiServerBuffers {
    static SERVER_BUFS: StaticCell<WifiServerBuffers> = StaticCell::new();
    let slot = SERVER_BUFS.uninit();
    // SAFETY: `WifiServerBuffers` contains only `[u8; N]` arrays, valid
    // for all-zero bit patterns; zeroing in place keeps ~14 KiB off stacks.
    unsafe {
        slot.as_mut_ptr().write_bytes(0, 1);
        slot.assume_init_mut()
    }
}

/// Runs the Wi-Fi TCP and mDNS server loop over `stack`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_session_loop<
    const CAPACITY: usize,
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
>(
    stack: Stack<'_>,
    identity: &NetDeviceIdentity,
    display: DisplayConfiguration,
    activity: &WifiActivityTracker,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
) -> ! {
    let bufs = init_server_buffers();

    stack.wait_config_up().await;
    let mut last_ip: Option<Ipv4Addr> = None;
    if let Some(cfg) = stack.config_v4() {
        let ip = cfg.address.address();
        last_ip = Some(ip);
        esp_println::println!("wifi: ipv4={}", ip);
    }
    let _ = stack.join_multicast_group(Ipv4Addr::from(MDNS_MULTICAST_V4));

    let mut mdns_rx_meta = [PacketMetadata::EMPTY; 4];
    let mut mdns_tx_meta = [PacketMetadata::EMPTY; 2];
    let mut mdns_sock = UdpSocket::new(
        stack,
        &mut mdns_rx_meta,
        &mut bufs.mdns_rx,
        &mut mdns_tx_meta,
        &mut bufs.mdns_tx,
    );
    let mdns_bound = mdns_sock.bind(MDNS_PORT).is_ok();

    let mut mdns = MdnsDriver::new(identity, display);
    mdns.on_bind_state(mdns_bound && last_ip.is_some());
    if let Some(ip) = last_ip {
        mdns.publish_now(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], ip)
            .await;
    }

    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());

    loop {
        if let Some(cfg) = stack.config_v4() {
            let ip = cfg.address.address();
            if last_ip != Some(ip) {
                last_ip = Some(ip);
                esp_println::println!("wifi: ipv4={}", ip);
                mdns.on_bind_state(mdns_bound);
                mdns.on_endpoint_changed();
                mdns.publish_now(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], ip)
                    .await;
            }
        } else if last_ip.take().is_some() {
            mdns.on_bind_state(false);
        }

        let mut tcp_sock = TcpSocket::new(stack, &mut bufs.tcp_rx, &mut bufs.tcp_tx);
        tcp_sock.set_timeout(Some(Duration::from_secs(30)));
        tcp_sock.set_keep_alive(Some(Duration::from_secs(10)));

        let event = {
            let mdns_recv_fut = async {
                if mdns_bound {
                    mdns_sock
                        .recv_from(&mut bufs.config_scratch[..MDNS_BUF_LEN])
                        .await
                } else {
                    core::future::pending().await
                }
            };
            let mdns_timer_fut = async {
                match mdns.next_deadline_ms() {
                    Some(due_ms) => Timer::at(Instant::from_millis(due_ms)).await,
                    None => core::future::pending::<()>().await,
                }
            };

            select3(
                tcp_sock.accept(OPENDISPLAY_TCP_PORT),
                mdns_recv_fut,
                select(mdns_timer_fut, crate::app::wait_msd_changed()),
            )
            .await
        };

        match event {
            Either3::First(Ok(())) => {
                esp_println::println!("wifi: tcp accept");
                activity.mark_activity(true);
                let _ = device.set_pipe_limits(DEFAULT_TCP_PIPE_LIMITS);
                let mut noop_energy = ();
                let res = serve_tcp_connection_with_energy(
                    &mut tcp_sock,
                    device,
                    sink,
                    control,
                    ota_sink,
                    &mut cadence,
                    &mut noop_energy,
                    Some(DEFAULT_TCP_IDLE_TIMEOUT_MS),
                    &mut bufs.rx_buf,
                    &mut bufs.chunk_buf,
                    &mut bufs.config_scratch,
                    || Instant::now().as_millis(),
                    async |deadline_ms| Timer::at(Instant::from_millis(deadline_ms)).await,
                )
                .await;
                if res.is_err() {
                    esp_println::println!("wifi: tcp session ended with error");
                }
                tcp_sock.close();
                activity.mark_activity(false);
            }
            Either3::First(Err(err)) => {
                esp_println::println!("wifi: tcp accept err={:?}", err);
                Timer::after_millis(200).await;
            }
            Either3::Second(Ok((len, _meta))) => {
                mdns.handle_query(
                    &bufs.config_scratch[..len],
                    &mut mdns_sock,
                    &mut bufs.rx_buf[..MDNS_BUF_LEN],
                    last_ip,
                )
                .await;
            }
            Either3::Second(Err(_)) => {}
            Either3::Third(Either::First(())) => {
                if let Some(ip) = last_ip {
                    mdns.publish_now(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], ip)
                        .await;
                }
            }
            Either3::Third(Either::Second(())) => {
                mdns.on_msd_changed(&mut mdns_sock, &mut bufs.rx_buf[..MDNS_BUF_LEN], last_ip)
                    .await;
            }
        }
    }
}
