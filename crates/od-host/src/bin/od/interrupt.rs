//! Cooperative OS signal (`SIGINT` / `SIGTERM` / Ctrl-C) handler for `od` CLI (`OD-31`).
//!
//! Single authoritative owner of CLI process interruption state so mid-flight `info`,
//! `upload`, `config`, and `ota` operations route cancellation through
//! `Coordinator::cancel_job` and clean transport retirement instead of abrupt death.

use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Installs OS `SIGINT` / `SIGTERM` (Unix) or console Ctrl-C (Windows) handlers once
/// at CLI startup. Subsequent signals flip [`is_interrupted`] so the coordinator loop
/// retires the active link before exiting with `EXIT_CANCELLED`.
pub(crate) fn install_signal_handlers() {
    #[cfg(unix)]
    {
        const SIGINT: i32 = 2;
        const SIGTERM: i32 = 15;

        extern "C" fn on_signal(_sig: i32) {
            INTERRUPTED.store(true, Ordering::SeqCst);
        }

        extern "C" {
            fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
        }

        // SAFETY: `on_signal` performs a single async-signal-safe lock-free atomic store,
        // and `SIGINT` / `SIGTERM` are standard POSIX signals valid for the process lifetime.
        unsafe {
            let _ = signal(SIGINT, on_signal);
            let _ = signal(SIGTERM, on_signal);
        }
    }

    #[cfg(windows)]
    {
        unsafe extern "system" fn on_ctrl(_ctrl_type: u32) -> i32 {
            INTERRUPTED.store(true, Ordering::SeqCst);
            1
        }

        extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }

        // SAFETY: `on_ctrl` performs an atomic store and returns TRUE (1) per Win32 contract.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(on_ctrl), 1);
        }
    }
}

/// Returns `true` once an OS interrupt signal (`SIGINT` / `SIGTERM` / Ctrl-C) has arrived.
pub(crate) fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::Acquire)
}

/// Future resolving immediately once [`is_interrupted`] becomes `true`.
///
/// Designed for `od`'s 1 ms `block_on_single` / `block_on_pair` polling executors.
pub(crate) async fn wait_for_interrupt() {
    std::future::poll_fn(|_cx| {
        if is_interrupted() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}
