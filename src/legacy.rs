// SPDX-License-Identifier: MPL-2.0

//! TAK 1.x (codec 0) uses different residual codes, filters and stereo modes.
use crate::Error::InvalidData;
use crate::{Format, Result, StreamInfo, bits::Reader, frame::integrate};
use std::io::Read;

mod encode;
pub use encode::encode;

fn signed(r: &mut Reader<impl Read>, x: i32) -> Result<i32> {
    Ok(if r.get(1)? == 1 { -x } else { x })
}

fn modes(r: &mut Reader<impl Read>, modes: &mut [u32]) -> Result<()> {
    let kind = r.get(2)?;
    let mut m = r.get(6)? as i32;
    if kind == 0 {
        let width = r.get(3)? + 1;
        for v in modes {
            *v = m as u32 + r.get(width)?;
        }
        return Ok(());
    }
    if kind == 3 {
        return Err(InvalidData("invalid legacy mode coding"));
    }
    modes[0] = m as u32;
    for v in &mut modes[1..] {
        let delta = if kind == 1 {
            r.unary(9)?
        } else {
            match r.get(2)? {
                0 => r.unary(7)? + 2,
                code => {
                    m += [0, 0, -1, 1][code as usize];
                    0
                }
            }
        };
        if delta == 9 {
            m = r.get(6)? as i32;
        } else if delta > 0 {
            m += signed(r, delta as i32)?;
        }
        *v = m as u32;
    }
    Ok(())
}

fn ceil_log(x: u32) -> u32 {
    (32 - x.saturating_sub(1).leading_zeros()).max(1)
}

fn small_extra(pivot: u32, limit: u32) -> u32 {
    match limit.saturating_sub(pivot + 3) {
        0 => 0,
        n => ceil_log(n),
    }
}

#[derive(Clone, Copy)]
struct Book {
    width: u32,
    start: u32,
    short: u32,
    base: u32,
    stride: u32,
}

impl Book {
    const fn new(mode: u32) -> Self {
        // Prefix width, unary start, short-code count, first tail and stride.
        let (width, start, short, base, stride) = match mode {
            4 => (3, 6, 4, 4, 2),
            5 => (4, 14, 10, 9, 2),
            6 => (4, 12, 4, 10, 4),
            _ => {
                let s = (mode - 7) / 2;
                if mode % 2 == 1 {
                    (5 + s, 28 << s, 22 << s, 17 << s, 4 << s)
                } else {
                    (5 + s, 26 << s, 12 << s, 20 << s, 6 << s)
                }
            }
        };
        Self {
            width,
            start,
            short,
            base,
            stride,
        }
    }

    fn extra(self, limit: u32) -> u32 {
        let escape = self.base + 9 * self.stride;
        if limit < escape + self.stride {
            0
        } else {
            ceil_log((limit - escape) / self.stride + 1)
        }
    }
}

fn segment(
    r: &mut Reader<impl Read>,
    values: &mut [i32],
    mode: u32,
    bits: u32,
    split: bool,
) -> Result<()> {
    if mode == 0 {
        values.fill(0);
        return Ok(());
    }
    if mode > 50 || bits > 28 {
        return Err(InvalidData("invalid legacy residual mode"));
    }
    let limit: u32 = if bits == 0 { 0 } else { 1 << bits };
    if mode <= 3 {
        let pivot = 1i32 << (mode - 1);
        let width = if !split {
            bits
        } else {
            1 + small_extra(pivot as u32, limit)
        };
        if width == 0 {
            return Err(InvalidData("invalid legacy residual width"));
        }
        for v in values {
            let x = r.get(mode)? as i32;
            *v = if x != 0 {
                if x <= pivot { x - 1 } else { pivot - x }
            } else {
                let n = r.unary(4)? as i32;
                if n < 4 {
                    signed(r, pivot + n)?
                } else {
                    let magnitude = pivot + 4 + r.get(width - 1)? as i32;
                    signed(r, magnitude)?
                }
            };
        }
        return Ok(());
    }
    let book = Book::new(mode);
    let Book {
        width,
        start,
        short,
        base,
        stride,
    } = book;
    let extra = if !split {
        bits.checked_sub(10)
            .ok_or(InvalidData("invalid legacy escape width"))?
    } else {
        book.extra(limit)
    };
    for v in values {
        let (x, sign) = r.prefix(width, short)?;
        if x < short {
            *v = (x >> 1) as i32 ^ -((x & 1) as i32);
        } else {
            let sign = -(sign as i32);
            let magnitude = if x < start {
                x - short / 2
            } else {
                let q = r.unary(9)?;
                let q = if q == 9 { q + r.get(extra)? } else { q };
                (x - start + base).wrapping_add(stride.wrapping_mul(q))
            };
            *v = magnitude as i32 ^ sign;
        }
    }
    Ok(())
}

// Boundaries are rounded independently, not multiples of a rounded duration.
fn boundary(i: usize, rate: usize, div: usize, align: usize) -> usize {
    (i * rate / div + align / 2) & !(align - 1)
}

fn partitions(len: usize, format: Format) -> impl ExactSizeIterator<Item = std::ops::Range<usize>> {
    let thresholds = if format.bits == 8 {
        [16000, 32000, 48000]
    } else {
        [11025, 22050, 44100]
    };
    let div = 64 << thresholds.partition_point(|&t| t <= format.rate);
    let position = move |i| boundary(i, format.rate as usize, div, 4);
    let mut count = 1;
    while count < 128 && position(count) + 4 <= len {
        count += 1;
    }
    (0..count).map(move |i| {
        let end = if i + 1 == count { len } else { position(i + 1) };
        position(i)..end
    })
}

fn residual(r: &mut Reader<impl Read>, values: &mut [i32], format: Format) -> Result<()> {
    if r.get(1)? == 0 {
        let mode = r.get(6)?;
        let bits = if mode == 0 { 0 } else { r.get(5)? };
        return segment(r, values, mode, bits, false);
    }
    let parts = partitions(values.len(), format);
    let count = parts.len();
    if count < 2 {
        return Err(InvalidData("invalid legacy partition count"));
    }
    let mut codes = [0; 128];
    modes(r, &mut codes[..count])?;
    let bits = r.get(5)?;
    for (range, &mode) in parts.zip(&codes) {
        segment(r, &mut values[range], mode, bits, true)?;
    }
    Ok(())
}

const ORDERS: [usize; 16] = [
    4, 8, 12, 16, 24, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256,
];

struct Filter {
    shift: u32,
    frac: u32,
    taps: Vec<i32>,
}

impl Filter {
    fn read(r: &mut Reader<impl Read>, order: usize, shift: u32) -> Result<Self> {
        let frac = 10 - r.get(3)?;
        let differential = order >= 12 && r.get(1)? != 0;
        let mut taps = vec![0; order];
        let (max, delta) = if order > 16 {
            (r.get(4)?, r.get(1)? + 2)
        } else {
            (0, 0)
        };
        for group in taps.as_chunks_mut::<4>().0 {
            let width = if order > 16 {
                max.saturating_sub(r.get(delta)?)
            } else {
                r.get(4)?
            };
            if width == 0 {
                return Err(InvalidData("invalid legacy coefficient width"));
            }
            for t in group {
                *t = r.signed(width)?;
            }
        }
        if differential {
            for i in 1..order {
                taps[i] -= taps[i - 1];
            }
        }
        Ok(Self { shift, frac, taps })
    }

    // Legacy predictors truncate inputs toward zero, then round the magnitude
    // of the dot product. An arithmetic right shift would bias negative PCM.
    fn input(&self, x: i32) -> i32 {
        let bias = (x >> 31) & ((1 << self.shift) - 1);
        (x + bias) >> self.shift
    }

    fn predict(&self, history: &[i32]) -> i32 {
        let mut sum = 0i32;
        for (&x, &k) in history.iter().zip(&self.taps) {
            sum = sum.wrapping_add(x.wrapping_mul(k));
        }
        let magnitude = ((sum.unsigned_abs() + (1 << (self.frac - 1))) >> self.frac).min(8191);
        (sum.signum() * magnitude as i32) << self.shift
    }

    fn restore(&self, values: &mut [i32], history: &mut Vec<i32>) {
        let order = self.taps.len();
        history.clear();
        history.extend(values[..order].iter().map(|&v| self.input(v)));
        for (i, value) in values[order..].iter_mut().enumerate() {
            *value = self.predict(&history[i..]).wrapping_sub(*value);
            history.push(self.input(*value));
        }
    }
}

fn warmup(r: &mut Reader<impl Read>, v: &mut [i32], format: Format) -> Result<()> {
    let order = r.get(2)? as usize;
    if order > 2 {
        return Err(InvalidData("invalid legacy warmup"));
    }
    residual(r, v, format)?;
    integrate(v, order);
    Ok(())
}

fn channel(
    r: &mut Reader<impl Read>,
    v: &mut [i32],
    info: StreamInfo,
    history: &mut Vec<i32>,
) -> Result<(u32, Option<Filter>)> {
    let shift = r.shift()?;
    if shift >= info.format.bits {
        return Err(InvalidData("invalid legacy shift"));
    }
    v[0] = r.signed(info.format.bits - shift)?;
    let filter = if r.get(1)? != 0 {
        let s = r.get(4)?;
        if r.get(2)? != 0 {
            return Err(InvalidData("invalid legacy channel filter"));
        }
        Some(Filter::read(r, 4, s)?)
    } else {
        None
    };
    let count = 1 + r.get(3)? as usize;
    if count > 5 {
        return Err(InvalidData("invalid legacy subframe count"));
    }
    let rate = info.format.rate as usize;
    let mut ends = [v.len() - 1; 5];
    for end in &mut ends[..count - 1] {
        *end = boundary(r.get(6)? as usize, rate, 256, 8);
    }
    let mut start = 0;
    for &end in &ends[..count] {
        if end <= start || end >= v.len() {
            return Err(InvalidData("invalid legacy subframe length"));
        }
        let part = &mut v[1 + start..=end];
        if r.get(1)? == 0 {
            warmup(r, part, info.format)?;
        } else {
            let s = r.get(4)?;
            let order = ORDERS[r.get(4)? as usize];
            if order >= part.len() {
                return Err(InvalidData("short legacy predictor"));
            }
            warmup(r, &mut part[..order], info.format)?;
            let filter = Filter::read(r, order, s)?;
            residual(r, &mut part[order..], info.format)?;
            filter.restore(part, history);
        }
        start = end;
    }
    Ok((shift, filter))
}

pub fn decode(
    info: StreamInfo,
    r: &mut Reader<impl Read>,
    planes: &mut [Vec<i32>],
    history: &mut Vec<i32>,
) -> Result<()> {
    let len = planes[0].len();
    let mode = if info.format.channels == 2 {
        r.get(3)?
    } else {
        0
    };
    if mode > 5 {
        return Err(InvalidData("invalid legacy stereo mode"));
    }
    let first = usize::from(matches!(mode, 2 | 4));
    let mut params = [(0, None), (0, None)];
    params[first] = channel(r, &mut planes[first], info, history)?;
    if let [left, right] = planes {
        let cross = if matches!(mode, 1 | 2) {
            let flags = r.get(2)?;
            let shift = r.get(4)?;
            if r.get(2)? != 1 || len < 257 {
                return Err(InvalidData("invalid legacy stereo filter"));
            }
            Some((flags, Filter::read(r, 8, shift)?))
        } else {
            None
        };
        let second = if first == 0 { &mut *right } else { &mut *left };
        params[1 - first] = channel(r, second, info, history)?;
        let (l, r) = (&mut left[1..], &mut right[1..]);
        if let Some((flags, filter)) = cross {
            let (source, target) = if mode == 1 { (l, r) } else { (r, l) };
            history.clear();
            history.extend(source.iter().map(|&v| filter.input(v)));
            for (i, y) in target.iter_mut().enumerate() {
                if i >= 4 && i + 4 <= source.len() {
                    *y = filter.predict(&history[i - 4..i + 4]).wrapping_sub(*y);
                } else if flags & (if i < 4 { 1 } else { 2 }) != 0 {
                    *y = y.wrapping_add(source[i]);
                }
            }
        } else {
            for (x, y) in l.iter_mut().zip(r) {
                match mode {
                    3 => *y = y.wrapping_add(*x),
                    4 => *x = y.wrapping_sub(*x),
                    5 => {
                        *x = x.wrapping_sub(*y >> 1);
                        *y = y.wrapping_add(*x);
                    }
                    _ => {}
                }
            }
        }
    }
    for (v, (shift, filter)) in planes.iter_mut().zip(params) {
        if let Some(f) = filter {
            f.restore(&mut v[1..], history);
        }
        integrate(v, 1);
        for x in v {
            *x <<= shift;
        }
    }
    Ok(())
}
