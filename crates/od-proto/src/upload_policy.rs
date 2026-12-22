//! Pure, allocation-free image upload capability and route selection policy.
//!
//! Separates application refresh intent ([`UpdateKind`]) from transport path
//! ([`UploadPath`]) and encoding ([`UploadEncoding`]), validating every
//! combination against device capabilities and baseline state before any
//! image bytes are transmitted.

use crate::direct::{DirectSecurity, TransferCapabilities, PARTIAL_PIXEL_ALIGNMENT};
use crate::drive_modes::PartialRect;
use crate::pipe::{PIPE_PARTIAL_EXTENSION_LEN, PIPE_START_FRAME_LEN};

const DIRECT_START_MIN_PLAINTEXT: usize = 3; // 2-byte header + >= 1 byte payload
const DIRECT_START_COMPRESSED_MIN_PAYLOAD: usize = 6; // 2-byte header + 4-byte u32_le uncompressed_size
const DIRECT_PARTIAL_HEADER_LEN: usize = 19;
const DIRECT_END_BARE_LEN: usize = 2;
const DIRECT_END_WITH_REFRESH_LEN: usize = 3;
const DIRECT_END_WITH_ETAG_LEN: usize = 7;

/// Visible refresh waveform requested by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateKind {
    Full,
    Fast,
    Partial,
}

/// Caller preference for payload compression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionPolicy {
    Auto,
    PreferCompressed,
    ForceUncompressed,
}

/// Device display baseline known to the caller/coordinator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadBaseline {
    None,
    Verified { etag: u32 },
}

/// Concrete transport path selected by [`plan_upload`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadPath {
    Pipe,
    Direct,
}

/// Concrete payload encoding selected by [`plan_upload`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadEncoding {
    Compressed,
    Uncompressed,
}

/// Minimum route `max_payload` at which Direct Write's multi-kilobyte frames
/// (e.g. 4094 B framed LAN/TCP) outperform 240 B Pipe frames while remaining
/// 100% wire-compatible with stock OpenDisplay firmware.
pub const DIRECT_PREFERRED_MIN_PAYLOAD: usize = 1024;

/// Inputs to [`plan_upload`], independent of transport or runtime state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadPolicyRequest {
    pub kind: UpdateKind,
    pub width: u16,
    pub height: u16,
    pub partial_rect: Option<PartialRect>,
    pub baseline: UploadBaseline,
    pub need_committed_etag: bool,
    pub supports_fast_refresh: bool,
    pub partial_requires_full_frame: bool,
    pub compression: CompressionPolicy,
    pub max_payload: usize,
    pub security: DirectSecurity,
    pub require_auth: bool,
}

/// Validated transfer plan returned by [`plan_upload`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadPlan {
    pub path: UploadPath,
    pub encoding: UploadEncoding,
    pub refresh_mode: UpdateKind,
    pub uses_automatic_end: bool,
    pub preserves_explicit_refresh: bool,
    pub can_commit_etag: bool,
    pub partial_rect: Option<PartialRect>,
    pub old_etag: Option<u32>,
}

/// Pure validation/capability rejection returned before any image writes occur.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadPolicyError {
    InvalidDimensions,
    UnsupportedRefreshMode,
    MissingBaseline,
    InvalidPartialRect,
    PartialRectForFullUpdate,
    MtuTooSmall,
}

fn is_valid_partial_rect(rect: PartialRect, width: u16, height: u16) -> bool {
    let align_mask = PARTIAL_PIXEL_ALIGNMENT - 1;
    rect.w > 0
        && rect.h > 0
        && (rect.x & align_mask) == 0
        && (rect.w & align_mask) == 0
        && u32::from(rect.x) + u32::from(rect.w) <= u32::from(width)
        && u32::from(rect.y) + u32::from(rect.h) <= u32::from(height)
}

/// Pure upload route, encoding, and capability planner.
///
/// Rules:
/// - Never silently upgrades `Partial` to `Full` or drops an explicit refresh mode.
/// - Uncompressed full `Pipe` uses automatic END (carries neither an explicit refresh
///   mode nor a new ETag), so `Fast` or `need_committed_etag` without compression
///   routes through `Direct` (or compressed `Pipe` when compression is supported).
/// - Encrypted transfers always use `Direct` (Pipe is plaintext).
pub fn plan_upload(
    caps: &TransferCapabilities,
    req: &UploadPolicyRequest,
) -> Result<UploadPlan, UploadPolicyError> {
    if req.width == 0 || req.height == 0 {
        return Err(UploadPolicyError::InvalidDimensions);
    }

    let want_compressed =
        caps.supports_compression && req.compression != CompressionPolicy::ForceUncompressed;
    let prefer_pipe = caps.supports_pipe && req.max_payload < DIRECT_PREFERRED_MIN_PAYLOAD;

    if req.kind == UpdateKind::Partial {
        if !caps.supports_partial || !caps.is_1bpp {
            return Err(UploadPolicyError::UnsupportedRefreshMode);
        }
        let UploadBaseline::Verified { etag } = req.baseline else {
            return Err(UploadPolicyError::MissingBaseline);
        };
        if etag == 0 {
            return Err(UploadPolicyError::MissingBaseline);
        }
        let Some(rect) = req.partial_rect else {
            return Err(UploadPolicyError::InvalidPartialRect);
        };
        if !is_valid_partial_rect(rect, req.width, req.height) {
            return Err(UploadPolicyError::InvalidPartialRect);
        }
        if req.partial_requires_full_frame
            && (rect.x != 0 || rect.y != 0 || rect.w != req.width || rect.h != req.height)
        {
            return Err(UploadPolicyError::InvalidPartialRect);
        }

        let pipe_partial_start_len = PIPE_START_FRAME_LEN + PIPE_PARTIAL_EXTENSION_LEN;
        if prefer_pipe
            && req.security == DirectSecurity::Plaintext
            && req.max_payload >= pipe_partial_start_len
        {
            return Ok(UploadPlan {
                path: UploadPath::Pipe,
                encoding: if want_compressed {
                    UploadEncoding::Compressed
                } else {
                    UploadEncoding::Uncompressed
                },
                refresh_mode: UpdateKind::Partial,
                uses_automatic_end: false,
                preserves_explicit_refresh: true,
                can_commit_etag: true,
                partial_rect: Some(rect),
                old_etag: Some(etag),
            });
        }

        if req.max_payload >= DIRECT_PARTIAL_HEADER_LEN && req.security.max_data_payload() > 0 {
            return Ok(UploadPlan {
                path: UploadPath::Direct,
                encoding: if want_compressed {
                    UploadEncoding::Compressed
                } else {
                    UploadEncoding::Uncompressed
                },
                refresh_mode: UpdateKind::Partial,
                uses_automatic_end: false,
                preserves_explicit_refresh: true,
                can_commit_etag: true,
                partial_rect: Some(rect),
                old_etag: Some(etag),
            });
        }

        return Err(UploadPolicyError::MtuTooSmall);
    }

    // Full or Fast update: never reinterpret a partial rectangle as a full image.
    if req.partial_rect.is_some() {
        return Err(UploadPolicyError::PartialRectForFullUpdate);
    }
    if req.kind == UpdateKind::Fast && !req.supports_fast_refresh {
        return Err(UploadPolicyError::UnsupportedRefreshMode);
    }

    let needs_explicit_end = req.kind == UpdateKind::Fast || req.need_committed_etag;
    if prefer_pipe
        && req.security == DirectSecurity::Plaintext
        && req.max_payload >= PIPE_START_FRAME_LEN
        && (!needs_explicit_end || want_compressed)
    {
        let uses_automatic_end = !want_compressed;
        return Ok(UploadPlan {
            path: UploadPath::Pipe,
            encoding: if want_compressed {
                UploadEncoding::Compressed
            } else {
                UploadEncoding::Uncompressed
            },
            refresh_mode: req.kind,
            uses_automatic_end,
            preserves_explicit_refresh: !uses_automatic_end,
            can_commit_etag: !uses_automatic_end,
            partial_rect: None,
            old_etag: None,
        });
    }

    let min_end_len = if req.need_committed_etag {
        DIRECT_END_WITH_ETAG_LEN
    } else if req.kind == UpdateKind::Fast {
        DIRECT_END_WITH_REFRESH_LEN
    } else {
        DIRECT_END_BARE_LEN
    };
    if req.max_payload < DIRECT_START_MIN_PLAINTEXT.max(min_end_len)
        || req.security.max_data_payload() == 0
    {
        return Err(UploadPolicyError::MtuTooSmall);
    }
    let encoding = if want_compressed && req.max_payload >= DIRECT_START_COMPRESSED_MIN_PAYLOAD {
        UploadEncoding::Compressed
    } else {
        UploadEncoding::Uncompressed
    };
    Ok(UploadPlan {
        path: UploadPath::Direct,
        encoding,
        refresh_mode: req.kind,
        uses_automatic_end: false,
        preserves_explicit_refresh: true,
        can_commit_etag: true,
        partial_rect: None,
        old_etag: None,
    })
}

#[cfg(kani)]
mod kani_proofs {
    use super::{
        plan_upload, CompressionPolicy, DirectSecurity, PartialRect, TransferCapabilities,
        UpdateKind, UploadBaseline, UploadPolicyError, UploadPolicyRequest,
    };

    fn any_caps() -> TransferCapabilities {
        TransferCapabilities {
            supports_pipe: kani::any(),
            supports_compression: kani::any(),
            supports_partial: kani::any(),
            is_1bpp: kani::any(),
        }
    }

    fn any_kind() -> UpdateKind {
        match kani::any::<u8>() % 3 {
            0 => UpdateKind::Full,
            1 => UpdateKind::Fast,
            _ => UpdateKind::Partial,
        }
    }

    fn any_compression() -> CompressionPolicy {
        match kani::any::<u8>() % 3 {
            0 => CompressionPolicy::Auto,
            1 => CompressionPolicy::PreferCompressed,
            _ => CompressionPolicy::ForceUncompressed,
        }
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn proof_upload_policy_never_silently_upgrades_partial_or_drops_explicit_refresh() {
        let caps = any_caps();
        let kind = any_kind();
        let compression = any_compression();
        let security = if kani::any() {
            DirectSecurity::Plaintext
        } else {
            DirectSecurity::Encrypted
        };
        let has_rect: bool = kani::any();
        let has_baseline: bool = kani::any();
        let etag: u32 = kani::any();
        let need_committed_etag: bool = kani::any();
        let supports_fast_refresh: bool = kani::any();
        let max_payload: usize = kani::any();
        kani::assume(max_payload <= 4096);

        let req = UploadPolicyRequest {
            kind,
            width: 16,
            height: 8,
            partial_rect: if has_rect {
                Some(PartialRect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 8,
                })
            } else {
                None
            },
            baseline: if has_baseline {
                UploadBaseline::Verified { etag }
            } else {
                UploadBaseline::None
            },
            need_committed_etag,
            supports_fast_refresh,
            partial_requires_full_frame: false,
            compression,
            max_payload,
            security,
            require_auth: kani::any(),
        };

        let res = plan_upload(&caps, &req);
        if kind == UpdateKind::Fast && !has_rect && !supports_fast_refresh {
            assert_eq!(res, Err(UploadPolicyError::UnsupportedRefreshMode));
        }
        if let Ok(plan) = res {
            assert_eq!(plan.refresh_mode, kind);
            if kind == UpdateKind::Partial {
                assert!(plan.partial_rect.is_some());
                assert!(plan.old_etag.is_some_and(|e| e != 0));
                assert!(!plan.uses_automatic_end);
                assert!(plan.preserves_explicit_refresh);
                assert!(plan.can_commit_etag);
            } else {
                assert!(plan.partial_rect.is_none());
            }
            if kind == UpdateKind::Fast {
                assert!(plan.preserves_explicit_refresh);
                assert!(!plan.uses_automatic_end);
            }
            if need_committed_etag {
                assert!(plan.can_commit_etag);
                assert!(!plan.uses_automatic_end);
            }
            if max_payload >= super::DIRECT_PREFERRED_MIN_PAYLOAD {
                assert_eq!(plan.path, super::UploadPath::Direct);
            }
        }
        kani::cover!(kind == UpdateKind::Partial && caps.supports_partial && caps.is_1bpp);
        kani::cover!(
            kind == UpdateKind::Fast
                && supports_fast_refresh
                && caps.supports_pipe
                && !caps.supports_compression
        );
        kani::cover!(kind == UpdateKind::Fast && !has_rect && !supports_fast_refresh);
        kani::cover!(
            kind == UpdateKind::Full
                && caps.supports_pipe
                && max_payload >= super::DIRECT_PREFERRED_MIN_PAYLOAD
        );
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn proof_upload_policy_rejects_invalid_partial_rect_and_missing_baseline() {
        let caps = TransferCapabilities {
            supports_pipe: kani::any(),
            supports_compression: kani::any(),
            supports_partial: true,
            is_1bpp: true,
        };
        let x: u16 = kani::any();
        let y: u16 = kani::any();
        let w: u16 = kani::any();
        let h: u16 = kani::any();
        let etag: u32 = kani::any();
        let has_baseline: bool = kani::any();
        let partial_requires_full_frame: bool = kani::any();

        let req = UploadPolicyRequest {
            kind: UpdateKind::Partial,
            width: 32,
            height: 16,
            partial_rect: Some(PartialRect { x, y, w, h }),
            baseline: if has_baseline {
                UploadBaseline::Verified { etag }
            } else {
                UploadBaseline::None
            },
            need_committed_etag: true,
            supports_fast_refresh: true,
            partial_requires_full_frame,
            compression: CompressionPolicy::Auto,
            max_payload: 64,
            security: DirectSecurity::Plaintext,
            require_auth: false,
        };

        let res = plan_upload(&caps, &req);
        if !has_baseline || etag == 0 {
            assert_eq!(res, Err(UploadPolicyError::MissingBaseline));
        } else if w == 0
            || h == 0
            || (x & 7) != 0
            || (w & 7) != 0
            || u32::from(x) + u32::from(w) > 32
            || u32::from(y) + u32::from(h) > 16
            || (partial_requires_full_frame && (x != 0 || y != 0 || w != 32 || h != 16))
        {
            assert_eq!(res, Err(UploadPolicyError::InvalidPartialRect));
        } else {
            assert!(res.is_ok());
        }
        kani::cover!(!has_baseline);
        kani::cover!(has_baseline && etag != 0 && (x & 7) != 0);
        kani::cover!(
            has_baseline
                && etag != 0
                && !partial_requires_full_frame
                && x == 8
                && w == 8
                && y == 0
                && h == 8
        );
        kani::cover!(
            has_baseline
                && etag != 0
                && partial_requires_full_frame
                && x == 0
                && y == 0
                && w == 32
                && h == 16
        );
        kani::cover!(
            has_baseline
                && etag != 0
                && partial_requires_full_frame
                && x == 8
                && w == 8
                && y == 0
                && h == 8
        );
    }
}
