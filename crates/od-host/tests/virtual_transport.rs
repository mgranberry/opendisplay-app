use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::thread;

use od_host::virtual_transport::{
    bind_lan_listener, read_lan_frame, serve_lan_client, write_lan_frame, SingleClientArbiter,
    TransportError, TransportKind,
};
use od_proto::generated::wire_constants as wire;
use od_proto::virtual_tag::{ControllerLayout, SafetyBudget, VirtualTagProfile};
use od_proto::virtual_tag_rx::BaselineVirtualTag;

fn small_profile() -> VirtualTagProfile {
    let layout = ControllerLayout {
        width: 16,
        height: 8,
        bits_per_pixel: 1,
        planes: 1,
    };
    let budget = SafetyBudget {
        max_command_bytes: 256,
        max_config_bytes: 256,
        max_width: 16,
        max_height: 8,
        max_packed_bytes: 16,
        max_inflated_bytes: 16,
        max_encoded_input: 16,
        max_queued_events: 4,
        max_peers: 1,
        max_work_per_poll: 8,
        max_gatt_envelope: wire::OD_BLE_MAX_FRAME as usize,
        max_lan_envelope: wire::OD_LAN_MAX_FRAME as usize,
        timeout_ms: 5000,
        max_retries: 2,
    };
    VirtualTagProfile::mode0_readonly(layout, budget)
}

#[test]
fn lan_tcp_listener_completes_mode0_upload_and_arbiter_blocks_second_client() {
    let mut arbiter = SingleClientArbiter::new();
    arbiter.try_acquire(TransportKind::LanTcp, 1).unwrap();
    assert!(matches!(
        arbiter.try_acquire(TransportKind::Ble, 2),
        Err(TransportError::SessionBusy)
    ));
    assert!(arbiter.tick_idle(5001, 5000));
    arbiter.try_acquire(TransportKind::Ble, 2).unwrap();

    let listener = bind_lan_listener(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let addr = listener.local_addr().unwrap();

    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let profile = small_profile();
        let config = [5, 0, 1, 0xbd, 0xdc];
        let mut staging = [0u8; 16];
        let mut committed = [0u8; 16];
        let mut tag =
            BaselineVirtualTag::new(profile, &config, &mut staging, &mut committed).unwrap();
        serve_lan_client(&mut stream, &mut tag).unwrap();
        tag.committed_snapshot().to_vec()
    });

    let mut client = TcpStream::connect(addr).unwrap();
    write_lan_frame(&mut client, &[0x00, 0x70]).unwrap();
    assert_eq!(read_lan_frame(&mut client).unwrap(), vec![0x00, 0x70]);

    let mut data_cmd = vec![0x00, 0x71];
    data_cmd.extend([0x5au8; 16]);
    write_lan_frame(&mut client, &data_cmd).unwrap();
    assert_eq!(read_lan_frame(&mut client).unwrap(), vec![0x00, 0x71]);

    write_lan_frame(&mut client, &[0x00, 0x72]).unwrap();
    assert_eq!(read_lan_frame(&mut client).unwrap(), vec![0x00, 0x72]);
    assert_eq!(read_lan_frame(&mut client).unwrap(), vec![0x00, 0x73]);
    drop(client);

    let snapshot = handle.join().unwrap();
    assert_eq!(snapshot, vec![0x5au8; 16]);
}
