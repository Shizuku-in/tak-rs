// SPDX-License-Identifier: MPL-2.0

use crate::Error::InvalidData;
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

const fn escape_width(n: u32) -> u32 {
    match n {
        0 | 1 => n,
        _ => 32 - (n - 1).leading_zeros(),
    }
}

impl Book {
    const fn new(mode: u32) -> Option<Self> {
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
            _ => return None,
        };
        Some(Self {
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

    const fn cost(self, x: u32) -> u32 {
        let bits = self.width + (x >= self.short) as u32;
        let tail = (2 << self.width) - self.group - self.short;
        if x < tail {
            return bits;
        }
        let q = (x - tail) / self.group;
        if q < 9 {
            bits + q + 1
        } else {
            let width = escape_width(q - 9);
            bits + 12 + width + 5 * (width >= 7) as u32
        }
    }

    fn decode(self, input: &mut Reader<impl Read>) -> Result<i32> {
        let (mut x, ext) = input.prefix(self.width, self.short)?;
        if ext == 1 {
            let base = 1 << self.width;
            if x >= base - self.group {
                let mut q = input.unary(9)?;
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

// Pack the lengths for four adjacent codebooks into independent 16-bit
// sums. Even the last, extended partition holds fewer than 576 values.
const fn lengths(first: u32, x: u32) -> u64 {
    let mut bits = 0;
    let mut i = 0;
    while i < 4 {
        bits |= (Book::new(first + i).unwrap().cost(x) as u64) << (16 * i);
        i += 1;
    }
    bits
}

const COSTS: [[u64; 128]; 6] = {
    let mut table = [[0; 128]; 6];
    let mut i = 0;
    while i < table.len() {
        let mut x = 0;
        while x < table[i].len() {
            table[i][x] = lengths(i as u32 + 1, x as u32);
            x += 1;
        }
        i += 1;
    }
    table
};

fn costs(values: &[i32]) -> (u32, [u32; 4]) {
    let sum: u64 = values.iter().map(|&v| u64::from(zigzag(v))).sum();
    if sum == 0 {
        return (
            0,
            [
                0,
                values.len() as u32,
                2 * values.len() as u32,
                3 * values.len() as u32,
            ],
        );
    }
    let (first, bits, outliers) = trial(values, sum, 1);
    // Isolated spikes can dominate the mean while most values are tiny.
    // Compare a second set of modes, still charging for every escape.
    if first > 1 && outliers > sum / 2 {
        // Modes 1 and 2 have a unit tail step, so a spike in a high-order
        // difference can exceed the 29-bit escape limit.
        let min_mode = if outliers >= 1 << 29 { 3 } else { 1 };
        let (alt, costs, _) = trial(values, sum - outliers, min_mode);
        if costs[best(&costs)] < bits[best(&bits)] {
            return (alt, costs);
        }
    }
    (first, bits)
}

fn trial(values: &[i32], sum: u64, min_mode: u32) -> (u32, [u32; 4], u64) {
    let mean = (sum / values.len() as u64).max(1) as u32;
    let k = mean.ilog2();
    let first = (2 * k + u32::from(mean > (1 << k) + (1 << k) / 3))
        .saturating_sub(2)
        .clamp(min_mode, 47);
    // Above mode 6, advancing two modes always adds a low data bit.
    let shift = first.saturating_sub(5) / 2;
    let base = first - 2 * shift;
    let table = &COSTS[(base - 1) as usize];
    let mut sums = 0u64;
    let mut outliers = 0;
    for &v in values {
        let x = zigzag(v) >> shift;
        sums += if let Some(&cost) = table.get(x as usize) {
            cost
        } else {
            outliers += u64::from(zigzag(v));
            lengths(base, x)
        };
    }
    let low = shift * values.len() as u32;
    let bits = std::array::from_fn(|i| low + u32::from((sums >> (16 * i)) as u16));
    (first, bits, outliers)
}

fn change(prev: u32, mode: u32) -> (u32, u32) {
    let diff = mode as i32 - prev as i32;
    match diff {
        0 => (1, 1),
        -1 => (2, 2),
        1 => (4, 3),
        -4..=-2 | 2..=4 => {
            let n = diff.unsigned_abs();
            ((1 + 2 * u32::from(diff < 0)) << (n + 1), n + 3)
        }
        _ => (mode << 6, 12),
    }
}

#[derive(Clone, Default)]
pub struct Plan {
    modes: Vec<u8>,
    block: usize,
    pub bits: usize,
}

fn best(costs: &[u32; 4]) -> usize {
    (0..4).min_by_key(|&i| costs[i]).unwrap()
}

impl Plan {
    pub fn new(values: &[i32], rate: u32) -> Self {
        let block = block_len(rate);
        let count = ((values.len() + block / 2) / block).max(1);
        let mut modes = Vec::with_capacity(count);
        let (first, mut total) = costs(if count == 1 { values } else { &values[..block] });
        modes.push(first as u8);
        if first == 0 && (count == 1 || values[block..].iter().all(|&v| v == 0)) {
            return Self {
                modes,
                block,
                bits: 7,
            };
        }
        let mut fixed = total;
        let mut prev = first;
        let mut path = [[0u8; 4]; 128];
        for (i, row) in path[..count].iter_mut().enumerate().skip(1) {
            let end = if i + 1 == count {
                values.len()
            } else {
                (i + 1) * block
            };
            let (first, sizes) = costs(&values[i * block..end]);
            modes.push(first as u8);
            // One mode for the entire subframe needs no change codes.
            fixed = std::array::from_fn(|i| {
                let index = (first + i as u32).wrapping_sub(prev) as usize;
                fixed
                    .get(index)
                    .copied()
                    .unwrap_or(u32::MAX)
                    .saturating_add(sizes[i])
            });
            let mut next = sizes;
            for (j, n) in next.iter_mut().enumerate() {
                let mode = first + j as u32;
                let cost = |k: usize| total[k] + change(prev + k as u32, mode).1;
                let k = (0..4).min_by_key(|&k| cost(k)).unwrap();
                *n += cost(k);
                row[j] = k as u8;
            }
            total = next;
            prev = first;
        }
        let single = best(&fixed);
        let mut index = best(&total);
        let bits = if fixed[single] <= total[index] {
            modes.truncate(1);
            modes[0] = prev as u8 + single as u8;
            fixed[single]
        } else {
            let bits = total[index];
            for (m, row) in modes.iter_mut().zip(&path).rev() {
                *m += index as u8;
                index = row[index] as usize;
            }
            bits
        };
        Self {
            modes,
            block,
            bits: 7 + bits as usize,
        }
    }

    pub fn write(&self, out: &mut Writer, values: &[i32]) {
        let before = out.bit_len();
        out.put(u32::from(self.modes.len() > 1), 1);
        out.put(self.modes[0] as u32, 6);
        for pair in self.modes.windows(2) {
            let (value, width) = change(pair[0] as u32, pair[1] as u32);
            out.put(value, width);
        }
        for (i, &mode) in self.modes.iter().enumerate() {
            if mode != 0 {
                let end = if i + 1 == self.modes.len() {
                    values.len()
                } else {
                    (i + 1) * self.block
                };
                let book = Book::new(mode as u32).unwrap();
                for &v in &values[i * self.block..end] {
                    book.encode(out, zigzag(v));
                }
            }
        }
        debug_assert_eq!(out.bit_len() - before, self.bits);
    }
}

pub fn encode(out: &mut Writer, values: &[i32], rate: u32) {
    Plan::new(values, rate).write(out, values);
}

fn next_mode(input: &mut Reader<impl Read>, prev: u32) -> Result<u32> {
    let n = input.unary(6)? as i32;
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
            let book = Book::new(mode).ok_or(InvalidData("invalid residual mode"))?;
            for v in chunk {
                *v = book.decode(input)?;
            }
        }
        remaining = rest;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(values: &[i32], rate: u32) -> usize {
        let plan = Plan::new(values, rate);
        let mut writer = Writer::default();
        plan.write(&mut writer, values);
        assert_eq!(writer.bit_len(), plan.bits);
        let mut bytes = Vec::new();
        writer.finish(&mut bytes);
        let mut src = std::io::BufReader::new(bytes.as_slice());
        let mut reader = Reader::new(&mut src);
        let mut decoded = vec![0; values.len()];
        decode(&mut reader, &mut decoded, rate).unwrap();
        reader.finish().unwrap();
        assert_eq!(decoded, values);
        plan.bits
    }

    #[test]
    fn sparse_warmup_differences_use_short_codes_with_valid_escapes() {
        let mut values = [0; 88];
        // Two warmup differences of a third-order 24-bit side channel.
        values[13] = (1 << 29) - 64;
        assert!(round_trip(&values, 44100) < 4 * values.len());
    }

    #[test]
    fn estimated_lengths_include_escapes_and_mode_changes() {
        let mut values = vec![0; 176];
        for bits in 1..=27 {
            let peak = (1 << bits) - 1;
            values.extend((0..88).map(|i| match i {
                0 => peak,
                1 => -peak,
                _ => (i * 173 - 7249) & peak,
            }));
        }
        values.extend([0; 37]);
        for rate in [8000, 44100, 192000] {
            round_trip(&values, rate);
        }
    }
}
