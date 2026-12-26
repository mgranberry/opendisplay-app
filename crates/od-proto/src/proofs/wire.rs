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
    let Ok(_) = reader.take(offset) else {
        panic!("reader.take(offset) must succeed within length");
    };
    let Ok(_) = writer.write(&bytes[..offset]) else {
        panic!("writer.write(offset) must succeed within length");
    };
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

#[kani::proof]
fn proof_reader_take_preserves_cursor_on_arbitrary_length() {
    let bytes: [u8; 8] = kani::any();
    let length: u8 = kani::any();
    kani::assume(length <= 8);
    let requested: usize = kani::any();
    let mut reader = WireReader::new(&bytes[..usize::from(length)]);
    let initial = reader.remaining();
    let result = reader.take(requested);
    if requested <= usize::from(length) {
        let Ok(taken) = result else {
            panic!("reader.take within length must succeed");
        };
        assert_eq!(taken.as_ptr(), initial.as_ptr());
        assert_eq!(taken.len(), requested);
        assert_eq!(reader.remaining().as_ptr(), initial[requested..].as_ptr());
        assert_eq!(reader.remaining().len(), initial.len() - requested);
    } else {
        assert_eq!(result, Err(BufferTooShort));
        assert_eq!(reader.remaining().as_ptr(), initial.as_ptr());
        assert_eq!(reader.remaining().len(), initial.len());
    }
    kani::cover!(requested == usize::MAX);
}

macro_rules! numeric_cursor_proof {
    ($name:ident, $method:ident, $writer:ident, $ty:ty, $width:expr, $bytes:ident, $to_bytes:ident) => {
        #[kani::proof]
        #[kani::unwind(6)]
        fn $name() {
            let input: [u8; 4] = kani::any();
            let length: u8 = kani::any();
            kani::assume(length <= 4);
            let mut reader = WireReader::new(&input[..usize::from(length)]);
            let value: $ty = kani::any();
            let initial: [u8; 4] = kani::any();
            let mut output = initial;
            let mut writer = WireWriter::new(&mut output[..usize::from(length)]);
            if usize::from(length) >= $width {
                let mut expected = [0; $width];
                expected.copy_from_slice(&input[..$width]);
                assert_eq!(reader.$method(), Ok(<$ty>::$bytes(expected)));
                assert_eq!(reader.remaining().len(), usize::from(length) - $width);
                assert_eq!(writer.$writer(value), Ok(()));
                assert_eq!(writer.written(), &value.$to_bytes()[..]);
            } else {
                assert_eq!(reader.$method(), Err(BufferTooShort));
                assert_eq!(reader.remaining().len(), usize::from(length));
                assert_eq!(writer.$writer(value), Err(BufferTooShort));
                assert!(writer.written().is_empty());
                assert_eq!(output, initial);
            }
        }
    };
}

numeric_cursor_proof!(
    proof_u16_le,
    u16_le,
    u16_le,
    u16,
    2,
    from_le_bytes,
    to_le_bytes
);
numeric_cursor_proof!(
    proof_u16_be,
    u16_be,
    u16_be,
    u16,
    2,
    from_be_bytes,
    to_be_bytes
);
numeric_cursor_proof!(
    proof_u32_le,
    u32_le,
    u32_le,
    u32,
    4,
    from_le_bytes,
    to_le_bytes
);
numeric_cursor_proof!(
    proof_u32_be,
    u32_be,
    u32_be,
    u32,
    4,
    from_be_bytes,
    to_be_bytes
);

#[kani::proof]
fn proof_byte_cursor() {
    let input: u8 = kani::any();
    let output_value: u8 = kani::any();
    let available: bool = kani::any();
    let input_bytes = [input];
    let mut output = [0];
    let length = usize::from(available);
    let mut reader = WireReader::new(&input_bytes[..length]);
    let mut writer = WireWriter::new(&mut output[..length]);
    if available {
        assert_eq!(reader.u8(), Ok(input));
        assert!(reader.remaining().is_empty());
        assert_eq!(writer.u8(output_value), Ok(()));
        assert_eq!(writer.written(), &[output_value]);
    } else {
        assert_eq!(reader.u8(), Err(BufferTooShort));
        assert_eq!(writer.u8(output_value), Err(BufferTooShort));
        assert!(writer.written().is_empty());
    }
}
