// SPDX-License-Identifier: MPL-2.0

//! RFC 1321 checksum of the PCM bytes in TAK metadata block 6.
pub struct Md5 {
    state: [u32; 4],
    buffer: [u8; 64],
    len: u64,
}

impl Md5 {
    pub fn new() -> Self {
        Self {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            buffer: [0; 64],
            len: 0,
        }
    }

    pub fn update_pcm(&mut self, samples: &[i32], bits: u32) {
        let mut bytes = [0; 3 * 256];
        for chunk in samples.chunks(256) {
            match bits {
                8 => {
                    for (out, &x) in bytes.iter_mut().zip(chunk) {
                        *out = (x + 128) as u8;
                    }
                }
                16 => {
                    for (out, &x) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(chunk) {
                        *out = (x as i16).to_le_bytes();
                    }
                }
                24 => {
                    for (out, &x) in bytes.as_chunks_mut::<3>().0.iter_mut().zip(chunk) {
                        out.copy_from_slice(&x.to_le_bytes()[..3]);
                    }
                }
                _ => unreachable!(),
            }
            self.update(&bytes[..chunk.len() * bits as usize / 8]);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        let used = self.len as usize % 64;
        self.len += data.len() as u64;
        if used > 0 {
            let n = data.len().min(64 - used);
            self.buffer[used..used + n].copy_from_slice(&data[..n]);
            if used + n < 64 {
                return;
            }
            compress(&mut self.state, &self.buffer);
            data = &data[n..];
        }
        let (blocks, rest) = data.as_chunks::<64>();
        for block in blocks {
            compress(&mut self.state, block);
        }
        self.buffer[..rest.len()].copy_from_slice(rest);
    }

    pub fn finish(mut self) -> [u8; 16] {
        let len = (self.len * 8).to_le_bytes();
        let mut padding = [0; 64];
        padding[0] = 0x80;
        self.update(&padding[..64 - (self.len as usize % 64 + 8) % 64]);
        self.update(&len);
        let mut out = [0; 16];
        for (dst, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *dst = word.to_le_bytes();
        }
        out
    }
}

fn compress(state: &mut [u32; 4], bytes: &[u8; 64]) {
    const ROTATE: [[u32; 4]; 4] = [
        [7, 12, 17, 22],
        [5, 9, 14, 20],
        [4, 11, 16, 23],
        [6, 10, 15, 21],
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut words = [0; 16];
    for (word, &chunk) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(chunk);
    }
    let [mut a, mut b, mut c, mut d] = *state;
    for (i, &k) in K.iter().enumerate() {
        let (f, j) = match i / 16 {
            0 => ((b & c) | (!b & d), i),
            1 => ((b & d) | (c & !d), (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let sum = a.wrapping_add(f).wrapping_add(k).wrapping_add(words[j]);
        let next = b.wrapping_add(sum.rotate_left(ROTATE[i / 16][i % 4]));
        (a, b, c, d) = (d, next, b, c);
    }
    for (word, v) in state.iter_mut().zip([a, b, c, d]) {
        *word = word.wrapping_add(v);
    }
}
