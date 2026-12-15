// SPDX-License-Identifier: MPL-2.0

use super::{Book, Filter, ORDERS, boundary, partitions, small_extra};
use crate::{Compression, Format, StreamInfo, bits::Writer, frame, predict, stereo};

struct Segment<'a> {
    values: &'a [i32],
    mode: u32,
    extra: u32,
    bits: usize,
}

impl Segment<'_> {
    fn write(&self, out: &mut Writer) {
        match self.mode {
            0 => {}
            1..=3 => small(out, self.values, self.mode, self.extra),
            _ => Book::new(self.mode).write(out, self.values, self.extra),
        }
    }
}

fn small(out: &mut Writer, values: &[i32], mode: u32, extra: u32) {
    let pivot = 1 << (mode - 1);
    for &v in values {
        let x = v.unsigned_abs();
        if x < pivot {
            out.put(if v < 0 { pivot + x } else { x + 1 }, mode);
        } else {
            out.put(0, mode);
            let n = x - pivot;
            if n < 4 {
                out.put(1 << n, n + 1);
            } else {
                out.put(0, 4);
                out.put(n - 4, extra);
            }
            out.put(u32::from(v < 0), 1);
        }
    }
}

impl Book {
    fn write(self, out: &mut Writer, values: &[i32], extra: u32) {
        for &v in values {
            let sign = u32::from(v < 0);
            let x = (v ^ (v >> 31)) as u32;
            if x < self.short / 2 {
                out.put(x * 2 + sign, self.width);
            } else if x < self.base {
                out.put(x + self.short / 2, self.width);
                out.put(sign, 1);
            } else {
                let tail = x - self.base;
                out.put(self.start + tail % self.stride, self.width);
                out.put(sign, 1);
                let q = tail / self.stride;
                if q < 9 {
                    out.put(1 << q, q + 1);
                } else {
                    out.put(0, 9);
                    out.put(q - 9, extra);
                }
            }
        }
    }
}

// Each of six 20-bit lanes holds a 12-bit length and an 8-bit escape count.
// The escape payload width depends on the peak and is charged after summing.
const fn costs(first: u32, z: u32) -> u128 {
    let mut lengths = 0;
    let mut i = 0;
    while i < 6 {
        let mode = first + i;
        let (bits, escape) = if mode <= 3 {
            let x = (z >> 1) + (z & 1);
            let pivot = 1 << (mode - 1);
            if x < pivot {
                (mode, false)
            } else if x < pivot + 4 {
                (mode + 2 + x - pivot, false)
            } else {
                (mode + 5, true)
            }
        } else {
            let book = Book::new(mode);
            let x = z >> 1;
            if x < book.base {
                (book.width + (x >= book.short / 2) as u32, false)
            } else {
                let q = (x - book.base) / book.stride;
                (book.width + 1 + if q < 9 { q + 1 } else { 9 }, q >= 9)
            }
        };
        lengths |= (bits as u128) << (i * 20);
        lengths |= (escape as u128) << (i * 20 + 12);
        i += 1;
    }
    lengths
}

static COSTS: [[u128; 256]; 8] = {
    let mut table = [[0; 256]; 8];
    let mut row = 0;
    while row < table.len() {
        let mut z = 0;
        while z < table[row].len() {
            table[row][z] = costs(row as u32 + 1, z as u32);
            z += 1;
        }
        row += 1;
    }
    table
};

fn escape_width(mode: u32, peak: u32) -> u32 {
    if mode <= 3 {
        small_extra(1 << (mode - 1), peak)
    } else {
        Book::new(mode).extra(peak)
    }
}

fn trial(values: &[i32], first: u32, peak: u32, split: bool) -> Segment<'_> {
    // Each pair above mode 7 adds one bit to the prefix and doubles its stride.
    let shift = first.saturating_sub(7) / 2;
    let base = first - 2 * shift;
    let table = &COSTS[(base - 1) as usize];
    let mut lengths = 0;
    let mut escapes = 0;
    // Up to 18 bits per value before the prefix shift and escape payload.
    const MASK: u128 = ((1 << 120) - 1) / 0xfffff * 0xfff;
    for chunk in values.chunks(192) {
        let mut total = 0;
        for &v in chunk {
            let z = ((v << 1) ^ (v >> 31)) as u32 >> shift;
            total += table
                .get(z as usize)
                .copied()
                .unwrap_or_else(|| costs(base, z));
        }
        lengths += total & MASK;
        escapes += (total & !MASK) >> 12;
    }
    let mut best = Segment {
        values,
        mode: 0,
        extra: 0,
        bits: usize::MAX,
    };
    for mode in first..first + 6 {
        let extra = escape_width(mode, peak);
        let bits = (lengths as usize & 0xfffff)
            + (escapes as usize & 0xfffff) * extra as usize
            + shift as usize * values.len();
        if bits < best.bits && (split || mode <= 3 || extra <= 18) {
            best = Segment {
                values,
                mode,
                extra,
                bits,
            };
        }
        lengths >>= 20;
        escapes >>= 20;
    }
    best
}

fn segment(values: &[i32], peak: u32, split: bool) -> Segment<'_> {
    let sum: u64 = values.iter().map(|v| u64::from(v.unsigned_abs())).sum();
    if sum == 0 {
        return Segment {
            mode: 0,
            bits: 0,
            values,
            extra: 0,
        };
    }
    let mean = |sum: u64| (sum / values.len() as u64).max(1);
    let start = |sum| (2 * mean(sum).ilog2()).clamp(1, 45);
    let first = start(sum);
    // A few large impulses may be cheaper as escapes. Include the modes
    // for the quieter samples, charging every candidate for all values.
    let cutoff = 8 * mean(sum);
    let normal = trial(values, first, peak, split);
    if first > 1 && u64::from(peak) > cutoff {
        let quiet = values
            .iter()
            .map(|v| u64::from(v.unsigned_abs()))
            .filter(|&v| v <= cutoff)
            .sum();
        if quiet < sum / 2 {
            let alternate = trial(values, start(quiet), peak, split);
            if alternate.bits < normal.bits {
                return alternate;
            }
        }
    }
    normal
}

fn modes(out: &mut Writer, parts: &[Segment]) {
    let min = parts.iter().map(|s| s.mode).min().unwrap();
    let max = parts.iter().map(|s| s.mode).max().unwrap();
    let width = (32 - (max - min).leading_zeros()).max(1);
    let mut delta = Writer::default();
    delta.put(1, 2);
    delta.put(parts[0].mode, 6);
    for pair in parts.windows(2) {
        let n = pair[0].mode.abs_diff(pair[1].mode);
        if n >= 9 {
            delta.put(0, 9);
            delta.put(pair[1].mode, 6);
        } else {
            delta.put(1 << n, n + 1);
            if n != 0 {
                delta.put(u32::from(pair[1].mode < pair[0].mode), 1);
            }
        }
    }
    if delta.bit_len() < 11 + parts.len() * width as usize {
        out.append(&delta);
    } else {
        out.put(0, 2);
        out.put(min, 6);
        out.put(width - 1, 3);
        for p in parts {
            out.put(p.mode - min, width);
        }
    }
}

fn residual(out: &mut Writer, values: &[i32], format: Format) {
    let peak = values.iter().map(|v| v.unsigned_abs()).max().unwrap();
    let full = segment(values, peak, false);
    let parts = partitions(values.len(), format);
    if parts.len() >= 2 && peak != 0 {
        let bits = 32 - peak.leading_zeros();
        let parts: Vec<_> = parts
            .map(|range| segment(&values[range], 1 << bits, true))
            .collect();
        let mut header = Writer::default();
        modes(&mut header, &parts);
        header.put(bits, 5);
        let cost = header.bit_len() + parts.iter().map(|p| p.bits).sum::<usize>();
        if cost < 11 + full.bits {
            out.put(1, 1);
            out.append(&header);
            for p in parts {
                p.write(out);
            }
            return;
        }
    }
    out.put(0, 1);
    out.put(full.mode, 6);
    if full.mode != 0 {
        out.put(full.extra + if full.mode <= 3 { 1 } else { 10 }, 5);
        full.write(out);
    }
}

fn warmup(out: &mut Writer, values: &[i32], format: Format) {
    let mut selected = vec![0; values.len()];
    let order = frame::best_order(&mut values.to_vec(), &mut selected, 2);
    out.put(order as u32, 2);
    residual(out, &selected, format);
}

impl Filter {
    fn write(&self, out: &mut Writer) {
        let order = self.taps.len();
        out.put(10 - self.frac, 3);
        if order >= 12 {
            out.put(0, 1);
        }
        let width = |group: &[i32; 4]| {
            let mask = group.iter().fold(0, |m, &k| m | (k ^ (k >> 31)) as u32);
            // TAKC 1.0.4 treats a one-bit group as all zeros, even for -1.
            if mask == 0 && group.contains(&-1) {
                2
            } else {
                33 - mask.leading_zeros()
            }
        };
        let groups = self.taps.as_chunks::<4>().0;
        let max = groups.iter().map(width).max().unwrap();
        let delta = if groups.iter().all(|g| max - width(g) < 4) {
            2
        } else {
            3
        };
        if order > 16 {
            out.put(max, 4);
            out.put(delta - 2, 1);
        }
        for group in groups {
            let w = if order > 16 {
                let drop = (max - width(group)).min((1 << delta) - 1);
                out.put(drop, delta);
                max - drop
            } else {
                let w = width(group);
                out.put(w, 4);
                w
            };
            for &tap in group {
                out.put(tap as u32, w);
            }
        }
    }
}

fn block(values: &[i32], format: Format, level: Compression) -> Writer {
    let mut direct = Writer::default();
    direct.put(0, 1);
    warmup(&mut direct, values, format);
    let bits = stereo::peak(values);
    if bits == 0 || values.len() < 64 {
        return direct;
    }
    let limit = match level {
        Compression::Fast => 16,
        Compression::Balanced => 64,
        Compression::High => 256,
    };
    // Codec 0 stores the taps directly. Keep a short candidate in each
    // search, since scaling high-resolution samples can hurt long filters.
    let mut models = [const { (f64::INFINITY, Vec::new()) }; 3];
    predict::lpc(values, limit.min(values.len() / 16), |taps, energy| {
        if !ORDERS.contains(&taps.len()) {
            return;
        }
        let group = match taps.len() {
            ..=16 => 0,
            17..=64 => 1,
            _ => 2,
        };
        let cost = values.len() as f64 * 0.5 * energy.log2() + 12.0 * taps.len() as f64;
        let (best, selected) = &mut models[group];
        if cost < *best {
            *best = cost;
            selected.clear();
            selected.extend_from_slice(taps);
        }
    });
    let shift = bits.saturating_sub(13);
    let mut best = direct;
    for (_, model) in models {
        if model.is_empty() {
            continue;
        }
        let order = model.len();
        let taps: Vec<_> = model
            .iter()
            .rev()
            .map(|&k| (-1024.0 * k).round() as i32)
            .collect();
        if taps.iter().any(|&k| !(-16384..16384).contains(&k)) {
            continue;
        }
        let filter = Filter {
            shift,
            frac: 10,
            taps,
        };
        let mut candidate = Writer::default();
        candidate.put(1, 1);
        candidate.put(shift, 4);
        candidate.put(ORDERS.iter().position(|&n| n == order).unwrap() as u32, 4);
        warmup(&mut candidate, &values[..order], format);
        filter.write(&mut candidate);
        let history: Vec<_> = values.iter().map(|&x| filter.input(x)).collect();
        let errors: Vec<_> = history
            .windows(order)
            .zip(&values[order..])
            .map(|(w, &v)| filter.predict(w) - v)
            .collect();
        residual(&mut candidate, &errors, format);
        if candidate.bit_len() < best.bit_len() {
            best = candidate;
        }
    }
    best
}

fn channel(values: &[i32], format: Format, level: Compression) -> Writer {
    let mut out = Writer::default();
    out.put(0, 1); // No channel-wide prefilter.
    let full = block(values, format, level);
    if level != Compression::Fast && values.len() >= 1024 && full.bit_len() > 32 {
        let rate = format.rate as usize;
        let index = (values.len() * 128 + rate / 2) / rate;
        let cut = boundary(index, rate, 256, 8);
        if index < 64 && cut >= 64 && cut + 64 <= values.len() {
            let left = block(&values[..cut], format, level);
            let right = block(&values[cut..], format, level);
            if left.bit_len() + right.bit_len() + 6 < full.bit_len() {
                out.put(1, 3);
                out.put(index as u32, 6);
                out.append(&left);
                out.append(&right);
                return out;
            }
        }
    }
    out.put(0, 3);
    out.append(&full);
    out
}

fn cross(x: &[i32], y: &[i32]) -> (Writer, Vec<i32>) {
    let filter = Filter {
        shift: stereo::peak(x).max(stereo::peak(y)).saturating_sub(13),
        frac: 10,
        taps: stereo::fit::<8>(x, y).to_vec(),
    };
    let mut header = Writer::default();
    let mut errors = y.to_vec();
    let end = x.len() - 3;
    header.put(u32::from(stereo::edge(&x[..4], &mut errors[..4])), 1);
    header.put(u32::from(stereo::edge(&x[end..], &mut errors[end..])), 1);
    header.put(filter.shift, 4);
    header.put(1, 2);
    filter.write(&mut header);
    let history: Vec<_> = x.iter().map(|&v| filter.input(v)).collect();
    for (w, e) in history.windows(8).zip(&mut errors[4..end]) {
        *e = filter.predict(w) - *e;
    }
    (header, errors)
}

fn search(format: Format, x: &[i32], y: &[i32], starts: &[Writer; 2]) -> Writer {
    let mut best = Writer::default();
    let mut cost = usize::MAX;
    let mut consider = |mode, main: &Writer, header: &Writer, other: &Writer| {
        let bits = main.bit_len() + header.bit_len() + other.bit_len();
        if bits < cost {
            cost = bits;
            let first = usize::from(matches!(mode, 2 | 4));
            best = Writer::default();
            best.put(mode, 3);
            best.append(&starts[first]);
            best.append(main);
            best.append(header);
            best.append(&starts[1 - first]);
            best.append(other);
        }
    };
    let encode = |v: &[i32]| channel(v, format, Compression::High);
    let empty = Writer::default();
    let left = encode(x);
    let side: Vec<_> = x.iter().zip(y).map(|(&l, &r)| r - l).collect();
    let diff = encode(&side);
    consider(3, &left, &empty, &diff);
    if x == y {
        return best;
    }
    let right = encode(y);
    let mid: Vec<_> = x.iter().zip(side).map(|(&l, s)| l + (s >> 1)).collect();
    consider(0, &left, &empty, &right);
    consider(4, &right, &empty, &diff);
    consider(5, &encode(&mid), &empty, &diff);
    if x.len() >= 256 {
        for (mode, a, b, main) in [(1, x, y, left), (2, y, x, right)] {
            let (header, errors) = cross(a, b);
            consider(mode, &main, &header, &encode(&errors));
        }
    }
    best
}

pub fn encode(
    info: StreamInfo,
    planes: &mut [Vec<i32>],
    shifts: &[u32],
    level: Compression,
) -> Writer {
    let mut out = Writer::default();
    let mut starts = [Writer::default(), Writer::default()];
    for ((p, &shift), start) in planes.iter_mut().zip(shifts).zip(&mut starts) {
        start.put_shift(shift);
        start.put(p[0] as u32, info.format.bits - shift);
        frame::difference(p, 1);
    }
    let first = if let [left, right] = planes {
        if level == Compression::High {
            return search(info.format, &left[1..], &right[1..], &starts);
        }
        let mode = frame::decorrelate(left, right);
        out.put([0, 3, 4, 5][mode as usize], 3);
        usize::from(mode == 2)
    } else {
        0
    };
    for i in 0..planes.len() {
        let c = i ^ first;
        out.append(&starts[c]);
        out.append(&channel(&planes[c][1..], info.format, level));
    }
    out
}

#[test]
fn packed_costs_match_legacy_codes_across_escape_boundaries() {
    let values: Vec<_> = (-257..=257)
        .chain([-(1 << 26), (1 << 26) - 1])
        .cycle()
        .take(4097)
        .collect();
    for first in 1..=45 {
        let best = trial(&values, first, 1 << 27, true);
        let expected = (first..first + 6)
            .map(|mode| {
                let mut writer = Writer::default();
                Segment {
                    mode,
                    extra: escape_width(mode, 1 << 27),
                    ..best
                }
                .write(&mut writer);
                (writer.bit_len(), mode)
            })
            .min()
            .unwrap();
        assert_eq!((best.bits, best.mode), expected);
    }
}

#[test]
fn negative_unit_taps_use_a_sign_bit_in_legacy_decoders() {
    let filter = Filter {
        shift: 0,
        frac: 10,
        taps: vec![0, 0, -1, -1, 2060, 0, 0, 1],
    };
    let mut writer = Writer::default();
    filter.write(&mut writer);
    let mut bytes = Vec::new();
    writer.finish(&mut bytes);
    let mut input = std::io::BufReader::new(bytes.as_slice());
    let mut reader = crate::bits::Reader::new(&mut input);
    assert_eq!(reader.get(3).unwrap(), 0);
    // A round trip with a newer decoder also succeeds at width 1.
    assert_eq!(reader.get(4).unwrap(), 2);
}
