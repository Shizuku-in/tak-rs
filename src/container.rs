// SPDX-License-Identifier: MPL-2.0

use crate::{
    Compression,
    Error::{CrcMismatch, InvalidData, InvalidInput, Unsupported},
    Format, MAX_CHANNELS, Result,
    bits::{Reader, Writer, crc24},
};
use std::io::{self, BufReader, Read};

pub(crate) const MAX_SAMPLES: u64 = (1 << 35) - 1;
pub(crate) const INDEX_MASK: u32 = (1 << 21) - 1;

/// Significant bits and speaker assignments for interleaved PCM.
///
/// Speaker IDs are one-based WAV mask bit positions in channel order. Zero denotes an unspecified or unused channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmLayout {
    /// Significant bits within the PCM storage width. Encoding requires `1..=format.bits`.
    pub valid_bits: u32,
    /// Speaker IDs in interleaving order. Use IDs up to 63 and zero-fill unused slots.
    pub speakers: [u8; MAX_CHANNELS],
}

impl PcmLayout {
    /// Convert a WAV channel mask to ascending speaker IDs.
    ///
    /// ```
    /// use tak::PcmLayout;
    ///
    /// let layout = PcmLayout::from_mask(24, 0x60f)?;
    /// assert_eq!(layout.speakers, [1, 2, 3, 4, 10, 11]);
    /// assert_eq!(layout.channel_mask(), Some(0x60f));
    /// # Ok::<(), tak::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`InvalidInput`] if the mask names more than six speakers. [`Encoder`](crate::Encoder) checks the layout against the actual PCM format.
    pub fn from_mask(valid_bits: u32, mut mask: u32) -> Result<Self> {
        if mask.count_ones() > MAX_CHANNELS as u32 {
            return Err(InvalidInput("too many speakers"));
        }
        let mut speakers = [0; MAX_CHANNELS];
        for id in &mut speakers {
            if mask == 0 {
                break;
            }
            *id = mask.trailing_zeros() as u8 + 1;
            mask &= mask - 1;
        }
        Ok(Self {
            valid_bits,
            speakers,
        })
    }

    /// WAV mask if the speaker order is representable without reordering PCM.
    pub fn channel_mask(self) -> Option<u32> {
        let mut mask = 0;
        let mut previous = 0;
        for id in self.speakers {
            if id != 0 {
                if id <= previous || id > 32 {
                    return None;
                }
                mask |= 1 << (id - 1);
                previous = id;
            } else {
                previous = u8::MAX;
            }
        }
        Some(mask)
    }
}

/// Coding parameters shared by all frames in a TAK stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfo {
    /// TAK codec ID. The decoder supports 0, 2 and 4.
    pub codec: u32,
    /// Decoded PCM format.
    pub format: Format,
    /// Optional bit-depth and speaker assignments.
    pub layout: Option<PcmLayout>,
    /// Samples per channel. Some streaming inputs omit this value.
    pub total_samples: Option<u64>,
    size: u32,
}

impl StreamInfo {
    pub(crate) fn new(
        format: Format,
        layout: Option<PcmLayout>,
        total_samples: Option<u64>,
        level: Compression,
        legacy: bool,
    ) -> Result<Self> {
        // Older files may use a wider range, including their embedded WAV.
        if !(8000..=192000).contains(&format.rate) {
            return Err(Unsupported("expected a sample rate of 8000..192000 Hz"));
        }
        format.validate()?;
        if legacy && (format.rate > 96000 || format.channels > 2) {
            return Err(Unsupported(
                "TAK 1.x requires mono or stereo at 8000..96000 Hz",
            ));
        }
        if legacy && layout.is_some() {
            return Err(Unsupported("extended PCM layouts require TAK 2.x"));
        }
        if let Some(layout) = layout
            && (!(1..=format.bits).contains(&layout.valid_bits)
                || layout.speakers.iter().any(|&id| id > 63)
                || layout.speakers[format.channels..].iter().any(|&id| id != 0))
        {
            return Err(InvalidInput("invalid PCM layout"));
        }
        if total_samples.is_some_and(|n| !(1..=MAX_SAMPLES).contains(&n)) {
            return Err(InvalidInput("invalid sample count"));
        }
        Ok(Self {
            codec: if legacy {
                0
            } else if format.channels > 2 {
                4
            } else {
                2
            },
            format,
            layout,
            total_samples,
            size: match level {
                Compression::High if format.rate <= 131072 => 1,
                Compression::High => 6,
                _ if format.rate < 44100 => 0,
                _ => 4,
            },
        })
    }

    /// Samples per channel in a full frame. The final frame may be shorter.
    pub fn frame_samples(self) -> usize {
        match self.size {
            0..=3 => self.format.rate as usize * [3, 4, 6, 8][self.size as usize] / 32,
            _ => [4096, 8192, 16384, 512, 1024, 2048][self.size as usize - 4],
        }
    }

    pub(crate) fn write(self, w: &mut Writer) {
        let count = self.total_samples.unwrap_or(0);
        w.put(self.codec, 6);
        w.put(0, 4);
        w.put(self.size, 4);
        w.put(count as u32, 24);
        w.put((count >> 24) as u32, 11);
        w.put(0, 3);
        w.put(self.format.rate - 6000, 18);
        w.put(self.format.bits - 8, 5);
        w.put(self.format.channels as u32 - 1, 4);
        w.put(u32::from(self.layout.is_some()), 1);
        if let Some(layout) = self.layout {
            w.put(layout.valid_bits - 1, 5);
            let assigned = layout.speakers.iter().any(|&s| s != 0);
            w.put(u32::from(assigned), 1);
            if assigned {
                for &s in &layout.speakers[..self.format.channels] {
                    w.put(u32::from(s), 6);
                }
            }
        }
    }

    fn read(r: &mut Reader<impl Read>) -> Result<Self> {
        let codec = r.get(6)?;
        if !matches!(codec, 0 | 2 | 4) {
            return Err(Unsupported("unsupported TAK codec"));
        }
        r.get(4)?;
        let size = r.get(4)?;
        let count = u64::from(r.get(24)?) | (u64::from(r.get(11)?) << 24);
        if r.get(3)? != 0 {
            return Err(Unsupported("unsupported sample type"));
        }
        let rate = r.get(18)? + 6000;
        let bits = r.get(5)? + 8;
        let channels = r.get(4)? as usize + 1;
        if codec != 4 && channels > 2 {
            return Err(InvalidData("too many channels for TAK codec"));
        }
        let format = Format {
            rate,
            bits,
            channels,
        };
        format.validate()?;
        let layout = if r.get(1)? != 0 {
            let valid_bits = r.get(5)? + 1;
            if valid_bits > bits {
                return Err(InvalidData("invalid PCM bit depth"));
            }
            let mut speakers = [0; MAX_CHANNELS];
            if r.get(1)? != 0 {
                for id in &mut speakers[..channels] {
                    *id = r.get(6)? as u8;
                }
            }
            Some(PcmLayout {
                valid_bits,
                speakers,
            })
        } else {
            None
        };
        let info = Self {
            codec,
            format,
            layout,
            total_samples: (count != 0).then_some(count),
            size,
        };
        if size > 9 || info.frame_samples() > 16384 {
            return Err(InvalidData("invalid frame size"));
        }
        Ok(info)
    }
}

/// Bytes surrounding the PCM data in the original WAV file.
///
/// [`EncoderConfig::wave`](crate::EncoderConfig::wave) stores these bytes verbatim. The caller is responsible for matching the WAV header to the encoded PCM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveMetadata {
    /// All bytes before the first PCM sample.
    pub head: Vec<u8>,
    /// Bytes following the PCM data, including padding.
    pub tail: Vec<u8>,
}

impl WaveMetadata {
    /// Maximum combined header and trailer size accepted by the encoder.
    pub const MAX_SIZE: usize = 1 << 20;

    fn read(data: &[u8]) -> Result<Self> {
        if data.len() < 6 {
            return Err(InvalidData("short WAV metadata"));
        }
        let head = u32::from_le_bytes([data[0], data[1], data[2], 0]) as usize;
        let tail = u32::from_le_bytes([data[3], data[4], data[5], 0]) as usize;
        if head + tail != data.len() - 6 {
            return Err(InvalidData("invalid WAV metadata sizes"));
        }
        Ok(Self {
            head: data[6..6 + head].to_vec(),
            tail: data[6 + head..].to_vec(),
        })
    }

    pub(crate) fn write(&self, out: &mut Vec<u8>) -> Result<()> {
        let len = self.head.len() + self.tail.len();
        if len > Self::MAX_SIZE {
            return Err(InvalidInput("WAV metadata exceeds 1 MiB"));
        }
        out.push(3);
        out.extend_from_slice(&((len + 9) as u32).to_le_bytes()[..3]);
        let start = out.len();
        for n in [self.head.len(), self.tail.len()] {
            out.extend_from_slice(&(n as u32).to_le_bytes()[..3]);
        }
        out.extend_from_slice(&self.head);
        out.extend_from_slice(&self.tail);
        out.extend(crc24(&out[start..]));
        Ok(())
    }
}

/// Optional data stored before the first audio frame.
///
/// For trailing `APEv2` fields, use [`Decoder::read_tags`](crate::Decoder::read_tags).
#[derive(Debug, Default)]
pub struct Metadata {
    /// Original encoder version as major, minor, patch.
    pub encoder_version: Option<[u8; 3]>,
    /// Digest of interleaved little-endian PCM as stored in a WAV file.
    pub md5: Option<[u8; 16]>,
    /// Original WAV header and trailer, if preserved.
    pub wave: Option<WaveMetadata>,
    pub(crate) last: Option<(u64, u32)>,
    pub(crate) table: Option<SeekTable>,
}

impl Metadata {
    /// Legacy seek points as a frame interval and offsets relative to the first frame.
    /// Entry zero points to the frame one interval after frame zero.
    /// Recovering a damaged frame discards the table.
    pub fn seek_table(&self) -> Option<(u64, &[u64])> {
        self.table
            .as_ref()
            .map(|t| (t.stride, t.offsets.as_slice()))
    }
}

#[derive(Debug)]
pub(crate) struct SeekTable {
    pub stride: u64,
    pub offsets: Vec<u64>,
}

impl SeekTable {
    pub fn write(&self, out: &mut Vec<u8>) {
        let count = self.offsets.len() as u32;
        out.push(2);
        out.extend_from_slice(&(7 + count * 5).to_le_bytes()[..3]);
        let start = out.len();
        out.extend((count | ((self.stride as u32 - 1) << 21)).to_le_bytes());
        for offset in &self.offsets {
            out.extend_from_slice(&offset.to_le_bytes()[..5]);
        }
        out.extend(crc24(&out[start..]));
    }

    fn read(data: &[u8]) -> Result<Self> {
        let Some((header, entries)) = data.split_first_chunk::<4>() else {
            return Err(InvalidData("short seek table"));
        };
        let header = u32::from_le_bytes(*header);
        let count = (header & INDEX_MASK) as usize;
        if entries.len() != count * 5 {
            return Err(InvalidData("invalid seek table length"));
        }
        // Frame zero is implicit. Each entry is a 40-bit offset from it.
        let mut offsets = Vec::with_capacity(count);
        for &[a, b, c, d, e] in entries.as_chunks::<5>().0 {
            let offset = u64::from_le_bytes([a, b, c, d, e, 0, 0, 0]);
            if offset <= offsets.last().copied().unwrap_or(0) {
                return Err(InvalidData("unordered seek table"));
            }
            offsets.push(offset);
        }
        Ok(Self {
            stride: u64::from(header >> 21) + 1,
            offsets,
        })
    }
}

// Preserve only fully checked blocks if a later one is damaged.
#[derive(Default)]
pub(crate) struct FileHeader {
    pub info: Option<StreamInfo>,
    pub metadata: Metadata,
}

pub(crate) fn metadata(
    input: &mut BufReader<impl Read>,
    file: &mut FileHeader,
) -> Result<StreamInfo> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    if &header != b"tBaK" {
        return Err(InvalidData("missing TAK signature"));
    }
    let meta = &mut file.metadata;
    loop {
        input.read_exact(&mut header)?;
        let size = u32::from_le_bytes(header) as usize >> 8;
        let id = header[0] & 127;
        match id {
            0 if size == 0 => return file.info.ok_or(InvalidData("missing stream info")),
            0 => return Err(InvalidData("invalid metadata terminator")),
            1 => {
                if file.info.is_some() {
                    return Err(InvalidData("duplicate stream info"));
                }
                let mut r = Reader::new(input);
                let info = StreamInfo::read(&mut r)?;
                if r.finish()? != size as u64 {
                    return Err(InvalidData("unexpected stream info length"));
                }
                file.info = Some(info);
            }
            2..=4 | 6 | 7 => {
                if size < 3 {
                    return Err(InvalidData("short metadata block"));
                }
                let mut block = vec![0; size];
                input.read_exact(&mut block)?;
                let (data, crc) = block.split_at(size - 3);
                if crc24(data) != crc {
                    return Err(CrcMismatch);
                }
                match (id, data) {
                    (2, _) => meta.table = Some(SeekTable::read(data)?),
                    (3, _) => meta.wave = Some(WaveMetadata::read(data)?),
                    (4, &[patch, minor, major, ..]) => {
                        meta.encoder_version = Some([major, minor, patch])
                    }
                    (6, _) => {
                        meta.md5 = Some(
                            data.try_into()
                                .map_err(|_| InvalidData("invalid MD5 length"))?,
                        )
                    }
                    (7, _) if data.len() == 8 => {
                        let packed = u64::from_le_bytes(data.try_into().unwrap());
                        meta.last = Some((packed & ((1 << 40) - 1), (packed >> 40) as u32));
                    }
                    _ => return Err(InvalidData("invalid metadata length")),
                }
            }
            _ => {
                if io::copy(&mut input.take(size as u64), &mut io::sink())? != size as u64 {
                    return Err(InvalidData("truncated metadata"));
                }
            }
        }
    }
}

pub(crate) struct FrameHeader {
    pub index: u32,
    pub last: bool,
    pub len: usize,
    pub bytes: u64,
}

impl FrameHeader {
    pub fn read(input: &mut BufReader<impl Read>, info: StreamInfo) -> Result<Self> {
        Self::parse(input, Some(info)).map(|(h, _)| h)
    }

    pub fn parse(
        input: &mut BufReader<impl Read>,
        known: Option<StreamInfo>,
    ) -> Result<(Self, StreamInfo)> {
        let mut h = Reader::new(input);
        if h.get(16)? != 0xa0ff {
            return Err(InvalidData("missing frame sync"));
        }
        let flags = h.get(3)?;
        if flags & 4 != 0 {
            return Err(Unsupported("unsupported frame metadata"));
        }
        let index = h.get(21)?;
        let last = flags & 1 != 0;
        let len = if last {
            Some(h.get(16)? as usize + 1)
        } else {
            None
        };
        let info = if flags & 2 != 0 {
            let mut repeated = StreamInfo::read(&mut h)?;
            // Streaming encoders can finalize the sample count in metadata only.
            if let Some(info) = known {
                repeated.total_samples = repeated.total_samples.or(info.total_samples);
                if repeated != info {
                    return Err(InvalidData("inconsistent stream info"));
                }
            }
            if h.get(6)? & 1 != 0 {
                h.get(25)?;
            }
            repeated
        } else {
            known.ok_or(InvalidData("missing frame stream info"))?
        };
        let len = len.unwrap_or_else(|| info.frame_samples());
        if len > info.frame_samples() {
            return Err(InvalidData("invalid final frame length"));
        }
        Ok((
            Self {
                index,
                last,
                len,
                bytes: h.finish()?,
            },
            info,
        ))
    }
}
