//! Checked, allocation-free wire cursors.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferTooShort;

pub struct WireReader<'a> {
    remaining: &'a [u8],
}

impl<'a> WireReader<'a> {
    pub fn new(input: &'a [u8]) -> Self {
        Self { remaining: input }
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8], BufferTooShort> {
        if len > self.remaining.len() {
            return Err(BufferTooShort);
        }
        let (value, remaining) = self.remaining.split_at(len);
        self.remaining = remaining;
        Ok(value)
    }

    pub fn remaining(&self) -> &'a [u8] {
        self.remaining
    }

    pub fn u8(&mut self) -> Result<u8, BufferTooShort> {
        Ok(self.take(1)?[0])
    }

    pub fn u16_le(&mut self) -> Result<u16, BufferTooShort> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    pub fn u16_be(&mut self) -> Result<u16, BufferTooShort> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    pub fn u32_le(&mut self) -> Result<u32, BufferTooShort> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u32_be(&mut self) -> Result<u32, BufferTooShort> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

pub struct WireWriter<'a> {
    buffer: &'a mut [u8],
    position: usize,
}

impl<'a> WireWriter<'a> {
    pub fn new(buffer: &'a mut [u8]) -> Self {
        Self {
            buffer,
            position: 0,
        }
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), BufferTooShort> {
        let remaining = &mut self.buffer[self.position..];
        let Some(output) = remaining.get_mut(..bytes.len()) else {
            return Err(BufferTooShort);
        };
        output.copy_from_slice(bytes);
        self.position += bytes.len();
        Ok(())
    }

    pub fn written(&self) -> &[u8] {
        &self.buffer[..self.position]
    }

    pub fn u8(&mut self, value: u8) -> Result<(), BufferTooShort> {
        self.write(&[value])
    }

    pub fn u16_le(&mut self, value: u16) -> Result<(), BufferTooShort> {
        self.write(&value.to_le_bytes())
    }

    pub fn u16_be(&mut self, value: u16) -> Result<(), BufferTooShort> {
        self.write(&value.to_be_bytes())
    }

    pub fn u32_le(&mut self, value: u32) -> Result<(), BufferTooShort> {
        self.write(&value.to_le_bytes())
    }

    pub fn u32_be(&mut self, value: u32) -> Result<(), BufferTooShort> {
        self.write(&value.to_be_bytes())
    }
}
