// SPDX-License-Identifier: MPL-2.0

use crate::Error::InvalidData;
use crate::{
    Compression,
    frame::{best_order, integrate},
};
use crate::{
    Result,
    bits::{Reader, Writer},
    residual,
};
use std::io::Read;

fn shift(r: &mut Reader<impl Read>) -> Result<u32> {
    Ok(if r.get(1)? != 0 { 1 + r.get(4)? } else { 0 })
}

fn coefficients(r: &mut Reader<impl Read>, order: usize) -> Result<(Vec<i32>, u32)> {
    let precision = r.get(1)? + 5;
    let reduction = if r.get(1)? == 0 { 0 } else { r.get(3)? + 1 };
    if reduction > 7 {
        return Err(InvalidData("invalid predictor precision"));
    }
    let mut reflection = vec![0; order];
    let mut width = precision + 1;
    let mut base = width;
    for (i, k) in reflection.iter_mut().enumerate() {
        if i == 4 {
            base -= r.get(1)?;
        }
        if i >= 4 && i % 4 == 0 {
            width = base - r.get(2)?;
        }
        *k = if i < 2 {
            r.signed(10)?
        } else {
            r.signed(width)? << (9 - precision)
        };
    }
    expand(&mut reflection, reduction);
    Ok((reflection, 10 - reduction))
}

// Both directions must round identically at each step of the Q15 recursion.
fn expand(taps: &mut [i32], reduction: u32) {
    for i in 0..taps.len() {
        let k = taps[i];
        for j in 0..i.div_ceil(2) {
            let a = taps[j];
            let b = taps[i - 1 - j];
            taps[j] = a.wrapping_add(b.wrapping_mul(k).wrapping_add(256) >> 9);
            taps[i - 1 - j] = b.wrapping_add(a.wrapping_mul(k).wrapping_add(256) >> 9);
        }
        taps[i] = k << 6;
    }
    taps.reverse();
    for t in taps {
        *t = -(t.wrapping_add(16 << reduction) >> (5 + reduction));
    }
}

fn predict(history: &[i32], taps: &[i32], shift: u32, frac: u32) -> i32 {
    let mut sum = 1i32 << (frac - 1);
    for (&value, &tap) in history.iter().zip(taps) {
        let input = (value >> shift) as i16 as i32;
        sum = sum.wrapping_add(input.wrapping_mul(tap));
    }
    (sum >> frac).clamp(-8192, 8191) << shift
}

const MAX_ORDER: usize = 128;
const ORDERS: [usize; 15] = [
    4, 8, 12, 16, 24, 32, 48, 64, 80, 96, 128, 160, 192, 224, 256,
];

// Taper both ends to reduce the influence of frame boundaries on the fit.
fn autocorrelation(values: &[i32], limit: usize) -> [f64; MAX_ORDER + 1] {
    let mut corr = [0.0; MAX_ORDER + 1];
    let mut padded = vec![0.0; limit + values.len()];
    for (x, &v) in padded[limit..].iter_mut().zip(values) {
        *x = f64::from(v);
    }
    let taper = values.len() / 8;
    for i in 0..taper {
        let weight = i as f64 / taper as f64;
        padded[limit + i] *= weight;
        padded[limit + values.len() - 1 - i] *= weight;
    }
    for w in padded.windows(limit + 1) {
        for (acc, &x) in corr.iter_mut().zip(w.iter().rev()) {
            *acc += w[limit] * x;
        }
    }
    corr
}

// Levinson-Durbin gives an error estimate at every supported order in one pass.
fn fit(values: &[i32], limit: usize) -> ([i32; MAX_ORDER], usize) {
    let corr = autocorrelation(values, limit);
    let mut reflection = [0; MAX_ORDER];
    let mut taps = [0.0; MAX_ORDER];
    let mut energy = corr[0];
    let mut best = 0;
    let mut score = f64::INFINITY;
    for i in 0..limit {
        if energy <= 0.0 {
            break;
        }
        let mut cross = corr[i + 1];
        for j in 0..i {
            cross += taps[j] * corr[i - j];
        }
        let k = (-cross / energy).clamp(-1.0, 1.0);
        for j in 0..i.div_ceil(2) {
            let (a, b) = (taps[j], taps[i - 1 - j]);
            taps[j] = a + k * b;
            taps[i - 1 - j] = b + k * a;
        }
        taps[i] = k;
        energy *= 1.0 - k * k;
        let scale = if i < 2 { 512 } else { 64 };
        let q = ((k * f64::from(scale)).round() as i32).clamp(-scale, scale - 1);
        reflection[i] = q * (512 / scale);
        if let Some(index) = ORDERS.iter().position(|&n| n == i + 1) {
            // Allow roughly 14 bits per tap for coefficients and warmup samples.
            let cost = values.len() as f64 * 0.5 * energy.log2() + 14.0 * (i + 1) as f64;
            if cost < score {
                score = cost;
                best = index;
            }
        }
    }
    (reflection, best)
}

fn write_coefficients(out: &mut Writer, reflection: &[i32]) {
    out.put(1, 2); // Six fractional bits, full filter precision.
    for &k in &reflection[..2] {
        out.put(k as u32, 10);
    }
    for &k in &reflection[2..4] {
        out.put((k >> 3) as u32, 7);
    }
    if reflection.len() == 4 {
        return;
    }
    // Each group can drop up to three sign-extension bits from a common base.
    let rest = &reflection[4..];
    let reduce = rest.iter().all(|&k| (-256..256).contains(&k));
    let base = 7 - u32::from(reduce);
    out.put(u32::from(reduce), 1);
    for group in rest.as_chunks::<4>().0 {
        let mask = group
            .iter()
            .fold(0, |m, &k| m | ((k ^ (k >> 31)) >> 3) as u32);
        let width = (33 - mask.leading_zeros()).max(base - 3);
        out.put(base - width, 2);
        for &k in group {
            out.put((k >> 3) as u32, width);
        }
    }
}

fn warmup(out: &mut Writer, values: &[i32], rate: u32, level: Compression) {
    let mut diffs = [0; MAX_ORDER];
    let diffs = &mut diffs[..values.len()];
    diffs.copy_from_slice(values);
    let mut selected = [0; MAX_ORDER];
    let best = best_order(diffs, &mut selected[..values.len()], 2);
    out.put(best as u32, 2);
    residual::encode(out, &selected[..values.len()], rate, level);
}

pub fn encode(values: &[i32], rate: u32, level: Compression) -> Writer {
    let mut out = Writer::default();
    out.put(0, 3);
    out.append(&block(values, 0, rate, level));
    out
}

fn block(signal: &[i32], start: usize, rate: u32, level: Compression) -> Writer {
    let values = &signal[start..];
    let mut out = Writer::default();
    out.put(0, 1);
    residual::encode(&mut out, values, rate, level);
    let peak = values.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
    if values.len() < 64 || peak == 0 {
        return out;
    }

    let limit = match level {
        Compression::Fast => 16,
        Compression::Balanced => 64,
        Compression::High => MAX_ORDER,
    };
    let (reflection, index) = fit(values, limit.min(values.len() / 2));
    let order = ORDERS[index];
    let mut taps = reflection;
    let taps = &mut taps[..order];
    expand(taps, 0);
    // Keep the full-precision filter usable by 16-bit SIMD decoders.
    if taps.iter().any(|&t| i16::try_from(t).is_err()) {
        return out;
    }
    let mut candidate = Writer::default();
    candidate.put(1, 1);
    candidate.put(index as u32, 4);
    let values = if start == 0 {
        warmup(&mut candidate, &values[..order], rate, level);
        values
    } else {
        // Noninitial subframes can reuse the preceding prediction history.
        candidate.put(1, 1);
        &signal[start - order..]
    };
    let peak = values[..order]
        .iter()
        .fold(peak, |m, v| m.max(v.unsigned_abs()));
    let shift = (32 - peak.leading_zeros()).saturating_sub(13);
    candidate.put(u32::from(shift != 0), 1);
    if shift != 0 {
        candidate.put(shift - 1, 4);
    }
    write_coefficients(&mut candidate, &reflection[..order]);
    // Accumulate one tap across all samples at a time for vectorization.
    let inputs: Vec<_> = values.iter().map(|&v| v >> shift).collect();
    let mut errors = vec![512i32; values.len() - order];
    for (i, &tap) in taps.iter().enumerate() {
        for (sum, &x) in errors.iter_mut().zip(&inputs[i..]) {
            *sum = sum.wrapping_add(x.wrapping_mul(tap));
        }
    }
    for (error, &sample) in errors.iter_mut().zip(&values[order..]) {
        *error = ((*error >> 10).clamp(-8192, 8191) << shift) - sample;
    }
    residual::encode(&mut candidate, &errors, rate, level);
    if candidate.bit_len() < out.bit_len() {
        candidate
    } else {
        out
    }
}

// Minimize the actual payload and boundary bits over a small grid of valid
// cuts. Every nonfinal segment must supply enough history for any LPC order.
pub fn split(values: &[i32], rate: u32, level: Compression, output: &mut Writer) {
    const MAX_PARTS: usize = 6;
    let parts = match level {
        Compression::Fast => return,
        Compression::Balanced => 2,
        Compression::High => MAX_PARTS,
    };
    let step = (rate as usize).div_ceil(2048) * 8;
    if values.len() < parts * (MAX_ORDER + step) {
        return;
    }
    let mut ends = [0; MAX_PARTS + 1];
    for (i, pos) in ends.iter_mut().enumerate().take(parts).skip(1) {
        *pos = (values.len() * i / parts + step / 2) / step * step;
        if *pos / step >= 64 {
            return;
        }
    }
    ends[parts] = values.len();
    let mut costs = [usize::MAX; MAX_PARTS + 1];
    let mut prev = [0; MAX_PARTS + 1];
    let mut blocks: [Writer; MAX_PARTS + 1] = std::array::from_fn(|_| Writer::default());
    costs[0] = 3;
    costs[parts] = output.bit_len();
    for end in 1..=parts {
        for start in 0..end {
            if (start == 0 && end == parts) || costs[start] >= costs[end] {
                continue;
            }
            let code = block(&values[..ends[end]], ends[start], rate, level);
            let cost = costs[start] + code.bit_len() + if start == 0 { 0 } else { 6 };
            if cost < costs[end] {
                costs[end] = cost;
                prev[end] = start;
                blocks[end] = code;
            }
        }
    }
    if costs[parts] < output.bit_len() {
        let mut path = Vec::new();
        let mut i = parts;
        while i > 0 {
            path.push(i);
            i = prev[i];
        }
        let mut out = Writer::default();
        out.put(path.len() as u32 - 1, 3);
        for &i in path[1..].iter().rev() {
            out.put((ends[i] / step) as u32, 6);
        }
        for &i in path.iter().rev() {
            out.append(&blocks[i]);
        }
        *output = out;
    }
}

pub fn subframes(r: &mut Reader<impl Read>, values: &mut [i32], rate: u32) -> Result<()> {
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
            return Err(InvalidData("invalid subframe boundary"));
        }
        if r.get(1)? == 0 {
            residual::decode(r, &mut values[start..end], rate)?;
        } else {
            let order = *ORDERS
                .get(r.get(4)? as usize)
                .ok_or(InvalidData("invalid filter order"))?;
            let mut first = start;
            if start != 0 && r.get(1)? != 0 {
                if previous < order {
                    return Err(InvalidData("insufficient predictor history"));
                }
            } else {
                first += order;
                if first >= end {
                    return Err(InvalidData("predictor exceeds subframe"));
                }
                let warmup = r.get(2)? as usize;
                if warmup > 2 {
                    return Err(InvalidData("invalid predictor warmup"));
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

pub fn restore_pair(
    r: &mut Reader<impl Read>,
    left: &mut [i32],
    right: &mut [i32],
    mode: u32,
) -> Result<()> {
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
    let (source, target) = if mode.is_multiple_of(2) {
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
            return Err(InvalidData("short stereo subframe"));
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

pub fn stereo(
    r: &mut Reader<impl Read>,
    left: &mut [i32],
    right: &mut [i32],
    rate: u32,
) -> Result<()> {
    let mut start = 1;
    if r.get(1)? != 0 {
        let end = 1 + r.get(6)? as usize * (rate as usize).div_ceil(2048) * 8;
        if end <= 1 || end >= left.len() {
            return Err(InvalidData("invalid stereo boundary"));
        }
        let mode = r.get(3)?;
        restore_pair(r, &mut left[1..end], &mut right[1..end], mode)?;
        start = end;
    }
    let mode = r.get(3)?;
    restore_pair(r, &mut left[start..], &mut right[start..], mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_distinct_periods_without_losing_filter_history() {
        let signal: Vec<_> = (0..4224)
            .map(|i| {
                let period = if i < 2112 { 13 } else { 23 };
                (i * i % period - 7) * 123
            })
            .collect();
        let mut code = encode(&signal, 44100, Compression::Balanced);
        let original = code.bit_len();
        split(&signal, 44100, Compression::Balanced, &mut code);
        assert!(code.bit_len() < original);
        let mut bytes = Vec::new();
        code.finish(&mut bytes);
        let mut input = std::io::BufReader::new(bytes.as_slice());
        let mut reader = Reader::new(&mut input);
        let mut decoded = vec![0; signal.len()];
        subframes(&mut reader, &mut decoded, 44100).unwrap();
        reader.finish().unwrap();
        assert_eq!(decoded, signal);
    }

    #[test]
    fn long_period_pcm_benefits_from_high_order_lpc() {
        // A 29-sample period needs a filter longer than 24 taps.
        let period: Vec<_> = (0..29).map(|i| (i * i % 29 - 14) * 400_001).collect();
        let values = period.repeat(128);
        let mut direct = Writer::default();
        direct.put(0, 1);
        residual::encode(&mut direct, &values, 48000, Compression::Balanced);

        let encoded = encode(&values, 48000, Compression::Balanced);
        assert!(encoded.bit_len() < 3 + direct.bit_len());

        let mut bytes = Vec::new();
        encoded.finish(&mut bytes);
        let mut input = std::io::BufReader::new(bytes.as_slice());
        let mut header = Reader::new(&mut input);
        assert_eq!(header.get(4).unwrap(), 8); // One subframe, LPC enabled.
        assert!(ORDERS[header.get(4).unwrap() as usize] >= period.len());
        let mut reader = Reader::new(&mut input);
        let mut decoded = vec![0; values.len()];
        subframes(&mut reader, &mut decoded, 48000).unwrap();
        assert_eq!(reader.finish().unwrap(), bytes.len() as u64);
        assert_eq!(decoded, values);
    }
}
