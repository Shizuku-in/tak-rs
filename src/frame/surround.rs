// SPDX-License-Identifier: MPL-2.0

use super::{Entry, magnitude, transform};
use crate::{Compression, MAX_CHANNELS, bits::Writer, predict, stereo};

#[derive(Default)]
struct Trial {
    entry: Entry,
    bits: usize,
    filter: Option<stereo::Filter>,
}

impl Trial {
    fn new(channel: usize, source: usize, mode: u32, bits: usize) -> Self {
        Self {
            entry: Entry {
                channel,
                source,
                mode,
            },
            bits,
            filter: None,
        }
    }
}

fn simple(planes: &[Vec<i32>]) -> Vec<Trial> {
    let mut order = Vec::with_capacity(planes.len());
    for (channel, target) in planes.iter().enumerate() {
        let y = &target[1..];
        let mut best = Trial::new(
            channel,
            0,
            0,
            y.iter().map(|&v| magnitude(v) as usize).sum(),
        );
        for (source, x) in planes[..channel].iter().enumerate() {
            let cost = y
                .iter()
                .zip(&x[1..])
                .map(|(&a, &b)| magnitude(a - b) as usize)
                .sum::<usize>()
                + 6;
            if cost < best.bits {
                best = Trial::new(channel, source, 1, cost);
            }
        }
        order.push(best);
    }
    order
}

fn search(planes: &[Vec<i32>], rate: u32) -> Vec<Trial> {
    let cost = |values: &[i32]| predict::analyze(values, rate, Compression::High).bit_len();
    let mut trials: Vec<_> = planes
        .iter()
        .enumerate()
        .map(|(c, y)| Trial::new(c, 0, 0, cost(&y[1..])))
        .collect();
    for (channel, y) in planes.iter().enumerate() {
        let y = &y[1..];
        if y.iter().all(|&v| v == 0) {
            continue;
        }
        for (source, x) in planes.iter().enumerate() {
            let x = &x[1..];
            if channel == source || x.iter().all(|&v| v == 0) {
                continue;
            }
            let side: Vec<_> = x.iter().zip(y).map(|(&a, &b)| b - a).collect();
            let mut best = Trial::new(channel, source, 1, cost(&side));
            if source < channel {
                let mid: Vec<_> = x.iter().zip(&side).map(|(&a, &s)| a + (s >> 1)).collect();
                let bits = cost(&mid) + best.bits;
                if bits + 1 < trials[source].bits + trials[channel].bits {
                    trials.push(Trial::new(channel, source, 3, bits));
                }
            }
            if x.len() >= 127 && x != y {
                for filter in stereo::filters(x, y) {
                    let bits = cost(&filter.errors) + filter.header.bit_len();
                    if bits < best.bits {
                        best = Trial::new(channel, source, filter.mode, bits);
                        best.filter = Some(filter);
                    }
                }
            }
            if best.bits + 6 < trials[channel].bits {
                trials.push(best);
            }
        }
    }
    select(trials, planes.len())
}

// Each mask represents channels already restored by the decoder. A pair
// supplies two new channels, while a reference needs its source in the mask.
fn select(mut trials: Vec<Trial>, channels: usize) -> Vec<Trial> {
    let mut costs = [usize::MAX; 1 << MAX_CHANNELS];
    let mut prev = [(0, 0); 1 << MAX_CHANNELS];
    let all = (1 << channels) - 1;
    costs[0] = 4; // Entry count. The map flag is always present.
    for mask in 0..all {
        for (i, trial) in trials.iter().enumerate() {
            let Some(next) = trial.entry.advance(mask) else {
                continue;
            };
            let cost = costs[mask] + trial.bits + if trial.entry.mode == 0 { 5 } else { 11 };
            if cost < costs[next] {
                costs[next] = cost;
                prev[next] = (mask, i);
            }
        }
    }
    if costs[all] >= trials[..channels].iter().map(|t| t.bits).sum() {
        return Vec::new();
    }
    let mut order = Vec::new();
    let mut mask = all;
    while mask != 0 {
        let (before, i) = prev[mask];
        order.push(std::mem::take(&mut trials[i]));
        mask = before;
    }
    order.reverse();
    order
}

pub(super) fn arrange(
    out: &mut Writer,
    planes: &mut [Vec<i32>],
    sequence: &mut [(usize, Writer)],
    rate: u32,
    level: Compression,
) {
    let mut order = if level == Compression::High {
        search(planes, rate)
    } else {
        simple(planes)
    };
    if order.iter().all(|t| t.entry.mode == 0) {
        out.put(0, 1);
        return;
    }
    out.put(1, 1);
    out.put(order.len() as u32 - 1, 4);
    let mut slots = sequence.iter_mut();
    for t in &mut order {
        t.entry.write(out);
        if t.entry.mode == 3 {
            slots.next().unwrap().0 = t.entry.source;
        }
        let slot = slots.next().unwrap();
        slot.0 = t.entry.channel;
        if let Some(filter) = &mut t.filter {
            slot.1 = std::mem::take(&mut filter.header);
        }
    }
    // Visit targets in reverse so each source is still unmodified.
    for trial in order.into_iter().rev() {
        let Entry {
            channel,
            source,
            mode,
        } = trial.entry;
        if let Some(filter) = trial.filter {
            planes[channel][1..].copy_from_slice(&filter.errors);
        } else if mode != 0 {
            let [left, right] = planes.get_disjoint_mut([source, channel]).unwrap();
            transform(left, right, mode as usize);
        }
    }
}
