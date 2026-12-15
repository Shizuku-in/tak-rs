// SPDX-License-Identifier: MPL-2.0

use crate::Error::InvalidData;
use crate::{
    Result, StreamInfo,
    bits::{Reader, Writer},
    predict,
};
use std::io::Read;

fn magnitude(x: i32) -> u32 {
    32 - x.unsigned_abs().leading_zeros()
}

// A first sample is stored separately for each channel. Stereo transforms
// operate on differences only, before those samples are integrated back.
fn decorrelate([left, right]: &mut [Vec<i32>; 2]) -> u32 {
    let mut costs = [0; 4];
    for (&l, &r) in left[1..].iter().zip(&right[1..]) {
        let side = r - l;
        costs[0] += magnitude(l) + magnitude(r);
        costs[1] += magnitude(l) + magnitude(side);
        costs[2] += magnitude(r) + magnitude(side);
        costs[3] += magnitude(l + (side >> 1)) + magnitude(side);
    }
    let mode = (0..4).min_by_key(|&i| costs[i]).unwrap();
    for (l, r) in left[1..].iter_mut().zip(&mut right[1..]) {
        let side = *r - *l;
        match mode {
            1 => *r = side,
            2 => *l = side,
            3 => {
                *l += side >> 1;
                *r = side;
            }
            _ => {}
        }
    }
    mode as u32
}

pub fn encode(info: StreamInfo, chunk: &[i32]) -> Writer {
    let mut out = Writer::default();
    let len = chunk.len() / info.format.channels;
    let mut planes = [Vec::new(), Vec::new()];
    let mut params = [(0, 0); 2];
    for c in 0..info.format.channels {
        let mut values: Vec<_> = chunk[c..]
            .iter()
            .step_by(info.format.channels)
            .copied()
            .collect();
        if len < 16 {
            for v in values {
                out.put(v as u32, info.format.bits);
            }
            continue;
        }
        let mask = values.iter().fold(0, |acc, v| acc | v);
        let shift = if mask == 0 {
            0
        } else {
            mask.trailing_zeros().min(16)
        };
        for v in &mut values {
            *v >>= shift;
        }
        // Preserve the lower-order starting values for each integration step.
        let mut score = u32::MAX;
        for n in 0..=3 {
            if n > 0 {
                for i in (n..len).rev() {
                    values[i] -= values[i - 1];
                }
            }
            let cost = values[1..].iter().map(|&v| magnitude(v)).sum();
            if cost < score {
                score = cost;
                params[c] = (shift, n);
                planes[c].clone_from(&values);
            }
        }
    }
    if len < 16 {
        return out;
    }
    let stereo = if info.format.channels == 2 {
        decorrelate(&mut planes)
    } else {
        0
    };
    for (values, (shift, order)) in planes[..info.format.channels].iter().zip(params) {
        out.put(u32::from(shift != 0), 1);
        if shift != 0 {
            out.put(shift - 1, 4);
        }
        out.put(values[0] as u32, info.format.bits - shift);
        out.put(order as u32, 2);
        out.put(0, 3);
        predict::encode(&mut out, &values[1..], info.format.rate);
    }
    if info.format.channels == 2 {
        out.put(stereo << 1, 4);
    }
    out
}

pub fn integrate(values: &mut [i32], order: usize) {
    for n in (1..=order).rev() {
        for i in n..values.len() {
            values[i] = values[i].wrapping_add(values[i - 1]);
        }
    }
}

pub fn decode(
    info: StreamInfo,
    len: usize,
    r: &mut Reader<impl Read>,
    samples: &mut Vec<i32>,
) -> Result<()> {
    if info.codec == 0 && len >= 16 {
        return crate::legacy::decode(info, len, r, samples);
    }
    let mut planes = [Vec::new(), Vec::new()];
    let mut params = [(0, 0); 2];
    for (c, values) in planes[..info.format.channels].iter_mut().enumerate() {
        values.resize(len, 0);
        if len < 16 {
            for v in values {
                *v = r.signed(info.format.bits)?;
            }
            continue;
        }
        let shift = if r.get(1)? == 0 { 0 } else { r.get(4)? + 1 };
        if shift >= info.format.bits {
            return Err(InvalidData("invalid sample shift"));
        }
        values[0] = r.signed(info.format.bits - shift)?;
        params[c] = (shift, r.get(2)? as usize);
        predict::subframes(r, &mut values[1..], info.format.rate)?;
    }
    if info.format.channels == 2 && len >= 16 {
        predict::stereo(r, &mut planes, info.format.rate)?;
    }
    for (values, (shift, order)) in planes.iter_mut().zip(params) {
        integrate(values, order);
        for value in values {
            *value <<= shift;
        }
    }
    for i in 0..len {
        for plane in &planes[..info.format.channels] {
            samples.push(plane[i]);
        }
    }
    Ok(())
}
