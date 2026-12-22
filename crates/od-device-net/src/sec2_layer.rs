//! Shared IP transport SEC2 session layer (`OD-29` / `A1`).
//!
//! Encapsulates `0x0055`/`0x0056` handshake interception, SECTION 10 H->D
//! record opening, sealed multi-chunk `CMD_CONFIG_READ` streaming, and D->H
//! reply sealing so both TCP (`serve_tcp_connection`) and UDP (`UdpSession`)
//! share one authoritative implementation without `#[cfg]` clutter.
//!
//! Compiles to zero-sized no-ops when the `sec2-ecdh` feature is disabled.

use od_device::control::{BlockCipher128, DeviceControl};
use od_device::security::DeviceAuthSession;

use crate::framing::{FrameError, StreamFrameError};

#[cfg(feature = "sec2-ecdh")]
use od_device::security::{
    dispatch_sec2_transport_frame, is_sec2_frame, LiveSec2Outcome, LiveSec2Session,
    Sec2UnwrapOutcome,
};
#[cfg(feature = "sec2-ecdh")]
use od_proto::generated::wire_constants as wire;

/// Result of feeding one incoming transport frame through [`NetSec2Layer`].
#[allow(dead_code)]
pub(crate) enum Sec2Ingress<'a> {
    /// Frame was a SEC2 handshake fragment or rejected record (already replied to).
    Consumed,
    /// Security violation (e.g. 3 bad tags) requires tearing down the session.
    Teardown,
    /// Frame should be dispatched to the normal OpenDisplay command handler.
    Forward { slice: &'a [u8], sealed: bool },
}

/// Per-session SEC2 transport state shared by TCP and UDP servers.
pub(crate) struct NetSec2Layer {
    #[cfg(feature = "sec2-ecdh")]
    inner: LiveSec2Session,
    #[cfg(feature = "sec2-ecdh")]
    frag_max: usize,
}

impl NetSec2Layer {
    #[inline]
    pub(crate) fn new_from_control<C: DeviceControl>(control: &C, frag_max: usize) -> Self {
        #[cfg(feature = "sec2-ecdh")]
        {
            Self {
                inner: LiveSec2Session::new_from_control(control, frag_max),
                frag_max,
            }
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            let _ = (control, frag_max);
            Self {}
        }
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        #[cfg(feature = "sec2-ecdh")]
        {
            self.inner.is_active()
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            false
        }
    }

    #[inline]
    pub(crate) fn on_disconnect(&mut self) {
        #[cfg(feature = "sec2-ecdh")]
        self.inner.on_disconnect();
    }

    /// Processes an incoming transport frame: handles SEC2 handshakes, unwraps
    /// active SECTION 10 records, or forwards plaintext frames unchanged.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_ingress<'a, C, IoErr, SendFn>(
        &mut self,
        frame: &'a [u8],
        t_rx: u64,
        busy: bool,
        auth: &mut DeviceAuthSession,
        control: &mut C,
        config_scratch: &mut [u8],
        plain_out: &'a mut [u8; 256],
        mut send_reply: SendFn,
    ) -> Result<Sec2Ingress<'a>, StreamFrameError<IoErr>>
    where
        C: DeviceControl,
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
    {
        #[cfg(feature = "sec2-ecdh")]
        {
            if is_sec2_frame(frame) {
                let outcome = dispatch_sec2_transport_frame(
                    &mut self.inner,
                    frame,
                    self.frag_max,
                    busy,
                    control,
                    config_scratch,
                    send_reply,
                )
                .await?;
                if matches!(
                    outcome,
                    LiveSec2Outcome::Claimed { .. } | LiveSec2Outcome::Authenticated { .. }
                ) {
                    auth.mark_sec2_authenticated(t_rx);
                }
                return Ok(Sec2Ingress::Consumed);
            }
            if self.inner.is_active() {
                return match self
                    .inner
                    .open_record(control.aes_engine(), frame, plain_out)
                {
                    Sec2UnwrapOutcome::Plaintext => Ok(Sec2Ingress::Forward {
                        slice: frame,
                        sealed: false,
                    }),
                    Sec2UnwrapOutcome::Decrypted { plain_len } => Ok(Sec2Ingress::Forward {
                        slice: &plain_out[..plain_len],
                        sealed: true,
                    }),
                    Sec2UnwrapOutcome::Rejected { code, teardown } => {
                        let nack = [
                            wire::RESP_NACK as u8,
                            frame.get(1).copied().unwrap_or(0),
                            code,
                        ];
                        let mut sealed_nack = [0u8; 32];
                        if let Some(sn) =
                            self.inner
                                .seal_reply(control.aes_engine(), &nack, &mut sealed_nack)
                        {
                            send_reply(&sealed_nack[..sn]).await?;
                        }
                        if teardown {
                            Ok(Sec2Ingress::Teardown)
                        } else {
                            Ok(Sec2Ingress::Consumed)
                        }
                    }
                };
            }
            Ok(Sec2Ingress::Forward {
                slice: frame,
                sealed: false,
            })
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            let _ = (
                t_rx,
                busy,
                auth,
                control,
                config_scratch,
                plain_out,
                &mut send_reply,
            );
            Ok(Sec2Ingress::Forward {
                slice: frame,
                sealed: false,
            })
        }
    }

    /// Streams multi-chunk `CMD_CONFIG_READ` replies when `sealed` is true,
    /// returning `Ok(true)` if handled or `Ok(false)` for all other commands.
    pub(crate) async fn try_stream_config_read<C, IoErr, SendFn>(
        &mut self,
        sealed: bool,
        frame: &[u8],
        control: &mut C,
        mut send_reply: SendFn,
    ) -> Result<bool, StreamFrameError<IoErr>>
    where
        C: DeviceControl,
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
    {
        #[cfg(feature = "sec2-ecdh")]
        {
            if !sealed
                || frame.len() != 2
                || frame[0] != 0x00
                || u32::from(frame[1]) != wire::CMD_CONFIG_READ
            {
                return Ok(false);
            }
            let chunks =
                od_device::control::config_read_chunk_count(control.current_config().len());
            let mut cbuf = [0u8; od_device::control::MAX_CONFIG_CHUNK_FRAME_LEN];
            let mut sealed_buf = [0u8; 288];
            for idx in 0..chunks {
                let plain = match od_device::control::encode_config_chunk(
                    control.current_config(),
                    idx,
                    &mut cbuf,
                ) {
                    Ok(n) => &cbuf[..n],
                    Err(_) => &[wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8],
                };
                let Some(sn) = self
                    .inner
                    .seal_reply(control.aes_engine(), plain, &mut sealed_buf)
                else {
                    return Err(StreamFrameError::Frame(FrameError::FrameTooLarge {
                        declared: plain.len(),
                    }));
                };
                send_reply(&sealed_buf[..sn]).await?;
            }
            control.clear_reboot_flag();
            Ok(true)
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            let _ = (sealed, frame, control, &mut send_reply);
            Ok(false)
        }
    }

    /// Seals one plaintext reply via the board's AES engine.
    #[cfg(feature = "sec2-ecdh")]
    pub(crate) fn seal_reply(
        &mut self,
        aes: &dyn BlockCipher128,
        plain: &[u8],
        out: &mut [u8],
    ) -> Option<usize> {
        self.inner.seal_reply(aes, plain, out)
    }
}

/// Bounded reply staging buffer used while `dispatch_frame` holds `&mut control`.
/// Multi-chunk `CMD_CONFIG_READ` is streamed separately by
/// [`NetSec2Layer::try_stream_config_read`], so staged replies are bounded by
/// control/ident/OTA/ACK frames (<= 64 B each). Zero-sized when `sec2-ecdh` is
/// disabled.
pub(crate) struct Sec2ReplyBuffer {
    #[cfg(feature = "sec2-ecdh")]
    slots: [[u8; 64]; 2],
    #[cfg(feature = "sec2-ecdh")]
    lens: [usize; 2],
    #[cfg(feature = "sec2-ecdh")]
    count: usize,
}

impl Sec2ReplyBuffer {
    #[inline]
    pub(crate) const fn new() -> Self {
        #[cfg(feature = "sec2-ecdh")]
        {
            Self {
                slots: [[0u8; 64]; 2],
                lens: [0; 2],
                count: 0,
            }
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            Self {}
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, reply: &[u8]) -> Result<(), FrameError> {
        #[cfg(feature = "sec2-ecdh")]
        {
            if self.count >= self.slots.len() || reply.len() > self.slots[0].len() {
                return Err(FrameError::FrameTooLarge {
                    declared: reply.len(),
                });
            }
            self.slots[self.count][..reply.len()].copy_from_slice(reply);
            self.lens[self.count] = reply.len();
            self.count += 1;
            Ok(())
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            let _ = reply;
            Ok(())
        }
    }

    pub(crate) async fn flush_sealed<IoErr, SendFn>(
        &self,
        layer: &mut NetSec2Layer,
        aes: &dyn BlockCipher128,
        mut send_reply: SendFn,
    ) -> Result<(), StreamFrameError<IoErr>>
    where
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
    {
        #[cfg(feature = "sec2-ecdh")]
        {
            let mut sealed_buf = [0u8; 288];
            for i in 0..self.count {
                let plain = &self.slots[i][..self.lens[i]];
                let Some(sn) = layer.seal_reply(aes, plain, &mut sealed_buf) else {
                    return Err(StreamFrameError::Frame(FrameError::FrameTooLarge {
                        declared: plain.len(),
                    }));
                };
                send_reply(&sealed_buf[..sn]).await?;
            }
            Ok(())
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            let _ = (layer, aes, &mut send_reply);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Sec2ReplyBuffer;

    #[test]
    fn reply_buffer_enforces_slot_and_length_limits() {
        let mut buf = Sec2ReplyBuffer::new();
        assert!(buf.push(&[0x00, 0x70]).is_ok());
        assert!(buf.push(&[0xAA; 64]).is_ok());
        #[cfg(feature = "sec2-ecdh")]
        {
            assert!(buf.push(&[0x01]).is_err());
            let mut buf2 = Sec2ReplyBuffer::new();
            assert!(buf2.push(&[0xBB; 65]).is_err());
        }
    }
}
