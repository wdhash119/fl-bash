//! Self-contained DEFLATE (RFC 1951) plus the gzip container (RFC 1952) and CRC-32.
//!
//! No new crate dependency: flash-sh's size budget is part of the product, so inflate and
//! deflate are written here. `inflate` must decode any valid raw DEFLATE stream (stored, fixed
//! and dynamic Huffman), because real `.gz` files from other producers use dynamic blocks.
//! `deflate` may emit any valid stream; it uses LZ77 matches with fixed Huffman codes.
use std::sync::OnceLock;

// ------------------------------------------------------------------ CRC-32

/// IEEE 802.3 CRC-32 (the gzip/zip/zlib polynomial, reflected 0xEDB88320).
static CRC_TABLE: OnceLock<[u32; 256]> = OnceLock::new();

fn crc_table() -> &'static [u32; 256] {
    CRC_TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            t[i as usize] = c;
        }
        t
    })
}

pub(crate) fn crc32(data: &[u8]) -> u32 {
    let t = crc_table();
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = t[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

// ------------------------------------------------------------------ bit reader

/// DEFLATE packs bits LSB-first into bytes, and Huffman codes are read MSB-first
/// (first bit of the code is the first bit in the stream).
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, bit: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        if self.pos >= self.data.len() {
            return None;
        }
        let b = ((self.data[self.pos] >> self.bit) & 1) as u32;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.pos += 1;
        }
        Some(b)
    }

    /// Read `n` bits LSB-first (extra bits, LEN/NLEN fields).
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for i in 0..n {
            v |= self.bit()? << i;
        }
        Some(v)
    }

    /// Discard bits until the next byte boundary (before stored-block payload).
    fn align(&mut self) -> Option<()> {
        while self.bit != 0 {
            self.bit()?;
        }
        Some(())
    }
}

// ------------------------------------------------------------------ bit writer

struct BitWriter {
    out: Vec<u8>,
    cur: u8,
    nbits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self { out: Vec::new(), cur: 0, nbits: 0 }
    }

    fn write_bit(&mut self, b: u32) {
        self.cur |= ((b as u8) & 1) << self.nbits;
        self.nbits += 1;
        if self.nbits == 8 {
            self.out.push(self.cur);
            self.cur = 0;
            self.nbits = 0;
        }
    }

    /// Extra bits and integers: written LSB-first.
    fn write_bits(&mut self, val: u32, n: u8) {
        for i in 0..n {
            self.write_bit((val >> i) & 1);
        }
    }

    /// Huffman codes: written MSB-first.
    fn write_code(&mut self, code: u32, n: u8) {
        for i in (0..n).rev() {
            self.write_bit((code >> i) & 1);
        }
    }

    fn flush(&mut self) {
        if self.nbits > 0 {
            self.out.push(self.cur);
            self.cur = 0;
            self.nbits = 0;
        }
    }
}

// ------------------------------------------------------------------ Huffman decoding

const MAXBITS: usize = 15;

/// Canonical Huffman decoder using the first-code / index / offset method: for each code
/// length, `first[len]` is the first (numerically smallest) code of that length, `count[len]`
/// the number of codes, and `index[len]` the offset of that length's symbols in `symbols`.
/// Decoding reads bits MSB-first and checks each length in order — one pass, no backtracking.
struct Huffman {
    counts: [u16; MAXBITS + 1],
    symbols: Vec<u16>,
    first: [u32; MAXBITS + 1],
    index: [usize; MAXBITS + 1],
}

impl Huffman {
    /// `lengths[i]` is the code length of symbol `i` (0 = unused).
    fn build(lengths: &[u8]) -> Option<Self> {
        let mut counts = [0u16; MAXBITS + 1];
        for &l in lengths {
            if l as usize > MAXBITS {
                return None;
            }
            counts[l as usize] += 1;
        }
        // Kraft inequality: the code must not be over-subscribed.
        let mut left: i32 = 1;
        for len in 1..=MAXBITS {
            left <<= 1;
            left -= counts[len] as i32;
            if left < 0 {
                return None;
            }
        }
        let total: usize = counts.iter().map(|&x| x as usize).sum();
        // Symbols in (length, symbol-value) order, which is the order the decoder's
        // `index[len] + (code - first[len])` indexing expects.
        let mut symbols = Vec::with_capacity(total);
        for len in 1..=MAXBITS {
            for (i, &l) in lengths.iter().enumerate() {
                if l as usize == len {
                    symbols.push(i as u16);
                }
            }
        }
        let mut first = [0u32; MAXBITS + 1];
        let mut index = [0usize; MAXBITS + 1];
        for len in 1..=MAXBITS {
            if len > 1 {
                first[len] = (first[len - 1] + counts[len - 1] as u32) << 1;
                index[len] = index[len - 1] + counts[len - 1] as usize;
            }
        }
        Some(Self { counts, symbols, first, index })
    }

    fn decode(&self, br: &mut BitReader) -> Option<u16> {
        let mut code: u32 = 0;
        for len in 1..=MAXBITS {
            code = (code << 1) | br.bit()?;
            let cnt = self.counts[len] as u32;
            // wrapping_sub: when code < first[len] this wraps to a huge value >= cnt,
            // which is exactly the "not this length" answer.
            if code.wrapping_sub(self.first[len]) < cnt {
                return Some(self.symbols[self.index[len] + code.wrapping_sub(self.first[len]) as usize]);
            }
        }
        None
    }
}

// ------------------------------------------------------------------ DEFLATE tables (RFC 1951 §3.2.5)

/// Length codes 257..=285: base length and number of extra bits.
/// Lengths: 3..10 (0 extra), 11..26 (1 extra), 27..58 (2 extra), 59..122 (3 extra),
/// 123..250 (4 extra), 251..258 (5 extra, last symbol is length 258 with 0 extra).
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
    131, 163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// Distance codes 0..=29: base distance and number of extra bits.
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
    13, 13,
];

/// Order in which the 19 code-length-code lengths are transmitted in a dynamic header.
const CLCL_ORDER: [u8; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

// ------------------------------------------------------------------ fixed Huffman

/// Fixed literal/length code lengths (RFC 1951 §3.2.6):
/// 0..143 -> 8 bits, 144..255 -> 9 bits, 256..279 -> 7 bits, 280..287 -> 8 bits.
fn fixed_literal_lengths() -> Vec<u8> {
    let mut v = vec![0u8; 288];
    for i in 0..=143 { v[i] = 8; }
    for i in 144..=255 { v[i] = 9; }
    for i in 256..=279 { v[i] = 7; }
    for i in 280..=287 { v[i] = 8; }
    v
}

fn fixed_distance_lengths() -> [u8; 30] {
    [5u8; 30]
}

// ------------------------------------------------------------------ inflate

/// Raw DEFLATE decompression. `out_limit` caps the output (gzip's ISIZE mod 2^32).
pub(crate) fn inflate(src: &[u8], out_limit: Option<usize>) -> Option<Vec<u8>> {
    let (out, _) = inflate_member(src, out_limit)?;
    Some(out)
}

/// Like `inflate` but also returns the number of input bytes consumed, so a gzip
/// container can locate the member's CRC32+ISIZE trailer.
pub(crate) fn inflate_member(src: &[u8], out_limit: Option<usize>) -> Option<(Vec<u8>, usize)> {
    let mut br = BitReader::new(src);
    let mut out: Vec<u8> = Vec::new();
    loop {
        let bfinal = br.bit()?;
        let btype = br.bits(2)?;
        match btype {
            0 => {
                br.align()?;
                let len = br.bits(16)? as usize;
                let nlen = br.bits(16)? as usize;
                if len != (!nlen & 0xFFFF) {
                    return None;
                }
                for _ in 0..len {
                    let b = br.bits(8)?;
                    out.push(b as u8);
                    if let Some(lim) = out_limit {
                        if out.len() > lim {
                            return None;
                        }
                    }
                }
            }
            1 => {
                let lit = Huffman::build(&fixed_literal_lengths())?;
                let dist = Huffman::build(&fixed_distance_lengths())?;
                decode_block(&mut br, &lit, &dist, &mut out, out_limit)?;
            }
            2 => {
                let (lit, dist) = read_dynamic_tables(&mut br)?;
                decode_block(&mut br, &lit, &dist, &mut out, out_limit)?;
            }
            _ => return None,
        }
        if bfinal == 1 {
            break;
        }
    }
    br.align()?;
    Some((out, br.pos))
}

fn decode_block(
    br: &mut BitReader,
    lit: &Huffman,
    dist: &Huffman,
    out: &mut Vec<u8>,
    out_limit: Option<usize>,
) -> Option<()> {
    loop {
        let sym = lit.decode(br)?;
        match sym {
            0..=255 => out.push(sym as u8),
            256 => return Some(()),
            257..=285 => {
                let li = (sym - 257) as usize;
                let len = LENGTH_BASE[li] as usize + br.bits(LENGTH_EXTRA[li] as u32)? as usize;
                let dsym = dist.decode(br)? as usize;
                if dsym >= 30 {
                    return None;
                }
                let d = DIST_BASE[dsym] as usize + br.bits(DIST_EXTRA[dsym] as u32)? as usize;
                if d > out.len() {
                    return None;
                }
                let start = out.len() - d;
                // Byte-at-a-time copy: LZ77 matches may overlap (distance < length).
                for i in 0..len {
                    let b = out[start + i];
                    out.push(b);
                }
            }
            _ => return None,
        }
        if let Some(lim) = out_limit {
            if out.len() > lim {
                return None;
            }
        }
    }
}

fn read_dynamic_tables(br: &mut BitReader) -> Option<(Huffman, Huffman)> {
    let hlit = br.bits(5)? as usize + 257;
    let hdist = br.bits(5)? as usize + 1;
    let hclen = br.bits(4)? as usize + 4;
    let mut clcl = vec![0u8; 19];
    for i in 0..hclen {
        clcl[CLCL_ORDER[i] as usize] = br.bits(3)? as u8;
    }
    let clcl_huff = Huffman::build(&clcl)?;
    let total = hlit + hdist;
    let mut lengths: Vec<u8> = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = clcl_huff.decode(br)? as usize;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths.last()?;
                let rep = 3 + br.bits(2)? as usize;
                for _ in 0..rep {
                    lengths.push(prev);
                }
            }
            17 => {
                let rep = 3 + br.bits(3)? as usize;
                for _ in 0..rep {
                    lengths.push(0);
                }
            }
            18 => {
                let rep = 11 + br.bits(7)? as usize;
                for _ in 0..rep {
                    lengths.push(0);
                }
            }
            _ => return None,
        }
    }
    if lengths.len() != total {
        return None;
    }
    let lit = Huffman::build(&lengths[..hlit])?;
    let dist = Huffman::build(&lengths[hlit..])?;
    Some((lit, dist))
}

// ------------------------------------------------------------------ deflate

const HASH_BITS: u32 = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MAX_MATCH: usize = 258;
const MAX_DIST: usize = 32768;
const UNSET: usize = usize::MAX;

fn hash3(a: u8, b: u8, c: u8) -> usize {
    (((a as u32) << 10) ^ ((b as u32) << 5) ^ (c as u32)) as usize & (HASH_SIZE - 1)
}

/// Find the length symbol for a match length 3..=258.
fn length_symbol(len: usize) -> (usize, u8) {
    for i in (0..29).rev() {
        let base = LENGTH_BASE[i] as usize;
        let extra = 1usize << LENGTH_EXTRA[i];
        if len >= base && len < base + extra {
            return (257 + i, LENGTH_EXTRA[i]);
        }
    }
    unreachable!()
}

/// Find the distance symbol for a distance 1..=32768.
fn distance_symbol(dist: usize) -> (usize, u8) {
    for i in (0..30).rev() {
        let base = DIST_BASE[i] as usize;
        let extra = 1usize << DIST_EXTRA[i];
        if dist >= base && dist < base + extra {
            return (i, DIST_EXTRA[i]);
        }
    }
    unreachable!()
}

/// Fixed Huffman code for a literal/length symbol (RFC 1951 §3.2.6).
fn fixed_lit_code(sym: u16) -> (u32, u8) {
    match sym {
        0..=143 => (0x30 + sym as u32, 8),
        144..=255 => (0x190 + (sym - 144) as u32, 9),
        256..=279 => (sym as u32 - 256, 7),
        280..=287 => (0xC0 + (sym - 280) as u32, 8),
        _ => unreachable!(),
    }
}

/// Raw DEFLATE compression: LZ77 + fixed Huffman (BTYPE=01), with a stored-block
/// fallback when the fixed encoding would be larger than the raw data.
///
/// `max_chain` bounds the hash-chain search per position: level 1 of `gzip` passes a
/// small value so it finishes sooner; levels 2..9 pass the full budget. The Huffman
/// stage is identical for every level — only match-finding effort differs.
pub(crate) fn deflate_with(data: &[u8], max_chain: usize) -> Vec<u8> {
    let mut bw = BitWriter::new();
    // Single final block, fixed Huffman.
    bw.write_bit(1);
    bw.write_bits(1, 2);
    lz77_fixed(&mut bw, data, max_chain);
    bw.write_code(256, 7); // end of block
    bw.flush();
    let fixed = bw.out;

    // Stored fallback: 5 bytes of header overhead; only worth it if fixed lost.
    if fixed.len() > data.len() + 5 && data.len() <= u16::MAX as usize {
        let mut sb = BitWriter::new();
        sb.write_bit(1); // BFINAL
        sb.write_bits(0, 2); // BTYPE=00 (stored)
        sb.flush(); // pad to byte boundary
        sb.write_bits(data.len() as u32 & 0xFFFF, 16);
        sb.write_bits((!(data.len() as u32)) & 0xFFFF, 16);
        sb.out.extend_from_slice(data);
        return sb.out;
    }
    fixed
}

pub(crate) fn deflate(data: &[u8]) -> Vec<u8> {
    deflate_with(data, 128)
}

fn lz77_fixed(bw: &mut BitWriter, data: &[u8], max_chain: usize) {
    if data.len() < 3 {
        for &b in data {
            let (code, len) = fixed_lit_code(b as u16);
            bw.write_code(code, len);
        }
        return;
    }
    // Hash chain: head[h] = most recent position with hash h, prev[p] = previous such.
    let mut head = vec![UNSET; HASH_SIZE];
    let mut prev = vec![UNSET; data.len()];
    for i in 0..data.len() - 2 {
        let h = hash3(data[i], data[i + 1], data[i + 2]);
        prev[i] = head[h];
        head[h] = i;
    }

    let mut i = 0;
    while i < data.len() {
        if i + 3 > data.len() {
            let (code, len) = fixed_lit_code(data[i] as u16);
            bw.write_code(code, len);
            i += 1;
            continue;
        }
        let h = hash3(data[i], data[i + 1], data[i + 2]);
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        let mut j = head[h];
        let mut chain = 0;
        while j != UNSET && chain < max_chain {
            // The chain is pre-built over the whole file, so head[h] may point
            // at a position >= i. Skip those: a match must come from strictly
            // earlier data (distance >= 1).
            if j >= i {
                j = prev[j];
                continue;
            }
            let dist = i - j;
            if dist > MAX_DIST {
                break;
            }
            // Longest match starting at j that continues into position i.
            let mut len = 0;
            while len < MAX_MATCH && i + len < data.len() && data[j + len] == data[i + len] {
                len += 1;
            }
            if len > best_len {
                best_len = len;
                best_dist = dist;
                if best_len >= MAX_MATCH {
                    break;
                }
            }
            j = prev[j];
            chain += 1;
        }
        if best_len >= 3 {
            let (lsym, lextra) = length_symbol(best_len);
            let (code, len) = fixed_lit_code(lsym as u16);
            bw.write_code(code, len);
            if lextra > 0 {
                bw.write_bits((best_len - LENGTH_BASE[lsym - 257] as usize) as u32, lextra);
            }
            let (dsym, dextra) = distance_symbol(best_dist);
            bw.write_code(dsym as u32, 5);
            if dextra > 0 {
                bw.write_bits((best_dist - DIST_BASE[dsym] as usize) as u32, dextra);
            }
            i += best_len;
        } else {
            let (code, len) = fixed_lit_code(data[i] as u16);
            bw.write_code(code, len);
            i += 1;
        }
    }
}

// ------------------------------------------------------------------ gzip container (RFC 1952)

/// Wrap raw data in one gzip member. `name` is the optional FNAME field (NUL-terminated
/// on the wire). MTIME is written as-is; pass 0 for `-n`.
pub(crate) fn gzip_wrap(data: &[u8], mtime: u64, name: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2 + 32);
    out.extend_from_slice(&[0x1f, 0x8b, 8]);
    let mut flg = 0u8;
    if name.is_some() {
        flg |= 8; // FNAME
    }
    out.push(flg);
    out.extend_from_slice(&(mtime as u32).to_le_bytes());
    out.push(2); // XFL=2: maximum compression (matches GNU gzip -9)
    out.push(3); // OS=Unix
    if let Some(n) = name {
        out.extend_from_slice(n);
        out.push(0);
    }
    out.extend_from_slice(&deflate(data));
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&((data.len() as u64) as u32).to_le_bytes());
    out
}

/// Unwrap one or more concatenated gzip members (the `cat a.gz b.gz` case).
/// Only the gzip container is handled — a raw zlib stream (78 xx) is rejected with
/// `None`, which the CLI reports as "not in gzip format". Returns the decompressed
/// bytes and the last member's FNAME, if any. CRC32/ISIZE mismatch -> `None`.
pub(crate) fn gzip_unwrap(data: &[u8]) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let mut result: Vec<u8> = Vec::new();
    let mut last_fname: Option<Vec<u8>> = None;
    let mut pos = 0usize;
    loop {
        if pos + 18 > data.len() {
            break;
        }
        if data[pos] != 0x1f || data[pos + 1] != 0x8b || data[pos + 2] != 8 {
            break;
        }
        let flg = data[pos + 3];
        let mut hlen = 10usize; // fixed gzip header: magic(2)+CM(1)+FLG(1)+MTIME(4)+XFL(1)+OS(1)
        if flg & 4 != 0 {
            // FEXTRA: 2-byte little-endian length, then that many bytes.
            if pos + hlen + 2 > data.len() {
                return None;
            }
            let xlen =
                u16::from_le_bytes([data[pos + hlen], data[pos + hlen + 1]]) as usize;
            hlen += 2 + xlen;
        }
        if flg & 8 != 0 {
            let start = pos + hlen;
            let mut end = start;
            while end < data.len() && data[end] != 0 {
                end += 1;
            }
            if end >= data.len() {
                return None;
            }
            last_fname = Some(data[start..end].to_vec());
            hlen = end + 1 - pos;
        }
        if flg & 16 != 0 {
            let start = pos + hlen;
            let mut end = start;
            while end < data.len() && data[end] != 0 {
                end += 1;
            }
            if end >= data.len() {
                return None;
            }
            hlen = end + 1 - pos;
        }
        if flg & 2 != 0 {
            hlen += 2; // FHCRC: header CRC, we do not verify it.
        }
        if pos + hlen > data.len() {
            return None;
        }
        let (decompressed, consumed) = inflate_member(&data[pos + hlen..], None)?;
        let trailer = pos + hlen + consumed;
        if trailer + 8 > data.len() {
            return None;
        }
        let crc = u32::from_le_bytes(data[trailer..trailer + 4].try_into().unwrap());
        let isize = u32::from_le_bytes(data[trailer + 4..trailer + 8].try_into().unwrap());
        if crc32(&decompressed) != crc || (decompressed.len() as u32) != isize {
            return None;
        }
        result.extend_from_slice(&decompressed);
        pos = trailer + 8;
    }
    Some((result, last_fname))
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic LCG so round-trip tests are reproducible without the rand crate.
    struct Lcg(u64);
    impl Lcg {
        fn next_byte(&mut self) -> u8 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u8
        }
    }

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"a"), 0xE8B7BE43);
    }

    #[test]
    fn inflate_stored_block() {
        // BFINAL=1, BTYPE=00, pad to byte, LEN=3, NLEN=0xFFFC, "abc"
        let src = [0x01u8, 0x03, 0x00, 0xFC, 0xFF, b'a', b'b', b'c'];
        assert_eq!(inflate(&src, None).unwrap(), b"abc");
    }

    #[test]
    fn deflate_inflate_roundtrip() {
        let mut rng = Lcg(0x1234_5678_9ABC_DEF0);
        for len in [0usize, 1, 2, 3, 100, 4096, 65536] {
            let data: Vec<u8> = (0..len).map(|_| rng.next_byte()).collect();
            let deflated = deflate(&data);
            let got = inflate(&deflated, None).expect("roundtrip");
            assert_eq!(got, data, "len={}", len);
        }
    }

    #[test]
    fn deflate_inflate_repetitive() {
        // Highly compressible: exercises LZ77 matches up to max length/distance.
        let data = b"abcdefgabcdefgabcdefg".repeat(500);
        let deflated = deflate(&data);
        assert!(deflated.len() < data.len() / 10);
        assert_eq!(inflate(&deflated, None).unwrap(), data);
    }

    #[test]
    fn gzip_roundtrip() {
        let data = b"hello gzip world";
        let gz = gzip_wrap(data, 0, Some(b"test.txt"));
        let (out, name) = gzip_unwrap(&gz).unwrap();
        assert_eq!(out, data);
        assert_eq!(name.unwrap(), b"test.txt");
    }

    #[test]
    fn gzip_crc_mismatch_detected() {
        let mut gz = gzip_wrap(b"hello", 0, None);
        let last = gz.len() - 1;
        gz[last] ^= 0xFF;
        assert!(gzip_unwrap(&gz).is_none());
    }

    #[test]
    fn gzip_multi_member() {
        let mut gz = gzip_wrap(b"aaa", 0, None);
        gz.extend_from_slice(&gzip_wrap(b"bbb", 0, None));
        let (out, _) = gzip_unwrap(&gz).unwrap();
        assert_eq!(out, b"aaabbb");
    }

    #[test]
    fn out_limit_enforced() {
        let data = vec![0u8; 100];
        let deflated = deflate(&data);
        assert!(inflate(&deflated, Some(50)).is_none());
    }
}