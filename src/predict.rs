// SPDX-License-Identifier: MPL-2.0

use crate::Error::InvalidData;
use crate::frame::integrate;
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

const MAX_ORDER: usize = 32;
const ORDERS: [usize; 15] = [
    4, 8, 12, 16, 24, 32, 48, 64, 80, 96, 128, 160, 192, 224, 256,
];

// Taper both ends to reduce the influence of frame boundaries on the fit.
fn autocorrelation(values: &[i32]) -> [f64; MAX_ORDER + 1] {
    let mut corr = [0.0; MAX_ORDER + 1];
    let mut padded = vec![0.0; MAX_ORDER + values.len()];
    for (x, &v) in padded[MAX_ORDER..].iter_mut().zip(values) {
        *x = f64::from(v);
    }
    let taper = values.len() / 16;
    for i in 0..taper {
        let weight = i as f64 / taper as f64;
        padded[MAX_ORDER + i] *= weight;
        padded[MAX_ORDER + values.len() - 1 - i] *= weight;
    }
    for w in padded.windows(MAX_ORDER + 1) {
        for j in 0..=MAX_ORDER {
            corr[j] += w[MAX_ORDER] * w[MAX_ORDER - j];
        }
    }
    corr
}

// Levinson-Durbin gives an error estimate at every supported order in one pass.
fn fit(values: &[i32]) -> ([i32; MAX_ORDER], usize) {
    let corr = autocorrelation(values);
    let mut reflection = [0; MAX_ORDER];
    let mut taps = [0.0; MAX_ORDER];
    let mut energy = corr[0];
    let mut best = 0;
    let mut score = f64::INFINITY;
    for i in 0..MAX_ORDER {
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

pub fn encode(out: &mut Writer, values: &[i32], rate: u32) {
    let peak = values.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
    let try_lpc = values.len() >= 2 * MAX_ORDER && peak != 0;
    let prefix = try_lpc.then(|| out.clone());
    out.put(0, 1);
    residual::encode(out, values, rate);
    let Some(mut candidate) = prefix else { return };

    let shift = (32 - peak.leading_zeros()).saturating_sub(13);
    let (reflection, index) = fit(values);
    let order = ORDERS[index];
    let mut taps = reflection;
    let taps = &mut taps[..order];
    expand(taps, 0);
    // Keep the full-precision filter usable by 16-bit SIMD decoders.
    if taps.iter().any(|&t| i16::try_from(t).is_err()) {
        return;
    }
    candidate.put(1, 1);
    candidate.put(index as u32, 4);
    candidate.put(0, 2); // Undifferenced warmup.
    residual::encode(&mut candidate, &values[..order], rate);
    candidate.put(u32::from(shift != 0), 1);
    if shift != 0 {
        candidate.put(shift - 1, 4);
    }
    candidate.put(1, 2); // Six fractional bits, full filter precision.
    for (i, &k) in reflection[..order].iter().enumerate() {
        if i == 4 {
            candidate.put(0, 1);
        }
        if i >= 4 && i % 4 == 0 {
            candidate.put(0, 2);
        }
        if i < 2 {
            candidate.put(k as u32, 10);
        } else {
            candidate.put((k >> 3) as u32, 7);
        }
    }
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
    residual::encode(&mut candidate, &errors, rate);
    if candidate.bit_len() < out.bit_len() {
        *out = candidate;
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
    fn long_period_pcm_benefits_from_high_order_lpc() {
        // A 29-sample period needs a filter longer than 24 taps.
        let period: Vec<_> = (0..29).map(|i| (i * i % 29 - 14) * 400_001).collect();
        let values = period.repeat(128);
        let mut direct = Writer::default();
        direct.put(0, 1);
        residual::encode(&mut direct, &values, 48000);

        let mut encoded = Writer::default();
        encoded.put(0, 3); // One subframe.
        encode(&mut encoded, &values, 48000);
        assert!(encoded.bit_len() < 3 + direct.bit_len());

        let mut bytes = Vec::new();
        encoded.finish(&mut bytes);
        let mut input = std::io::BufReader::new(bytes.as_slice());
        let mut header = Reader::new(&mut input);
        assert_eq!(header.get(4).unwrap(), 8); // One subframe, LPC enabled.
        assert_eq!(ORDERS[header.get(4).unwrap() as usize], 32);
        let mut reader = Reader::new(&mut input);
        let mut decoded = vec![0; values.len()];
        subframes(&mut reader, &mut decoded, 48000).unwrap();
        assert_eq!(reader.finish().unwrap(), bytes.len() as u64);
        assert_eq!(decoded, values);
    }
}
