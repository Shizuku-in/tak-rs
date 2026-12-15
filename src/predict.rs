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

fn coefficients(r: &mut Reader<impl Read>, reflection: &mut [i32]) -> Result<u32> {
    let precision = r.get(1)? + 5;
    let reduction = if r.get(1)? == 0 { 0 } else { r.get(3)? + 1 };
    if reduction > 7 {
        return Err(InvalidData("invalid predictor precision"));
    }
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
    expand(reflection, reduction);
    Ok(10 - reduction)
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

pub fn predict(history: &[i32], taps: &[i32], shift: u32, frac: u32) -> i32 {
    let mut sum = 1i32 << (frac - 1);
    for (&value, &tap) in history.iter().zip(taps) {
        let input = (value >> shift) as i16 as i32;
        sum = sum.wrapping_add(input.wrapping_mul(tap));
    }
    (sum >> frac).clamp(-8192, 8191) << shift
}

const ORDERS: [usize; 15] = [
    4, 8, 12, 16, 24, 32, 48, 64, 80, 96, 128, 160, 192, 224, 256,
];
const MAX_ORDER: usize = ORDERS[ORDERS.len() - 1];
const TRIAL_ORDER: usize = 64;
const SAMPLES_PER_TAP: usize = 16;
const MIN_BLOCK: usize = ORDERS[0] * SAMPLES_PER_TAP;

fn restore(values: &mut [i32], taps: &[i32], shift: u32, frac: u32) {
    let order = taps.len();
    let mut coeff = [0i16; MAX_ORDER];
    for (k, &tap) in coeff.iter_mut().zip(taps) {
        let Ok(t) = i16::try_from(tap) else {
            for i in order..values.len() {
                values[i] =
                    predict(&values[i - order..i], taps, shift, frac).wrapping_sub(values[i]);
            }
            return;
        };
        *k = t;
    }

    // Mirroring the ring keeps each dot product contiguous. Shift each
    // reconstructed sample just once, including reused subframe history.
    let (initial, rest) = values.split_at_mut(order);
    let mut history = [0i16; 2 * MAX_ORDER];
    for (h, &v) in history.iter_mut().zip(&*initial) {
        *h = (v >> shift) as i16;
    }
    for chunk in rest.chunks_mut(order) {
        for (i, v) in chunk.iter_mut().enumerate() {
            let mut sum = 1i32 << (frac - 1);
            for (&x, &k) in history[i..i + order].iter().zip(&coeff[..order]) {
                sum = sum.wrapping_add(i32::from(x) * i32::from(k));
            }
            *v = ((sum >> frac).clamp(-8192, 8191) << shift).wrapping_sub(*v);
            history[i] = (*v >> shift) as i16;
            history[i + order] = history[i];
        }
    }
}

// Taper both ends to reduce the influence of frame boundaries on the fit.
fn autocorrelation(values: &[i32], limit: usize) -> [f64; MAX_ORDER + 1] {
    const CHUNK: usize = 12;
    let mut corr = [0.0; MAX_ORDER + 1];
    let mut padded = vec![0.0; limit + values.len().next_multiple_of(CHUNK)];
    for (x, &v) in padded[limit..].iter_mut().zip(values) {
        *x = f64::from(v);
    }
    let taper = values.len() / 8;
    for i in 0..taper {
        let weight = i as f64 / taper as f64;
        padded[limit + i] *= weight;
        padded[limit + values.len() - 1 - i] *= weight;
    }
    // Accumulate adjacent lags together, reusing each sum for a full chunk.
    for w in padded.windows(limit + CHUNK).step_by(CHUNK) {
        let x = w.last_chunk::<CHUNK>().unwrap();
        for (acc, y) in corr.iter_mut().zip(w.array_windows::<CHUNK>()) {
            for i in 0..CHUNK {
                *acc += x[i] * y[i];
            }
        }
    }
    corr[..=limit].reverse();
    corr
}

// Levinson-Durbin gives an error estimate at every supported order in one pass.
pub fn lpc(values: &[i32], limit: usize, mut visit: impl FnMut(&[f64], f64)) {
    let corr = autocorrelation(values, limit);
    let mut taps = [0.0; MAX_ORDER];
    let mut energy = corr[0];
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
        visit(&taps[..=i], energy);
    }
}

fn fit(values: &[i32], limit: usize, first: bool) -> ([i32; MAX_ORDER], usize) {
    let mut reflection = [0; MAX_ORDER];
    let mut best = 0;
    let mut score = f64::INFINITY;
    lpc(values, limit, |taps, energy| {
        let i = taps.len() - 1;
        let k = taps[i];
        let scale = if i < 2 { 512 } else { 64 };
        let q = ((k * f64::from(scale)).round() as i32).clamp(-scale, scale - 1);
        reflection[i] = q * (512 / scale);
        if let Some(index) = ORDERS.iter().position(|&n| n == i + 1) {
            // Later subframes reuse history, so only the first pays for warmup.
            let overhead = if first { 8.0 } else { 5.0 };
            let cost = values.len() as f64 * 0.5 * energy.log2() + overhead * (i + 1) as f64;
            if cost < score {
                score = cost;
                best = index;
            }
        }
    });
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

fn warmup(out: &mut Writer, values: &[i32], rate: u32) {
    let mut diffs = [0; MAX_ORDER];
    let diffs = &mut diffs[..values.len()];
    diffs.copy_from_slice(values);
    let mut selected = [0; MAX_ORDER];
    let best = best_order(diffs, &mut selected[..values.len()], 2);
    out.put(best as u32, 2);
    residual::encode(out, &selected[..values.len()], rate);
}

// Searching may discard dozens of alternatives. Only pack residuals for
// blocks that actually make it into the stream.
#[derive(Clone, Default)]
pub struct Block {
    header: Writer,
    errors: Vec<i32>,
    plan: residual::Plan,
}

impl Block {
    pub fn bit_len(&self) -> usize {
        self.header.bit_len() + self.plan.bits
    }

    fn write(&self, out: &mut Writer, values: &[i32]) {
        out.append(&self.header);
        let data = if self.errors.is_empty() {
            values
        } else {
            &self.errors
        };
        self.plan.write(out, data);
    }
}

pub fn analyze(values: &[i32], rate: u32, level: Compression) -> Block {
    let limit = if level == Compression::Fast {
        16
    } else {
        TRIAL_ORDER
    };
    block(values, 0, rate, limit)
}

fn block(signal: &[i32], start: usize, rate: u32, limit: usize) -> Block {
    let values = &signal[start..];
    let mut out = Block {
        plan: residual::Plan::new(values, rate),
        ..Block::default()
    };
    out.header.put(0, 1);
    let peak = values.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
    if values.len() < MIN_BLOCK || peak == 0 {
        return out;
    }

    let limit = limit.min(values.len() / SAMPLES_PER_TAP);
    let (reflection, index) = fit(values, limit, start == 0);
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
        warmup(&mut candidate, &values[..order], rate);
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
    candidate.put_shift(shift);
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
    let plan = residual::Plan::new(&errors, rate);
    if candidate.bit_len() + plan.bits < out.bit_len() {
        Block {
            header: candidate,
            errors,
            plan,
        }
    } else {
        out
    }
}

pub fn write(out: &mut Writer, values: &[i32], rate: u32, level: Compression, full: &Block) {
    // Only search long filters after channel selection. Keep the shorter
    // filter if quantization erases the estimated gain.
    let refined = (level == Compression::High && values.len() / SAMPLES_PER_TAP > TRIAL_ORDER)
        .then(|| block(values, 0, rate, MAX_ORDER));
    let full = refined
        .as_ref()
        .filter(|b| b.bit_len() < full.bit_len())
        .unwrap_or(full);
    if !split(out, values, rate, level, full.bit_len()) {
        out.put(0, 3);
        full.write(out, values);
    }
}

// Minimize payload and boundary bits over a small grid of valid cuts.
fn split(out: &mut Writer, values: &[i32], rate: u32, level: Compression, limit: usize) -> bool {
    const MAX_PARTS: usize = 6;
    // Two predictor flags, two residual headers and a boundary already cost 22 bits.
    if limit <= 22 {
        return false;
    }
    let (parts, order) = match level {
        Compression::Fast => return false,
        Compression::Balanced => (2, TRIAL_ORDER),
        Compression::High => (MAX_PARTS, MAX_ORDER),
    };
    let step = (rate as usize).div_ceil(2048) * 8;
    if values.len() < parts * (MIN_BLOCK + step) {
        return false;
    }
    let mut ends = [0; MAX_PARTS + 1];
    for (i, pos) in ends.iter_mut().enumerate().take(parts).skip(1) {
        *pos = (values.len() * i / parts + step / 2) / step * step;
        if *pos / step >= 64 {
            return false;
        }
    }
    ends[parts] = values.len();
    let mut costs = [usize::MAX; MAX_PARTS + 1];
    let mut prev = [0; MAX_PARTS + 1];
    let mut blocks: [Block; MAX_PARTS + 1] = std::array::from_fn(|_| Block::default());
    costs[0] = 0;
    costs[parts] = limit;
    for end in 1..=parts {
        for start in 0..end {
            if (start == 0 && end == parts) || costs[start] >= costs[end] {
                continue;
            }
            // The preceding interval is available on every path to this cut.
            let history = if start == 0 {
                order
            } else {
                order.min(ends[start] - ends[start - 1])
            };
            let code = block(&values[..ends[end]], ends[start], rate, history);
            let cost = costs[start] + code.bit_len() + if start == 0 { 0 } else { 6 };
            if cost < costs[end] {
                costs[end] = cost;
                prev[end] = start;
                blocks[end] = code;
            }
        }
    }
    if costs[parts] < limit {
        let mut path = Vec::new();
        let mut i = parts;
        while i > 0 {
            path.push(i);
            i = prev[i];
        }
        out.put(path.len() as u32 - 1, 3);
        for &i in path[1..].iter().rev() {
            out.put((ends[i] / step) as u32, 6);
        }
        for &i in path.iter().rev() {
            blocks[i].write(out, &values[ends[prev[i]]..ends[i]]);
        }
        return true;
    }
    false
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
            let shift = r.shift()?;
            let mut taps = [0; MAX_ORDER];
            let taps = &mut taps[..order];
            let frac = coefficients(r, taps)?;
            residual::decode(r, &mut values[first..end], rate)?;
            restore(&mut values[first - order..end], taps, shift, frac);
        }
        previous = end - start;
        start = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrored_history_matches_scalar_prediction_across_wraps() {
        let mut seed = 233u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed as i32
        };
        for order in ORDERS {
            let mut taps: Vec<_> = (0..order).map(|_| next() >> 16).collect();
            let input: Vec<_> = (0..4 * order + 3).map(|_| next()).collect();
            for (shift, frac) in [(0, 10), (11, 3)] {
                let mut expected = input.clone();
                for i in order..expected.len() {
                    expected[i] = predict(&expected[i - order..i], &taps, shift, frac)
                        .wrapping_sub(expected[i]);
                }
                let mut actual = input.clone();
                restore(&mut actual, &taps, shift, frac);
                assert_eq!(actual, expected);
                taps[order - 1] = 32768;
            }
        }
    }

    #[test]
    fn split_distinct_periods_without_losing_filter_history() {
        let signal: Vec<_> = (0..4224)
            .map(|i| {
                let period = if i < 2112 { 13 } else { 23 };
                (i * i % period - 7) * 123
            })
            .collect();
        let full = analyze(&signal, 44100, Compression::Balanced);
        let mut code = Writer::default();
        write(&mut code, &signal, 44100, Compression::Balanced, &full);
        assert!(code.bit_len() < full.bit_len() + 3);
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
        let short: Vec<_> = (0..29).map(|i| (i * i % 29 - 14) * 400_001).collect();
        check_period(&short, 128, Compression::Balanced);

        // A 241-sample period requires the final 256-tap search.
        let mut seed = 233u32;
        let long: Vec<_> = (0..241)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed as i32) >> 20
            })
            .collect();
        check_period(&long, 22, Compression::High);
    }

    fn check_period(period: &[i32], count: usize, level: Compression) {
        let values = period.repeat(count);
        let mut direct = Writer::default();
        direct.put(0, 1);
        residual::encode(&mut direct, &values, 48000);

        let full = analyze(&values, 48000, level);
        let mut encoded = Writer::default();
        write(&mut encoded, &values, 48000, level, &full);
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
