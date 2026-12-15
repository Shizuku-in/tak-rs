// SPDX-License-Identifier: MPL-2.0

use std::io::{self, Read, Seek, SeekFrom, Write};
use tak::{
    Decoder, Encoder,
    Error::{InvalidData, InvalidInput, Unsupported},
    Format, Frame, PcmLayout, Result, StreamInfo, WaveMetadata,
};

const PCM_GUID: [u8; 16] = [1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113];

fn u16le(p: &[u8]) -> u16 {
    u16::from_le_bytes(p[..2].try_into().unwrap())
}

fn u32le(p: &[u8]) -> u32 {
    u32::from_le_bytes(p[..4].try_into().unwrap())
}

fn u64le(p: &[u8]) -> u64 {
    u64::from_le_bytes(p[..8].try_into().unwrap())
}

fn align(f: Format) -> u64 {
    f.channels as u64 * u64::from(f.bits / 8)
}

fn parse_format(p: &[u8]) -> Result<(Format, Option<PcmLayout>)> {
    if p.len() < 16 {
        return Err(InvalidData("short WAV format"));
    }
    let format = Format {
        channels: usize::from(u16le(&p[2..])),
        rate: u32le(&p[4..]),
        bits: u32::from(u16le(&p[14..])),
    };
    let layout = match u16le(p) {
        1 | 0xfffe if p.len() >= 40 && u16le(&p[16..]) >= 22 && p[24..40] == PCM_GUID => {
            let valid = u32::from(u16le(&p[18..]));
            if valid > format.bits {
                return Err(InvalidData("invalid WAV bit depth"));
            }
            let mask = u32le(&p[20..]);
            if mask != 0 && mask.count_ones() as usize != format.channels {
                return Err(InvalidData("WAV speaker count mismatch"));
            }
            let valid = if valid == 0 { format.bits } else { valid };
            Some(PcmLayout::from_mask(valid, mask)?)
        }
        1 => None,
        _ => return Err(Unsupported("expected integer PCM WAV")),
    };
    format.validate()?;
    if u64::from(u16le(&p[12..])) != align(format) {
        return Err(InvalidData("invalid PCM block alignment"));
    }
    Ok((format, layout))
}

pub struct Header {
    pub format: Format,
    pub layout: Option<PcmLayout>,
    pub samples: Option<u64>,
    head: u64,
    tail: Option<u64>,
}

impl Header {
    pub fn read(input: &mut impl Read, ignore_size: bool) -> Result<Self> {
        let mut h = [0; 12];
        input.read_exact(&mut h)?;
        let rf64 = &h[..4] == b"RF64";
        if (!rf64 && &h[..4] != b"RIFF") || &h[8..] != b"WAVE" {
            return Err(InvalidData("expected RIFF/WAVE or RF64"));
        }
        let size = u32le(&h[4..]);
        let mut end = (!ignore_size && size != u32::MAX).then_some(u64::from(size) + 8);
        let mut data_size = None;
        let mut format = None;
        let mut pos = 12u64;
        loop {
            let mut chunk = [0; 8];
            input.read_exact(&mut chunk)?;
            pos += 8;
            let len = u32le(&chunk[4..]);
            if &chunk[..4] == b"data" {
                let (format, layout) = format.ok_or(InvalidData("missing WAV format"))?;
                let len = if ignore_size {
                    None
                } else if len != u32::MAX {
                    Some(u64::from(len))
                } else if rf64 {
                    Some(data_size.ok_or(InvalidData("missing RF64 sizes"))?)
                } else {
                    end.map(|n| n.saturating_sub(pos))
                };
                if len.is_some_and(|n| !n.is_multiple_of(align(format))) {
                    return Err(InvalidData("partial PCM sample"));
                }
                let tail = match (end, len) {
                    (Some(end), Some(len)) => Some(
                        end.checked_sub(pos)
                            .and_then(|n| n.checked_sub(len))
                            .ok_or(InvalidData("WAV data exceeds RIFF size"))?,
                    ),
                    _ => None,
                };
                return Ok(Self {
                    format,
                    layout,
                    samples: len.map(|n| n / align(format)),
                    head: pos,
                    tail,
                });
            }

            let padded = u64::from(len) + u64::from(len & 1);
            pos += padded;
            if end.is_some_and(|n| pos > n) {
                return Err(InvalidData("invalid RIFF size"));
            }
            let mut bytes = [0; 40];
            let n = bytes.len().min(len as usize);
            input.read_exact(&mut bytes[..n])?;
            match &chunk[..4] {
                b"fmt " => format = Some(parse_format(&bytes[..n])?),
                b"ds64" if rf64 && !ignore_size && n >= 28 => {
                    end = Some(
                        u64le(&bytes)
                            .checked_add(8)
                            .ok_or(InvalidData("invalid RF64 size"))?,
                    );
                    data_size = Some(u64le(&bytes[8..]));
                }
                _ => {}
            }
            let skip = padded - n as u64;
            if io::copy(&mut input.take(skip), &mut io::sink())? != skip {
                return Err(InvalidData("truncated WAV chunk"));
            }
        }
    }

    pub fn metadata(&self, input: &mut (impl Read + Seek)) -> Result<Option<WaveMetadata>> {
        let (Some(samples), Some(tail)) = (self.samples, self.tail) else {
            return Ok(None);
        };
        if self.head.saturating_add(tail) > WaveMetadata::MAX_SIZE as u64 {
            return Err(InvalidInput(
                "WAV metadata exceeds 1 MiB, use --no-wave to discard it",
            ));
        }
        let mut wave = WaveMetadata {
            head: vec![0; self.head as usize],
            tail: vec![0; tail as usize],
        };
        if tail != 0 {
            input.seek(SeekFrom::Start(self.head + samples * align(self.format)))?;
            input.read_exact(&mut wave.tail)?;
        }
        input.rewind()?;
        input.read_exact(&mut wave.head)?;
        Ok(Some(wave))
    }

    pub fn encode(
        &self,
        input: &mut impl Read,
        mut encoder: Encoder<impl Write>,
        tags: Option<&tak::ApeTag>,
    ) -> Result<()> {
        let mut last_track = None;
        if let Some(sheet) = tags.and_then(|tag| tag.text("CUESHEET")) {
            let mut info = encoder.info();
            info.total_samples = self.samples;
            last_track = tak::cue_tracks(sheet, info)?.last().map(|t| t.start);
        }
        let width = self.format.bits as usize / 8;
        let stride = align(self.format);
        let mut left = self.samples.map(|n| n * stride);
        let mut count = 0;
        let mut bytes = Vec::new();
        let mut samples = Vec::new();
        loop {
            let size = left.unwrap_or(u64::MAX).min(4096 * stride);
            if size == 0 {
                break;
            }
            bytes.clear();
            let n = input.take(size).read_to_end(&mut bytes)? as u64;
            if let Some(rest) = &mut left {
                if n != size {
                    return Err(InvalidData("truncated WAV data"));
                }
                *rest -= n;
            }
            if n == 0 {
                break;
            }
            if !n.is_multiple_of(stride) {
                return Err(InvalidData("partial PCM sample"));
            }
            count += n / stride;
            samples.clear();
            samples.extend(bytes.chunks_exact(width).map(|s| match *s {
                [a] => i32::from(a) - 128,
                [a, b] => i32::from(i16::from_le_bytes([a, b])),
                [a, b, c] => i32::from_le_bytes([0, a, b, c]) >> 8,
                _ => unreachable!(),
            }));
            encoder.write_samples(&samples)?;
        }
        if last_track.is_some_and(|start| start >= count) {
            return Err(InvalidData("invalid CUE position"));
        }
        let mut output = encoder.finish()?;
        if let Some(tags) = tags {
            tags.write(&mut output)?;
            output.flush()?;
        }
        Ok(())
    }
}

fn wave_header(info: StreamInfo, count: Option<u64>, force_rf64: bool) -> Vec<u8> {
    let format = info.format;
    let stride = align(format) as u16;
    let len = count.unwrap_or(0) * u64::from(stride);
    let size = 36 + len + (len & 1) + if info.layout.is_some() { 24 } else { 0 };
    let rf64 = force_rf64 || size >= u64::from(u32::MAX);
    let unknown = rf64 || count.is_none();
    let mut out = Vec::new();
    out.extend(if rf64 { b"RF64" } else { b"RIFF" });
    out.extend(if unknown { u32::MAX } else { size as u32 }.to_le_bytes());
    out.extend(b"WAVE");
    if rf64 {
        out.extend(b"ds64\x1c\0\0\0");
        out.extend((size + 36).to_le_bytes());
        out.extend(len.to_le_bytes());
        out.extend(count.unwrap_or(0).to_le_bytes());
        out.extend([0; 4]);
    }
    if info.layout.is_some() {
        out.extend(b"fmt \x28\0\0\0\xfe\xff");
    } else {
        out.extend(b"fmt \x10\0\0\0\x01\0");
    }
    out.extend((format.channels as u16).to_le_bytes());
    out.extend(format.rate.to_le_bytes());
    out.extend((format.rate * u32::from(stride)).to_le_bytes());
    out.extend(stride.to_le_bytes());
    out.extend((format.bits as u16).to_le_bytes());
    if let Some(layout) = info.layout {
        out.extend(22u16.to_le_bytes());
        out.extend((layout.valid_bits as u16).to_le_bytes());
        out.extend(layout.channel_mask().unwrap_or(0).to_le_bytes());
        out.extend(PCM_GUID);
    }
    out.extend(b"data");
    out.extend(if unknown { u32::MAX } else { len as u32 }.to_le_bytes());
    out
}

pub fn decode<R: Read>(
    mut decoder: Decoder<R>,
    out: &mut impl Write,
    opt: crate::Options,
    file: bool,
    next: crate::NextFrame<R>,
) -> Result<Option<Vec<u8>>> {
    let info = decoder.info();
    let format = info.format;
    let width = format.bits as usize / 8;
    let available = info
        .total_samples
        .map(|n| {
            n.checked_sub(opt.start)
                .ok_or(InvalidInput("sample position past end"))
        })
        .transpose()?;
    if opt
        .samples
        .is_some_and(|n| n == 0 || n > available.unwrap_or((1 << 35) - 1))
    {
        return Err(InvalidInput("invalid sample range"));
    }
    let length = opt.samples.or(available);
    let restore = !opt.no_wave && opt.start == 0 && opt.samples.is_none();
    let wave = decoder.metadata().wave.as_ref().filter(|_| restore);
    let patch = file && length.is_none() && wave.is_none();
    if let Some(meta) = wave {
        let header = Header::read(&mut meta.head.as_slice(), false)?;
        if header.format != format
            || header.samples != info.total_samples
            || header.head != meta.head.len() as u64
            || header.tail != Some(meta.tail.len() as u64)
        {
            return Err(InvalidData(
                "inconsistent WAV metadata, use --no-wave to discard it",
            ));
        }
        out.write_all(&meta.head)?;
    } else {
        out.write_all(&wave_header(info, length, patch))?;
    }
    let mut bytes = Vec::with_capacity(info.frame_samples() * format.channels * width);
    let mut skip = opt.start - decoder.position();
    let mut count = 0u64;
    while skip != 0 || length != Some(count) {
        let Some(frame) = next(&mut decoder)? else {
            break;
        };
        let frames = match &frame {
            Frame::Samples(pcm) => (pcm.len() / format.channels) as u64,
            Frame::Gap { samples, .. } => samples.end - samples.start,
        };
        let drop = skip.min(frames);
        skip -= drop;
        let take = (frames - drop).min(length.unwrap_or(u64::MAX) - count);
        count += take;
        let frame = match frame {
            Frame::Samples(pcm) => pcm,
            Frame::Gap { samples, error } => {
                let start = samples.start + drop;
                if take != 0 {
                    eprintln!("tak: muted samples {start}..{} ({error})", start + take);
                    let silence = if width == 1 { 128 } else { 0 };
                    io::copy(&mut io::repeat(silence).take(take * align(format)), out)?;
                } else if samples.is_empty() && skip == 0 {
                    eprintln!("tak: skipped damaged data at sample {start} ({error})");
                }
                continue;
            }
        };
        let range = drop as usize * format.channels..(drop + take) as usize * format.channels;
        bytes.clear();
        for &x in &frame[range] {
            if width == 1 {
                bytes.push((x + 128) as u8);
            } else {
                bytes.extend_from_slice(&x.to_le_bytes()[..width]);
            }
        }
        out.write_all(&bytes)?;
    }
    if skip > 0 || length.is_some_and(|n| count != n) {
        return Err(InvalidInput("sample range past end"));
    }
    if let Some(meta) = decoder.metadata().wave.as_ref().filter(|_| restore) {
        out.write_all(&meta.tail)?;
    } else if count * align(format) % 2 == 1 {
        out.write_all(&[0])?;
    }
    out.flush()?;
    Ok(patch.then(|| wave_header(info, Some(count), true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rf64_carries_pcm_length_past_four_gib() {
        let format = Format {
            rate: 44100,
            channels: 2,
            bits: 16,
        };
        let samples = (1 << 30) + 3;
        let info = Encoder::streaming(io::sink(), format, samples)
            .unwrap()
            .info();
        let data = wave_header(info, Some(samples), false);
        assert_eq!(&data[..4], b"RF64");
        assert_eq!(u64le(&data[20..]), 72 + 4 * samples);
        assert_eq!(u64le(&data[28..]), 4 * samples);
        assert_eq!(u64le(&data[36..]), samples);
        let parsed = Header::read(&mut data.as_slice(), false).unwrap();
        assert_eq!(parsed.samples, Some(samples));
        assert_eq!(parsed.tail, Some(0));
    }
}
