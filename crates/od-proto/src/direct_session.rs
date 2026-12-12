//! A direct or 1-bpp partial image transfer driven through one Session operation.

use crate::direct::{
    DirectError, DirectEvent, DirectRefreshMode, DirectSecurity, DirectTransfer,
    PartialStartConfig, TransferCapabilities, TransferRoute, PARTIAL_PIXEL_ALIGNMENT,
};
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, SessionPhase};
use crate::session::{
    EventResult, OperationId, PollResult, ReplyMode, Request, Session, StartError, TransportEvent,
};

const PARTIAL_PIXEL_ALIGNMENT_MASK: u16 = PARTIAL_PIXEL_ALIGNMENT - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectSessionError {
    Session(StartError),
    Direct(DirectError),
    ReplayNotRequired,
    ReplayAlreadyUsed,
    InvalidEnd,
    CompressionUnsupported,
}

impl From<StartError> for DirectSessionError {
    fn from(error: StartError) -> Self {
        Self::Session(error)
    }
}

impl From<DirectError> for DirectSessionError {
    fn from(error: DirectError) -> Self {
        Self::Direct(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectSessionEvent {
    Applied,
    Ignored,
    Rejected(DecodeError),
    Direct(DirectEvent),
    /// Compression was refused. Rewind the caller-owned source, then call
    /// `restart_uncompressed` to send a bare START and replay raw bytes.
    CompressionRefused {
        route: TransferRoute,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectStart<'a> {
    Compressed {
        uncompressed_size: u32,
        initial_zlib: &'a [u8],
    },
    Uncompressed,
    Partial {
        config: PartialStartConfig,
        initial_stream: &'a [u8],
        panel_width: u16,
        panel_height: u16,
    },
}

/// One direct transfer operation. Payload/source storage remains with the caller.
pub struct DirectSession<'s, 'buffers> {
    session: &'s mut Session<'buffers>,
    direct: DirectTransfer,
    operation: OperationId,
    security: DirectSecurity,
    capabilities: TransferCapabilities,
    restart_required: bool,
    replay_used: bool,
    terminal: bool,
}

impl<'buffers> Session<'buffers> {
    pub fn start_direct<'s>(
        &'s mut self,
        start: DirectStart<'_>,
        security: DirectSecurity,
        capabilities: TransferCapabilities,
        scratch: &mut [u8],
        send_at: u32,
        deadline: u32,
    ) -> Result<DirectSession<'s, 'buffers>, DirectSessionError> {
        let mut direct = DirectTransfer::new();
        let frame_len = match start {
            DirectStart::Compressed {
                uncompressed_size: _,
                initial_zlib,
            } => initial_zlib
                .len()
                .checked_add(6)
                .ok_or(DirectError::StartTooLarge)?,
            DirectStart::Uncompressed => 2,
            DirectStart::Partial {
                config,
                initial_stream,
                panel_width,
                panel_height,
            } => {
                validate_partial(config, panel_width, panel_height)?;
                initial_stream
                    .len()
                    .checked_add(19)
                    .ok_or(DirectError::StartTooLarge)?
            }
        };
        if matches!(start, DirectStart::Compressed { .. }) && !capabilities.supports_compression {
            return Err(DirectSessionError::CompressionUnsupported);
        }
        if frame_len.saturating_sub(2) > security.max_start_payload() {
            return Err(DirectError::StartTooLarge.into());
        }
        self.prepare_new_operation(frame_len, send_at, deadline)?;
        if scratch.len() < frame_len {
            return Err(DirectError::BufferTooShort.into());
        }
        let written = match start {
            DirectStart::Compressed {
                uncompressed_size,
                initial_zlib,
            } => direct.start_direct(Some(uncompressed_size), initial_zlib, scratch)?,
            DirectStart::Uncompressed => direct.start_direct(None, &[], scratch)?,
            DirectStart::Partial {
                config,
                initial_stream,
                ..
            } => direct.start_partial(config, initial_stream, scratch)?,
        };
        let operation = self.start(Request {
            frame: &scratch[..written],
            phase: SessionPhase::Reply,
            mode: ReplyMode::Stream,
            send_at,
            deadline,
        })?;
        Ok(DirectSession {
            session: self,
            direct,
            operation,
            security,
            capabilities,
            restart_required: false,
            replay_used: false,
            terminal: false,
        })
    }
}

fn validate_partial(
    config: PartialStartConfig,
    panel_width: u16,
    panel_height: u16,
) -> Result<(), DirectSessionError> {
    if !config.is_1bpp
        || config.old_etag == 0
        || config.new_etag == 0
        || config.w == 0
        || config.h == 0
        || config.x & PARTIAL_PIXEL_ALIGNMENT_MASK != 0
        || config.w & PARTIAL_PIXEL_ALIGNMENT_MASK != 0
        || u32::from(config.x) + u32::from(config.w) > u32::from(panel_width)
        || u32::from(config.y) + u32::from(config.h) > u32::from(panel_height)
    {
        return Err(DirectError::InvalidPartial.into());
    }
    Ok(())
}

impl DirectSession<'_, '_> {
    pub const fn operation(&self) -> OperationId {
        self.operation
    }

    pub const fn capabilities(&self) -> TransferCapabilities {
        self.capabilities
    }

    pub fn poll(&mut self, now: u32) -> PollResult<'_> {
        let result = self.session.poll(now);
        if matches!(result, PollResult::Complete { .. }) {
            self.terminal = true;
        }
        result
    }

    pub fn on_event(
        &mut self,
        operation: OperationId,
        now: u32,
        event: TransportEvent<'_>,
    ) -> Result<DirectSessionEvent, DirectSessionError> {
        let frame = match event {
            TransportEvent::Notification(frame) => Some(frame),
            _ => None,
        };
        let is_legacy_refusal = frame == Some(&[0xff, 0xff][..]);
        if operation != self.operation {
            return Ok(DirectSessionEvent::Ignored);
        }
        let result = self.session.on_event(operation, now, event);
        if matches!(
            event,
            TransportEvent::Disconnected | TransportEvent::SendFailed
        ) {
            self.terminal = true;
        }
        if is_legacy_refusal
            && matches!(
                result,
                EventResult::Rejected(DecodeError::UnexpectedResponse)
            )
            && self.restart_available()
        {
            return self.process_frame(&[0xff, 0xff]);
        }
        match result {
            EventResult::Applied => Ok(DirectSessionEvent::Applied),
            EventResult::Ignored => Ok(DirectSessionEvent::Ignored),
            EventResult::Rejected(error) => Ok(DirectSessionEvent::Rejected(error)),
            EventResult::Notification(_) => match frame {
                Some(frame) => self.process_frame(frame),
                None => Ok(DirectSessionEvent::Ignored),
            },
        }
    }

    fn restart_available(&self) -> bool {
        self.direct.awaiting_compressed_start_reply()
            && !self.restart_required
            && !self.replay_used
            && self.capabilities.supports_compression
    }

    fn process_frame(&mut self, frame: &[u8]) -> Result<DirectSessionEvent, DirectSessionError> {
        match self.direct.handle_frame(frame) {
            Ok(DirectEvent::CompressionRefused) => {
                self.capabilities.supports_compression = false;
                self.restart_required = true;
                Ok(DirectSessionEvent::CompressionRefused {
                    route: TransferRoute::DirectUncompressed,
                })
            }
            Ok(DirectEvent::EndAcked) => {
                self.session.expect(
                    self.operation,
                    wire::CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
                    SessionPhase::Refresh,
                );
                Ok(DirectSessionEvent::Direct(DirectEvent::EndAcked))
            }
            Ok(event @ DirectEvent::Complete { .. }) => {
                self.session.finish(self.operation);
                self.terminal = true;
                Ok(DirectSessionEvent::Direct(event))
            }
            Ok(event) => Ok(DirectSessionEvent::Direct(event)),
            Err(error) => {
                self.session.abort(self.operation);
                self.terminal = true;
                Err(error.into())
            }
        }
    }

    /// Rewind the caller-owned image source before calling this after a refusal.
    /// The peer's compression capability is downgraded for subsequent route selection.
    pub fn restart_uncompressed(
        &mut self,
        now: u32,
        scratch: &mut [u8],
    ) -> Result<(), DirectSessionError> {
        if !self.restart_required {
            return Err(DirectSessionError::ReplayNotRequired);
        }
        if self.replay_used {
            return Err(DirectSessionError::ReplayAlreadyUsed);
        }
        self.session.prepare_stream_frame(self.operation, now, 2)?;
        let written = self.direct.start_direct(None, &[], scratch)?;
        self.session.queue_stream_frame(
            self.operation,
            now,
            &scratch[..written],
            SessionPhase::Reply,
        )?;
        self.restart_required = false;
        self.replay_used = true;
        Ok(())
    }

    pub fn queue_data(
        &mut self,
        now: u32,
        chunk: &[u8],
        scratch: &mut [u8],
    ) -> Result<(), DirectSessionError> {
        let frame_len = chunk
            .len()
            .checked_add(wire::BLE_CMD_HEADER_SIZE as usize)
            .ok_or(DirectError::DataTooLarge)?;
        self.session
            .prepare_stream_frame(self.operation, now, frame_len)?;
        let written = self
            .direct
            .encode_data_with_security(chunk, self.security, scratch)?;
        self.session.queue_stream_frame(
            self.operation,
            now,
            &scratch[..written],
            SessionPhase::Reply,
        )?;
        Ok(())
    }

    pub fn queue_end(
        &mut self,
        now: u32,
        refresh: Option<DirectRefreshMode>,
        new_etag: Option<u32>,
        scratch: &mut [u8],
    ) -> Result<(), DirectSessionError> {
        if refresh.is_none() && new_etag.is_some() {
            return Err(DirectSessionError::InvalidEnd);
        }
        let frame_len = if refresh.is_none() {
            2
        } else if new_etag.is_some() {
            7
        } else {
            3
        };
        self.session
            .prepare_stream_frame(self.operation, now, frame_len)?;
        let written = match refresh {
            Some(refresh) => self.direct.encode_end(refresh, new_etag, scratch)?,
            None => self.direct.encode_bare_end(scratch)?,
        };
        self.session.queue_stream_frame(
            self.operation,
            now,
            &scratch[..written],
            SessionPhase::Reply,
        )?;
        Ok(())
    }

    pub fn abort(&mut self) -> bool {
        let aborted = self.session.abort(self.operation);
        self.terminal = true;
        aborted
    }
}

impl Drop for DirectSession<'_, '_> {
    fn drop(&mut self) {
        if !self.terminal {
            self.session.abort(self.operation);
        }
    }
}
