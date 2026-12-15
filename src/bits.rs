// SPDX-License-Identifier: MPL-2.0

use crate::{Error, Result};
use std::io::{self, BufRead, BufReader, Read};

const CRC24: [[u32; 256]; 4] = {
    let mut table = [[0; 256]; 4];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u32) << 16;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc << 1) ^ if crc & 0x800000 != 0 { 0x1864cfb } else { 0 };
            bit += 1;
        }
        table[0][i] = crc;
        i += 1;
    }
    let mut n = 1;
    while n < 4 {
        let mut i = 0;
        while i < 256 {
            let crc = table[n - 1][i];
            table[n][i] = (crc << 8) ^ table[0][(crc >> 16) as u8 as usize];
            i += 1;
        }
        n += 1;
    }
    table
};

fn update_crc(mut crc: u32, data: &[u8]) -> u32 {
    let (words, rest) = data.as_chunks::<4>();
    for &[a, b, c, d] in words {
        let [x, y, z, _] = crc.to_le_bytes();
        crc = CRC24[3][(a ^ z) as usize]
            ^ CRC24[2][(b ^ y) as usize]
            ^ CRC24[1][(c ^ x) as usize]
            ^ CRC24[0][d as usize];
    }
    for &byte in rest {
        let index = (crc >> 16) as u8 ^ byte;
        crc = (crc << 8) ^ CRC24[0][index as usize];
    }
    crc
}

const INIT: u32 = 0xb704ce;

pub fn crc24(data: &[u8]) -> [u8; 3] {
    let [a, b, c, _] = update_crc(INIT, data).to_le_bytes();
    [a, b, c]
}

#[derive(Clone, Default)]
pub struct Writer {
    bytes: Vec<u8>,
    pending: u64,
    used: u32,
}

impl Writer {
    pub fn bit_len(&self) -> usize {
        self.bytes.len() * 8 + self.used as usize
    }

    pub fn put(&mut self, value: u32, width: u32) {
        debug_assert!(width <= 32);
        self.pending |= (u64::from(value) & ((1 << width) - 1)) << self.used;
        self.used += width;
        if self.used >= 32 {
            self.bytes
                .extend_from_slice(&(self.pending as u32).to_le_bytes());
            self.pending >>= 32;
            self.used -= 32;
        }
    }

    pub fn append(&mut self, other: &Self) {
        for &word in other.bytes.as_chunks::<4>().0 {
            self.put(u32::from_le_bytes(word), 32);
        }
        self.put(other.pending as u32, other.used);
    }

    pub fn put_shift(&mut self, shift: u32) {
        debug_assert!(shift <= 16);
        self.put(u32::from(shift != 0), 1);
        if shift != 0 {
            self.put(shift - 1, 4);
        }
    }

    pub fn finish(mut self, out: &mut Vec<u8>) {
        self.bytes
            .extend_from_slice(&self.pending.to_le_bytes()[..self.used.div_ceil(8) as usize]);
        out.extend_from_slice(&self.bytes);
        out.extend_from_slice(&crc24(&self.bytes));
    }
}

// Bytes stay in the buffer until a refill or the end of a checksummed block.
// The last word can include the CRC or even the next header.
pub struct Reader<'a, R> {
    src: &'a mut BufReader<R>,
    offset: usize,
    read: u64,
    crc: u32,
    cached: u64,
    left: u32,
}

impl<'a, R: Read> Reader<'a, R> {
    pub fn new(src: &'a mut BufReader<R>) -> Self {
        Self {
            src,
            offset: 0,
            read: 0,
            crc: INIT,
            cached: 0,
            left: 0,
        }
    }

    fn consume(&mut self) {
        self.crc = update_crc(self.crc, &self.src.buffer()[..self.offset]);
        self.src.consume(self.offset);
        self.read += self.offset as u64;
        self.offset = 0;
    }

    fn refill(&mut self) -> Result<()> {
        self.consume();
        loop {
            match self.src.fill_buf() {
                Ok([]) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    #[inline]
    fn ensure(&mut self, width: u32) -> Result<()> {
        debug_assert!(width <= 32);
        while self.left < width {
            let bytes = &self.src.buffer()[self.offset..];
            if let Some(word) = bytes.first_chunk::<4>() {
                self.cached |= u64::from(u32::from_le_bytes(*word)) << self.left;
                self.left += 32;
                self.offset += 4;
            } else if let Some(&byte) = bytes.first() {
                self.cached |= u64::from(byte) << self.left;
                self.left += 8;
                self.offset += 1;
            } else {
                self.refill()?;
            }
        }
        Ok(())
    }

    // Read an optional extension bit in the same step as its prefix.
    #[inline]
    pub fn prefix(&mut self, width: u32, short: u32) -> Result<(u32, u32)> {
        self.ensure(width + 1)?;
        let x = self.cached as u32 & ((1 << width) - 1);
        let ext = u32::from(x >= short);
        let next = (self.cached as u32 >> width) & ext;
        self.cached >>= width + ext;
        self.left -= width + ext;
        Ok((x, next))
    }

    #[inline]
    pub fn get(&mut self, width: u32) -> Result<u32> {
        self.ensure(width)?;
        let value = self.cached & ((1 << width) - 1);
        self.cached >>= width;
        self.left -= width;
        Ok(value as u32)
    }

    #[inline]
    pub fn unary(&mut self, limit: u32) -> Result<u32> {
        // At most eight bits of lookahead can belong to the trailing CRC.
        debug_assert!((1..=9).contains(&limit));
        self.ensure(limit)?;
        let count = self.cached.trailing_zeros().min(limit);
        let used = (count + 1).min(limit);
        self.cached >>= used;
        self.left -= used;
        Ok(count)
    }

    pub fn signed(&mut self, width: u32) -> Result<i32> {
        let shift = 32 - width;
        Ok(((self.get(width)? << shift) as i32) >> shift)
    }

    pub fn shift(&mut self) -> Result<u32> {
        Ok(if self.get(1)? == 0 {
            0
        } else {
            self.get(4)? + 1
        })
    }

    pub fn finish(mut self) -> Result<u64> {
        let padding = self.cached & ((1 << (self.left % 8)) - 1);
        self.offset -= (self.left / 8) as usize;
        self.consume();
        let mut crc = [0; 3];
        self.src.read_exact(&mut crc)?;
        if crc != self.crc.to_le_bytes()[..3] {
            return Err(Error::CrcMismatch);
        }
        if padding != 0 {
            return Err(Error::InvalidData("nonzero padding bits"));
        }
        Ok(self.read + 3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookahead_preserves_crc_and_rejects_nonzero_padding() {
        for byte in [1u8, 0x81] {
            let mut bytes = vec![byte];
            bytes.extend(crc24(&[byte]));
            bytes.extend(b"tail");
            for size in 1..=bytes.len() {
                let mut input = BufReader::with_capacity(size, bytes.as_slice());
                let mut r = Reader::new(&mut input);
                assert_eq!(r.unary(9).unwrap(), 0);
                assert_eq!(r.prefix(6, 1).unwrap(), (0, 0));
                if byte == 1 {
                    assert_eq!(r.finish().unwrap(), 4);
                } else {
                    assert!(matches!(r.finish(), Err(Error::InvalidData(_))));
                }
                let mut rest = Vec::new();
                input.read_to_end(&mut rest).unwrap();
                assert_eq!(rest, b"tail");
            }
        }
    }
}
