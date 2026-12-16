//! zlib streams with std alone: deflate's fixed Huffman codes over LZ77 matches in a 32 KiB window. A screenshot's
//! filtered rows are mostly runs and repeats, which this compresses well, and it keeps the harness to std and serde.

/// How far back a match may reach, and the most bytes one match covers.
const WINDOW: usize = 32 * 1024;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const HASH_BITS: u32 = 15;
/// Most earlier positions tried for one match, and the length taken without trying more.
const CHAIN: usize = 48;
const NICE: usize = 128;

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// Writes bits least significant first, as deflate packs them.
struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    fn put(&mut self, value: u32, bits: u32) {
        self.acc |= u64::from(value) << self.n;
        self.n += bits;
        while self.n >= 8 {
            self.out.push((self.acc & 0xff) as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }

    /// A Huffman code, which deflate stores most significant bit first.
    fn code(&mut self, code: u32, bits: u32) {
        self.put(code.reverse_bits() >> (32 - bits), bits);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push((self.acc & 0xff) as u8);
        }
        self.out
    }
}

/// A literal byte, a length's code or the end of the block, in the fixed literal/length code.
fn symbol(bits: &mut Bits, symbol: u16) {
    let s = u32::from(symbol);
    match s {
        0..=143 => bits.code(0x30 + s, 8),
        144..=255 => bits.code(0x190 + s - 144, 9),
        256..=279 => bits.code(s - 256, 7),
        _ => bits.code(0xc0 + s - 280, 8),
    }
}

fn matched(bits: &mut Bits, length: usize, distance: usize) {
    let length = u16::try_from(length).unwrap_or(258);
    let at = LEN_BASE.partition_point(|&base| base <= length) - 1;
    symbol(bits, 257 + u16::try_from(at).unwrap_or(0));
    bits.put(u32::from(length - LEN_BASE[at]), u32::from(LEN_EXTRA[at]));
    let distance = u16::try_from(distance).unwrap_or(1);
    let at = DIST_BASE.partition_point(|&base| base <= distance) - 1;
    bits.code(u32::try_from(at).unwrap_or(0), 5);
    bits.put(
        u32::from(distance - DIST_BASE[at]),
        u32::from(DIST_EXTRA[at]),
    );
}

fn hash(data: &[u8], at: usize) -> usize {
    let word = u32::from(data[at]) << 16 | u32::from(data[at + 1]) << 8 | u32::from(data[at + 2]);
    (word.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize
}

/// Earlier positions by the hash of their first three bytes, each chained to the one before it.
struct Chains {
    head: Vec<u32>,
    prev: Vec<u32>,
}

const NONE: u32 = u32::MAX;

impl Chains {
    fn insert(&mut self, data: &[u8], at: usize) {
        if at + MIN_MATCH > data.len() {
            return;
        }
        let h = hash(data, at);
        self.prev[at % WINDOW] = self.head[h];
        self.head[h] = u32::try_from(at).unwrap_or(NONE);
    }

    /// The longest match for the bytes at `at` among earlier positions in the window: its length and distance.
    fn longest(&self, data: &[u8], at: usize) -> (usize, usize) {
        if at + MIN_MATCH > data.len() {
            return (0, 0);
        }
        let most = MAX_MATCH.min(data.len() - at);
        let (mut best, mut distance) = (0, 0);
        let mut candidate = self.head[hash(data, at)];
        for _ in 0..CHAIN {
            if candidate == NONE {
                break;
            }
            let from = candidate as usize;
            if from >= at || at - from > WINDOW {
                break;
            }
            if data[from + best.min(most - 1)] == data[at + best.min(most - 1)] {
                let length = data[from..from + most]
                    .iter()
                    .zip(&data[at..at + most])
                    .take_while(|(a, b)| a == b)
                    .count();
                if length > best {
                    best = length;
                    distance = at - from;
                    if length >= NICE || length == most {
                        break;
                    }
                }
            }
            let next = self.prev[from % WINDOW];
            if next != NONE && next as usize >= from {
                break;
            }
            candidate = next;
        }
        (best, distance)
    }
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    // 5552 bytes is the most that cannot overflow b before it is reduced.
    for block in data.chunks(5552) {
        for &byte in block {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}

/// `data` as a zlib stream: one fixed-Huffman deflate block.
pub fn zlib(data: &[u8]) -> Vec<u8> {
    let mut bits = Bits {
        out: Vec::with_capacity(data.len() / 4 + 64),
        acc: 0,
        n: 0,
    };
    // CMF 0x78 (deflate, 32 KiB window) and FLG 0x01, which make the header a multiple of 31.
    bits.put(0x78, 8);
    bits.put(0x01, 8);
    // The final block, of fixed Huffman codes.
    bits.put(1, 1);
    bits.put(1, 2);
    let mut chains = Chains {
        head: vec![NONE; 1 << HASH_BITS],
        prev: vec![NONE; WINDOW],
    };
    let mut at = 0;
    while at < data.len() {
        let (length, distance) = chains.longest(data, at);
        if length >= MIN_MATCH {
            matched(&mut bits, length, distance);
            for p in at..at + length {
                chains.insert(data, p);
            }
            at += length;
        } else {
            symbol(&mut bits, u16::from(data[at]));
            chains.insert(data, at);
            at += 1;
        }
    }
    symbol(&mut bits, 256);
    let mut out = bits.finish();
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Reads bits least significant first.
    struct Reader<'a> {
        data: &'a [u8],
        at: usize,
    }

    impl Reader<'_> {
        fn bit(&mut self) -> u32 {
            let bit = (self.data[self.at / 8] >> (self.at % 8)) & 1;
            self.at += 1;
            u32::from(bit)
        }

        fn bits(&mut self, n: u8) -> u32 {
            (0..n).fold(0, |acc, i| acc | self.bit() << i)
        }

        /// A Huffman code of `n` more bits after `code`.
        fn more(&mut self, mut code: u32, n: u32) -> u32 {
            for _ in 0..n {
                code = code << 1 | self.bit();
            }
            code
        }

        fn symbol(&mut self) -> u32 {
            let code = self.more(0, 7);
            if code <= 0b001_0111 {
                return code + 256;
            }
            let code = self.more(code, 1);
            match code {
                0x30..=0xbf => code - 0x30,
                0xc0..=0xc7 => code - 0xc0 + 280,
                _ => self.more(code, 1) - 0x190 + 144,
            }
        }
    }

    /// Inflates a zlib stream of fixed-Huffman blocks, as `zlib` writes, and checks its checksum.
    pub fn inflate(stream: &[u8]) -> Vec<u8> {
        assert_eq!(&stream[..2], &[0x78, 0x01]);
        let body = &stream[2..stream.len() - 4];
        let mut r = Reader { data: body, at: 0 };
        let mut out: Vec<u8> = Vec::new();
        loop {
            let last = r.bit();
            assert_eq!(r.bits(2), 1, "a fixed-Huffman block");
            loop {
                let s = r.symbol();
                match s {
                    0..=255 => out.push(s as u8),
                    256 => break,
                    _ => {
                        let i = (s - 257) as usize;
                        let length = usize::from(LEN_BASE[i]) + r.bits(LEN_EXTRA[i]) as usize;
                        let d = r.more(0, 5) as usize;
                        let distance = usize::from(DIST_BASE[d]) + r.bits(DIST_EXTRA[d]) as usize;
                        for _ in 0..length {
                            out.push(out[out.len() - distance]);
                        }
                    }
                }
            }
            if last == 1 {
                break;
            }
        }
        let sum = u32::from_be_bytes(stream[stream.len() - 4..].try_into().unwrap());
        assert_eq!(sum, adler32(&out));
        out
    }

    #[test]
    fn what_is_compressed_comes_back() {
        let mut noise = Vec::new();
        let mut x = 12345u32;
        for _ in 0..70_000 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            noise.push((x >> 16) as u8);
        }
        let mut runs = vec![0u8; 100_000];
        runs.extend((0..=255u8).cycle().take(40_000));
        runs.extend_from_slice(&noise[..5000]);
        runs.extend(vec![7u8; 300]);
        for data in [Vec::new(), vec![1], b"abcabcabcabc".to_vec(), noise, runs] {
            let z = zlib(&data);
            assert_eq!(inflate(&z), data);
        }
        // Runs shrink to almost nothing.
        assert!(zlib(&[0u8; 1_000_000]).len() < 10_000);
    }

    #[test]
    fn the_checksum_is_adlers() {
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        assert_eq!(adler32(&[]), 1);
    }
}
