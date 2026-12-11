use crate::wire::{BufferTooShort, WireReader, WireWriter};

#[kani::proof]
#[kani::unwind(10)]
fn proof_cursor_bounds() {
    let bytes: [u8; 8] = kani::any();
    let length: usize = kani::any();
    kani::assume(length <= bytes.len());
    let mut reader = WireReader::new(&bytes[..length]);
    let mut output: [u8; 8] = kani::any();
    let before = output;
    let mut writer = WireWriter::new(&mut output[..length]);
    let offset: usize = kani::any();
    kani::assume(offset <= length);
    reader.take(offset).unwrap();
    writer.write(&bytes[..offset]).unwrap();
    let remaining = reader.remaining();
    let value: u32 = kani::any();
    if length - offset >= 4 {
        assert!(
            (reader.u32_be())
                == (Ok(u32::from_be_bytes([
                    bytes[offset],
                    bytes[offset + 1],
                    bytes[offset + 2],
                    bytes[offset + 3]
                ])))
        );
        assert!(reader.remaining().len() == length - offset - 4);
        assert!((writer.u32_le(value)) == (Ok(())));
        assert!(writer.written().len() == offset + 4);
        let index = usize::from(kani::any::<u8>());
        kani::assume(index < 4);
        assert!(writer.written()[offset + index] == value.to_le_bytes()[index]);
    } else {
        assert!((reader.u32_be()) == (Err(BufferTooShort)));
        assert!(reader.remaining().len() == remaining.len());
        assert!(reader.remaining().as_ptr() == remaining.as_ptr());
        assert!((writer.u32_le(value)) == (Err(BufferTooShort)));
        assert!(writer.written().len() == offset);
        let index = usize::from(kani::any::<u8>());
        kani::assume(index < output.len());
        assert!(
            output[index]
                == if index < offset {
                    bytes[index]
                } else {
                    before[index]
                }
        );
    }
}
