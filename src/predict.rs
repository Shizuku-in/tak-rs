// SPDX-License-Identifier: MPL-2.0

use crate::frame::integrate;
use crate::{Result, bits::Reader, residual};

fn shift(r: &mut Reader) -> Result<u32> {
    Ok(if r.get(1)? != 0 { 1 + r.get(4)? } else { 0 })
}

// Reflection coefficients are quantized in groups of four. Expand them
// to a Q15 polynomial, rounding after every step of the recursion.
fn coefficients(r: &mut Reader, order: usize) -> Result<(Vec<i32>, u32)> {
    let precision = r.get(1)? + 5;
    let reduction = if r.get(1)? == 0 { 0 } else { r.get(3)? + 1 };
    if reduction > 7 {
        return Err("invalid predictor precision");
    }
    let mut taps = vec![0i32; order];
    let mut width = precision + 1;
    let mut base = width;
    for i in 0..order {
        if i == 4 {
            base -= r.get(1)?;
        }
        if i >= 4 && i % 4 == 0 {
            width = base - r.get(2)?;
        }
        let k = if i < 2 {
            r.signed(10)?
        } else {
            r.signed(width)? << (9 - precision)
        };
        for j in 0..i.div_ceil(2) {
            let a = taps[j];
            let b = taps[i - 1 - j];
            taps[j] = a.wrapping_add(b.wrapping_mul(k).wrapping_add(256) >> 9);
            taps[i - 1 - j] = b.wrapping_add(a.wrapping_mul(k).wrapping_add(256) >> 9);
        }
        taps[i] = k << 6;
    }
    taps.reverse();
    for t in &mut taps {
        *t = -(t.wrapping_add(16 << reduction) >> (5 + reduction));
    }
    Ok((taps, 10 - reduction))
}

fn predict(history: &[i32], taps: &[i32], shift: u32, frac: u32) -> i32 {
    let mut sum = 1i32 << (frac - 1);
    for (&value, &tap) in history.iter().zip(taps) {
        let input = (value >> shift) as i16 as i32;
        sum = sum.wrapping_add(input.wrapping_mul(tap));
    }
    (sum >> frac).clamp(-8192, 8191) << shift
}

pub fn subframes(r: &mut Reader, values: &mut [i32], rate: u32) -> Result<()> {
    let scale = (rate as usize).div_ceil(2048) * 4;
    let n = 1 + r.get(3)? as usize;
    let mut ends = [values.len(); 8];
    for end in &mut ends[..n - 1] {
        *end = r.get(6)? as usize * scale * 2;
    }
    let mut start = 0;
    let mut previous = 0;
    for &end in &ends[..n] {
        if end <= start || end > values.len() {
            return Err("invalid subframe boundary");
        }
        if r.get(1)? == 0 {
            residual::decode(r, &mut values[start..end], rate)?;
        } else {
            const ORDERS: [usize; 15] = [
                4, 8, 12, 16, 24, 32, 48, 64, 80, 96, 128, 160, 192, 224, 256,
            ];
            let order = *ORDERS
                .get(r.get(4)? as usize)
                .ok_or("invalid filter order")?;
            let mut first = start;
            if start != 0 && r.get(1)? != 0 {
                if previous < order {
                    return Err("insufficient predictor history");
                }
            } else {
                first += order;
                if first >= end {
                    return Err("predictor exceeds subframe");
                }
                let warmup = r.get(2)? as usize;
                if warmup > 2 {
                    return Err("invalid predictor warmup");
                }
                residual::decode(r, &mut values[start..first], rate)?;
                integrate(&mut values[start..first], warmup);
            }
            let shift = shift(r)?;
            let (taps, frac) = coefficients(r, order)?;
            residual::decode(r, &mut values[first..end], rate)?;
            for i in first..end {
                values[i] =
                    predict(&values[i - order..i], &taps, shift, frac).wrapping_sub(values[i]);
            }
        }
        previous = end - start;
        start = end;
    }
    Ok(())
}

fn stereo_block(r: &mut Reader, left: &mut [i32], right: &mut [i32]) -> Result<()> {
    let mode = r.get(3)?;
    if mode < 4 {
        for (l, r) in left.iter_mut().zip(right) {
            match mode {
                1 => *r = r.wrapping_add(*l),
                2 => *l = r.wrapping_sub(*l),
                3 => {
                    *l = l.wrapping_sub(*r >> 1);
                    *r = r.wrapping_add(*l);
                }
                _ => {}
            }
        }
        return Ok(());
    }
    let (source, target) = if mode % 2 == 0 {
        (left, right)
    } else {
        (right, left)
    };
    let shift = shift(r)?;
    if mode < 6 {
        let weight = r.signed(10)?;
        for (x, y) in source.iter().zip(target) {
            let value = ((*x >> shift).wrapping_mul(weight).wrapping_add(128) >> 8) << shift;
            *y = value.wrapping_sub(*y);
        }
    } else {
        let order = 8 << r.get(1)?;
        if source.len() < order {
            return Err("short stereo subframe");
        }
        let prefix = r.get(1)? != 0;
        let suffix = r.get(1)? != 0;
        let mut taps = [0; 16];
        for group in taps[..order].as_chunks_mut::<4>().0 {
            let width = 14 - r.get(3)?;
            for tap in group {
                *tap = r.signed(width)?;
            }
        }
        let mid = order / 2;
        for (i, y) in target.iter_mut().enumerate() {
            if i < mid || i + mid > source.len() {
                if (i < mid && prefix) || (i >= mid && suffix) {
                    *y = y.wrapping_add(source[i]);
                }
            } else {
                *y = predict(&source[i - mid..i + mid], &taps[..order], shift, 10).wrapping_sub(*y);
            }
        }
    }
    Ok(())
}

pub fn stereo(r: &mut Reader, planes: &mut [Vec<i32>; 2], rate: u32) -> Result<()> {
    let [left, right] = planes;
    let mut start = 1;
    if r.get(1)? != 0 {
        let end = 1 + r.get(6)? as usize * (rate as usize).div_ceil(2048) * 8;
        if end <= 1 || end >= left.len() {
            return Err("invalid stereo boundary");
        }
        stereo_block(r, &mut left[1..end], &mut right[1..end])?;
        start = end;
    }
    stereo_block(r, &mut left[start..], &mut right[start..])
}
