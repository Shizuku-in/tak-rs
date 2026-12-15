// SPDX-License-Identifier: MPL-2.0

use crate::{
    Error::{self, InvalidData, InvalidInput},
    Metadata, Result, StreamInfo,
    container::{FrameHeader, INDEX_MASK},
};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

// Streams without an unambiguous frame count need a consecutive scan.
// Save one checked header per 1024 frames so later seeks can skip that work.
const STRIDE: u64 = 1024;

#[derive(Default)]
pub(crate) struct Index(Vec<u64>);

impl Index {
    pub fn record(&mut self, frame: u64, offset: u64) {
        if frame == (self.0.len() as u64 + 1) * STRIDE {
            self.0.push(offset);
        }
    }
}

// The reader starts at `from` and remains just after a matching header.
pub(crate) fn scan(
    input: &mut BufReader<impl Read + Seek>,
    info: StreamInfo,
    mut from: u64,
    end: u64,
) -> Result<Option<(u64, FrameHeader)>> {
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
    cache: &mut Index,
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
    let (stride, offsets) = match &meta.table {
        Some(table) => (table.stride, &table.offsets),
        None => (STRIDE, &cache.0),
    };
    let i = (target / stride).min(offsets.len() as u64) as usize;
    let first = i as u64 * stride;
    let mut low = if i == 0 {
        start
    } else {
        absolute(offsets[i - 1])?
    };
    if first == target {
        return Ok(low);
    }
    let mut high = offsets.get(i).copied().map(absolute).transpose()?;
    let upper = if high.is_some() {
        Some(first + stride)
    } else {
        frames
    };
    if let (Some((offset, _)), Some(n)) = (meta.last, frames) {
        if target == n - 1 {
            return absolute(offset);
        }
        high.get_or_insert(absolute(offset)?);
    }
    let mut high = match high {
        Some(pos) => pos,
        None => input.seek(SeekFrom::End(0))?,
    };
    // Frame numbers wrap at 21 bits. Without an unambiguous upper bound,
    // follow consecutive headers from the nearest known position.
    if frames.is_none_or(|n| n > u64::from(INDEX_MASK) + 1) {
        let mut index = first;
        input.seek(SeekFrom::Start(low))?;
        while let Some((offset, h)) = scan(input, info, low, high)? {
            if h.index != index as u32 & INDEX_MASK {
                return Err(InvalidData("unexpected frame number"));
            }
            cache.record(index, offset - start);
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
        let mut estimate = upper;
        let mut position = None;
        while low < high {
            let span = high - low;
            let probe = if span < 65536 {
                low
            } else if let Some(n) = estimate.take() {
                low + (u128::from(span) * u128::from(target - first) / u128::from(n - first)) as u64
            } else {
                low + span / 2
            };
            if position != Some(probe) {
                input.seek(SeekFrom::Start(probe))?;
            }
            position = None;
            if let Some((offset, h)) = scan(input, info, probe, high)? {
                let index = u64::from(h.index);
                if index == target {
                    return Ok(offset);
                }
                if index < target {
                    low = offset + h.bytes;
                    position = Some(low);
                    continue;
                }
            }
            high = probe;
        }
    }
    Err(InvalidData("frame not found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compression, Decoder, Encoder, EncoderConfig, Format, bits::Writer};
    use std::io::Cursor;

    #[test]
    fn unknown_length_stream_seeks_across_cached_boundaries_and_eof() {
        let mut config = EncoderConfig::from(Format {
            rate: 8000,
            channels: 1,
            bits: 16,
        });
        config.compression = Compression::Fast;
        let mut encoder = Encoder::new(Cursor::new(Vec::new()), config).unwrap();
        let size = encoder.info().frame_samples();
        // Keep the original count-free stream header after finishing the file.
        let mut info = Writer::default();
        encoder.info().write(&mut info);
        let mut header = Vec::new();
        info.finish(&mut header);
        for i in 0..STRIDE + 2 {
            encoder.write_samples(&vec![i as i32; size]).unwrap();
        }
        encoder.write_samples(&[7; 17]).unwrap();
        let mut bytes = encoder.finish().unwrap().into_inner();
        bytes[8..8 + header.len()].copy_from_slice(&header);

        let mut decoder = Decoder::new(Cursor::new(bytes)).unwrap();
        let boundary = STRIDE * size as u64;
        let end = boundary + 2 * size as u64 + 17;
        assert_eq!(decoder.info().total_samples, None);
        decoder.seek(end).unwrap();
        assert!(decoder.next_frame().unwrap().is_none());
        for (pos, expected) in [
            (boundary - 1, STRIDE as i32 - 1),
            (boundary + 5, STRIDE as i32),
            (end - 1, 7),
        ] {
            decoder.seek(pos).unwrap();
            assert!(decoder.seek(end + 1).is_err());
            assert_eq!(decoder.position(), pos);
            assert_eq!(decoder.next_frame().unwrap().unwrap()[0], expected);
        }
    }
}
