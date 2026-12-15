// SPDX-License-Identifier: MPL-2.0

use crate::{
    Error::InvalidData,
    Result,
    bits::{Reader, Writer},
    predict::predict,
};
use std::io::Read;

pub struct Filter {
    pub mode: u32,
    pub header: Writer,
    pub errors: Vec<i32>,
}

fn scale(x: i32, weight: i32, shift: u32) -> i32 {
    let input = (x >> shift) as i16 as i32;
    ((input * weight + 128) >> 8) << shift
}

fn header(shift: u32) -> Writer {
    let mut out = Writer::default();
    out.put_shift(shift);
    out
}

pub fn peak(values: &[i32]) -> u32 {
    32 - values
        .iter()
        .map(|x| x.unsigned_abs())
        .max()
        .unwrap_or(0)
        .leading_zeros()
}

fn weighted(x: &[i32], y: &[i32]) -> Filter {
    let mut xy = 0.0;
    let mut xx = 0.0;
    for (&a, &b) in x.iter().zip(y) {
        xy += f64::from(a) * f64::from(b);
        xx += f64::from(a) * f64::from(a);
    }
    let weight = (256.0 * xy / xx.max(1.0)).round().clamp(-512.0, 511.0) as i32;
    let shift = peak(x).saturating_sub(15);
    let mut header = header(shift);
    header.put(weight as u32, 10);
    let errors = x
        .iter()
        .zip(y)
        .map(|(&a, &b)| scale(a, weight, shift) - b)
        .collect();
    Filter {
        mode: 4,
        header,
        errors,
    }
}

// Fit a centered FIR by least squares. A small diagonal term keeps the
// system invertible for tonal signals and repeated samples.
pub fn fit<const N: usize>(x: &[i32], y: &[i32]) -> [i32; N] {
    let mut cov = [[0.0; N]; N];
    let mut rhs = [0.0; N];
    let step = x.len().div_ceil(1024);
    for (w, &v) in x.array_windows::<N>().zip(&y[N / 2..]).step_by(step) {
        let w = w.map(f64::from);
        for i in 0..N {
            rhs[i] += w[i] * f64::from(v);
            for j in i..N {
                cov[i][j] += w[i] * w[j];
            }
        }
    }
    let ridge = (0..N).map(|i| cov[i][i]).sum::<f64>() * 1e-7 + 1e-6;
    for i in 0..N {
        cov[i][i] += ridge;
        for j in i + 1..N {
            let ratio = cov[i][j] / cov[i][i];
            rhs[j] -= ratio * rhs[i];
            for k in j..N {
                cov[j][k] -= ratio * cov[i][k];
            }
        }
    }
    for i in (0..N).rev() {
        for j in i + 1..N {
            rhs[i] -= cov[i][j] * rhs[j];
        }
        rhs[i] /= cov[i][i];
    }
    rhs.map(|a| (a * 1024.0).round().clamp(-8192.0, 8191.0) as i32)
}

pub fn edge(x: &[i32], y: &mut [i32]) -> bool {
    let direct: u32 = y.iter().map(|v| v.unsigned_abs()).sum();
    let side: u32 = x
        .iter()
        .zip(&*y)
        .map(|(&a, &b)| (a - b).unsigned_abs())
        .sum();
    if side < direct {
        for (&a, b) in x.iter().zip(y) {
            *b -= a;
        }
    }
    side < direct
}

fn fir<const N: usize>(x: &[i32], y: &[i32]) -> Filter {
    let taps = fit::<N>(x, y);
    let shift = peak(x).max(peak(y)).saturating_sub(13);
    let mut header = header(shift);
    let mut errors = y.to_vec();
    let mid = N / 2;
    let tail = x.len() - mid + 1;
    header.put(u32::from(N == 16), 1);
    header.put(u32::from(edge(&x[..mid], &mut errors[..mid])), 1);
    header.put(u32::from(edge(&x[tail..], &mut errors[tail..])), 1);
    for group in taps.as_chunks::<4>().0 {
        let mask = group.iter().fold(0, |m, &k| m | (k ^ (k >> 31)) as u32);
        let width = (33 - mask.leading_zeros()).max(7);
        header.put(14 - width, 3);
        for &k in group {
            header.put(k as u32, width);
        }
    }
    for (w, e) in x.array_windows::<N>().zip(&mut errors[mid..tail]) {
        *e = predict(w, &taps, shift, 10) - *e;
    }
    Filter {
        mode: 6,
        header,
        errors,
    }
}

pub fn filters(x: &[i32], y: &[i32]) -> impl Iterator<Item = Filter> {
    // TAKC 2.3.3 checks the length after the separately coded first sample.
    let single = (x.len() >= 64).then(|| weighted(x, y));
    let centered = (x.len() >= 256).then(|| [fir::<8>(x, y), fir::<16>(x, y)]);
    single.into_iter().chain(centered.into_iter().flatten())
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
    let shift = r.shift()?;
    if mode < 6 {
        let weight = r.signed(10)?;
        for (x, y) in source.iter().zip(target) {
            let value = scale(*x, weight, shift);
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

pub fn decode(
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

#[test]
fn pair_filters_respect_takc_minimum_lengths() {
    let ramp: Vec<_> = (0..257).collect();
    let offered = |len, mode| filters(&ramp[1..len], &ramp[..len - 1]).any(|f| f.mode == mode);
    for (len, mode) in [(64, 4), (256, 6)] {
        assert!(!offered(len, mode));
        assert!(offered(len + 1, mode));
    }
}
