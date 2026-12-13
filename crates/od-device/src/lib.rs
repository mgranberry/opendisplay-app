#![no_std]

//! Shared allocation-free device application core. Platform crates provide
//! controller bring-up, BLE event delivery, logging, interrupts and a display
//! configuration; this crate owns the application state for a Direct upload.

use od_proto::generated::wire_constants as wire;

/// Current client command frames carry a zero-valued leading envelope byte.
/// This is the command envelope prefix, not the protocol major version.
const CURRENT_COMMAND_ENVELOPE_PREFIX: u8 = 0;

/// Device-specific display configuration injected by the board application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayConfiguration {
    pub width: u16,
    pub height: u16,
    /// DisplayConfig color scheme wire value.
    pub color_scheme: u8,
}

impl DisplayConfiguration {
    fn mono_frame_len(self) -> Option<usize> {
        if self.width == 0 || self.height == 0 || self.color_scheme != wire::ColorScheme::Mono as u8
        {
            return None;
        }
        usize::from(self.width.div_ceil(8)).checked_mul(usize::from(self.height))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceError {
    UnsupportedDisplay,
    FrameTooLarge,
    PacketTooLarge,
    InvalidRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceReply {
    pub response: [u8; 2],
    pub image_complete: bool,
}

/// Platform logging boundary for a successfully received and rendered image.
pub trait DeviceLogger: Clone {
    fn image_received(&mut self, packed: &[u8], pixels: &[u8], display: DisplayConfiguration);
}

/// Maximum owned packet scratch allowed by the BLE frame format.
pub const MAX_DEVICE_PACKET_LEN: usize = wire::OD_BLE_MAX_FRAME as usize;

/// An owned bounded request packet. Passing this by value into a client future
/// detaches it from the transport event buffer; dropping that future releases
/// the packet storage with the rest of the client task.
pub struct DevicePacket {
    bytes: [u8; MAX_DEVICE_PACKET_LEN],
    len: usize,
}

impl DevicePacket {
    pub fn copy_from(packet: &[u8]) -> Result<Self, DeviceError> {
        if packet.len() > MAX_DEVICE_PACKET_LEN {
            return Err(DeviceError::PacketTooLarge);
        }
        let mut owned = Self {
            bytes: [0; MAX_DEVICE_PACKET_LEN],
            len: packet.len(),
        };
        owned.bytes[..packet.len()].copy_from_slice(packet);
        Ok(owned)
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Async handoff from a transport event to one client's protocol state.
/// Implementations and their future are statically dispatched, allocation-free,
/// and may yield while performing protocol work. The future is local-executor
/// friendly and intentionally does not require `Send`.
#[allow(async_fn_in_trait)]
pub trait DeviceProtocol {
    type Error;

    async fn process_packet(&mut self, packet: DevicePacket) -> Result<DeviceReply, Self::Error>;
}

impl<const CAPACITY: usize> DeviceProtocol for DeviceCore<CAPACITY> {
    type Error = DeviceError;

    async fn process_packet(&mut self, packet: DevicePacket) -> Result<DeviceReply, Self::Error> {
        self.on_request(packet.as_slice())
    }
}

/// Direct image receiver state shared by all platform applications.
pub struct DeviceCore<const CAPACITY: usize> {
    display: DisplayConfiguration,
    expected: usize,
    frame: [u8; CAPACITY],
    received: usize,
    writing: bool,
}

impl<const CAPACITY: usize> DeviceCore<CAPACITY> {
    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        let expected = display
            .mono_frame_len()
            .ok_or(DeviceError::UnsupportedDisplay)?;
        if expected > CAPACITY {
            return Err(DeviceError::FrameTooLarge);
        }
        Ok(Self {
            display,
            expected,
            frame: [0; CAPACITY],
            received: 0,
            writing: false,
        })
    }

    /// Consume one unencrypted v2 request payload and return its simulated
    /// command response. The transport adapter owns notification delivery.
    pub fn on_request(&mut self, request: &[u8]) -> Result<DeviceReply, DeviceError> {
        let (&version, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, payload) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if version != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        let mut status = wire::RESP_NACK as u8;
        let mut image_complete = false;
        match u32::from(command) {
            wire::CMD_DIRECT_WRITE_START if payload.is_empty() => {
                self.received = 0;
                self.writing = true;
                status = wire::RESP_ACK as u8;
            }
            wire::CMD_DIRECT_WRITE_DATA if self.writing && !payload.is_empty() => {
                if let Some(end) = self
                    .received
                    .checked_add(payload.len())
                    .filter(|&n| n <= self.expected)
                {
                    self.frame[self.received..end].copy_from_slice(payload);
                    self.received = end;
                    status = wire::RESP_ACK as u8;
                } else {
                    self.writing = false;
                }
            }
            wire::CMD_DIRECT_WRITE_END
                if self.writing && payload.is_empty() && self.received == self.expected =>
            {
                self.writing = false;
                status = wire::RESP_ACK as u8;
                image_complete = true;
            }
            _ => self.writing = false,
        }
        Ok(DeviceReply {
            response: [status, command],
            image_complete,
        })
    }

    pub fn image(&self) -> &[u8] {
        &self.frame[..self.expected]
    }

    /// Render a packed one-bit frame as row-major palette indices for the
    /// injected display geometry.
    pub fn render_mono(&self, output: &mut [u8]) -> Result<usize, DeviceError> {
        let pixel_count = usize::from(self.display.width)
            .checked_mul(usize::from(self.display.height))
            .ok_or(DeviceError::UnsupportedDisplay)?;
        if output.len() < pixel_count {
            return Err(DeviceError::FrameTooLarge);
        }
        let row_bytes = usize::from(self.display.width.div_ceil(8));
        for y in 0..usize::from(self.display.height) {
            for x in 0..usize::from(self.display.width) {
                output[y * usize::from(self.display.width) + x] =
                    (self.frame[y * row_bytes + x / 8] >> (7 - x % 8)) & 1;
            }
        }
        Ok(pixel_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY: DisplayConfiguration = DisplayConfiguration {
        width: 9,
        height: 3,
        color_scheme: wire::ColorScheme::Mono as u8,
    };

    #[test]
    fn common_core_receives_and_renders_complete_frame() {
        let mut core = DeviceCore::<6>::new(DISPLAY).unwrap();
        assert_eq!(
            core.on_request(&[0, wire::CMD_DIRECT_WRITE_START as u8])
                .unwrap()
                .response[0],
            wire::RESP_ACK as u8
        );
        assert_eq!(
            core.on_request(&[
                0,
                wire::CMD_DIRECT_WRITE_DATA as u8,
                0x55,
                0,
                0xff,
                0x80,
                0x55,
                0
            ])
            .unwrap()
            .response[0],
            wire::RESP_ACK as u8
        );
        let end = core
            .on_request(&[0, wire::CMD_DIRECT_WRITE_END as u8])
            .unwrap();
        assert!(end.image_complete);
        let mut pixels = [0; 27];
        assert_eq!(core.render_mono(&mut pixels), Ok(27));
        assert_eq!(pixels[0..9], [0, 1, 0, 1, 0, 1, 0, 1, 0]);
        assert_eq!(pixels[9..18], [1; 9]);
    }

    #[test]
    fn device_packet_owns_the_transport_bytes() {
        let mut transport_bytes = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let packet = DevicePacket::copy_from(&transport_bytes).unwrap();
        transport_bytes[1] = 0;
        assert_eq!(transport_bytes[1], 0);
        assert_eq!(packet.as_slice(), &[0, wire::CMD_DIRECT_WRITE_START as u8]);
        assert!(matches!(
            DevicePacket::copy_from(&[0; MAX_DEVICE_PACKET_LEN + 1]),
            Err(DeviceError::PacketTooLarge)
        ));
    }
}
