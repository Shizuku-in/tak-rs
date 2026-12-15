// SPDX-License-Identifier: MPL-2.0

use crate::Error::InvalidData;
use crate::{
    MAX_CHANNELS, Result, StreamInfo,
    bits::{Reader, Writer},
    predict,
};
use std::io::Read;

fn magnitude(x: i32) -> u32 {
    32 - x.unsigned_abs().leading_zeros()
}

// A first sample is stored separately for each channel. Stereo transforms
// operate on differences only, before those samples are integrated back.
fn decorrelate(left: &mut [i32], right: &mut [i32]) -> u32 {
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

// Visit targets in reverse so each candidate source is still unmodified.
fn multichannel(out: &mut Writer, planes: &mut [Vec<i32>]) {
    let mut sources = [None; MAX_CHANNELS];
    for channel in (1..planes.len()).rev() {
        let (earlier, target) = planes.split_at_mut(channel);
        let target = &mut target[0][1..];
        let mut cost: u32 = target.iter().map(|&v| magnitude(v)).sum();
        for (i, source) in earlier.iter().enumerate() {
            let side: u32 = target
                .iter()
                .zip(&source[1..])
                .map(|(&x, &y)| magnitude(x - y))
                .sum();
            if side + 6 < cost {
                sources[channel] = Some(i);
                cost = side;
            }
        }
        if let Some(i) = sources[channel] {
            for (x, &y) in target.iter_mut().zip(&earlier[i][1..]) {
                *x -= y;
            }
        }
    }
    if sources.iter().all(Option::is_none) {
        out.put(0, 1);
        return;
    }
    out.put(1, 1);
    out.put(planes.len() as u32 - 1, 4);
    for (i, source) in sources.iter().take(planes.len()).enumerate() {
        out.put(i as u32, 4);
        out.put(u32::from(source.is_some()), 1);
        if let Some(index) = source {
            out.put(0, 2); // Difference from an earlier channel.
            out.put(*index as u32, 4);
        }
    }
}

pub fn encode(info: StreamInfo, chunk: &[i32]) -> Writer {
    let mut out = Writer::default();
    let len = chunk.len() / info.format.channels;
    let mut planes = [const { Vec::new() }; MAX_CHANNELS];
    let mut params = [(0, 0); MAX_CHANNELS];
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
    let stereo = match info.format.channels {
        1 => 0,
        2 => {
            let [left, right, ..] = &mut planes;
            decorrelate(left, right)
        }
        n => {
            multichannel(&mut out, &mut planes[..n]);
            0
        }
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

// Each multichannel entry either codes one channel, or a mid/side pair.
// Other transforms refer back to a previously reconstructed channel.
#[derive(Clone, Copy, Default)]
struct Entry {
    channel: usize,
    source: usize,
    mode: u32,
}

fn read_order(r: &mut Reader<impl Read>, entries: &mut [Entry]) -> Result<usize> {
    let n = r.get(4)? as usize + 1;
    if n > entries.len() {
        return Err(InvalidData("too many channel entries"));
    }
    let channels = entries.len();
    let mut seen = [false; MAX_CHANNELS];
    for entry in &mut entries[..n] {
        let c = r.get(4)? as usize;
        if c >= channels || seen[c] {
            return Err(InvalidData("invalid channel index"));
        }
        entry.channel = c;
        if r.get(1)? != 0 {
            entry.mode = [1, 3, 4, 6][r.get(2)? as usize];
            let source = r.get(4)? as usize;
            if source >= channels || source == c || seen[source] == (entry.mode == 3) {
                return Err(InvalidData("invalid channel reference"));
            }
            entry.source = source;
            seen[source] = true;
        }
        seen[c] = true;
    }
    if !seen[..channels].iter().all(|&v| v) {
        return Err(InvalidData("incomplete channel map"));
    }
    Ok(n)
}

fn channel(
    info: StreamInfo,
    r: &mut Reader<impl Read>,
    values: &mut [i32],
) -> Result<(u32, usize)> {
    if values.len() < 16 {
        for v in values {
            *v = r.signed(info.format.bits)?;
        }
        return Ok((0, 0));
    }
    let shift = if r.get(1)? == 0 { 0 } else { r.get(4)? + 1 };
    if shift >= info.format.bits {
        return Err(InvalidData("invalid sample shift"));
    }
    values[0] = r.signed(info.format.bits - shift)?;
    let order = r.get(2)? as usize;
    predict::subframes(r, &mut values[1..], info.format.rate)?;
    Ok((shift, order))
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
    let channels = info.format.channels;
    let mut planes = [const { Vec::new() }; MAX_CHANNELS];
    let mut params = [(0, 0); MAX_CHANNELS];
    let mut entries = [Entry::default(); MAX_CHANNELS];
    let count = if info.codec == 4 && len >= 16 && r.get(1)? != 0 {
        read_order(r, &mut entries[..channels])?
    } else {
        for (i, entry) in entries[..channels].iter_mut().enumerate() {
            entry.channel = i;
        }
        channels
    };
    for &Entry {
        channel: c,
        source,
        mode,
    } in &entries[..count]
    {
        if mode == 3 {
            planes[source].resize(len, 0);
            params[source] = channel(info, r, &mut planes[source])?;
        }
        planes[c].resize(len, 0);
        params[c] = channel(info, r, &mut planes[c])?;
        if mode != 0 {
            let [left, right] = planes.get_disjoint_mut([source, c]).unwrap();
            predict::restore_pair(r, &mut left[1..], &mut right[1..], mode)?;
        }
    }
    if info.codec == 2 && channels == 2 && len >= 16 {
        let [left, right, ..] = &mut planes;
        predict::stereo(r, left, right, info.format.rate)?;
    }
    for (values, (shift, order)) in planes.iter_mut().zip(params).take(channels) {
        integrate(values, order);
        for value in values {
            *value <<= shift;
        }
    }
    for i in 0..len {
        for plane in &planes[..channels] {
            samples.push(plane[i]);
        }
    }
    Ok(())
}
