// SPDX-License-Identifier: MPL-2.0

use crate::{Compression, Error::InvalidData};
use crate::{
    Result,
    bits::{Reader, Writer},
};
use std::io::Read;

// Each codebook has a short prefix range, an extended range and
// groups of equally sized tails identified by a unary quotient.
#[derive(Clone, Copy)]
struct Book {
    width: u32,
    short: u32,
    group: u32,
}

fn escape_width(n: u32) -> u32 {
    if n == 0 {
        0
    } else {
        (32 - (n - 1).leading_zeros()).max(1)
    }
}

impl Book {
    fn new(mode: u32) -> Result<Self> {
        let (width, short, group) = match mode {
            1 => (1, 1, 1),
            2 => (2, 3, 1),
            3 => (3, 5, 2),
            4 => (3, 3, 3),
            5..=50 => {
                let shift = (mode - 5) / 2;
                let (s, g) = if mode % 2 == 1 { (11, 4) } else { (6, 6) };
                (4 + shift, s << shift, g << shift)
            }
            _ => return Err(InvalidData("invalid residual mode")),
        };
        Ok(Self {
            width,
            short,
            group,
        })
    }

    fn encode(self, out: &mut Writer, x: u32) {
        let base = 1 << self.width;
        if x < base {
            out.put(x, self.width + u32::from(x >= self.short));
            return;
        }
        let tail = 2 * base - self.group;
        if x + self.short < tail {
            out.put(x + self.short, self.width + 1);
            return;
        }
        let v = x + self.short - tail;
        out.put(tail + v % self.group, self.width + 1);
        let q = v / self.group;
        if q < 9 {
            out.put(1 << q, q + 1);
        } else {
            out.put(0, 9);
            let n = q - 9;
            let width = escape_width(n);
            out.put(width.min(7), 3);
            if width >= 7 {
                out.put(width - 7, 5);
            }
            if n != 0 {
                out.put(n - 1, width);
            }
        }
    }

    fn cost(self, values: &[i32]) -> u32 {
        let mut bits = values.len() as u32 * self.width;
        let tail = (2 << self.width) - self.group - self.short;
        for &v in values {
            let x = zigzag(v);
            bits += u32::from(x >= self.short);
            if x >= tail {
                let q = (x - tail) / self.group;
                bits += if q < 9 {
                    q + 1
                } else {
                    let width = escape_width(q - 9);
                    12 + width + 5 * u32::from(width >= 7)
                };
            }
        }
        bits
    }

    fn decode(self, input: &mut Reader<impl Read>) -> Result<i32> {
        let mut x = input.get(self.width)?;
        if x >= self.short && input.get(1)? == 1 {
            let base = 1 << self.width;
            if x >= base - self.group {
                let mut q = 0;
                while q < 9 && input.get(1)? == 0 {
                    q += 1;
                }
                if q == 9 {
                    let mut w = input.get(3)?;
                    if w == 7 {
                        w += input.get(5)?;
                    }
                    if w > 29 {
                        return Err(InvalidData("invalid residual width"));
                    }
                    if w != 0 {
                        q += 1 + input.get(w)?;
                    }
                }
                x = x
                    .checked_add(
                        self.group
                            .checked_mul(q)
                            .ok_or(InvalidData("residual overflow"))?,
                    )
                    .ok_or(InvalidData("residual overflow"))?;
            }
            x = x
                .checked_add(base - self.short)
                .ok_or(InvalidData("residual overflow"))?;
        }
        Ok((x >> 1) as i32 ^ -((x & 1) as i32))
    }
}

fn zigzag(x: i32) -> u32 {
    ((x << 1) ^ (x >> 31)) as u32
}

fn block_len(rate: u32) -> usize {
    let shift = match rate {
        0..11025 => 3,
        11025..22050 => 2,
        22050..44100 => 1,
        _ => 0,
    };
    ((rate as usize).div_ceil(2048) * 4) << shift
}

fn choose(values: &[i32], level: Compression) -> u32 {
    let sum: u64 = values.iter().map(|&v| u64::from(zigzag(v))).sum();
    if sum == 0 {
        return 0;
    }
    let mean = (sum / values.len() as u64).max(1) as u32;
    let k = mean.ilog2();
    let estimate = (2 * k + u32::from(mean > (1 << k) + (1 << k) / 3))
        .saturating_sub(1)
        .clamp(1, 50);
    if level == Compression::Fast {
        return estimate;
    }
    (estimate.saturating_sub(2).max(1)..=(estimate + 2).min(50))
        .min_by_key(|&mode| Book::new(mode).unwrap().cost(values))
        .unwrap()
}

fn write_change(out: &mut Writer, prev: u32, mode: u32) {
    let diff = mode as i32 - prev as i32;
    match diff {
        0 => out.put(1, 1),
        -1 => out.put(2, 2),
        1 => out.put(4, 3),
        -4..=-2 | 2..=4 => {
            out.put(1 << (diff.unsigned_abs() + 1), diff.unsigned_abs() + 2);
            out.put(u32::from(diff < 0), 1);
        }
        _ => out.put(mode << 6, 12),
    }
}

pub fn encode(out: &mut Writer, values: &[i32], rate: u32, level: Compression) {
    let block = block_len(rate);
    let count = ((values.len() + block / 2) / block).max(1);
    let mut modes = [0; 128];
    let range = |i: usize| {
        i * block..if i + 1 == count {
            values.len()
        } else {
            (i + 1) * block
        }
    };
    for (i, mode) in modes[..count].iter_mut().enumerate() {
        *mode = choose(&values[range(i)], level);
    }
    let split = modes[..count].iter().any(|&m| m != modes[0]);
    out.put(u32::from(split), 1);
    out.put(modes[0], 6);
    if split {
        for pair in modes[..count].windows(2) {
            write_change(out, pair[0], pair[1]);
        }
    }
    for (i, &mode) in modes[..count].iter().enumerate() {
        if mode != 0 {
            let book = Book::new(mode).unwrap();
            for &v in &values[range(i)] {
                book.encode(out, zigzag(v));
            }
        }
    }
}

fn next_mode(input: &mut Reader<impl Read>, prev: u32) -> Result<u32> {
    let mut n = 0;
    while n < 6 && input.get(1)? == 0 {
        n += 1;
    }
    let delta = match n {
        0 => 0,
        1 => -1,
        2 => 1,
        6 => return input.get(6),
        _ => {
            if input.get(1)? == 0 {
                n - 1
            } else {
                1 - n
            }
        }
    };
    prev.checked_add_signed(delta)
        .ok_or(InvalidData("invalid residual mode change"))
}

pub fn decode(input: &mut Reader<impl Read>, values: &mut [i32], rate: u32) -> Result<()> {
    let block = block_len(rate);
    let count = if input.get(1)? == 0 {
        1
    } else {
        let n = (values.len() + block / 2) / block;
        if !(2..=128).contains(&n) {
            return Err(InvalidData("invalid residual partition count"));
        }
        n
    };
    let mut modes = [0; 128];
    modes[0] = input.get(6)?;
    for i in 1..count {
        modes[i] = next_mode(input, modes[i - 1])?;
    }
    let mut remaining = values;
    for (i, &mode) in modes[..count].iter().enumerate() {
        let len = if i + 1 == count {
            remaining.len()
        } else {
            block
        };
        let (chunk, rest) = remaining.split_at_mut(len);
        if mode == 0 {
            chunk.fill(0);
        } else {
            let book = Book::new(mode)?;
            for v in chunk {
                *v = book.decode(input)?;
            }
        }
        remaining = rest;
    }
    Ok(())
}
