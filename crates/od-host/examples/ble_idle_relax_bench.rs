use std::env;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use od_host::ble::btleplug_backend::BtleplugTransport;
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{CallerId, CoordinatorConfig, RouteCapabilities, RouteKind};
use od_host::coordinator::Coordinator;
use od_host::lan::SystemAsyncClock;
use od_host::update::{CompressionPolicy, Display, IndexedFrame, UpdateKind, UpdateOptions};
use od_imaging::{ColorScheme, FrameLayout};

fn block_on_pair<A: Future, B: Future<Output = T>, T>(a: A, b: B) -> T {
    let mut a = pin!(a);
    let mut b = pin!(b);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        let _ = a.as_mut().poll(&mut cx);
        if let Poll::Ready(res) = b.as_mut().poll(&mut cx) {
            return res;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

async fn sleep_async(dur: Duration) {
    let deadline = Instant::now() + dur;
    std::future::poll_fn(|_| {
        if Instant::now() >= deadline {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

fn make_bars_frame(invert: bool) -> IndexedFrame {
    let (w, h) = (800u16, 480u16);
    let mut pixels = Vec::with_capacity((w as usize) * (h as usize));
    for _y in 0..h {
        for x in 0..w {
            let mut v = if (x / 100) % 2 == 0 { 0u8 } else { 1u8 };
            if invert {
                v ^= 1;
            }
            pixels.push(v);
        }
    }
    IndexedFrame {
        width: w,
        height: h,
        scheme: ColorScheme::Mono1Bpp,
        layout: FrameLayout::default(),
        pixels,
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let device_id = args
        .get(1)
        .map(String::as_str)
        .unwrap_or("16:63:93:F6:8F:A5");
    let idle_secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(4);

    let clock = SystemAsyncClock::new();
    let transport =
        BtleplugTransport::new(device_id, None, 30_000, 244, clock.clone()).expect("ble transport");
    let cfg = CoordinatorConfig {
        connect_timeout_ms: 30_000,
        refresh_timeout_ms: 30_000,
        upload_inactivity_timeout_ms: 30_000,
        pipe_req_ack_every: 4,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: device_id.to_string(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: transport.max_payload(),
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some(device_id.to_string()),
                hardware_key: Some(HardwareKey::Serial(device_id.to_string())),
                target_hint: None,
                panel_hint: Some((800, 480)),
                payload: DiscoveryPayload::None,
            },
        )
        .expect("discovery");

    let (display, driver) = Display::new(
        dev,
        CallerId::new("idle-relax-bench"),
        coord,
        FakeAuthenticator::always_succeed(None),
        transport.clone(),
        clock,
    );

    let frame1 = make_bars_frame(false);
    let frame2 = make_bars_frame(true);

    block_on_pair(driver.run(), async {
        // Upload Image 1 (48 KB uncompressed).
        transport.reset_attempt_metrics();
        let t1 = Instant::now();
        let r1 = display
            .update_with_options(
                UpdateKind::Full,
                &frame1,
                UpdateOptions {
                    compression: CompressionPolicy::ForceUncompressed,
                    ..UpdateOptions::default()
                },
            )
            .await
            .expect("upload 1");
        let m1 = transport.metrics_snapshot();
        let e2e1 = t1.elapsed().as_millis();
        let xfer1 = match (m1.first_write_us, m1.last_local_complete_us) {
            (Some(a), Some(b)) => Some((b - a) / 1000),
            _ => None,
        };
        let refresh1 = match (m1.end_ack_us, m1.refresh_us) {
            (Some(a), Some(b)) => Some((b - a) / 1000),
            _ => None,
        };
        println!(
            "IMAGE 1: run_id={:?} e2e={}ms transfer_ms={:?} refresh_wait_ms={:?} writes={}",
            r1.run_id, e2e1, xfer1, refresh1, m1.image_writes
        );

        // Stay connected and idle so peripheral relaxes connection interval.
        println!("SLEEPING {idle_secs}s on same BLE connection...");
        sleep_async(Duration::from_secs(idle_secs)).await;

        // Upload Image 2 (48 KB uncompressed) on the same relaxed connection.
        transport.reset_attempt_metrics();
        let t2 = Instant::now();
        let r2 = display
            .update_with_options(
                UpdateKind::Full,
                &frame2,
                UpdateOptions {
                    compression: CompressionPolicy::ForceUncompressed,
                    ..UpdateOptions::default()
                },
            )
            .await
            .expect("upload 2");
        let m2 = transport.metrics_snapshot();
        let e2e2 = t2.elapsed().as_millis();
        let xfer2 = match (m2.first_write_us, m2.last_local_complete_us) {
            (Some(a), Some(b)) => Some((b - a) / 1000),
            _ => None,
        };
        let refresh2 = match (m2.end_ack_us, m2.refresh_us) {
            (Some(a), Some(b)) => Some((b - a) / 1000),
            _ => None,
        };
        println!(
            "IMAGE 2: run_id={:?} e2e={}ms transfer_ms={:?} refresh_wait_ms={:?} writes={}",
            r2.run_id, e2e2, xfer2, refresh2, m2.image_writes
        );
    });

    transport.disconnect_blocking();
}
