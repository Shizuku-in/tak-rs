// SPDX-License-Identifier: MPL-2.0

use crate::{
    Error::{self, InvalidData, InvalidInput},
    Metadata, Result, StreamInfo,
    container::{FrameHeader, INDEX_MASK},
};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

fn scan(
    input: &mut BufReader<impl Read + Seek>,
    info: StreamInfo,
    mut from: u64,
    end: u64,
) -> Result<Option<(u64, FrameHeader)>> {
    input.seek(SeekFrom::Start(from))?;
    while from < end {
        let bytes = match input.fill_buf() {
            Ok([]) => break,
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        // Try a sync word even if it straddles the buffer boundary.
        let skip = bytes
            .windows(2)
            .position(|w| w == [0xff, 0xa0])
            .unwrap_or_else(|| bytes.len() - usize::from(bytes.last() == Some(&0xff)));
        let candidate = skip < bytes.len();
        input.consume(skip);
        from += skip as u64;
        if candidate && from < end {
            match FrameHeader::read(input, info) {
                Ok(h) => return Ok(Some((from, h))),
                Err(Error::Io(e)) if e.kind() != io::ErrorKind::UnexpectedEof => {
                    return Err(e.into());
                }
                _ => {
                    from += 1;
                    input.seek(SeekFrom::Start(from))?;
                }
            }
        }
    }
    Ok(None)
}

/// Find a frame without decoding preceding audio. Search bounds are byte
/// positions, so an estimate inside a frame never skips its actual header.
pub(crate) fn locate(
    input: &mut BufReader<impl Read + Seek>,
    info: StreamInfo,
    meta: &Metadata,
    start: u64,
    target: u64,
) -> Result<u64> {
    if target == 0 {
        return Ok(start);
    }
    let frames = info
        .total_samples
        .map(|n| n.div_ceil(info.frame_samples() as u64));
    let absolute = |offset| {
        start
            .checked_add(offset)
            .ok_or(InvalidData("frame offset overflow"))
    };
    let mut low = start;
    let mut first = 0;
    let mut high = None;
    if let Some(table) = &meta.table {
        let i = (target / table.stride).min(table.offsets.len() as u64 - 1) as usize;
        low = absolute(table.offsets[i])?;
        first = i as u64 * table.stride;
        if first == target {
            return Ok(low);
        }
        if let Some(&offset) = table.offsets.get(i + 1) {
            high = Some(absolute(offset)?);
        }
    }
    if let (Some((offset, _)), Some(n)) = (meta.last, frames) {
        if target == n - 1 {
            return absolute(offset);
        }
        high = Some(absolute(offset)?);
    }
    let mut high = match high {
        Some(pos) => pos,
        None => input.seek(SeekFrom::End(0))?,
    };
    // Frame numbers wrap at 21 bits. Without an unambiguous upper bound,
    // follow consecutive headers from the nearest known position.
    if frames.is_none_or(|n| n > u64::from(INDEX_MASK) + 1) {
        let mut index = first;
        while let Some((offset, h)) = scan(input, info, low, high)? {
            if h.index != index as u32 & INDEX_MASK {
                return Err(InvalidData("unexpected frame number"));
            }
            if target == index {
                return Ok(offset);
            }
            if h.last {
                return Err(InvalidInput("sample position past end"));
            }
            index += 1;
            low = offset + h.bytes;
        }
    } else {
        // Interpolate once for fairly constant bit rates, then bisect until
        // the remaining window is small enough for a linear scan.
        let mut estimate = frames.filter(|_| meta.table.is_none());
        while low < high {
            let span = high - low;
            let probe = if span < 65536 {
                low
            } else if let Some(n) = estimate.take() {
                low + (u128::from(span) * u128::from(target) / u128::from(n)) as u64
            } else {
                low + span / 2
            };
            if let Some((offset, h)) = scan(input, info, probe, high)? {
                let index = u64::from(h.index);
                if index == target {
                    return Ok(offset);
                }
                if index < target {
                    low = offset + h.bytes;
                    continue;
                }
            }
            high = probe;
        }
    }
    Err(InvalidData("frame not found"))
}
