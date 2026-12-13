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
    ConnectionCapacity,
    GenerationExhausted,
    RetiredConnection,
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
    committed: [u8; CAPACITY],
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
            committed: [0; CAPACITY],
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
            wire::CMD_DIRECT_WRITE_START if payload.is_empty() && !self.writing => {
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
                }
            }
            wire::CMD_DIRECT_WRITE_END
                if self.writing && payload.is_empty() && self.received == self.expected =>
            {
                self.committed[..self.expected].copy_from_slice(&self.frame[..self.expected]);
                self.writing = false;
                status = wire::RESP_ACK as u8;
                image_complete = true;
            }
            _ => {}
        }
        Ok(DeviceReply {
            response: [status, command],
            image_complete,
        })
    }

    pub fn image(&self) -> &[u8] {
        &self.committed[..self.expected]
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
                    (self.committed[y * row_bytes + x / 8] >> (7 - x % 8)) & 1;
            }
        }
        Ok(pixel_count)
    }
}

/// Routes multiple transport connections to one display receiver.
///
/// Each live connection must receive a distinct generation from the transport.
/// The owner is released explicitly on disconnect or after a complete upload.
pub struct SharedDevice<const CAPACITY: usize> {
    core: DeviceCore<CAPACITY>,
    owner: Option<u32>,
    next_generation: u32,
    connections: [Option<u32>; 4],
}

impl<const CAPACITY: usize> SharedDevice<CAPACITY> {
    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        Ok(Self {
            core: DeviceCore::new(display)?,
            owner: None,
            next_generation: 0,
            connections: [None; 4],
        })
    }

    /// Register a connection and return its unique generation. Generations are
    /// never reused during this receiver's lifetime, including after disconnect.
    pub fn connect(&mut self) -> Result<u32, DeviceError> {
        let slot = self
            .connections
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(DeviceError::ConnectionCapacity)?;
        let generation = self
            .next_generation
            .checked_add(1)
            .ok_or(DeviceError::GenerationExhausted)?;
        self.next_generation = generation;
        *slot = Some(generation);
        Ok(generation)
    }

    pub fn on_request(
        &mut self,
        generation: u32,
        request: &[u8],
    ) -> Result<DeviceReply, DeviceError> {
        if !self.connections.contains(&Some(generation)) {
            return Err(DeviceError::RetiredConnection);
        }
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.owner.is_some_and(|owner| owner != generation) {
            return Ok(DeviceReply {
                response: [wire::RESP_NACK as u8, command],
                image_complete: false,
            });
        }
        let result = self.core.on_request(request)?;
        if self.owner.is_none()
            && u32::from(command) == wire::CMD_DIRECT_WRITE_START
            && result.response[0] == wire::RESP_ACK as u8
        {
            self.owner = Some(generation);
        }
        if result.image_complete {
            self.owner = None;
        }
        Ok(result)
    }

    /// Discard an owner's incomplete upload while preserving the committed image.
    /// Returns whether this connection owned an upload.
    pub fn abort_upload(&mut self, generation: u32) -> bool {
        if self.owner != Some(generation) {
            return false;
        }
        self.core.writing = false;
        self.core.received = 0;
        self.owner = None;
        true
    }

    pub fn disconnect(&mut self, generation: u32) {
        self.abort_upload(generation);
        if let Some(slot) = self
            .connections
            .iter_mut()
            .find(|slot| **slot == Some(generation))
        {
            *slot = None;
        }
    }

    pub fn image(&self) -> &[u8] {
        self.core.image()
    }

    pub fn render_mono(&self, output: &mut [u8]) -> Result<usize, DeviceError> {
        self.core.render_mono(output)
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
    fn conflicting_commands_do_not_destroy_an_active_upload() {
        let mut core = DeviceCore::<6>::new(DISPLAY).unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let data = wire::CMD_DIRECT_WRITE_DATA as u8;
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        assert_eq!(
            core.on_request(&start).unwrap().response[0],
            wire::RESP_ACK as u8
        );
        assert_eq!(
            core.on_request(&[0, data, 1, 2, 3]).unwrap().response[0],
            wire::RESP_ACK as u8
        );
        assert_eq!(
            core.on_request(&start).unwrap().response[0],
            wire::RESP_NACK as u8
        );
        assert_eq!(
            core.on_request(&[0, data, 4, 5, 6, 7]).unwrap().response[0],
            wire::RESP_NACK as u8
        );
        assert_eq!(
            core.on_request(&[0, wire::CMD_LED_ACTIVATE as u8])
                .unwrap()
                .response[0],
            wire::RESP_NACK as u8
        );
        assert_eq!(
            core.on_request(&[0, data, 4, 5, 6]).unwrap().response[0],
            wire::RESP_ACK as u8
        );
        assert!(core.on_request(&end).unwrap().image_complete);
        assert_eq!(core.image(), &[1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn competing_connections_cannot_disrupt_the_owner() {
        let mut device = SharedDevice::<6>::new(DISPLAY).unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let data = wire::CMD_DIRECT_WRITE_DATA as u8;
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        assert_eq!(device.connect(), Ok(1));
        assert_eq!(device.connect(), Ok(2));
        assert_eq!(
            device.on_request(1, &start).unwrap().response[0],
            wire::RESP_ACK as u8
        );
        device.on_request(1, &[0, data, 1, 2, 3]).unwrap();
        assert_eq!(
            device.on_request(2, &start).unwrap().response[0],
            wire::RESP_NACK as u8
        );
        assert_eq!(
            device.on_request(2, &[0, data, 9, 9, 9]).unwrap().response[0],
            wire::RESP_NACK as u8
        );
        device.on_request(1, &[0, data, 4, 5, 6]).unwrap();
        assert!(device.on_request(1, &end).unwrap().image_complete);
        assert_eq!(device.image(), &[1, 2, 3, 4, 5, 6]);
        device.on_request(1, &start).unwrap();
        device.on_request(1, &[0, data, 9]).unwrap();
        device.disconnect(1);
        assert_eq!(
            device.on_request(1, &start),
            Err(DeviceError::RetiredConnection)
        );
        assert_eq!(
            device.on_request(2, &start).unwrap().response[0],
            wire::RESP_ACK as u8
        );
        assert_eq!(
            device.on_request(1, &[0, data, 9]),
            Err(DeviceError::RetiredConnection)
        );
        device.on_request(2, &[0, data, 6, 5, 4, 3, 2, 1]).unwrap();
        assert!(device.on_request(2, &end).unwrap().image_complete);
        assert_eq!(device.image(), &[6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn connection_generations_are_bounded_and_never_reused() {
        let mut device = SharedDevice::<6>::new(DISPLAY).unwrap();
        for expected in 1..=4 {
            assert_eq!(device.connect(), Ok(expected));
        }
        assert_eq!(device.connect(), Err(DeviceError::ConnectionCapacity));
        device.disconnect(2);
        assert_eq!(device.connect(), Ok(5));
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        assert_eq!(
            device.on_request(2, &start),
            Err(DeviceError::RetiredConnection)
        );
        device.disconnect(5);
        device.next_generation = u32::MAX;
        assert_eq!(device.connect(), Err(DeviceError::GenerationExhausted));
        assert_eq!(
            device.on_request(5, &start),
            Err(DeviceError::RetiredConnection)
        );
    }

    #[test]
    fn interrupted_upload_preserves_committed_image() {
        let mut device = SharedDevice::<6>::new(DISPLAY).unwrap();
        let a = device.connect().unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let data = wire::CMD_DIRECT_WRITE_DATA as u8;
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        device.on_request(a, &start).unwrap();
        device.on_request(a, &[0, data, 1, 2, 3, 4, 5, 6]).unwrap();
        assert!(device.on_request(a, &end).unwrap().image_complete);
        device.on_request(a, &start).unwrap();
        device.on_request(a, &[0, data, 9, 8, 7]).unwrap();
        assert_eq!(device.image(), &[1, 2, 3, 4, 5, 6]);
        let other = device.connect().unwrap();
        assert!(!device.abort_upload(other));
        assert!(device.abort_upload(a));
        assert!(!device.abort_upload(a));
        assert_eq!(device.image(), &[1, 2, 3, 4, 5, 6]);
        assert_eq!(
            device.on_request(other, &start).unwrap().response[0],
            wire::RESP_ACK as u8
        );
        device.disconnect(other);
        device.disconnect(a);
        assert_eq!(device.image(), &[1, 2, 3, 4, 5, 6]);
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
