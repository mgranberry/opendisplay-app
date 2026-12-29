//! Host-side image ETag generation (`OD-203` `R01`) and atomic confirmed
//! baseline tracking (`OD-203` §5.1).

use core::num::NonZeroU32;
use std::collections::VecDeque;

use od_proto::identity::FirmwareTarget;

use crate::coordinator::types::DeviceId;

use super::IndexedFrame;

/// Source of fresh nonzero 32-bit image ETags for host-side display updates (`OD-203` `R01`).
///
/// Production callers must use [`OsRandomEtagSource`] so independent drivers and
/// restarted processes never deterministically collide on the same ETag sequence.
pub trait EtagSource {
    fn next_etag(&mut self) -> NonZeroU32;
}

/// Production [`EtagSource`] backed by the operating system CSPRNG (`getrandom`),
/// retrying zero to guarantee a [`NonZeroU32`] (matching upstream `py-opendisplay/partial.py`).
#[derive(Clone, Copy, Debug, Default)]
pub struct OsRandomEtagSource;

impl EtagSource for OsRandomEtagSource {
    #[cfg(not(target_arch = "wasm32"))]
    fn next_etag(&mut self) -> NonZeroU32 {
        loop {
            let mut bytes = [0u8; 4];
            getrandom::fill(&mut bytes)
                .expect("OS CSPRNG failed while generating nonzero image ETag");
            if let Some(etag) = NonZeroU32::new(u32::from_be_bytes(bytes)) {
                return etag;
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn next_etag(&mut self) -> NonZeroU32 {
        panic!(
            "OsRandomEtagSource requires a host CSPRNG; inject a platform EtagSource \
             via Display::new_with_etag_source on wasm32-unknown-unknown"
        );
    }
}

/// Deterministic [`EtagSource`] yielding a pre-configured sequence of nonzero ETags.
///
/// Intended only for unit/integration tests and pinned wire-vector replay.
#[derive(Clone, Debug)]
pub struct SequenceEtagSource {
    etags: VecDeque<NonZeroU32>,
}

impl SequenceEtagSource {
    /// Creates a deterministic sequence source from an iterator of nonzero ETags.
    pub fn new<I>(etags: I) -> Self
    where
        I: IntoIterator<Item = NonZeroU32>,
    {
        Self {
            etags: etags.into_iter().collect(),
        }
    }

    /// Returns the number of unconsumed ETags remaining in the sequence.
    pub fn remaining(&self) -> usize {
        self.etags.len()
    }
}

impl EtagSource for SequenceEtagSource {
    fn next_etag(&mut self) -> NonZeroU32 {
        self.etags
            .pop_front()
            .expect("SequenceEtagSource exhausted: no remaining test ETags")
    }
}

/// Device identity snapshot bound to a [`ConfirmedBaseline`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayBaselineIdentity {
    pub device_id: DeviceId,
    pub target: Option<FirmwareTarget>,
    pub panel: Option<(u16, u16)>,
}

/// Single atomic record of the last confirmed displayed image and its
/// matching nonzero protocol ETag (`OD-203` §5.1).
///
/// ETag and frame pixels are always installed or invalidated together so a
/// stale ETag and mismatched pixel buffer can never split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmedBaseline {
    etag: NonZeroU32,
    frame: IndexedFrame,
    display_identity: DisplayBaselineIdentity,
    config_hash: Option<[u8; 32]>,
}

impl ConfirmedBaseline {
    pub fn new(
        etag: NonZeroU32,
        frame: IndexedFrame,
        display_identity: DisplayBaselineIdentity,
        config_hash: Option<[u8; 32]>,
    ) -> Self {
        Self {
            etag,
            frame,
            display_identity,
            config_hash,
        }
    }

    pub fn etag(&self) -> NonZeroU32 {
        self.etag
    }

    pub fn frame(&self) -> &IndexedFrame {
        &self.frame
    }

    pub fn display_identity(&self) -> DisplayBaselineIdentity {
        self.display_identity
    }

    pub fn config_hash(&self) -> Option<[u8; 32]> {
        self.config_hash
    }

    /// Returns `true` only when the coordinator's displayed ETag, device identity,
    /// and configuration hash all still match this confirmed baseline.
    pub fn matches_context(
        &self,
        coordinator_etag: Option<u32>,
        display_identity: DisplayBaselineIdentity,
        config_hash: Option<[u8; 32]>,
    ) -> bool {
        coordinator_etag == Some(self.etag.get())
            && self.display_identity == display_identity
            && self.config_hash == config_hash
    }
}
