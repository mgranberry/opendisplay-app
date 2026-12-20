//! Bounded, allocation-free, streaming 512-byte-window zlib/DEFLATE inflater (`OD-103`).
//!
//! Designed for `#![no_std]` embedded targets (`CINFO <= 1`):
//! - Zero heap allocations (`#![forbid(unsafe_code)]`).
//! - Fixed Huffman tables and DEFLATE length/distance tables live in flash (`.rodata`).
//! - LUT modes (mutually exclusive; `inflate-wide-lut` takes precedence):
//!   - Default (~1.9 KiB): 8-bit lit/len `u16` + 7-bit dist `u8` fast LUTs.
//!   - `inflate-compact` (~1.25 KiB): disables fast LUTs for constrained MCUs.
//!   - `inflate-wide-lut` (~6.6 KiB): 10-bit lit/len + 8-bit dist packed `u32` fast LUTs
//!     with `LEN_BASE`/`LEN_EXTRA` and `DIST_BASE`/`DIST_EXTRA` pre-decoded.
//! - `inflate-fastloop` (0 B extra RAM): register-resident tight inner decode loop.
//! - Decodes directly into the caller's output slice (zero-copy for literals, stored
//!   blocks, and in-buffer matches) with doubling overlapping match copies, 16x unrolled
//!   Adler-32, and bulk 512-byte ring updates per step.

use crate::direct_receiver::{DirectInflater, InflateChunkResult, InflateError};

const WINDOW_SIZE: usize = 512;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const MAX_BITS: usize = 15;
const NUM_LITLEN_SYMS: usize = 288;
const NUM_DIST_SYMS: usize = 32;
const NUM_CL_SYMS: usize = 19;
const MAX_CL_BITS: usize = 7;
const EOB_SYMBOL: u16 = 256;
const ADLER_MOD: u32 = 65521;
const ADLER_NMAX: usize = 5552;

const ZLIB_CM_DEFLATE: u8 = 8;
const ZLIB_MAX_CINFO: u8 = 1;
const ZLIB_FDICT_MASK: u8 = 0x20;
const ZLIB_FCHECK_MOD: u16 = 31;

const BTYPE_STORED: u8 = 0;
const BTYPE_FIXED: u8 = 1;
const BTYPE_DYNAMIC: u8 = 2;

#[cfg(feature = "inflate-wide-lut")]
const LITLEN_FAST_BITS: usize = 10;
#[cfg(feature = "inflate-wide-lut")]
const LITLEN_FAST_SIZE: usize = 1 << LITLEN_FAST_BITS;
#[cfg(feature = "inflate-wide-lut")]
const DIST_FAST_BITS: usize = 8;
#[cfg(feature = "inflate-wide-lut")]
const DIST_FAST_SIZE: usize = 1 << DIST_FAST_BITS;

#[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
const LITLEN_FAST_BITS: usize = 8;
#[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
const LITLEN_FAST_SIZE: usize = 1 << LITLEN_FAST_BITS;
#[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
const DIST_FAST_BITS: usize = 7;
#[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
const DIST_FAST_SIZE: usize = 1 << DIST_FAST_BITS;

#[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
const DEFAULT_LITLEN_LEN_SHIFT: u16 = 12;
#[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
const DEFAULT_LITLEN_SYM_MASK: u16 = 0x0FFF;
#[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
const DEFAULT_DIST_LEN_SHIFT: u8 = 5;
#[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
const DEFAULT_DIST_SYM_MASK: u8 = 0x1F;

#[cfg(feature = "inflate-wide-lut")]
const FAST_BITS_MASK: u32 = 0x1F;
#[cfg(feature = "inflate-wide-lut")]
const FAST_KIND_SHIFT: u32 = 5;
#[cfg(feature = "inflate-wide-lut")]
const FAST_KIND_MASK: u32 = 0x07;
#[cfg(feature = "inflate-wide-lut")]
const FAST_KIND_LIT: u32 = 1;
#[cfg(feature = "inflate-wide-lut")]
const FAST_KIND_EOB: u32 = 2;
#[cfg(feature = "inflate-wide-lut")]
const FAST_KIND_LEN: u32 = 3;
#[cfg(feature = "inflate-wide-lut")]
const FAST_EXTRA_SHIFT: u32 = 8;
#[cfg(feature = "inflate-wide-lut")]
const FAST_EXTRA_MASK: u32 = 0xFF;
#[cfg(feature = "inflate-wide-lut")]
const FAST_VAL_SHIFT: u32 = 16;

#[cfg(feature = "inflate-fastloop")]
const FASTLOOP_MIN_INPUT: usize = 16;
#[cfg(feature = "inflate-fastloop")]
const FASTLOOP_MIN_OUTPUT: usize = 258;

/// RFC 1951 §3.2.5 length base values for codes 257..=285.
const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

/// RFC 1951 §3.2.5 length extra bits for codes 257..=285.
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// RFC 1951 §3.2.5 distance base values for codes 0..=29.
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

/// RFC 1951 §3.2.5 distance extra bits for codes 0..=29.
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// RFC 1951 §3.2.7 code-length alphabet order.
const CL_ORDER: [usize; NUM_CL_SYMS] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

#[derive(Clone, Copy)]
struct LitLenTable {
    counts: [u16; MAX_BITS + 1],
    symbols: [u16; NUM_LITLEN_SYMS],
    #[cfg(feature = "inflate-wide-lut")]
    fast: [u32; LITLEN_FAST_SIZE],
    #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
    fast: [u16; LITLEN_FAST_SIZE],
}

impl LitLenTable {
    const fn empty() -> Self {
        Self {
            counts: [0u16; MAX_BITS + 1],
            symbols: [0u16; NUM_LITLEN_SYMS],
            #[cfg(feature = "inflate-wide-lut")]
            fast: [0u32; LITLEN_FAST_SIZE],
            #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
            fast: [0u16; LITLEN_FAST_SIZE],
        }
    }
}

#[derive(Clone, Copy)]
struct DistTable {
    counts: [u16; MAX_BITS + 1],
    symbols: [u8; NUM_DIST_SYMS],
    #[cfg(feature = "inflate-wide-lut")]
    fast: [u32; DIST_FAST_SIZE],
    #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
    fast: [u8; DIST_FAST_SIZE],
}

impl DistTable {
    const fn empty() -> Self {
        Self {
            counts: [0u16; MAX_BITS + 1],
            symbols: [0u8; NUM_DIST_SYMS],
            #[cfg(feature = "inflate-wide-lut")]
            fast: [0u32; DIST_FAST_SIZE],
            #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
            fast: [0u8; DIST_FAST_SIZE],
        }
    }
}

#[derive(Clone, Copy)]
struct ClTable {
    counts: [u16; MAX_CL_BITS + 1],
    symbols: [u8; NUM_CL_SYMS],
}

#[cfg(any(feature = "inflate-wide-lut", not(feature = "inflate-compact")))]
const fn reverse_bits(code: u16, len: u8) -> usize {
    let mut rev = 0usize;
    let mut c = code as usize;
    let mut i = 0u8;
    while i < len {
        rev = (rev << 1) | (c & 1);
        c >>= 1;
        i += 1;
    }
    rev
}

#[cfg(feature = "inflate-wide-lut")]
const fn pack_litlen_fast(sym: u16, len: u8) -> u32 {
    let bits = len as u32;
    if sym < EOB_SYMBOL {
        bits | (FAST_KIND_LIT << FAST_KIND_SHIFT) | ((sym as u32) << FAST_VAL_SHIFT)
    } else if sym == EOB_SYMBOL {
        bits | (FAST_KIND_EOB << FAST_KIND_SHIFT)
    } else if sym <= 285 {
        let idx = (sym - 257) as usize;
        let base = LEN_BASE[idx] as u32;
        let extra = LEN_EXTRA[idx] as u32;
        bits | (FAST_KIND_LEN << FAST_KIND_SHIFT)
            | (extra << FAST_EXTRA_SHIFT)
            | (base << FAST_VAL_SHIFT)
    } else {
        // Invalid symbols 286..=287 in fixed table miss the fast LUT and hit CorruptStream.
        0
    }
}

#[cfg(feature = "inflate-wide-lut")]
const fn pack_dist_fast(sym: u8, len: u8) -> u32 {
    if (sym as usize) < DIST_BASE.len() {
        let idx = sym as usize;
        let base = DIST_BASE[idx] as u32;
        let extra = DIST_EXTRA[idx] as u32;
        (len as u32) | (extra << FAST_EXTRA_SHIFT) | (base << FAST_VAL_SHIFT)
    } else {
        // Invalid distance symbols 30..=31 miss the fast LUT and hit CorruptStream.
        0
    }
}

const fn build_fixed_litlen() -> LitLenTable {
    let mut lengths = [0u8; NUM_LITLEN_SYMS];
    let mut i = 0usize;
    while i <= 143 {
        lengths[i] = 8;
        i += 1;
    }
    while i <= 255 {
        lengths[i] = 9;
        i += 1;
    }
    while i <= 279 {
        lengths[i] = 7;
        i += 1;
    }
    while i <= 287 {
        lengths[i] = 8;
        i += 1;
    }

    let mut counts = [0u16; MAX_BITS + 1];
    let mut idx = 0usize;
    while idx < NUM_LITLEN_SYMS {
        counts[lengths[idx] as usize] += 1;
        idx += 1;
    }

    let mut offsets = [0u16; MAX_BITS + 1];
    let mut sum = 0u16;
    let mut b = 1usize;
    while b <= MAX_BITS {
        offsets[b] = sum;
        sum += counts[b];
        b += 1;
    }

    let mut symbols = [0u16; NUM_LITLEN_SYMS];
    let mut sym = 0usize;
    while sym < NUM_LITLEN_SYMS {
        let len = lengths[sym] as usize;
        let off = offsets[len] as usize;
        symbols[off] = sym as u16;
        offsets[len] += 1;
        sym += 1;
    }

    #[cfg(feature = "inflate-wide-lut")]
    let fast = {
        let mut fast = [0u32; LITLEN_FAST_SIZE];
        let mut code = 0u16;
        let mut sym_idx = 0usize;
        let mut len = 1u8;
        while len as usize <= LITLEN_FAST_BITS {
            let count = counts[len as usize] as usize;
            let mut k = 0usize;
            while k < count {
                let s = symbols[sym_idx + k];
                let packed = pack_litlen_fast(s, len);
                let rev = reverse_bits(code, len);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < LITLEN_FAST_SIZE {
                    fast[slot] = packed;
                    slot += step;
                }
                code += 1;
                k += 1;
            }
            sym_idx += count;
            code <<= 1;
            len += 1;
        }
        fast
    };

    #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
    let fast = {
        let mut fast = [0u16; LITLEN_FAST_SIZE];
        let mut code = 0u16;
        let mut sym_idx = 0usize;
        let mut len = 1u8;
        while len as usize <= LITLEN_FAST_BITS {
            let count = counts[len as usize] as usize;
            let mut k = 0usize;
            while k < count {
                let s = symbols[sym_idx + k];
                let rev = reverse_bits(code, len);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < LITLEN_FAST_SIZE {
                    fast[slot] = ((len as u16) << DEFAULT_LITLEN_LEN_SHIFT) | s;
                    slot += step;
                }
                code += 1;
                k += 1;
            }
            sym_idx += count;
            code <<= 1;
            len += 1;
        }
        fast
    };

    LitLenTable {
        counts,
        symbols,
        #[cfg(any(feature = "inflate-wide-lut", not(feature = "inflate-compact")))]
        fast,
    }
}

const fn build_fixed_dist() -> DistTable {
    let mut counts = [0u16; MAX_BITS + 1];
    counts[5] = NUM_DIST_SYMS as u16;

    let mut symbols = [0u8; NUM_DIST_SYMS];
    let mut i = 0usize;
    while i < NUM_DIST_SYMS {
        symbols[i] = i as u8;
        i += 1;
    }

    #[cfg(feature = "inflate-wide-lut")]
    let fast = {
        let mut fast = [0u32; DIST_FAST_SIZE];
        let mut code = 0u16;
        while (code as usize) < NUM_DIST_SYMS {
            let rev = reverse_bits(code, 5);
            let packed = pack_dist_fast(code as u8, 5);
            let mut slot = rev;
            while slot < DIST_FAST_SIZE {
                fast[slot] = packed;
                slot += 32;
            }
            code += 1;
        }
        fast
    };

    #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
    let fast = {
        let mut fast = [0u8; DIST_FAST_SIZE];
        let mut code = 0u16;
        while (code as usize) < NUM_DIST_SYMS {
            let rev = reverse_bits(code, 5);
            let s = code as u8;
            let mut slot = rev;
            while slot < DIST_FAST_SIZE {
                fast[slot] = (5u8 << DEFAULT_DIST_LEN_SHIFT) | s;
                slot += 32;
            }
            code += 1;
        }
        fast
    };

    DistTable {
        counts,
        symbols,
        #[cfg(any(feature = "inflate-wide-lut", not(feature = "inflate-compact")))]
        fast,
    }
}

/// Flash-resident fixed Huffman literal/length table (`.rodata`, 0 B RAM).
static FIXED_LITLEN: LitLenTable = build_fixed_litlen();

/// Flash-resident fixed Huffman distance table (`.rodata`, 0 B RAM).
static FIXED_DIST: DistTable = build_fixed_dist();

fn validate_tree_lengths(
    lengths: &[u8],
    max_bits: usize,
    allow_empty: bool,
) -> Result<u16, InflateError> {
    let mut counts = [0u16; MAX_BITS + 1];
    let mut total_used = 0u16;
    for &len in lengths {
        if usize::from(len) > max_bits {
            return Err(InflateError::CorruptStream);
        }
        if len > 0 {
            counts[usize::from(len)] += 1;
            total_used = total_used.saturating_add(1);
        }
    }
    if total_used == 0 {
        return if allow_empty {
            Ok(0)
        } else {
            Err(InflateError::CorruptStream)
        };
    }
    let mut left: i32 = 1;
    for &count in &counts[1..=max_bits] {
        left = left.checked_shl(1).ok_or(InflateError::CorruptStream)?;
        left -= i32::from(count);
        if left < 0 {
            return Err(InflateError::CorruptStream);
        }
    }
    if left > 0 && total_used != 1 {
        return Err(InflateError::CorruptStream);
    }
    Ok(total_used)
}

fn build_litlen_table(lengths: &[u8], out: &mut LitLenTable) -> Result<(), InflateError> {
    if lengths.len() <= usize::from(EOB_SYMBOL) || lengths[usize::from(EOB_SYMBOL)] == 0 {
        return Err(InflateError::CorruptStream);
    }
    validate_tree_lengths(lengths, MAX_BITS, false)?;

    out.counts = [0u16; MAX_BITS + 1];
    for &len in lengths {
        if len > 0 {
            out.counts[usize::from(len)] += 1;
        }
    }

    let mut offsets = [0u16; MAX_BITS + 1];
    let mut sum = 0u16;
    for b in 1..=MAX_BITS {
        offsets[b] = sum;
        sum += out.counts[b];
    }

    for (sym, &len) in lengths.iter().enumerate() {
        if len > 0 {
            let b = usize::from(len);
            let off = usize::from(offsets[b]);
            out.symbols[off] = sym as u16;
            offsets[b] += 1;
        }
    }

    #[cfg(feature = "inflate-wide-lut")]
    {
        out.fast.fill(0);
        let mut code = 0u16;
        let mut sym_idx = 0usize;
        for len in 1..=LITLEN_FAST_BITS {
            let count = usize::from(out.counts[len]);
            for k in 0..count {
                let s = out.symbols[sym_idx + k];
                let packed = pack_litlen_fast(s, len as u8);
                let rev = reverse_bits(code, len as u8);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < LITLEN_FAST_SIZE {
                    out.fast[slot] = packed;
                    slot += step;
                }
                code += 1;
            }
            sym_idx += count;
            code <<= 1;
        }
    }

    #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
    {
        out.fast.fill(0);
        let mut code = 0u16;
        let mut sym_idx = 0usize;
        for len in 1..=LITLEN_FAST_BITS {
            let count = usize::from(out.counts[len]);
            for k in 0..count {
                let s = out.symbols[sym_idx + k];
                let rev = reverse_bits(code, len as u8);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < LITLEN_FAST_SIZE {
                    out.fast[slot] = ((len as u16) << DEFAULT_LITLEN_LEN_SHIFT) | s;
                    slot += step;
                }
                code += 1;
            }
            sym_idx += count;
            code <<= 1;
        }
    }

    Ok(())
}

fn build_dist_table(lengths: &[u8], out: &mut DistTable) -> Result<(), InflateError> {
    let used = validate_tree_lengths(lengths, MAX_BITS, true)?;
    out.counts = [0u16; MAX_BITS + 1];
    if used == 0 {
        #[cfg(any(feature = "inflate-wide-lut", not(feature = "inflate-compact")))]
        out.fast.fill(0);
        return Ok(());
    }

    for &len in lengths {
        if len > 0 {
            out.counts[usize::from(len)] += 1;
        }
    }

    let mut offsets = [0u16; MAX_BITS + 1];
    let mut sum = 0u16;
    for b in 1..=MAX_BITS {
        offsets[b] = sum;
        sum += out.counts[b];
    }

    for (sym, &len) in lengths.iter().enumerate() {
        if len > 0 {
            let b = usize::from(len);
            let off = usize::from(offsets[b]);
            out.symbols[off] = sym as u8;
            offsets[b] += 1;
        }
    }

    #[cfg(feature = "inflate-wide-lut")]
    {
        out.fast.fill(0);
        let mut code = 0u16;
        let mut sym_idx = 0usize;
        for len in 1..=DIST_FAST_BITS {
            let count = usize::from(out.counts[len]);
            for k in 0..count {
                let s = out.symbols[sym_idx + k];
                let packed = pack_dist_fast(s, len as u8);
                let rev = reverse_bits(code, len as u8);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < DIST_FAST_SIZE {
                    out.fast[slot] = packed;
                    slot += step;
                }
                code += 1;
            }
            sym_idx += count;
            code <<= 1;
        }
    }

    #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
    {
        out.fast.fill(0);
        let mut code = 0u16;
        let mut sym_idx = 0usize;
        for len in 1..=DIST_FAST_BITS {
            let count = usize::from(out.counts[len]);
            for k in 0..count {
                let s = out.symbols[sym_idx + k];
                let rev = reverse_bits(code, len as u8);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < DIST_FAST_SIZE {
                    out.fast[slot] = ((len as u8) << DEFAULT_DIST_LEN_SHIFT) | s;
                    slot += step;
                }
                code += 1;
            }
            sym_idx += count;
            code <<= 1;
        }
    }

    Ok(())
}

fn build_cl_table(lengths: &[u8; NUM_CL_SYMS]) -> Result<ClTable, InflateError> {
    validate_tree_lengths(lengths, MAX_CL_BITS, false)?;
    let mut counts = [0u16; MAX_CL_BITS + 1];
    for &len in lengths {
        if len > 0 {
            counts[usize::from(len)] += 1;
        }
    }
    let mut offsets = [0u16; MAX_CL_BITS + 1];
    let mut sum = 0u16;
    for b in 1..=MAX_CL_BITS {
        offsets[b] = sum;
        sum += counts[b];
    }
    let mut symbols = [0u8; NUM_CL_SYMS];
    for (sym, &len) in lengths.iter().enumerate() {
        if len > 0 {
            let b = usize::from(len);
            let off = usize::from(offsets[b]);
            symbols[off] = sym as u8;
            offsets[b] += 1;
        }
    }
    Ok(ClTable { counts, symbols })
}

#[derive(Clone, Copy)]
#[allow(clippy::large_enum_variant)] // Intentionally unboxed so DynamicHeader overlaps Dynamic with 0 heap.
enum BlockTables {
    None,
    Fixed,
    DynamicHeader {
        hlit: u16,
        hdist: u8,
        hclen: u8,
        cl_idx: u8,
        cl_lengths: [u8; NUM_CL_SYMS],
        cl_table: ClTable,
        lengths: [u8; 320],
        len_idx: u16,
        pending_rep_sym: u8,
    },
    Dynamic {
        litlen: LitLenTable,
        dist: DistTable,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Uninitialized,
    ZlibCmf,
    ZlibFlg,
    BlockHeader,
    StoredHeader,
    StoredData,
    DynHeaderCounts,
    DynClLengths,
    DynTreeLengths,
    DynTreeRepeatExtra,
    DecodeLitLen,
    DecodeLenExtra,
    DecodeDist,
    DecodeDistExtra,
    MatchCopy,
    Trailer,
    Finished,
}

#[derive(Clone, Copy)]
struct BitReader {
    buf: u64,
    count: u8,
}

impl BitReader {
    const fn new() -> Self {
        Self { buf: 0, count: 0 }
    }

    #[inline]
    fn refill(&mut self, input: &mut &[u8]) {
        while self.count <= 32 && input.len() >= 4 {
            let word = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
            self.buf |= u64::from(word) << self.count;
            self.count += 32;
            *input = &input[4..];
        }
        while self.count <= 56 && !input.is_empty() {
            self.buf |= u64::from(input[0]) << self.count;
            self.count += 8;
            *input = &input[1..];
        }
    }

    #[inline]
    fn ensure(&mut self, n: u8, input: &mut &[u8]) -> bool {
        if self.count >= n {
            return true;
        }
        self.refill(input);
        self.count >= n
    }

    #[inline]
    fn peek(&self, n: u8) -> u16 {
        (self.buf & ((1u64 << n) - 1)) as u16
    }

    #[inline]
    fn consume(&mut self, n: u8) {
        self.buf >>= n;
        self.count -= n;
    }

    #[inline]
    fn align_to_byte(&mut self) {
        let drop = self.count & 7;
        if drop > 0 {
            self.consume(drop);
        }
    }

    #[inline]
    fn read_aligned_byte(&mut self, input: &mut &[u8]) -> Option<u8> {
        if self.count >= 8 {
            let b = (self.buf & 0xFF) as u8;
            self.consume(8);
            Some(b)
        } else if !input.is_empty() {
            let b = input[0];
            *input = &input[1..];
            Some(b)
        } else {
            None
        }
    }

    #[inline]
    fn decode_canonical_u16(
        &mut self,
        counts: &[u16; MAX_BITS + 1],
        symbols: &[u16],
        input: &mut &[u8],
    ) -> Result<Option<u16>, InflateError> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=(MAX_BITS as u8) {
            if !self.ensure(len, input) {
                return Ok(None);
            }
            code |= ((self.buf >> (len - 1)) & 1) as i32;
            let count = i32::from(counts[usize::from(len)]);
            if code - count < first {
                let sym = symbols[(index + (code - first)) as usize];
                self.consume(len);
                return Ok(Some(sym));
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(InflateError::CorruptStream)
    }

    #[inline]
    fn decode_canonical_u8(
        &mut self,
        counts: &[u16],
        symbols: &[u8],
        max_bits: u8,
        input: &mut &[u8],
    ) -> Result<Option<u8>, InflateError> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=max_bits {
            if !self.ensure(len, input) {
                return Ok(None);
            }
            code |= ((self.buf >> (len - 1)) & 1) as i32;
            let count = i32::from(counts[usize::from(len)]);
            if code - count < first {
                let sym = symbols[(index + (code - first)) as usize];
                self.consume(len);
                return Ok(Some(sym));
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(InflateError::CorruptStream)
    }
}

#[derive(Clone, Copy)]
enum LitLenToken {
    Literal(u8),
    Eob,
    Length { base: u16, extra_bits: u8 },
}

#[derive(Clone, Copy)]
struct DistToken {
    base: u16,
    extra_bits: u8,
}

#[inline]
fn litlen_token_from_sym(sym: u16) -> Result<LitLenToken, InflateError> {
    if sym < EOB_SYMBOL {
        Ok(LitLenToken::Literal(sym as u8))
    } else if sym == EOB_SYMBOL {
        Ok(LitLenToken::Eob)
    } else if sym <= 285 {
        let idx = usize::from(sym - 257);
        Ok(LitLenToken::Length {
            base: LEN_BASE[idx],
            extra_bits: LEN_EXTRA[idx],
        })
    } else {
        Err(InflateError::CorruptStream)
    }
}

#[inline]
fn dist_token_from_sym(sym: u8) -> Result<DistToken, InflateError> {
    let idx = usize::from(sym);
    if idx >= DIST_BASE.len() {
        return Err(InflateError::CorruptStream);
    }
    Ok(DistToken {
        base: DIST_BASE[idx],
        extra_bits: DIST_EXTRA[idx],
    })
}

#[inline]
fn decode_litlen_from_table(
    table: &LitLenTable,
    bits: &mut BitReader,
    input: &mut &[u8],
) -> Result<Option<LitLenToken>, InflateError> {
    #[cfg(any(feature = "inflate-wide-lut", not(feature = "inflate-compact")))]
    if bits.count < LITLEN_FAST_BITS as u8 {
        bits.refill(input);
    }

    #[cfg(feature = "inflate-wide-lut")]
    if bits.count > 0 {
        let entry = table.fast[(bits.buf & ((LITLEN_FAST_SIZE as u64) - 1)) as usize];
        if entry != 0 {
            let len = (entry & FAST_BITS_MASK) as u8;
            if bits.count >= len {
                bits.consume(len);
                let kind = (entry >> FAST_KIND_SHIFT) & FAST_KIND_MASK;
                return match kind {
                    FAST_KIND_LIT => {
                        Ok(Some(LitLenToken::Literal((entry >> FAST_VAL_SHIFT) as u8)))
                    }
                    FAST_KIND_EOB => Ok(Some(LitLenToken::Eob)),
                    FAST_KIND_LEN => Ok(Some(LitLenToken::Length {
                        base: (entry >> FAST_VAL_SHIFT) as u16,
                        extra_bits: ((entry >> FAST_EXTRA_SHIFT) & FAST_EXTRA_MASK) as u8,
                    })),
                    _ => Err(InflateError::CorruptStream),
                };
            }
        }
    }

    #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
    if bits.count > 0 {
        let entry = table.fast[(bits.buf & ((LITLEN_FAST_SIZE as u64) - 1)) as usize];
        if entry != 0 {
            let len = (entry >> DEFAULT_LITLEN_LEN_SHIFT) as u8;
            if bits.count >= len {
                bits.consume(len);
                return litlen_token_from_sym(entry & DEFAULT_LITLEN_SYM_MASK).map(Some);
            }
        }
    }

    match bits.decode_canonical_u16(&table.counts, &table.symbols, input)? {
        Some(sym) => litlen_token_from_sym(sym).map(Some),
        None => Ok(None),
    }
}

#[inline]
fn decode_dist_from_table(
    table: &DistTable,
    bits: &mut BitReader,
    input: &mut &[u8],
) -> Result<Option<DistToken>, InflateError> {
    #[cfg(any(feature = "inflate-wide-lut", not(feature = "inflate-compact")))]
    if bits.count < DIST_FAST_BITS as u8 {
        bits.refill(input);
    }

    #[cfg(feature = "inflate-wide-lut")]
    if bits.count > 0 {
        let entry = table.fast[(bits.buf & ((DIST_FAST_SIZE as u64) - 1)) as usize];
        if entry != 0 {
            let len = (entry & FAST_BITS_MASK) as u8;
            if bits.count >= len {
                bits.consume(len);
                return Ok(Some(DistToken {
                    base: (entry >> FAST_VAL_SHIFT) as u16,
                    extra_bits: ((entry >> FAST_EXTRA_SHIFT) & FAST_EXTRA_MASK) as u8,
                }));
            }
        }
    }

    #[cfg(all(not(feature = "inflate-wide-lut"), not(feature = "inflate-compact")))]
    if bits.count > 0 {
        let entry = table.fast[(bits.buf & ((DIST_FAST_SIZE as u64) - 1)) as usize];
        if entry != 0 {
            let len = entry >> DEFAULT_DIST_LEN_SHIFT;
            if bits.count >= len {
                bits.consume(len);
                return dist_token_from_sym(entry & DEFAULT_DIST_SYM_MASK).map(Some);
            }
        }
    }

    match bits.decode_canonical_u8(&table.counts, &table.symbols, MAX_BITS as u8, input)? {
        Some(sym) => dist_token_from_sym(sym).map(Some),
        None => Ok(None),
    }
}

#[inline]
fn copy_overlapping_in_out(out: &mut [u8], pos: usize, dist: usize, len: usize) {
    let mut copied = dist.min(len);
    out.copy_within(pos - dist..pos - dist + copied, pos);
    while copied < len {
        let step = copied.min(len - copied);
        out.copy_within(pos..pos + step, pos + copied);
        copied += step;
    }
}

#[inline]
fn push_ring_buf_sized<const N: usize>(ring: &mut [u8; N], ring_pos: &mut u16, data: &[u8]) {
    debug_assert!(N.is_power_of_two());
    if data.is_empty() {
        return;
    }
    if data.len() >= N {
        let tail = &data[data.len() - N..];
        ring.copy_from_slice(tail);
        *ring_pos = 0;
        return;
    }
    let pos = usize::from(*ring_pos);
    let first = (N - pos).min(data.len());
    ring[pos..pos + first].copy_from_slice(&data[..first]);
    let rem = data.len() - first;
    if rem > 0 {
        ring[..rem].copy_from_slice(&data[first..]);
    }
    *ring_pos = ((pos + data.len()) & (N - 1)) as u16;
}

#[inline]
fn push_ring_buf(ring: &mut [u8; WINDOW_SIZE], ring_pos: &mut u16, data: &[u8]) {
    push_ring_buf_sized::<WINDOW_SIZE>(ring, ring_pos, data);
}

#[inline]
fn copy_from_ring_buf(
    ring: &[u8; WINDOW_SIZE],
    ring_pos: u16,
    dist_from_ring_end: usize,
    dst: &mut [u8],
) {
    let len = dst.len();
    let start = (usize::from(ring_pos) + WINDOW_SIZE - dist_from_ring_end) & WINDOW_MASK;
    let first = (WINDOW_SIZE - start).min(len);
    dst[..first].copy_from_slice(&ring[start..start + first]);
    if len > first {
        let rem = len - first;
        dst[first..].copy_from_slice(&ring[..rem]);
    }
}

#[inline]
fn copy_in_out(out: &mut [u8], pos: usize, dist: usize, len: usize) {
    if dist == 1 {
        let fill_byte = out[pos - 1];
        out[pos..pos + len].fill(fill_byte);
    } else if dist >= len {
        let src_start = pos - dist;
        out.copy_within(src_start..src_start + len, pos);
    } else {
        copy_overlapping_in_out(out, pos, dist, len);
    }
}

/// Bounded, allocation-free streaming 512-byte-window zlib inflater (`OD-103`).
pub struct BoundedZlibInflater {
    phase: Phase,
    tables: BlockTables,
    ring: [u8; WINDOW_SIZE],
    ring_pos: u16,
    bits: BitReader,
    zlib_cmf: u8,
    max_window: u16,
    bfinal: bool,
    stored_rem: u16,
    pending_extra_bits: u8,
    pending_match_len: u16,
    pending_match_dist: u16,
    adler_s1: u16,
    adler_s2: u16,
    trailer_buf: [u8; 4],
    trailer_len: u8,
    expected: u32,
    emitted: u32,
    raw_mode: bool,
}

impl Default for BoundedZlibInflater {
    fn default() -> Self {
        Self::new()
    }
}

impl BoundedZlibInflater {
    /// Returns `true` while a compressed inflate session is active (`begin()` called and not reset).
    pub const fn is_active(&self) -> bool {
        !matches!(self.phase, Phase::Uninitialized)
    }

    /// Create a new uninitialized inflater. Call [`DirectInflater::begin`] before pushing data.
    pub const fn new() -> Self {
        Self {
            phase: Phase::Uninitialized,
            tables: BlockTables::None,
            ring: [0u8; WINDOW_SIZE],
            ring_pos: 0,
            bits: BitReader::new(),
            zlib_cmf: 0,
            max_window: WINDOW_SIZE as u16,
            bfinal: false,
            stored_rem: 0,
            pending_extra_bits: 0,
            pending_match_len: 0,
            pending_match_dist: 0,
            adler_s1: 1,
            adler_s2: 0,
            trailer_buf: [0u8; 4],
            trailer_len: 0,
            expected: 0,
            emitted: 0,
            raw_mode: false,
        }
    }

    /// Decompress one complete raw-DEFLATE stream (`RFC 1951`, no zlib header/trailer)
    /// directly into `out`, returning the exact decompressed byte count.
    ///
    /// Supports history distances up to 1024 bytes (per `OD_MODE_SEQ_COMPRESSED` /
    /// `OD_LUT_SLOT_COMPRESSED`) directly out of `out` without growing the 512-byte
    /// streaming ring buffer. Rejects streams that exceed `out.len()`, use a history
    /// distance > 1024 bytes, are truncated, or carry trailing bytes after the final block.
    pub fn inflate_raw(
        &mut self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<usize, InflateError> {
        const RAW_MODE_MAX_WINDOW: u16 = 1024;
        self.reset();
        self.raw_mode = true;
        self.max_window = RAW_MODE_MAX_WINDOW;
        self.phase = Phase::BlockHeader;
        self.expected = u32::try_from(out.len()).unwrap_or(u32::MAX);
        let res = self.inflate_step(compressed, out);
        let finished = self.phase == Phase::Finished;
        self.reset();
        let res = res?;
        if !finished {
            return Err(InflateError::CorruptStream);
        }
        if res.consumed != compressed.len() {
            return Err(InflateError::CorruptStream);
        }
        Ok(res.produced)
    }

    #[inline]
    fn decode_litlen(&mut self, input: &mut &[u8]) -> Result<Option<LitLenToken>, InflateError> {
        let table: &LitLenTable = match &self.tables {
            BlockTables::Fixed => &FIXED_LITLEN,
            BlockTables::Dynamic { litlen, .. } => litlen,
            _ => return Err(InflateError::CorruptStream),
        };
        decode_litlen_from_table(table, &mut self.bits, input)
    }

    #[inline]
    fn decode_dist(&mut self, input: &mut &[u8]) -> Result<Option<DistToken>, InflateError> {
        let table: &DistTable = match &self.tables {
            BlockTables::Fixed => &FIXED_DIST,
            BlockTables::Dynamic { dist, .. } => dist,
            _ => return Err(InflateError::CorruptStream),
        };
        decode_dist_from_table(table, &mut self.bits, input)
    }

    fn update_adler(&mut self, data: &[u8]) {
        let mut s1 = u32::from(self.adler_s1);
        let mut s2 = u32::from(self.adler_s2);
        for chunk in data.chunks(ADLER_NMAX) {
            let (blocks, rem) = chunk.as_chunks::<16>();
            for block in blocks {
                for &b in block {
                    s1 += u32::from(b);
                    s2 += s1;
                }
            }
            for &b in rem {
                s1 += u32::from(b);
                s2 += s1;
            }
            s1 %= ADLER_MOD;
            s2 %= ADLER_MOD;
        }
        self.adler_s1 = s1 as u16;
        self.adler_s2 = s2 as u16;
    }

    fn push_ring(&mut self, data: &[u8]) {
        push_ring_buf(&mut self.ring, &mut self.ring_pos, data);
    }

    fn copy_from_ring(&self, dist_from_ring_end: usize, dst: &mut [u8]) {
        copy_from_ring_buf(&self.ring, self.ring_pos, dist_from_ring_end, dst);
    }

    fn copy_match(&mut self, out: &mut [u8], out_pos: &mut usize) -> bool {
        let dist = usize::from(self.pending_match_dist);
        let total = usize::from(self.pending_match_len);
        let avail = out.len() - *out_pos;
        let copy_len = total.min(avail);
        if copy_len == 0 {
            return false;
        }

        let mut left = copy_len;
        if dist > *out_pos {
            let ring_back = dist - *out_pos;
            let from_ring = left.min(ring_back);
            self.copy_from_ring(ring_back, &mut out[*out_pos..*out_pos + from_ring]);
            *out_pos += from_ring;
            left -= from_ring;
        }

        if left > 0 {
            copy_in_out(out, *out_pos, dist, left);
            *out_pos += left;
        }

        self.pending_match_len = (total - copy_len) as u16;
        self.pending_match_len == 0
    }

    #[cfg(feature = "inflate-fastloop")]
    fn decode_fastloop(
        &mut self,
        input: &mut &[u8],
        out: &mut [u8],
        out_pos: &mut usize,
    ) -> Result<(), InflateError> {
        let rem_expected = self.expected.saturating_sub(self.emitted) as usize;
        let out_limit = out.len().min(rem_expected);
        if *out_pos + FASTLOOP_MIN_OUTPUT > out_limit {
            return Ok(());
        }

        let (litlen_table, dist_table) = match &self.tables {
            BlockTables::Fixed => (&FIXED_LITLEN, &FIXED_DIST),
            BlockTables::Dynamic { litlen, dist } => (litlen, dist),
            _ => return Err(InflateError::CorruptStream),
        };

        let mut bits = self.bits;
        let mut pos = *out_pos;
        let max_window = usize::from(self.max_window);
        let emitted = self.emitted;
        let ring = &self.ring;
        let ring_pos = self.ring_pos;
        let bfinal = self.bfinal;
        let mut next_phase: Option<Phase> = None;

        let res: Result<(), InflateError> = (|| {
            while input.len() >= FASTLOOP_MIN_INPUT && pos + FASTLOOP_MIN_OUTPUT <= out_limit {
                if bits.count < 32 {
                    bits.refill(input);
                }
                let Some(token) = decode_litlen_from_table(litlen_table, &mut bits, input)? else {
                    break;
                };
                match token {
                    LitLenToken::Literal(b) => {
                        out[pos] = b;
                        pos += 1;
                    }
                    LitLenToken::Eob => {
                        if bfinal {
                            bits.align_to_byte();
                            next_phase = Some(Phase::Trailer);
                        } else {
                            next_phase = Some(Phase::BlockHeader);
                        }
                        break;
                    }
                    LitLenToken::Length { base, extra_bits } => {
                        let add = bits.peek(extra_bits);
                        bits.consume(extra_bits);
                        let match_len = usize::from(base) + usize::from(add);

                        if bits.count < 32 {
                            bits.refill(input);
                        }
                        let Some(d_tok) = decode_dist_from_table(dist_table, &mut bits, input)?
                        else {
                            return Err(InflateError::CorruptStream);
                        };
                        let d_add = bits.peek(d_tok.extra_bits);
                        bits.consume(d_tok.extra_bits);
                        let dist = usize::from(d_tok.base) + usize::from(d_add);
                        if dist == 0 || dist > max_window {
                            return Err(InflateError::CorruptStream);
                        }
                        if pos < max_window && (emitted + pos as u32) < dist as u32 {
                            return Err(InflateError::CorruptStream);
                        }

                        if dist > pos {
                            let ring_back = dist - pos;
                            let from_ring = match_len.min(ring_back);
                            copy_from_ring_buf(
                                ring,
                                ring_pos,
                                ring_back,
                                &mut out[pos..pos + from_ring],
                            );
                            let rem = match_len - from_ring;
                            if rem > 0 {
                                copy_in_out(out, pos + from_ring, dist, rem);
                            }
                        } else {
                            copy_in_out(out, pos, dist, match_len);
                        }
                        pos += match_len;
                    }
                }
            }
            Ok(())
        })();

        self.bits = bits;
        *out_pos = pos;
        if let Some(p) = next_phase {
            self.phase = p;
        }
        res
    }

    fn commit_output(&mut self, written: &[u8]) {
        if written.is_empty() {
            return;
        }
        self.emitted += written.len() as u32;
        self.update_adler(written);
        self.push_ring(written);
    }

    fn inflate_step(
        &mut self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<InflateChunkResult, InflateError> {
        if self.phase == Phase::Uninitialized {
            return Err(InflateError::CorruptStream);
        }
        if out.is_empty() && self.emitted < self.expected {
            return Err(InflateError::OutputOverflow);
        }

        let mut input = compressed;
        let mut out_pos = 0usize;

        let step_result: Result<(), InflateError> = (|| {
            loop {
                match self.phase {
                    Phase::Uninitialized => return Err(InflateError::CorruptStream),
                    Phase::ZlibCmf => {
                        let Some(cmf) = self.bits.read_aligned_byte(&mut input) else {
                            break;
                        };
                        let cm = cmf & 0x0F;
                        let cinfo = cmf >> 4;
                        if cm != ZLIB_CM_DEFLATE || cinfo > ZLIB_MAX_CINFO {
                            return Err(InflateError::CorruptStream);
                        }
                        self.zlib_cmf = cmf;
                        self.max_window = 256u16 << cinfo;
                        self.phase = Phase::ZlibFlg;
                    }
                    Phase::ZlibFlg => {
                        let Some(flg) = self.bits.read_aligned_byte(&mut input) else {
                            break;
                        };
                        if (flg & ZLIB_FDICT_MASK) != 0 {
                            return Err(InflateError::CorruptStream);
                        }
                        let check = (u16::from(self.zlib_cmf) << 8) | u16::from(flg);
                        if check % ZLIB_FCHECK_MOD != 0 {
                            return Err(InflateError::CorruptStream);
                        }
                        self.phase = Phase::BlockHeader;
                    }
                    Phase::BlockHeader => {
                        if !self.bits.ensure(3, &mut input) {
                            break;
                        }
                        let hdr = self.bits.peek(3);
                        self.bits.consume(3);
                        self.bfinal = (hdr & 1) != 0;
                        let btype = ((hdr >> 1) & 3) as u8;
                        match btype {
                            BTYPE_STORED => {
                                self.bits.align_to_byte();
                                self.phase = Phase::StoredHeader;
                            }
                            BTYPE_FIXED => {
                                self.tables = BlockTables::Fixed;
                                self.phase = Phase::DecodeLitLen;
                            }
                            BTYPE_DYNAMIC => {
                                self.phase = Phase::DynHeaderCounts;
                            }
                            _ => return Err(InflateError::CorruptStream),
                        }
                    }
                    Phase::StoredHeader => {
                        if !self.bits.ensure(32, &mut input) {
                            break;
                        }
                        let len = self.bits.peek(16);
                        self.bits.consume(16);
                        let nlen = self.bits.peek(16);
                        self.bits.consume(16);
                        if len != !nlen {
                            return Err(InflateError::CorruptStream);
                        }
                        let next_total = self
                            .emitted
                            .checked_add(out_pos as u32)
                            .and_then(|v| v.checked_add(u32::from(len)))
                            .ok_or(InflateError::OutputOverflow)?;
                        if next_total > self.expected {
                            return Err(InflateError::OutputOverflow);
                        }
                        self.stored_rem = len;
                        if len == 0 {
                            self.phase = if self.bfinal {
                                Phase::Trailer
                            } else {
                                Phase::BlockHeader
                            };
                        } else {
                            self.phase = Phase::StoredData;
                        }
                    }
                    Phase::StoredData => {
                        while self.stored_rem > 0 && out_pos < out.len() && self.bits.count >= 8 {
                            if let Some(b) = self.bits.read_aligned_byte(&mut input) {
                                out[out_pos] = b;
                                out_pos += 1;
                                self.stored_rem -= 1;
                            }
                        }
                        let avail_out = out.len() - out_pos;
                        let copy_n = usize::from(self.stored_rem).min(avail_out).min(input.len());
                        if copy_n > 0 {
                            out[out_pos..out_pos + copy_n].copy_from_slice(&input[..copy_n]);
                            out_pos += copy_n;
                            input = &input[copy_n..];
                            self.stored_rem -= copy_n as u16;
                        }
                        if self.stored_rem == 0 {
                            self.phase = if self.bfinal {
                                Phase::Trailer
                            } else {
                                Phase::BlockHeader
                            };
                        } else if out_pos == out.len() || input.is_empty() {
                            break;
                        }
                    }
                    Phase::DynHeaderCounts => {
                        if !self.bits.ensure(14, &mut input) {
                            break;
                        }
                        let hlit = self.bits.peek(5) + 257;
                        self.bits.consume(5);
                        let hdist = (self.bits.peek(5) + 1) as u8;
                        self.bits.consume(5);
                        let hclen = (self.bits.peek(4) + 4) as u8;
                        self.bits.consume(4);
                        if usize::from(hlit) > NUM_LITLEN_SYMS || usize::from(hdist) > NUM_DIST_SYMS
                        {
                            return Err(InflateError::CorruptStream);
                        }
                        self.tables = BlockTables::DynamicHeader {
                            hlit,
                            hdist,
                            hclen,
                            cl_idx: 0,
                            cl_lengths: [0u8; NUM_CL_SYMS],
                            cl_table: ClTable {
                                counts: [0u16; MAX_CL_BITS + 1],
                                symbols: [0u8; NUM_CL_SYMS],
                            },
                            lengths: [0u8; 320],
                            len_idx: 0,
                            pending_rep_sym: 0,
                        };
                        self.phase = Phase::DynClLengths;
                    }
                    Phase::DynClLengths => {
                        let BlockTables::DynamicHeader {
                            hclen,
                            cl_idx,
                            cl_lengths,
                            cl_table,
                            ..
                        } = &mut self.tables
                        else {
                            return Err(InflateError::CorruptStream);
                        };
                        while *cl_idx < *hclen {
                            if !self.bits.ensure(3, &mut input) {
                                break;
                            }
                            let val = self.bits.peek(3) as u8;
                            self.bits.consume(3);
                            cl_lengths[CL_ORDER[usize::from(*cl_idx)]] = val;
                            *cl_idx += 1;
                        }
                        if *cl_idx < *hclen {
                            break;
                        }
                        *cl_table = build_cl_table(cl_lengths)?;
                        self.phase = Phase::DynTreeLengths;
                    }
                    Phase::DynTreeLengths => {
                        let (hlit, hdist, cl_table) = match &self.tables {
                            BlockTables::DynamicHeader {
                                hlit,
                                hdist,
                                cl_table,
                                ..
                            } => (*hlit, *hdist, *cl_table),
                            _ => return Err(InflateError::CorruptStream),
                        };
                        let total_lens = hlit + u16::from(hdist);
                        let mut need_more = false;
                        loop {
                            let len_idx = match &self.tables {
                                BlockTables::DynamicHeader { len_idx, .. } => *len_idx,
                                _ => return Err(InflateError::CorruptStream),
                            };
                            if len_idx >= total_lens {
                                break;
                            }
                            let Some(sym) = self.bits.decode_canonical_u8(
                                &cl_table.counts,
                                &cl_table.symbols,
                                MAX_CL_BITS as u8,
                                &mut input,
                            )?
                            else {
                                need_more = true;
                                break;
                            };
                            if sym < 16 {
                                if let BlockTables::DynamicHeader {
                                    lengths, len_idx, ..
                                } = &mut self.tables
                                {
                                    lengths[usize::from(*len_idx)] = sym;
                                    *len_idx += 1;
                                }
                            } else {
                                if let BlockTables::DynamicHeader {
                                    pending_rep_sym, ..
                                } = &mut self.tables
                                {
                                    *pending_rep_sym = sym;
                                }
                                self.phase = Phase::DynTreeRepeatExtra;
                                break;
                            }
                        }
                        if need_more {
                            break;
                        }
                        if self.phase == Phase::DynTreeRepeatExtra {
                            continue;
                        }
                        let (hlit, hdist, lengths) = match &self.tables {
                            BlockTables::DynamicHeader {
                                hlit,
                                hdist,
                                lengths,
                                ..
                            } => (*hlit, *hdist, *lengths),
                            _ => return Err(InflateError::CorruptStream),
                        };
                        self.tables = BlockTables::Dynamic {
                            litlen: LitLenTable::empty(),
                            dist: DistTable::empty(),
                        };
                        let BlockTables::Dynamic { litlen, dist } = &mut self.tables else {
                            return Err(InflateError::CorruptStream);
                        };
                        build_litlen_table(&lengths[..usize::from(hlit)], litlen)?;
                        build_dist_table(
                            &lengths[usize::from(hlit)..usize::from(hlit) + usize::from(hdist)],
                            dist,
                        )?;
                        self.phase = Phase::DecodeLitLen;
                    }
                    Phase::DynTreeRepeatExtra => {
                        let (rep_sym, hlit, hdist) = match &self.tables {
                            BlockTables::DynamicHeader {
                                pending_rep_sym,
                                hlit,
                                hdist,
                                ..
                            } => (*pending_rep_sym, *hlit, *hdist),
                            _ => return Err(InflateError::CorruptStream),
                        };
                        let (extra_bits, base_rep) = match rep_sym {
                            16 => (2u8, 3u16),
                            17 => (3u8, 3u16),
                            18 => (7u8, 11u16),
                            _ => return Err(InflateError::CorruptStream),
                        };
                        if !self.bits.ensure(extra_bits, &mut input) {
                            break;
                        }
                        let rep = base_rep + self.bits.peek(extra_bits);
                        self.bits.consume(extra_bits);
                        let total_lens = hlit + u16::from(hdist);
                        let BlockTables::DynamicHeader {
                            lengths, len_idx, ..
                        } = &mut self.tables
                        else {
                            return Err(InflateError::CorruptStream);
                        };
                        let val = if rep_sym == 16 {
                            if *len_idx == 0 {
                                return Err(InflateError::CorruptStream);
                            }
                            lengths[usize::from(*len_idx - 1)]
                        } else {
                            0
                        };
                        let end = len_idx
                            .checked_add(rep)
                            .filter(|&e| e <= total_lens)
                            .ok_or(InflateError::CorruptStream)?;
                        lengths[usize::from(*len_idx)..usize::from(end)].fill(val);
                        *len_idx = end;
                        self.phase = Phase::DynTreeLengths;
                    }
                    Phase::DecodeLitLen => {
                        #[cfg(feature = "inflate-fastloop")]
                        if input.len() >= FASTLOOP_MIN_INPUT
                            && out_pos + FASTLOOP_MIN_OUTPUT
                                <= out
                                    .len()
                                    .min(self.expected.saturating_sub(self.emitted) as usize)
                        {
                            self.decode_fastloop(&mut input, out, &mut out_pos)?;
                            continue;
                        }
                        if out_pos >= out.len()
                            && self.emitted.saturating_add(out_pos as u32) < self.expected
                        {
                            break;
                        }
                        let Some(token) = self.decode_litlen(&mut input)? else {
                            break;
                        };
                        match token {
                            LitLenToken::Literal(b) => {
                                let next_total = self
                                    .emitted
                                    .checked_add(out_pos as u32)
                                    .and_then(|v| v.checked_add(1))
                                    .ok_or(InflateError::OutputOverflow)?;
                                if next_total > self.expected {
                                    return Err(InflateError::OutputOverflow);
                                }
                                out[out_pos] = b;
                                out_pos += 1;
                            }
                            LitLenToken::Eob => {
                                if self.bfinal {
                                    self.bits.align_to_byte();
                                    self.phase = Phase::Trailer;
                                } else {
                                    self.phase = Phase::BlockHeader;
                                }
                            }
                            LitLenToken::Length { base, extra_bits } => {
                                self.pending_match_len = base;
                                self.pending_extra_bits = extra_bits;
                                self.phase = Phase::DecodeLenExtra;
                            }
                        }
                    }
                    Phase::DecodeLenExtra => {
                        let extra = self.pending_extra_bits;
                        if extra > 0 && !self.bits.ensure(extra, &mut input) {
                            break;
                        }
                        let add = if extra > 0 {
                            let v = self.bits.peek(extra);
                            self.bits.consume(extra);
                            v
                        } else {
                            0
                        };
                        self.pending_match_len += add;
                        self.phase = Phase::DecodeDist;
                    }
                    Phase::DecodeDist => {
                        let Some(token) = self.decode_dist(&mut input)? else {
                            break;
                        };
                        self.pending_match_dist = token.base;
                        self.pending_extra_bits = token.extra_bits;
                        self.phase = Phase::DecodeDistExtra;
                    }
                    Phase::DecodeDistExtra => {
                        let extra = self.pending_extra_bits;
                        if extra > 0 && !self.bits.ensure(extra, &mut input) {
                            break;
                        }
                        let add = if extra > 0 {
                            let v = self.bits.peek(extra);
                            self.bits.consume(extra);
                            v
                        } else {
                            0
                        };
                        let dist = self
                            .pending_match_dist
                            .checked_add(add)
                            .ok_or(InflateError::CorruptStream)?;
                        let produced_so_far = self
                            .emitted
                            .checked_add(out_pos as u32)
                            .ok_or(InflateError::OutputOverflow)?;
                        if dist == 0 || dist > self.max_window || u32::from(dist) > produced_so_far
                        {
                            return Err(InflateError::CorruptStream);
                        }
                        let next_total = produced_so_far
                            .checked_add(u32::from(self.pending_match_len))
                            .ok_or(InflateError::OutputOverflow)?;
                        if next_total > self.expected {
                            return Err(InflateError::OutputOverflow);
                        }
                        self.pending_match_dist = dist;
                        self.phase = Phase::MatchCopy;
                    }
                    Phase::MatchCopy => {
                        if self.copy_match(out, &mut out_pos) {
                            self.phase = Phase::DecodeLitLen;
                        } else {
                            break;
                        }
                    }
                    Phase::Trailer => {
                        if self.raw_mode {
                            self.bits.align_to_byte();
                            self.commit_output(&out[..out_pos]);
                            self.phase = Phase::Finished;
                            return Ok(());
                        }
                        while self.trailer_len < 4 {
                            let Some(b) = self.bits.read_aligned_byte(&mut input) else {
                                break;
                            };
                            self.trailer_buf[usize::from(self.trailer_len)] = b;
                            self.trailer_len += 1;
                        }
                        if self.trailer_len < 4 {
                            break;
                        }
                        if self.bits.count > 0 || !input.is_empty() {
                            return Err(InflateError::CorruptStream);
                        }
                        // Commit any pending output produced in this call before verifying Adler-32.
                        self.commit_output(&out[..out_pos]);
                        let expected_adler = u32::from_be_bytes(self.trailer_buf);
                        let actual_adler =
                            (u32::from(self.adler_s2) << 16) | u32::from(self.adler_s1);
                        if expected_adler != actual_adler || self.emitted != self.expected {
                            return Err(InflateError::CorruptStream);
                        }
                        self.phase = Phase::Finished;
                        return Ok(());
                    }
                    Phase::Finished => {
                        if !compressed.is_empty() {
                            return Err(InflateError::CorruptStream);
                        }
                        break;
                    }
                }
            }
            Ok(())
        })();

        if step_result.is_err() {
            self.phase = Phase::Uninitialized;
            step_result?;
        }
        if self.phase != Phase::Finished {
            self.commit_output(&out[..out_pos]);
        }

        let buffered_bytes = if self.raw_mode && self.phase == Phase::Finished {
            usize::from(self.bits.count / 8)
        } else {
            0
        };
        let consumed = (compressed.len() - input.len()).saturating_sub(buffered_bytes);
        Ok(InflateChunkResult {
            consumed,
            produced: out_pos,
        })
    }
}

impl DirectInflater for BoundedZlibInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.reset();
        self.phase = Phase::ZlibCmf;
        self.expected = expected_uncompressed;
        Ok(())
    }

    fn push(
        &mut self,
        compressed: &[u8],
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        let mut out = [0u8; 512];
        let mut remaining = compressed;
        let mut total_produced = 0u32;
        loop {
            let step = self.inflate_step(remaining, &mut out)?;
            if step.produced > 0 {
                let written_u32 =
                    u32::try_from(step.produced).map_err(|_| InflateError::OutputOverflow)?;
                total_produced = total_produced
                    .checked_add(written_u32)
                    .ok_or(InflateError::OutputOverflow)?;
                on_chunk(&out[..step.produced])?;
            }
            remaining = &remaining[step.consumed..];
            if step.consumed == 0 && step.produced == 0 {
                break;
            }
            if remaining.is_empty() && step.produced < out.len() {
                break;
            }
        }
        Ok(total_produced)
    }

    fn push_chunk(
        &mut self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<InflateChunkResult, InflateError> {
        self.inflate_step(compressed, out)
    }

    fn finish(
        &mut self,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        let mut out = [0u8; 512];
        let mut total_produced = 0u32;
        while self.phase != Phase::Finished {
            let step = self.inflate_step(&[], &mut out)?;
            if step.produced > 0 {
                let written_u32 =
                    u32::try_from(step.produced).map_err(|_| InflateError::OutputOverflow)?;
                total_produced = total_produced
                    .checked_add(written_u32)
                    .ok_or(InflateError::OutputOverflow)?;
                on_chunk(&out[..step.produced])?;
            } else if self.phase != Phase::Finished {
                return Err(InflateError::CorruptStream);
            }
        }
        if self.emitted != self.expected {
            return Err(InflateError::CorruptStream);
        }
        Ok(total_produced)
    }

    fn finish_chunk(&mut self, out: &mut [u8]) -> Result<usize, InflateError> {
        if self.phase == Phase::Uninitialized {
            return Err(InflateError::CorruptStream);
        }
        if self.phase == Phase::Finished {
            return if self.emitted == self.expected {
                Ok(0)
            } else {
                Err(InflateError::CorruptStream)
            };
        }
        let step = self.inflate_step(&[], out)?;
        if step.produced == 0 && self.phase != Phase::Finished {
            return Err(InflateError::CorruptStream);
        }
        Ok(step.produced)
    }

    fn reset(&mut self) {
        self.phase = Phase::Uninitialized;
        self.tables = BlockTables::None;
        self.ring_pos = 0;
        self.bits = BitReader::new();
        self.zlib_cmf = 0;
        self.max_window = WINDOW_SIZE as u16;
        self.bfinal = false;
        self.stored_rem = 0;
        self.pending_extra_bits = 0;
        self.pending_match_len = 0;
        self.pending_match_dist = 0;
        self.adler_s1 = 1;
        self.adler_s2 = 0;
        self.trailer_buf = [0u8; 4];
        self.trailer_len = 0;
        self.expected = 0;
        self.emitted = 0;
        self.raw_mode = false;
    }
}

impl crate::compress::RawDeflateDecoder for BoundedZlibInflater {
    type Error = InflateError;

    /// One-shot raw DEFLATE decoder matching [`inflate_raw`] (up to 1024-byte LZ77 window).
    /// Resets unconditionally on entry and exit so errors, abandoned zlib sessions, or
    /// `NeedOutput`/`NeedInput` returns never leak state into subsequent calls.
    fn decode_raw(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<crate::compress::RawDeflateProgress, Self::Error> {
        const RAW_MODE_MAX_WINDOW: u16 = 1024;
        self.reset();
        self.raw_mode = true;
        self.max_window = RAW_MODE_MAX_WINDOW;
        self.phase = Phase::BlockHeader;
        self.expected = u32::try_from(output.len()).unwrap_or(u32::MAX);
        let step = self.inflate_step(input, output);
        let finished = self.phase == Phase::Finished;
        self.reset();
        match step {
            Ok(res) => Ok(crate::compress::RawDeflateProgress {
                consumed: res.consumed,
                written: res.produced,
                status: if finished {
                    crate::compress::RawDeflateStatus::Finished
                } else {
                    crate::compress::RawDeflateStatus::NeedInput
                },
            }),
            Err(InflateError::OutputOverflow) => Ok(crate::compress::RawDeflateProgress {
                consumed: input.len(),
                written: output.len(),
                status: crate::compress::RawDeflateStatus::NeedOutput,
            }),
            Err(err) => Err(err),
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that [`copy_in_out`] (including `dist == 1` RLE, non-overlapping `dist >= len`,
    /// and doubling overlapping copies `1 < dist < len`) matches byte-by-byte LZ77 semantics
    /// and never modifies bytes outside `pos..pos + len`.
    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_copy_in_out_matches_bytewise_lz77_reference() {
        let initial: [u8; 8] = kani::any();
        let pos: usize = kani::any();
        let dist: usize = kani::any();
        let len: usize = kani::any();
        kani::assume(pos >= 1 && pos < initial.len());
        kani::assume(dist >= 1 && dist <= pos);
        kani::assume(len <= initial.len() - pos);

        let mut actual = initial;
        copy_in_out(&mut actual, pos, dist, len);

        let mut expected = initial;
        for i in 0..len {
            expected[pos + i] = expected[pos + i - dist];
        }

        assert_eq!(actual, expected);
        kani::cover!(dist == 1 && len >= 3);
        kani::cover!(dist >= 2 && dist < len);
        kani::cover!(dist >= 2 && dist >= len && len >= 2);
    }

    /// Prove that [`copy_from_ring_buf`] wraps cleanly across the 512-byte ring boundary
    /// for all symbolic `(ring_pos, dist_from_ring_end, dst_len, probe_idx)`.
    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_copy_from_ring_buf_matches_wraparound_reference() {
        let ring_pos: u16 = kani::any();
        let dist: usize = kani::any();
        let dst_len: usize = kani::any();
        kani::assume(usize::from(ring_pos) < WINDOW_SIZE);
        kani::assume(dist >= 1 && dist <= WINDOW_SIZE);
        kani::assume(dst_len >= 1 && dst_len <= 4 && dst_len <= dist);

        let probe_idx: usize = kani::any();
        kani::assume(probe_idx < dst_len);

        let expected_src = (usize::from(ring_pos) + WINDOW_SIZE - dist + probe_idx) & WINDOW_MASK;
        let marker: u8 = kani::any();
        let mut ring = [0u8; WINDOW_SIZE];
        ring[expected_src] = marker;

        let mut dst = [0xAAu8; 4];
        copy_from_ring_buf(&ring, ring_pos, dist, &mut dst[..dst_len]);

        assert_eq!(dst[probe_idx], marker);
        for &untouched in &dst[dst_len..] {
            assert_eq!(untouched, 0xAA);
        }
        let ring_start = (usize::from(ring_pos) + WINDOW_SIZE - dist) & WINDOW_MASK;
        kani::cover!(ring_start + dst_len > WINDOW_SIZE);
        kani::cover!(ring_start + dst_len <= WINDOW_SIZE);
    }

    /// Prove that [`BitReader`] extracts exact LSB-first bitfields across multiple refills
    /// (including unaligned non-zero `self.count`, `ensure() == false`, and byte-aligned reads
    /// from both buffered bits and direct input) without losing or shifting bits.
    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_bit_reader_refill_peek_consume_and_align() {
        let bytes: [u8; 7] = kani::any();
        let n1: u8 = kani::any();
        let n2: u8 = kani::any();
        kani::assume((1..=15).contains(&n1));
        kani::assume((1..=15).contains(&n2));

        let mut reader = BitReader::new();
        let mut chunk1: &[u8] = &bytes[..2];
        assert!(reader.ensure(n1, &mut chunk1));
        let v1 = reader.peek(n1);
        reader.consume(n1);

        let had_enough_in_chunk1 = reader.ensure(n2, &mut chunk1);
        let mut chunk2: &[u8] = &bytes[2..];
        let v2 = if !had_enough_in_chunk1 {
            assert!(reader.ensure(n2, &mut chunk2));
            let v = reader.peek(n2);
            reader.consume(n2);
            v
        } else {
            let v = reader.peek(n2);
            reader.consume(n2);
            v
        };
        reader.align_to_byte();
        let next_byte = reader
            .read_aligned_byte(&mut chunk2)
            .expect("at least 1 aligned byte must remain in 7-byte input");

        let mut word = 0u64;
        for (i, &b) in bytes.iter().enumerate() {
            word |= u64::from(b) << (i * 8);
        }
        assert_eq!(u64::from(v1), word & ((1u64 << n1) - 1));
        assert_eq!(u64::from(v2), (word >> n1) & ((1u64 << n2) - 1));
        let aligned_byte_idx = (usize::from(n1) + usize::from(n2)).div_ceil(8);
        assert_eq!(next_byte, bytes[aligned_byte_idx]);

        kani::cover!(!had_enough_in_chunk1 && n1 % 8 != 0);
        kani::cover!(had_enough_in_chunk1 && usize::from(n1) + usize::from(n2) == 16);
    }

    /// Prove that [`push_ring_buf_sized`] handles empty chunks, wrapping partial chunks
    /// (preserving all untouched ring slots), and `data.len() >= N` full-overwrite chunks
    /// with exact modular slot placement.
    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_push_ring_buf_writes_exact_wrapped_slot() {
        const N: usize = 8;
        let initial_ring: [u8; N] = kani::any();
        let initial_pos: u16 = kani::any();
        kani::assume(usize::from(initial_pos) < N);
        let chunk: [u8; 10] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= chunk.len());

        let mut ring = initial_ring;
        let mut ring_pos = initial_pos;
        push_ring_buf_sized::<N>(&mut ring, &mut ring_pos, &chunk[..len]);

        if len == 0 {
            assert_eq!(ring_pos, initial_pos);
            assert_eq!(ring, initial_ring);
        } else if len >= N {
            assert_eq!(ring_pos, 0);
            let probe_idx: usize = kani::any();
            kani::assume(probe_idx < N);
            assert_eq!(ring[probe_idx], chunk[len - N + probe_idx]);
        } else {
            let expected_pos = ((usize::from(initial_pos) + len) & (N - 1)) as u16;
            assert_eq!(ring_pos, expected_pos);
            let probe_idx: usize = kani::any();
            kani::assume(probe_idx < N);
            let slot = (usize::from(initial_pos) + probe_idx) & (N - 1);
            if probe_idx < len {
                assert_eq!(ring[slot], chunk[probe_idx]);
            } else {
                assert_eq!(ring[slot], initial_ring[slot]);
            }
        }
        kani::cover!(len == 0);
        kani::cover!(len >= N);
        kani::cover!(len > 0 && len < N && usize::from(initial_pos) + len > N);
    }
}
