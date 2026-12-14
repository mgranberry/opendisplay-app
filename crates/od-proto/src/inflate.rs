//! Bounded, allocation-free, streaming 512-byte-window zlib/DEFLATE inflater (`OD-103`).
//!
//! Designed for `#![no_std]` embedded targets (`CINFO <= 1`):
//! - Zero heap allocations (`#![forbid(unsafe_code)]`).
//! - Fixed Huffman tables and DEFLATE length/distance tables live in flash (`.rodata`).
//! - Balanced default (~1.9 KiB) uses compact 8-bit lit/len + 6-bit dist fast LUTs;
//!   `inflate-compact` (~1.25 KiB) disables the fast LUTs for constrained MCUs.
//! - Decodes directly into the caller's output slice (zero-copy for literals, stored
//!   blocks, and in-buffer matches) and updates the 512-byte history ring + Adler-32
//!   in bulk per step.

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

#[cfg(not(feature = "inflate-compact"))]
const LITLEN_FAST_BITS: usize = 8;
#[cfg(not(feature = "inflate-compact"))]
const LITLEN_FAST_SIZE: usize = 1 << LITLEN_FAST_BITS;
#[cfg(not(feature = "inflate-compact"))]
const DIST_FAST_BITS: usize = 6;
#[cfg(not(feature = "inflate-compact"))]
const DIST_FAST_SIZE: usize = 1 << DIST_FAST_BITS;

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
    #[cfg(not(feature = "inflate-compact"))]
    fast: [u16; LITLEN_FAST_SIZE],
}

#[derive(Clone, Copy)]
struct DistTable {
    counts: [u16; MAX_BITS + 1],
    symbols: [u8; NUM_DIST_SYMS],
    #[cfg(not(feature = "inflate-compact"))]
    fast: [u16; DIST_FAST_SIZE],
}

#[derive(Clone, Copy)]
struct ClTable {
    counts: [u16; MAX_CL_BITS + 1],
    symbols: [u8; NUM_CL_SYMS],
}

#[cfg(not(feature = "inflate-compact"))]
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

    #[cfg(not(feature = "inflate-compact"))]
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
                    fast[slot] = ((len as u16) << 12) | s;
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
        #[cfg(not(feature = "inflate-compact"))]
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

    #[cfg(not(feature = "inflate-compact"))]
    let fast = {
        let mut fast = [0u16; DIST_FAST_SIZE];
        let mut code = 0u16;
        while (code as usize) < NUM_DIST_SYMS {
            let rev = reverse_bits(code, 5);
            let s = code;
            let mut slot = rev;
            while slot < DIST_FAST_SIZE {
                fast[slot] = (5u16 << 8) | s;
                slot += 32;
            }
            code += 1;
        }
        fast
    };

    DistTable {
        counts,
        symbols,
        #[cfg(not(feature = "inflate-compact"))]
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
    if left > 0 && !(total_used == 1 && counts[1] == 1) {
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

    #[cfg(not(feature = "inflate-compact"))]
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
                    out.fast[slot] = ((len as u16) << 12) | s;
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
        #[cfg(not(feature = "inflate-compact"))]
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

    #[cfg(not(feature = "inflate-compact"))]
    {
        out.fast.fill(0);
        let mut code = 0u16;
        let mut sym_idx = 0usize;
        for len in 1..=DIST_FAST_BITS {
            let count = usize::from(out.counts[len]);
            for k in 0..count {
                let s = u16::from(out.symbols[sym_idx + k]);
                let rev = reverse_bits(code, len as u8);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < DIST_FAST_SIZE {
                    out.fast[slot] = ((len as u16) << 8) | s;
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

/// Bounded, allocation-free streaming 512-byte-window zlib inflater (`OD-103`).
pub struct BoundedZlibInflater {
    phase: Phase,
    tables: BlockTables,
    ring: [u8; WINDOW_SIZE],
    ring_pos: u16,
    bit_buf: u64,
    bit_count: u8,
    zlib_cmf: u8,
    max_window: u16,
    bfinal: bool,
    stored_rem: u16,
    pending_len_sym: u8,
    pending_dist_sym: u8,
    pending_match_len: u16,
    pending_match_dist: u16,
    adler_s1: u16,
    adler_s2: u16,
    trailer_buf: [u8; 4],
    trailer_len: u8,
    expected: u32,
    emitted: u32,
}

impl Default for BoundedZlibInflater {
    fn default() -> Self {
        Self::new()
    }
}

impl BoundedZlibInflater {
    /// Create a new uninitialized inflater. Call [`DirectInflater::begin`] before pushing data.
    pub const fn new() -> Self {
        Self {
            phase: Phase::Uninitialized,
            tables: BlockTables::None,
            ring: [0u8; WINDOW_SIZE],
            ring_pos: 0,
            bit_buf: 0,
            bit_count: 0,
            zlib_cmf: 0,
            max_window: WINDOW_SIZE as u16,
            bfinal: false,
            stored_rem: 0,
            pending_len_sym: 0,
            pending_dist_sym: 0,
            pending_match_len: 0,
            pending_match_dist: 0,
            adler_s1: 1,
            adler_s2: 0,
            trailer_buf: [0u8; 4],
            trailer_len: 0,
            expected: 0,
            emitted: 0,
        }
    }

    #[inline]
    fn refill_bits(&mut self, input: &mut &[u8]) {
        while self.bit_count <= 32 && input.len() >= 4 {
            let word = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
            self.bit_buf |= u64::from(word) << self.bit_count;
            self.bit_count += 32;
            *input = &input[4..];
        }
        while self.bit_count <= 56 && !input.is_empty() {
            self.bit_buf |= u64::from(input[0]) << self.bit_count;
            self.bit_count += 8;
            *input = &input[1..];
        }
    }

    #[inline]
    fn ensure_bits(&mut self, n: u8, input: &mut &[u8]) -> bool {
        if self.bit_count >= n {
            return true;
        }
        self.refill_bits(input);
        self.bit_count >= n
    }

    #[inline]
    fn peek_bits(&self, n: u8) -> u16 {
        (self.bit_buf & ((1u64 << n) - 1)) as u16
    }

    #[inline]
    fn consume_bits(&mut self, n: u8) {
        self.bit_buf >>= n;
        self.bit_count -= n;
    }

    #[inline]
    fn align_to_byte(&mut self) {
        let drop = self.bit_count & 7;
        if drop > 0 {
            self.consume_bits(drop);
        }
    }

    #[inline]
    fn read_aligned_byte(&mut self, input: &mut &[u8]) -> Option<u8> {
        if self.bit_count >= 8 {
            let b = (self.bit_buf & 0xFF) as u8;
            self.consume_bits(8);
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
            if !self.ensure_bits(len, input) {
                return Ok(None);
            }
            code |= ((self.bit_buf >> (len - 1)) & 1) as i32;
            let count = i32::from(counts[usize::from(len)]);
            if code - count < first {
                let sym = symbols[(index + (code - first)) as usize];
                self.consume_bits(len);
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
            if !self.ensure_bits(len, input) {
                return Ok(None);
            }
            code |= ((self.bit_buf >> (len - 1)) & 1) as i32;
            let count = i32::from(counts[usize::from(len)]);
            if code - count < first {
                let sym = symbols[(index + (code - first)) as usize];
                self.consume_bits(len);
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
    fn decode_litlen(&mut self, input: &mut &[u8]) -> Result<Option<u16>, InflateError> {
        #[cfg(not(feature = "inflate-compact"))]
        if self.bit_count < LITLEN_FAST_BITS as u8 {
            self.refill_bits(input);
        }
        let table: &LitLenTable = match &self.tables {
            BlockTables::Fixed => &FIXED_LITLEN,
            BlockTables::Dynamic { litlen, .. } => litlen,
            _ => return Err(InflateError::CorruptStream),
        };
        #[cfg(not(feature = "inflate-compact"))]
        if self.bit_count > 0 {
            let entry = table.fast[(self.bit_buf & ((LITLEN_FAST_SIZE as u64) - 1)) as usize];
            if entry != 0 {
                let len = (entry >> 12) as u8;
                if self.bit_count >= len {
                    self.consume_bits(len);
                    return Ok(Some(entry & 0x0FFF));
                }
            }
        }
        let counts = table.counts;
        let symbols = table.symbols;
        self.decode_canonical_u16(&counts, &symbols, input)
    }

    #[inline]
    fn decode_dist(&mut self, input: &mut &[u8]) -> Result<Option<u8>, InflateError> {
        #[cfg(not(feature = "inflate-compact"))]
        if self.bit_count < DIST_FAST_BITS as u8 {
            self.refill_bits(input);
        }
        let table: &DistTable = match &self.tables {
            BlockTables::Fixed => &FIXED_DIST,
            BlockTables::Dynamic { dist, .. } => dist,
            _ => return Err(InflateError::CorruptStream),
        };
        #[cfg(not(feature = "inflate-compact"))]
        if self.bit_count > 0 {
            let entry = table.fast[(self.bit_buf & ((DIST_FAST_SIZE as u64) - 1)) as usize];
            if entry != 0 {
                let len = (entry >> 8) as u8;
                if self.bit_count >= len {
                    self.consume_bits(len);
                    return Ok(Some((entry & 0xFF) as u8));
                }
            }
        }
        let counts = table.counts;
        let symbols = table.symbols;
        self.decode_canonical_u8(&counts, &symbols, MAX_BITS as u8, input)
    }

    fn update_adler(&mut self, data: &[u8]) {
        let mut s1 = u32::from(self.adler_s1);
        let mut s2 = u32::from(self.adler_s2);
        for chunk in data.chunks(ADLER_NMAX) {
            for &b in chunk {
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
        if data.is_empty() {
            return;
        }
        if data.len() >= WINDOW_SIZE {
            let tail = &data[data.len() - WINDOW_SIZE..];
            self.ring.copy_from_slice(tail);
            self.ring_pos = 0;
            return;
        }
        let pos = usize::from(self.ring_pos);
        let first = (WINDOW_SIZE - pos).min(data.len());
        self.ring[pos..pos + first].copy_from_slice(&data[..first]);
        let rem = data.len() - first;
        if rem > 0 {
            self.ring[..rem].copy_from_slice(&data[first..]);
        }
        self.ring_pos = ((pos + data.len()) & WINDOW_MASK) as u16;
    }

    fn copy_from_ring(&self, dist_from_ring_end: usize, dst: &mut [u8]) {
        let len = dst.len();
        let start = (usize::from(self.ring_pos) + WINDOW_SIZE - dist_from_ring_end) & WINDOW_MASK;
        let first = (WINDOW_SIZE - start).min(len);
        dst[..first].copy_from_slice(&self.ring[start..start + first]);
        if len > first {
            let rem = len - first;
            dst[first..].copy_from_slice(&self.ring[..rem]);
        }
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
            if dist == 1 {
                let fill_byte = out[*out_pos - 1];
                out[*out_pos..*out_pos + left].fill(fill_byte);
                *out_pos += left;
            } else if dist >= left {
                let src_start = *out_pos - dist;
                out.copy_within(src_start..src_start + left, *out_pos);
                *out_pos += left;
            } else {
                let mut pos = *out_pos;
                for _ in 0..left {
                    out[pos] = out[pos - dist];
                    pos += 1;
                }
                *out_pos = pos;
            }
        }

        self.pending_match_len = (total - copy_len) as u16;
        self.pending_match_len == 0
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
        if out.is_empty() {
            return Err(InflateError::OutputOverflow);
        }

        let mut input = compressed;
        let mut out_pos = 0usize;

        let step_result: Result<(), InflateError> = (|| {
            loop {
                match self.phase {
                    Phase::Uninitialized => return Err(InflateError::CorruptStream),
                    Phase::ZlibCmf => {
                        let Some(cmf) = self.read_aligned_byte(&mut input) else {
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
                        let Some(flg) = self.read_aligned_byte(&mut input) else {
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
                        if !self.ensure_bits(3, &mut input) {
                            break;
                        }
                        let hdr = self.peek_bits(3);
                        self.consume_bits(3);
                        self.bfinal = (hdr & 1) != 0;
                        let btype = ((hdr >> 1) & 3) as u8;
                        match btype {
                            BTYPE_STORED => {
                                self.align_to_byte();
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
                        if self.bit_count < 32 {
                            self.refill_bits(&mut input);
                            if self.bit_count < 32 {
                                break;
                            }
                        }
                        let b0 = self.read_aligned_byte(&mut input).unwrap_or(0);
                        let b1 = self.read_aligned_byte(&mut input).unwrap_or(0);
                        let b2 = self.read_aligned_byte(&mut input).unwrap_or(0);
                        let b3 = self.read_aligned_byte(&mut input).unwrap_or(0);
                        let len = u16::from_le_bytes([b0, b1]);
                        let nlen = u16::from_le_bytes([b2, b3]);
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
                        while self.stored_rem > 0 && out_pos < out.len() && self.bit_count >= 8 {
                            if let Some(b) = self.read_aligned_byte(&mut input) {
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
                        if !self.ensure_bits(14, &mut input) {
                            break;
                        }
                        let hlit = self.peek_bits(5) + 257;
                        self.consume_bits(5);
                        let hdist = (self.peek_bits(5) + 1) as u8;
                        self.consume_bits(5);
                        let hclen = (self.peek_bits(4) + 4) as u8;
                        self.consume_bits(4);
                        if hlit > 286 || hdist > 32 {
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
                            if self.bit_count < 3 {
                                while self.bit_count <= 32 && input.len() >= 4 {
                                    let w = u32::from_le_bytes([
                                        input[0], input[1], input[2], input[3],
                                    ]);
                                    self.bit_buf |= u64::from(w) << self.bit_count;
                                    self.bit_count += 32;
                                    input = &input[4..];
                                }
                                while self.bit_count <= 56 && !input.is_empty() {
                                    self.bit_buf |= u64::from(input[0]) << self.bit_count;
                                    self.bit_count += 8;
                                    input = &input[1..];
                                }
                                if self.bit_count < 3 {
                                    break;
                                }
                            }
                            let val = (self.bit_buf & 7) as u8;
                            self.bit_buf >>= 3;
                            self.bit_count -= 3;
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
                            let Some(sym) = self.decode_canonical_u8(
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
                        let mut litlen = LitLenTable {
                            counts: [0u16; MAX_BITS + 1],
                            symbols: [0u16; NUM_LITLEN_SYMS],
                            #[cfg(not(feature = "inflate-compact"))]
                            fast: [0u16; LITLEN_FAST_SIZE],
                        };
                        let mut dist = DistTable {
                            counts: [0u16; MAX_BITS + 1],
                            symbols: [0u8; NUM_DIST_SYMS],
                            #[cfg(not(feature = "inflate-compact"))]
                            fast: [0u16; DIST_FAST_SIZE],
                        };
                        build_litlen_table(&lengths[..usize::from(hlit)], &mut litlen)?;
                        build_dist_table(
                            &lengths[usize::from(hlit)..usize::from(hlit) + usize::from(hdist)],
                            &mut dist,
                        )?;
                        self.tables = BlockTables::Dynamic { litlen, dist };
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
                        if !self.ensure_bits(extra_bits, &mut input) {
                            break;
                        }
                        let rep = base_rep + self.peek_bits(extra_bits);
                        self.consume_bits(extra_bits);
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
                        if out_pos >= out.len() {
                            break;
                        }
                        let Some(sym) = self.decode_litlen(&mut input)? else {
                            break;
                        };
                        if sym < EOB_SYMBOL {
                            let next_total = self
                                .emitted
                                .checked_add(out_pos as u32)
                                .and_then(|v| v.checked_add(1))
                                .ok_or(InflateError::OutputOverflow)?;
                            if next_total > self.expected {
                                return Err(InflateError::OutputOverflow);
                            }
                            out[out_pos] = sym as u8;
                            out_pos += 1;
                        } else if sym == EOB_SYMBOL {
                            if self.bfinal {
                                self.align_to_byte();
                                self.phase = Phase::Trailer;
                            } else {
                                self.phase = Phase::BlockHeader;
                            }
                        } else if sym <= 285 {
                            self.pending_len_sym = (sym - 257) as u8;
                            self.phase = Phase::DecodeLenExtra;
                        } else {
                            return Err(InflateError::CorruptStream);
                        }
                    }
                    Phase::DecodeLenExtra => {
                        let idx = usize::from(self.pending_len_sym);
                        let extra = LEN_EXTRA[idx];
                        if extra > 0 && !self.ensure_bits(extra, &mut input) {
                            break;
                        }
                        let add = if extra > 0 {
                            let v = self.peek_bits(extra);
                            self.consume_bits(extra);
                            v
                        } else {
                            0
                        };
                        self.pending_match_len = LEN_BASE[idx] + add;
                        self.phase = Phase::DecodeDist;
                    }
                    Phase::DecodeDist => {
                        let Some(dist_sym) = self.decode_dist(&mut input)? else {
                            break;
                        };
                        if usize::from(dist_sym) >= DIST_BASE.len() {
                            return Err(InflateError::CorruptStream);
                        }
                        self.pending_dist_sym = dist_sym;
                        self.phase = Phase::DecodeDistExtra;
                    }
                    Phase::DecodeDistExtra => {
                        let idx = usize::from(self.pending_dist_sym);
                        let extra = DIST_EXTRA[idx];
                        if extra > 0 && !self.ensure_bits(extra, &mut input) {
                            break;
                        }
                        let add = if extra > 0 {
                            let v = self.peek_bits(extra);
                            self.consume_bits(extra);
                            v
                        } else {
                            0
                        };
                        let dist = DIST_BASE[idx]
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
                        while self.trailer_len < 4 {
                            let Some(b) = self.read_aligned_byte(&mut input) else {
                                break;
                            };
                            self.trailer_buf[usize::from(self.trailer_len)] = b;
                            self.trailer_len += 1;
                        }
                        if self.trailer_len < 4 {
                            break;
                        }
                        if self.bit_count > 0 || !input.is_empty() {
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

        if self.phase != Phase::Finished {
            self.commit_output(&out[..out_pos]);
        }
        step_result?;

        let consumed = compressed.len() - input.len();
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
        self.bit_buf = 0;
        self.bit_count = 0;
        self.zlib_cmf = 0;
        self.max_window = WINDOW_SIZE as u16;
        self.bfinal = false;
        self.stored_rem = 0;
        self.pending_len_sym = 0;
        self.pending_dist_sym = 0;
        self.pending_match_len = 0;
        self.pending_match_dist = 0;
        self.adler_s1 = 1;
        self.adler_s2 = 0;
        self.trailer_buf = [0u8; 4];
        self.trailer_len = 0;
        self.expected = 0;
        self.emitted = 0;
    }
}
