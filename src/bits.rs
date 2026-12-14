// SPDX-License-Identifier: MPL-2.0

use crate::Result;

fn crc24(data: &[u8]) -> [u8; 3] {
    let mut crc = 0xb704ce_u32;
    for &byte in data {
        crc ^= u32::from(byte) << 16;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc & 0x800000 != 0 { 0x1864cfb } else { 0 };
        }
    }
    let [a, b, c, _] = crc.to_le_bytes();
    [a, b, c]
}

#[derive(Default)]
pub struct Writer {
    bytes: Vec<u8>,
    pending: u64,
    used: u32,
}

impl Writer {
    pub fn put(&mut self, value: u32, width: u32) {
        debug_assert!(width <= 32);
        self.pending |= (u64::from(value) & ((1 << width) - 1)) << self.used;
        self.used += width;
        while self.used >= 8 {
            self.bytes.push(self.pending as u8);
            self.pending >>= 8;
            self.used -= 8;
        }
    }

    pub fn finish(mut self, out: &mut Vec<u8>) {
        if self.used != 0 {
            self.bytes.push(self.pending as u8);
        }
        out.extend_from_slice(&self.bytes);
        out.extend_from_slice(&crc24(&self.bytes));
    }
}

#[derive(Clone, Copy)]
pub struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
    cached: u64,
    left: u32,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            offset: 0,
            cached: 0,
            left: 0,
        }
    }

    pub fn get(&mut self, width: u32) -> Result<u32> {
        debug_assert!(width <= 32);
        while self.left < width {
            let byte = *self.data.get(self.offset).ok_or("truncated bitstream")?;
            self.cached |= u64::from(byte) << self.left;
            self.offset += 1;
            self.left += 8;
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

    pub fn finish(self) -> Result<&'a [u8]> {
        let (data, tail) = self.data.split_at(self.offset);
        let (crc, rest) = tail.split_at_checked(3).ok_or("missing CRC")?;
        if crc != crc24(data) {
            return Err("CRC mismatch");
        }
        Ok(rest)
    }
}
