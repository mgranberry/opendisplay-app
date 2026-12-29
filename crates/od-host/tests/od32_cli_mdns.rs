//! OD-32 CLI mDNS / DNS-SD target resolution verification across `od scan`, `info`,
//! `upload`, `config`, and `ota`.
//!
//! Exercises the real DNS-SD PTR query + SRV/TXT/A wire codec over a local UDP socket
//! (`OD_MDNS_ADDR`) paired with non-default SRV TCP ports, distinct explicit vs
//! discovered endpoint reporting, ambiguous target rejection, missing target rejection,
//! and fail-closed `tls=1` rejection without plaintext downgrade.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use od_host::lan::{
    build_mdns_ptr_query, encode_lan_frame, LoopbackLanServer, MDNS_OVERRIDE_ADDR_ENV,
    MDNS_SERVICE_FQDN,
};
use od_proto::direct::TransferCapabilities;

#[derive(Clone)]
struct MockDnsService {
    instance_fqdn: String,
    host_fqdn: String,
    ipv4: Ipv4Addr,
    port: u16,
    txt: Vec<(&'static str, &'static str)>,
}

struct LocalMdnsResponder {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalMdnsResponder {
    fn start(services: Vec<MockDnsService>) -> Self {
        Self::start_with_delay_and_extra_datagrams(services, Vec::new(), Duration::ZERO)
    }

    /// Starts an mDNS UDP responder with an optional pre-response sleep (`delay` > 250 ms
    /// tests sleepy Wi-Fi/Thread responders) and additional separate UDP datagrams (simulating
    /// multiple distinct responders replying with colliding same-case `instance_fqdn`s).
    fn start_with_delay_and_extra_datagrams(
        primary_services: Vec<MockDnsService>,
        extra_datagrams: Vec<Vec<MockDnsService>>,
        delay: Duration,
    ) -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind local mDNS UDP responder");
        sock.set_read_timeout(Some(Duration::from_millis(25)))
            .expect("set UDP read timeout");
        let addr = sock.local_addr().expect("UDP local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let expected_query = build_mdns_ptr_query(MDNS_SERVICE_FQDN);

        let handle = thread::spawn(move || {
            let mut extra_socks: Vec<UdpSocket> = extra_datagrams
                .iter()
                .map(|_| UdpSocket::bind("127.0.0.1:0").expect("bind peer UDP socket"))
                .collect();
            let mut buf = [0u8; 1024];
            while !stop_bg.load(Ordering::Acquire) {
                match sock.recv_from(&mut buf) {
                    Ok((n, peer)) => {
                        assert_eq!(
                            &buf[..n],
                            expected_query.as_slice(),
                            "unexpected mDNS PTR query bytes"
                        );
                        if !delay.is_zero() {
                            thread::sleep(delay);
                        }
                        let resp = encode_dns_sd_response(&primary_services);
                        let _ = sock.send_to(&resp, peer);
                        for (peer_sock, peer_svcs) in
                            extra_socks.iter_mut().zip(extra_datagrams.iter())
                        {
                            let extra_pkt = encode_dns_sd_response(peer_svcs);
                            let _ = peer_sock.send_to(&extra_pkt, peer);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn addr_str(&self) -> String {
        self.addr.to_string()
    }
}

impl Drop for LocalMdnsResponder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(jh) = self.handle.take() {
            let _ = jh.join();
        }
    }
}

fn push_dns_name(out: &mut Vec<u8>, fqdn: &str) {
    for label in fqdn.trim_end_matches('.').split('.') {
        out.push(u8::try_from(label.len()).expect("dns label <= 63"));
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
}

fn encode_dns_sd_response(services: &[MockDnsService]) -> Vec<u8> {
    let rr_count = u16::try_from(services.len() * 4).expect("rr count");
    let mut pkt = Vec::with_capacity(512);
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ID
    pkt.extend_from_slice(&0x8400u16.to_be_bytes()); // QR=1, AA=1
    pkt.extend_from_slice(&0u16.to_be_bytes()); // QDCOUNT=0
    pkt.extend_from_slice(&rr_count.to_be_bytes()); // ANCOUNT
    pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT

    for svc in services {
        // 1. PTR: `_opendisplay._tcp.local.` -> instance_fqdn
        push_dns_name(&mut pkt, MDNS_SERVICE_FQDN);
        pkt.extend_from_slice(&12u16.to_be_bytes()); // PTR
        pkt.extend_from_slice(&1u16.to_be_bytes()); // IN
        pkt.extend_from_slice(&120u32.to_be_bytes()); // TTL
        let mut ptr_rdata = Vec::new();
        push_dns_name(&mut ptr_rdata, &svc.instance_fqdn);
        pkt.extend_from_slice(&u16::try_from(ptr_rdata.len()).unwrap().to_be_bytes());
        pkt.extend_from_slice(&ptr_rdata);

        // 2. SRV: instance_fqdn -> (priority=0, weight=0, port, host_fqdn)
        let inst_offset = u16::try_from(pkt.len()).unwrap();
        push_dns_name(&mut pkt, &svc.instance_fqdn);
        pkt.extend_from_slice(&33u16.to_be_bytes()); // SRV
        pkt.extend_from_slice(&1u16.to_be_bytes()); // IN
        pkt.extend_from_slice(&120u32.to_be_bytes());
        let mut srv_rdata = Vec::new();
        srv_rdata.extend_from_slice(&0u16.to_be_bytes()); // priority
        srv_rdata.extend_from_slice(&0u16.to_be_bytes()); // weight
        srv_rdata.extend_from_slice(&svc.port.to_be_bytes()); // non-default SRV port
        push_dns_name(&mut srv_rdata, &svc.host_fqdn);
        pkt.extend_from_slice(&u16::try_from(srv_rdata.len()).unwrap().to_be_bytes());
        pkt.extend_from_slice(&srv_rdata);

        // 3. TXT: use DNS pointer compression (`0xC000 | inst_offset`) to exercise `read_dns_name` jumps!
        pkt.extend_from_slice(&(0xC000u16 | inst_offset).to_be_bytes());
        pkt.extend_from_slice(&16u16.to_be_bytes()); // TXT
        pkt.extend_from_slice(&1u16.to_be_bytes()); // IN
        pkt.extend_from_slice(&120u32.to_be_bytes());
        let mut txt_rdata = Vec::new();
        for &(k, v) in &svc.txt {
            let entry = format!("{k}={v}");
            txt_rdata.push(u8::try_from(entry.len()).unwrap());
            txt_rdata.extend_from_slice(entry.as_bytes());
        }
        pkt.extend_from_slice(&u16::try_from(txt_rdata.len()).unwrap().to_be_bytes());
        pkt.extend_from_slice(&txt_rdata);

        // 4. A: host_fqdn -> ipv4
        push_dns_name(&mut pkt, &svc.host_fqdn);
        pkt.extend_from_slice(&1u16.to_be_bytes()); // A
        pkt.extend_from_slice(&1u16.to_be_bytes()); // IN
        pkt.extend_from_slice(&120u32.to_be_bytes());
        pkt.extend_from_slice(&4u16.to_be_bytes());
        pkt.extend_from_slice(&svc.ipv4.octets());
    }
    pkt
}

#[test]
fn cli_mdns_scan_info_upload_nondefault_port_and_rejection_paths() {
    let od = env!("CARGO_BIN_EXE_od");
    let srv = LoopbackLanServer::start(
        9,
        3,
        6,
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
        },
    )
    .expect("start loopback LAN server on non-default port");
    let srv_port: u16 = srv.endpoint().rsplit_once(':').unwrap().1.parse().unwrap();
    assert_ne!(srv_port, 2446, "ephemeral test port must be non-default");

    let valid_msd = "000102030405060708090a508010";
    let mdns = LocalMdnsResponder::start_with_delay_and_extra_datagrams(
        vec![
            MockDnsService {
                instance_fqdn: "OD542381._opendisplay._tcp.local.".into(),
                host_fqdn: "od542381.local.".into(),
                ipv4: Ipv4Addr::LOCALHOST,
                port: srv_port,
                txt: vec![
                    ("mac", "df:b0:9c:df:9d:48"),
                    ("tls", "0"),
                    ("net", "wifi"),
                    ("msd", valid_msd),
                ],
            },
            // Colliding same-case `dup-panel._opendisplay._tcp.local.` advertised both inside a
            // multi-RR packet AND from a distinct UDP peer socket below (`extra_datagrams`).
            MockDnsService {
                instance_fqdn: "dup-panel._opendisplay._tcp.local.".into(),
                host_fqdn: "dup1.local.".into(),
                ipv4: Ipv4Addr::LOCALHOST,
                port: srv_port.wrapping_add(1).max(2500),
                txt: vec![("mac", "aa:bb:cc:00:00:01"), ("tls", "0")],
            },
            // TLS-PSK (`tls=1`) service that MUST fail closed without plaintext downgrade.
            MockDnsService {
                instance_fqdn: "OD-TLS-ONLY._opendisplay._tcp.local.".into(),
                host_fqdn: "odtls.local.".into(),
                ipv4: Ipv4Addr::LOCALHOST,
                port: srv_port,
                txt: vec![("mac", "aa:bb:cc:00:00:99"), ("tls", "1")],
            },
        ],
        vec![vec![MockDnsService {
            // Exact same-case `dup-panel._opendisplay._tcp.local.` from a second UDP peer!
            instance_fqdn: "dup-panel._opendisplay._tcp.local.".into(),
            host_fqdn: "dup2.local.".into(),
            ipv4: Ipv4Addr::LOCALHOST,
            port: srv_port.wrapping_add(2).max(2501),
            txt: vec![("mac", "aa:bb:cc:00:00:02"), ("tls", "0")],
        }]],
        Duration::ZERO,
    );

    // 1. `od scan --transport tcp --jsonl`
    let scan = Command::new(od)
        .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
        .args([
            "scan",
            "--transport",
            "tcp",
            "--timeout-ms",
            "150",
            "--jsonl",
        ])
        .output()
        .expect("run od scan tcp");
    assert_eq!(scan.status.code(), Some(0));
    let scan_out = String::from_utf8(scan.stdout).unwrap();
    let od_scan_line = scan_out
        .lines()
        .find(|l| l.contains("OD542381._opendisplay._tcp.local"))
        .expect("OD542381 present in scan output");
    let scan_json: serde_json::Value = serde_json::from_str(od_scan_line).expect("valid scan json");
    assert_eq!(scan_json["service_port"], srv_port);
    assert_eq!(scan_json["mac"], "df:b0:9c:df:9d:48");
    assert_eq!(scan_json["net"], "wifi");
    assert_eq!(scan_json["msd_hex"], valid_msd);
    assert!(scan_json["discovery_us"].as_u64().is_some());

    // 2. `od info` resolved by short instance name, full service FQDN, MAC address, and `--transport auto`
    for (transport_arg, query) in [
        ("tcp", "OD542381"),
        ("tcp", "OD542381._opendisplay._tcp.local."),
        ("tcp", "DF:B0:9C:DF:9D:48"),
        ("auto", "OD542381"),
    ] {
        let info = Command::new(od)
            .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
            .args([
                "info",
                "--transport",
                transport_arg,
                "--device",
                query,
                "--timeout-ms",
                "1000",
                "--jsonl",
            ])
            .output()
            .expect("run od info mdns");
        assert_eq!(
            info.status.code(),
            Some(0),
            "query={query} stderr: {}",
            String::from_utf8_lossy(&info.stderr)
        );
        let info_json: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&info.stdout).trim())
                .expect("valid info json");
        assert_eq!(info_json["transport"], "tcp");
        assert_eq!(info_json["device_id"], query);
        assert_eq!(info_json["discovery"], "mdns");
        assert_eq!(info_json["resolved_host"], "127.0.0.1");
        assert_eq!(info_json["service_port"], srv_port);
        assert_eq!(info_json["advertised_mac"], "df:b0:9c:df:9d:48");
        assert_eq!(
            info_json["instance_name"],
            "OD542381._opendisplay._tcp.local"
        );
        assert!(info_json["discovery_us"].as_u64().is_some());
        assert_eq!(info_json["width"], 9);
        assert_eq!(info_json["height"], 3);
    }

    // 3. Explicit endpoint `od info` stays distinct (`"discovery":"explicit"`, `"advertised_mac":null`)
    let explicit_ep = srv.endpoint();
    let explicit_info = Command::new(od)
        .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
        .args([
            "info",
            "--transport",
            "tcp",
            "--device",
            &explicit_ep,
            "--jsonl",
        ])
        .output()
        .expect("run explicit od info");
    assert_eq!(explicit_info.status.code(), Some(0));
    let explicit_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&explicit_info.stdout).trim()).unwrap();
    assert_eq!(explicit_json["discovery"], "explicit");
    assert_eq!(explicit_json["service_port"], srv_port);
    assert!(explicit_json["advertised_mac"].is_null());

    // 4. `od upload` by MAC address via mDNS records discovery, service port, timing, and identity separately
    let up = Command::new(od)
        .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            "df:b0:9c:df:9d:48",
            "mono_odd",
            "--refresh-mode",
            "full",
            "--timeout-ms",
            "2000",
            "--jsonl",
        ])
        .output()
        .expect("run od upload mdns");
    assert_eq!(
        up.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let up_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&up.stdout).trim()).expect("upload json");
    assert_eq!(up_json["outcome"], "completed");
    assert_eq!(up_json["discovery"]["method"], "mdns");
    assert_eq!(up_json["discovery"]["resolved_host"], "127.0.0.1");
    assert_eq!(up_json["discovery"]["service_port"], srv_port);
    assert_eq!(up_json["discovery"]["advertised_mac"], "df:b0:9c:df:9d:48");
    assert_eq!(
        up_json["discovery"]["instance_name"],
        "OD542381._opendisplay._tcp.local"
    );
    assert!(up_json["discovery"]["discovery_us"].as_u64().is_some());
    assert_eq!(
        srv.delivered_bytes(),
        vec![0x55, 0x00, 0xff, 0x80, 0x55, 0x00]
    );

    // 5. `od config read --transport tcp --device OD542381 --json` resolves mDNS to non-default port
    let cfg_read = Command::new(od)
        .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
        .args([
            "config",
            "read",
            "--transport",
            "tcp",
            "--device",
            "OD542381",
            "--timeout-ms",
            "2000",
            "--json",
        ])
        .output()
        .expect("run od config read mdns");
    assert_eq!(
        cfg_read.status.code(),
        Some(0),
        "config read stderr: {}",
        String::from_utf8_lossy(&cfg_read.stderr)
    );
    let cfg_json: serde_json::Value =
        serde_json::from_slice(&cfg_read.stdout).expect("valid exported config json");
    assert!(cfg_json.is_object());

    // 6. Negative checks: ambiguous target (exit 2), tls=1 target (exit 3), missing target (exit 1)
    let amb = Command::new(od)
        .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            "dup-panel",
            "mono_odd",
            "--timeout-ms",
            "200",
            "--jsonl",
        ])
        .output()
        .expect("run ambiguous upload");
    assert_eq!(amb.status.code(), Some(2));
    let amb_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&amb.stdout).trim()).unwrap();
    assert_eq!(amb_json["error_code"], "ambiguous_device");
    assert_eq!(amb_json["image_writes"], 0);

    for tls_query in ["OD-TLS-ONLY", "aa:bb:cc:00:00:99"] {
        let tls_out = Command::new(od)
            .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
            .args([
                "info",
                "--transport",
                "tcp",
                "--device",
                tls_query,
                "--timeout-ms",
                "200",
                "--jsonl",
            ])
            .output()
            .expect("run tls=1 info");
        assert_eq!(
            tls_out.status.code(),
            Some(3),
            "tls=1 target '{tls_query}' must fail closed with EXIT_UNSUPPORTED (3)"
        );
        let tls_json: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&tls_out.stdout).trim()).unwrap();
        assert_eq!(tls_json["error_code"], "unsupported_transport");
    }

    let missing = Command::new(od)
        .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
        .args([
            "info",
            "--transport",
            "tcp",
            "--device",
            "OD-NONEXISTENT",
            "--timeout-ms",
            "200",
            "--jsonl",
        ])
        .output()
        .expect("run missing info");
    assert_eq!(missing.status.code(), Some(1));
    let missing_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&missing.stdout).trim()).unwrap();
    assert_eq!(missing_json["error_code"], "device_not_found");

    // 7. Delayed mDNS responder (> 250 ms, e.g. 340 ms sleepy Wi-Fi/Thread panel) succeeds
    //    within `--timeout-ms 1200` without aborting after the first 250 ms read slice!
    let sleepy_mdns = LocalMdnsResponder::start_with_delay_and_extra_datagrams(
        vec![MockDnsService {
            instance_fqdn: "OD-SLEEPY._opendisplay._tcp.local.".into(),
            host_fqdn: "odsleepy.local.".into(),
            ipv4: Ipv4Addr::LOCALHOST,
            port: srv_port,
            txt: vec![("mac", "df:b0:9c:df:9d:77"), ("tls", "0")],
        }],
        Vec::new(),
        Duration::from_millis(340),
    );
    let sleepy_info = Command::new(od)
        .env(MDNS_OVERRIDE_ADDR_ENV, sleepy_mdns.addr_str())
        .args([
            "info",
            "--transport",
            "tcp",
            "--device",
            "OD-SLEEPY",
            "--timeout-ms",
            "1200",
            "--jsonl",
        ])
        .output()
        .expect("run delayed mDNS od info");
    assert_eq!(
        sleepy_info.status.code(),
        Some(0),
        "sleepy (>250ms) mDNS responder must succeed: {}",
        String::from_utf8_lossy(&sleepy_info.stderr)
    );
    let sleepy_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&sleepy_info.stdout).trim()).unwrap();
    assert_eq!(sleepy_json["discovery"], "mdns");
    assert_eq!(sleepy_json["advertised_mac"], "df:b0:9c:df:9d:77");
    assert!(
        sleepy_json["discovery_us"].as_u64().unwrap_or(0) >= 300_000,
        "discovery_us must reflect real >300ms wait: {sleepy_json}"
    );
}

#[test]
fn cli_ota_resolves_mdns_mac_and_instance_to_nondefault_port() {
    use od_device::ota::{dispatch_ota_frame, OtaAction, OtaReceiver, OtaSink};
    use od_device::storage::ConfigWriteReassembler;
    use od_device::{DisplayConfiguration, SharedDevice};
    use od_ota::wire::{OtaErrorCode, OtaTarget};

    struct MemOtaSink {
        written: Arc<Mutex<Vec<u8>>>,
        hasher: od_crypto_rust::sha256::Sha256,
    }

    impl OtaSink for MemOtaSink {
        fn target(&self) -> Option<OtaTarget> {
            Some(OtaTarget::Nrf52840)
        }
        fn slot_size(&self) -> u32 {
            16 * 1024
        }
        fn ota_hasher(&mut self) -> &mut dyn od_ota::sha256::OtaHasher {
            &mut self.hasher
        }
        async fn begin(&mut self, _total_len: u32) -> Result<(), OtaErrorCode> {
            self.written.lock().unwrap().clear();
            Ok(())
        }
        async fn write_chunk(
            &mut self,
            offset: u32,
            data: &[u8],
            _stage: &mut [u8],
        ) -> Result<(), OtaErrorCode> {
            let mut buf = self.written.lock().unwrap();
            assert_eq!(buf.len(), offset as usize);
            buf.extend_from_slice(data);
            Ok(())
        }
        async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            Ok(())
        }
        async fn abort(&mut self) {}
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind OTA TCP listener");
    let srv_port = listener.local_addr().unwrap().port();
    let written = Arc::new(Mutex::new(Vec::new()));
    let written_srv = Arc::clone(&written);

    let srv_thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept OTA client");
        let mut device = SharedDevice::<64>::new(DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        })
        .unwrap();
        let mut ota_rx = OtaReceiver::default();
        let mut ota_sink = MemOtaSink {
            written: written_srv,
            hasher: od_crypto_rust::sha256::Sha256::new(),
        };
        let mut cfg_writer = ConfigWriteReassembler::new();
        let mut scratch = [0u8; 4096];
        let mut reply = [0u8; 32];
        loop {
            let mut hdr = [0u8; 2];
            if stream.read_exact(&mut hdr).is_err() {
                break;
            }
            let len = usize::from(u16::from_le_bytes(hdr));
            let mut frame = vec![0u8; len];
            if stream.read_exact(&mut frame).is_err() {
                break;
            }
            if frame.len() == 2 && frame[0] == 0x00 && frame[1] == 0x43 {
                let mut fw = [0u8; 32];
                let n = od_device::control::encode_fw_version_reply(&mut fw).unwrap();
                let _ = stream.write_all(&encode_lan_frame(&fw[..n]).unwrap());
                continue;
            }
            let action = futures::executor::block_on(dispatch_ota_frame(
                &frame,
                &mut device,
                &mut ota_rx,
                &mut ota_sink,
                &mut cfg_writer,
                &mut scratch,
                true,
                &mut reply,
            ))
            .expect("valid OTA frame");
            match action {
                OtaAction::None => {}
                OtaAction::Reply(n) => {
                    let _ = stream.write_all(&encode_lan_frame(&reply[..n]).unwrap());
                }
                OtaAction::RebootAfterReply(n) => {
                    let _ = stream.write_all(&encode_lan_frame(&reply[..n]).unwrap());
                    break;
                }
            }
        }
    });

    let mdns = LocalMdnsResponder::start(vec![MockDnsService {
        instance_fqdn: "OD-OTA-NODE._opendisplay._tcp.local.".into(),
        host_fqdn: "odota.local.".into(),
        ipv4: Ipv4Addr::LOCALHOST,
        port: srv_port,
        txt: vec![("mac", "e1:96:e3:fa:e5:ec"), ("tls", "0")],
    }]);

    let mut image: Vec<u8> = (0..1024u32).map(|i| ((i * 7) ^ 0x5A) as u8).collect();
    image[0..4].copy_from_slice(&0x2004_0000u32.to_le_bytes());
    image[4..8].copy_from_slice(&0x0000_3101u32.to_le_bytes());
    image[64..80].copy_from_slice(od_ota::family::RODIE_NRF_IMAGE_MARKER);
    let tmp_path = std::env::temp_dir().join(format!("od32-mdns-ota-{}.bin", std::process::id()));
    std::fs::write(&tmp_path, &image).expect("write temp OTA image");

    let od = env!("CARGO_BIN_EXE_od");
    let out = Command::new(od)
        .env(MDNS_OVERRIDE_ADDR_ENV, mdns.addr_str())
        .args([
            "ota",
            "--transport",
            "auto",
            "--device",
            "E1:96:E3:FA:E5:EC",
            "--target",
            "nrf52840",
            "--timeout-ms",
            "2000",
            tmp_path.to_str().unwrap(),
        ])
        .output()
        .expect("run od ota via mDNS MAC");
    let _ = std::fs::remove_file(&tmp_path);
    srv_thread.join().expect("join OTA server");
    assert_eq!(
        out.status.code(),
        Some(0),
        "ota stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(*written.lock().unwrap(), image);
}
