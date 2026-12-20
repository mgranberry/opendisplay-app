//! USB and the panel share MPSL's single application HFXO request.
//! Both clients run on the same Embassy thread executor.

use core::cell::RefCell;
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, mutex::Mutex};
use nrf_mpsl::{Hfclk, MultiprotocolServiceLayer};

pub struct SharedHfclk {
    mpsl: &'static MultiprotocolServiceLayer<'static>,
    // Only the first client waits for startup. MPSL has one clock waker.
    starting: Mutex<NoopRawMutex, ()>,
    active: RefCell<Option<(Hfclk, u8)>>,
}

impl SharedHfclk {
    pub fn new(mpsl: &'static MultiprotocolServiceLayer<'static>) -> Self {
        Self {
            mpsl,
            starting: Mutex::new(()),
            active: RefCell::new(None),
        }
    }

    pub async fn acquire(&self) -> Result<HfclkLease<'_>, nrf_mpsl::Error> {
        let _lock = self.starting.lock().await;
        if let Some((_, count)) = self.active.borrow_mut().as_mut() {
            *count = count.checked_add(1).expect("too many HFXO clients");
            return Ok(HfclkLease(self));
        }
        // Cancellation or startup error drops this local guard.
        let guard = self.mpsl.request_hfclk().await?;
        Hfclk::wait().await?;
        self.active.replace(Some((guard, 1)));
        Ok(HfclkLease(self))
    }
}

#[must_use]
pub struct HfclkLease<'a>(&'a SharedHfclk);

impl Drop for HfclkLease<'_> {
    fn drop(&mut self) {
        let mut active = self.0.active.borrow_mut();
        let (_, count) = active.as_mut().unwrap();
        *count -= 1;
        if *count == 0 {
            *active = None;
        }
    }
}
