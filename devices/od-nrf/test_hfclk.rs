---cargo
[package]
edition = "2021"
[dependencies]
embassy-sync = "0.8"
---
//! Host regression test. Run with cargo +nightly -Zscript devices/od-nrf/test_hfclk.rs
//! The fake MPSL allows one live hardware request, just like nrf-mpsl 0.4.
extern crate self as nrf_mpsl;
#[path = "../../../miser/crates/hypnos-nrf/src/hfclk.rs"]
mod hfclk;

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::task::{Context, Poll, Waker};

static HELD: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);

pub type Error = ();
pub struct MultiprotocolServiceLayer<'a>(&'a AtomicBool);
pub struct Hfclk;

impl MultiprotocolServiceLayer<'_> {
    async fn request_hfclk(&self) -> Result<Hfclk, Error> {
        assert!(!self.0.swap(true, SeqCst));
        Ok(Hfclk)
    }
}

impl Hfclk {
    async fn wait() -> Result<(), Error> {
        std::future::poll_fn(|_| {
            if READY.load(SeqCst) {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

impl Drop for Hfclk {
    fn drop(&mut self) {
        assert!(HELD.swap(false, SeqCst));
    }
}

fn main() {
    static MPSL: MultiprotocolServiceLayer = MultiprotocolServiceLayer(&HELD);
    let clock = hfclk::SharedHfclk::new(&MPSL);
    let mut cx = Context::from_waker(Waker::noop());
    let mut usb = Box::pin(clock.acquire());
    let mut panel = Box::pin(clock.acquire());
    assert!(usb.as_mut().poll(&mut cx).is_pending());
    assert!(panel.as_mut().poll(&mut cx).is_pending());
    assert!(HELD.load(SeqCst));
    drop(usb); // Unplug during startup.
    assert!(!HELD.load(SeqCst));
    READY.store(true, SeqCst);
    let Poll::Ready(Ok(panel)) = panel.as_mut().poll(&mut cx) else {
        panic!()
    };
    let acquire = || {
        let Poll::Ready(Ok(lease)) = Box::pin(clock.acquire())
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!()
        };
        lease
    };
    let usb = acquire();
    drop(panel);
    assert!(HELD.load(SeqCst));
    drop(usb);
    assert!(!HELD.load(SeqCst));
    for _ in 0..8 {
        let usb = acquire();
        let panel = acquire();
        drop(usb);
        assert!(HELD.load(SeqCst));
        drop(panel);
        assert!(!HELD.load(SeqCst));
    }
}
