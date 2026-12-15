// SPDX-License-Identifier: MPL-2.0

use crate::{Error, Result};
use std::io::{self, BufRead, BufReader, Read};

const CRC24: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u32) << 16;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc << 1) ^ if crc & 0x800000 != 0 { 0x1864cfb } else { 0 };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn update_crc(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        let index = (crc >> 16) as u8 ^ byte;
        crc = (crc << 8) ^ CRC24[index as usize];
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
    pub fn get(&mut self, width: u32) -> Result<u32> {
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
        let value = self.cached & ((1 << width) - 1);
        self.cached >>= width;
        self.left -= width;
        Ok(value as u32)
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
        self.offset -= (self.left / 8) as usize;
        self.consume();
        let mut crc = [0; 3];
        self.src.read_exact(&mut crc)?;
        if crc != self.crc.to_le_bytes()[..3] {
            return Err(Error::CrcMismatch);
        }
        Ok(self.read + 3)
    }
}
