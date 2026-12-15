// SPDX-License-Identifier: MPL-2.0

use crate::Error::InvalidData;
use crate::{
    Compression, MAX_CHANNELS, Result, StreamInfo,
    bits::{Reader, Writer},
    predict, stereo,
};
use std::io::Read;

mod surround;

fn magnitude(x: i32) -> u32 {
    32 - x.unsigned_abs().leading_zeros()
}

// A first sample is stored separately for each channel. Stereo transforms
// operate on differences only, before those samples are integrated back.
pub fn decorrelate(left: &mut [i32], right: &mut [i32]) -> u32 {
    let mut costs = [0; 4];
    for (&l, &r) in left[1..].iter().zip(&right[1..]) {
        let side = r - l;
        costs[0] += magnitude(l) + magnitude(r);
        costs[1] += magnitude(l) + magnitude(side);
        costs[2] += magnitude(r) + magnitude(side);
        costs[3] += magnitude(l + (side >> 1)) + magnitude(side);
    }
    let mode = (0..4).min_by_key(|&i| costs[i]).unwrap();
    transform(left, right, mode);
    mode as u32
}

fn transform(left: &mut [i32], right: &mut [i32], mode: usize) {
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
}

pub fn difference(values: &mut [i32], order: usize) {
    if order != 0 {
        // Preserve the starting value of each lower-order difference.
        for i in (order..values.len()).rev() {
            values[i] -= values[i - 1];
        }
    }
}

pub fn best_order(values: &mut [i32], selected: &mut [i32], limit: usize) -> usize {
    let mut best = 0;
    let mut score = u32::MAX;
    for order in 0..=limit {
        difference(values, order);
        let cost = values[1..].iter().map(|&x| magnitude(x)).sum();
        if cost < score {
            best = order;
            score = cost;
            selected.copy_from_slice(values);
        }
    }
    best
}

#[derive(Clone, Default)]
struct Coded {
    order: usize,
    data: predict::Block,
}

impl Coded {
    fn keep(&mut self, order: usize, data: &predict::Block) {
        if self.data.bit_len() == 0 || self.data.bit_len() > data.bit_len() {
            self.order = order;
            self.data.clone_from(data);
        }
    }
}

enum Pair {
    Simple(u32),
    Filtered(usize, stereo::Filter),
}

// A single side code can be combined with the left, right or mid channel.
// Independent channels may use different orders, joint trials share one.
fn search(planes: &mut [Vec<i32>], coded: &mut [Coded], rate: u32) -> Pair {
    let duplicate = planes.len() == 2 && planes[0] == planes[1];
    let mut joint = None;
    let mut score = usize::MAX;
    for order in 0..=3 {
        let mut trial = [predict::Block::default(), predict::Block::default()];
        for (i, plane) in planes.iter_mut().enumerate() {
            difference(plane, order);
            if duplicate && i == 1 {
                continue;
            }
            trial[i] = predict::analyze(&plane[1..], rate, Compression::High);
            coded[i].keep(order, &trial[i]);
        }
        if planes.len() != 2 || duplicate {
            continue;
        }
        if order <= 1 && planes[0].len() >= 128 {
            for source in 0..2 {
                let x = &planes[source][1..];
                let y = &planes[1 - source][1..];
                for filter in stereo::filters(x, y) {
                    let other = predict::analyze(&filter.errors, rate, Compression::High);
                    let cost =
                        trial[source].bit_len() + other.bit_len() + filter.header.bit_len() + 4;
                    if cost < score {
                        let mut pair = [trial[source].clone(), other];
                        pair.swap(0, source);
                        joint = Some((
                            Pair::Filtered(source, filter),
                            pair.map(|data| Coded { order, data }),
                        ));
                        score = cost;
                    }
                }
            }
        }
        let mut side = Vec::with_capacity(planes[0].len() - 1);
        let mut mid = Vec::with_capacity(side.capacity());
        for (&l, &r) in planes[0][1..].iter().zip(&planes[1][1..]) {
            side.push(r - l);
            mid.push(l + ((r - l) >> 1));
        }
        let side = predict::analyze(&side, rate, Compression::High);
        let mid = predict::analyze(&mid, rate, Compression::High);
        let [left, right] = trial;
        let (mode, main) = [(1, left), (2, right), (3, mid)]
            .into_iter()
            .min_by_key(|(_, data)| data.bit_len())
            .unwrap();
        let cost = main.bit_len() + side.bit_len() + 4;
        if cost < score {
            let pair = if mode == 2 {
                [side, main]
            } else {
                [main, side]
            };
            joint = Some((Pair::Simple(mode), pair.map(|data| Coded { order, data })));
            score = cost;
        }
    }
    if duplicate {
        // A zero side channel already has the shortest possible code.
        let zero = vec![0; planes[0].len() - 1];
        coded[1].order = coded[0].order;
        coded[1].data = predict::analyze(&zero, rate, Compression::High);
        return Pair::Simple(u32::from(coded[0].data.bit_len() > coded[1].data.bit_len()));
    }
    if score < 4 + coded.iter().map(|c| c.data.bit_len()).sum::<usize>() {
        let (mode, pair) = joint.unwrap();
        for (dest, channel) in coded.iter_mut().zip(pair) {
            *dest = channel;
        }
        return mode;
    }
    Pair::Simple(0)
}

pub fn encode(info: StreamInfo, chunk: &[i32], level: Compression) -> Writer {
    let mut out = Writer::default();
    let format = info.format;
    let channels = format.channels;
    let len = chunk.len() / channels;
    let mut planes = [const { Vec::new() }; MAX_CHANNELS];
    let mut shifts = [0; MAX_CHANNELS];
    let mut coded: [Coded; MAX_CHANNELS] = std::array::from_fn(|_| Coded::default());
    for c in 0..channels {
        let values = chunk[c..].iter().step_by(channels).copied();
        if len < 16 {
            for v in values {
                out.put(v as u32, format.bits);
            }
            continue;
        }
        planes[c].extend(values);
        let mask = planes[c].iter().fold(0, |acc, v| acc | v);
        let shift = if mask == 0 {
            0
        } else {
            mask.trailing_zeros().min(16)
        };
        for v in &mut planes[c] {
            *v >>= shift;
        }
        shifts[c] = shift;
    }
    if len < 16 {
        return out;
    }
    if info.codec == 0 {
        return crate::legacy::encode(info, &mut planes[..channels], &shifts, level);
    }
    let mut sequence = std::array::from_fn::<_, MAX_CHANNELS, _>(|i| (i, Writer::default()));
    let mode = if channels <= 2 && level == Compression::High {
        let mode = search(&mut planes[..channels], &mut coded[..channels], format.rate);
        for i in 0..channels {
            integrate(&mut planes[i], 3);
            for n in 1..=coded[i].order {
                difference(&mut planes[i], n);
            }
        }
        match &mode {
            Pair::Simple(0) => {}
            Pair::Simple(n) => {
                let [left, right, ..] = &mut planes;
                transform(left, right, *n as usize);
            }
            Pair::Filtered(source, filter) => {
                planes[1 - source][1..].copy_from_slice(&filter.errors)
            }
        }
        mode
    } else {
        let mut selected = vec![0; len];
        for i in 0..channels {
            coded[i].order = best_order(&mut planes[i], &mut selected, 3);
            std::mem::swap(&mut selected, &mut planes[i]);
        }
        let mode = match channels {
            1 => 0,
            2 => {
                let [left, right, ..] = &mut planes;
                decorrelate(left, right)
            }
            n => {
                surround::arrange(
                    &mut out,
                    &mut planes[..n],
                    &mut sequence[..n],
                    format.rate,
                    level,
                );
                0
            }
        };
        for c in 0..channels {
            coded[c].data = predict::analyze(&planes[c][1..], format.rate, level);
        }
        Pair::Simple(mode)
    };
    for (c, params) in sequence.into_iter().take(channels) {
        let shift = shifts[c];
        out.put_shift(shift);
        out.put(planes[c][0] as u32, format.bits - shift);
        out.put(coded[c].order as u32, 2);
        predict::write(
            &mut out,
            &planes[c][1..],
            format.rate,
            level,
            &coded[c].data,
        );
        out.append(&params);
    }
    if channels == 2 {
        match mode {
            Pair::Simple(n) => out.put(n << 1, 4),
            Pair::Filtered(source, filter) => {
                out.put((filter.mode + source as u32) << 1, 4);
                out.append(&filter.header);
            }
        }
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

impl Entry {
    const MODES: [u32; 4] = [1, 3, 4, 6];

    fn advance(self, seen: usize) -> Option<usize> {
        let target = 1 << self.channel;
        let source = 1 << self.source;
        if seen & target != 0 {
            return None;
        }
        match self.mode {
            0 => Some(seen | target),
            3 if source != target && seen & source == 0 => Some(seen | source | target),
            1 | 4 | 6 if seen & source != 0 => Some(seen | target),
            _ => None,
        }
    }

    fn write(self, out: &mut Writer) {
        out.put(self.channel as u32, 4);
        out.put(u32::from(self.mode != 0), 1);
        if self.mode != 0 {
            let index = Self::MODES.iter().position(|&m| m == self.mode).unwrap();
            out.put(index as u32, 2);
            out.put(self.source as u32, 4);
        }
    }
}

fn read_order(r: &mut Reader<impl Read>, entries: &mut [Entry]) -> Result<usize> {
    let n = r.get(4)? as usize + 1;
    if n > entries.len() {
        return Err(InvalidData("too many channel entries"));
    }
    let channels = entries.len();
    let mut seen = 0;
    for entry in &mut entries[..n] {
        entry.channel = r.get(4)? as usize;
        if r.get(1)? != 0 {
            entry.mode = Entry::MODES[r.get(2)? as usize];
            entry.source = r.get(4)? as usize;
        }
        if entry.channel >= channels || entry.source >= channels {
            return Err(InvalidData("invalid channel index"));
        }
        seen = entry
            .advance(seen)
            .ok_or(InvalidData("invalid channel reference"))?;
    }
    if seen != (1 << channels) - 1 {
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
    let shift = r.shift()?;
    if shift >= info.format.bits {
        return Err(InvalidData("invalid sample shift"));
    }
    values[0] = r.signed(info.format.bits - shift)?;
    let order = r.get(2)? as usize;
    predict::subframes(r, &mut values[1..], info.format.rate)?;
    Ok((shift, order))
}

#[derive(Default)]
pub struct Scratch {
    planes: [Vec<i32>; MAX_CHANNELS],
    legacy_history: Vec<i32>,
}

impl Scratch {
    pub fn decode(
        &mut self,
        info: StreamInfo,
        len: usize,
        r: &mut Reader<impl Read>,
        samples: &mut Vec<i32>,
    ) -> Result<()> {
        let planes = &mut self.planes[..info.format.channels];
        for plane in &mut *planes {
            plane.resize(len, 0);
        }
        if info.codec == 0 && len >= 16 {
            crate::legacy::decode(info, r, planes, &mut self.legacy_history)?;
        } else {
            decode_planes(info, len, r, planes)?;
        }
        samples.resize(len * planes.len(), 0);
        match planes {
            [mono] => samples.copy_from_slice(mono),
            [left, right] => {
                for (pair, (&l, &r)) in samples
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(left.iter().zip(&*right))
                {
                    *pair = [l, r];
                }
            }
            _ => {
                for (i, group) in samples.chunks_exact_mut(planes.len()).enumerate() {
                    for (v, plane) in group.iter_mut().zip(&*planes) {
                        *v = plane[i];
                    }
                }
            }
        }
        Ok(())
    }
}

fn decode_planes(
    info: StreamInfo,
    len: usize,
    r: &mut Reader<impl Read>,
    planes: &mut [Vec<i32>],
) -> Result<()> {
    let channels = info.format.channels;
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
            params[source] = channel(info, r, &mut planes[source])?;
        }
        params[c] = channel(info, r, &mut planes[c])?;
        if mode != 0 {
            let [left, right] = planes.get_disjoint_mut([source, c]).unwrap();
            stereo::restore_pair(r, &mut left[1..], &mut right[1..], mode)?;
        }
    }
    if info.codec == 2
        && len >= 16
        && let [left, right] = planes
    {
        stereo::decode(r, left, right, info.format.rate)?;
    }
    for (values, (shift, order)) in planes.iter_mut().zip(params).take(channels) {
        integrate(values, order);
        for value in values {
            *value <<= shift;
        }
    }
    Ok(())
}
