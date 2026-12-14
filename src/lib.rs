// SPDX-License-Identifier: MPL-2.0

//! In-memory TAK audio codec for mono and stereo integer PCM.
#![forbid(unsafe_code)]
mod bits;
mod frame;
mod legacy;
mod predict;
mod residual;
use bits::{Reader, Writer};

pub type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audio {
    pub rate: u32,
    pub channels: usize,
    pub bits: u32,
    /// Interleaved, sign-extended, unscaled PCM.
    pub samples: Vec<i32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Info {
    codec: u32,
    rate: u32,
    channels: usize,
    bits: u32,
    count: u64,
    size: u32,
}

impl Info {
    fn validate(self) -> Result<Self> {
        if !matches!(self.channels, 1 | 2)
            || !matches!(self.bits, 16 | 24)
            || !(6000..=262144).contains(&self.rate)
        {
            return Err("expected mono or stereo 16/24-bit PCM at 6000..262144 Hz");
        }
        if self.count >= (1 << 35) {
            return Err("too many samples");
        }
        if self.size > 9 || self.frame_len() > 16384 {
            return Err("invalid frame size");
        }
        Ok(self)
    }

    fn frame_len(self) -> usize {
        match self.size {
            0..=3 => self.rate as usize * [3, 4, 6, 8][self.size as usize] / 32,
            _ => [4096, 8192, 16384, 512, 1024, 2048][self.size as usize - 4],
        }
    }

    fn write(self, w: &mut Writer) {
        w.put(self.codec, 6);
        w.put(0, 4);
        w.put(self.size, 4);
        w.put(self.count as u32, 24);
        w.put((self.count >> 24) as u32, 11);
        w.put(0, 3);
        w.put(self.rate - 6000, 18);
        w.put(self.bits - 8, 5);
        w.put(self.channels as u32 - 1, 4);
        w.put(0, 1);
    }

    fn read(r: &mut Reader) -> Result<Self> {
        let codec = r.get(6)?;
        if !matches!(codec, 0 | 2) {
            return Err("unsupported TAK codec");
        }
        r.get(4)?;
        let size = r.get(4)?;
        let count = u64::from(r.get(24)?) | (u64::from(r.get(11)?) << 24);
        if r.get(3)? != 0 {
            return Err("unsupported sample type");
        }
        let rate = r.get(18)? + 6000;
        let bits = r.get(5)? + 8;
        let channels = r.get(4)? as usize + 1;
        if r.get(1)? != 0 {
            if r.get(5)? + 1 != bits {
                return Err("unsupported valid bit depth");
            }
            if r.get(1)? != 0 {
                for _ in 0..channels {
                    r.get(6)?;
                }
            }
        }
        Self {
            codec,
            rate,
            bits,
            channels,
            count,
            size,
        }
        .validate()
    }
}

/// Encode a nonempty PCM buffer as a standalone TAK file.
pub fn encode(audio: &Audio) -> Result<Vec<u8>> {
    let Audio {
        rate,
        bits,
        channels,
        ref samples,
    } = *audio;
    if samples.is_empty() || channels == 0 || !samples.len().is_multiple_of(channels) {
        return Err("empty or incomplete PCM");
    }
    let info = Info {
        codec: 2,
        rate,
        channels,
        bits,
        count: (samples.len() / channels) as u64,
        size: if rate < 44100 { 0 } else { 4 },
    }
    .validate()?;
    let limit = 1 << (bits - 1);
    if samples.iter().any(|s| !(-limit..limit).contains(s)) {
        return Err("sample out of range");
    }

    let mut out = b"tBaK\x01\x0d\0\0".to_vec();
    let mut stream = Writer::default();
    info.write(&mut stream);
    stream.finish(&mut out);
    // Reserve a fixed-size last-frame locator before the metadata terminator.
    out.extend_from_slice(&[7, 11, 0, 0]);
    let locator = out.len();
    out.resize(locator + 11 + 4, 0);
    let start = out.len();
    let chunks = samples.chunks(info.frame_len() * channels);
    let frames = chunks.len();
    for (i, chunk) in chunks.enumerate() {
        let last = i + 1 == frames;
        let offset = out.len() - start;
        let mut h = Writer::default();
        h.put(0xa0ff, 16);
        h.put(2 + u32::from(last), 3);
        h.put(i as u32, 21);
        if last {
            h.put((chunk.len() / channels - 1) as u32, 16);
        }
        info.write(&mut h);
        h.put(0, 6);
        h.finish(&mut out);
        frame::encode(info, chunk).finish(&mut out);
        if last {
            let mut w = Writer::default();
            w.put(offset as u32, 32);
            w.put(((offset as u64) >> 32) as u32, 8);
            w.put((out.len() - start - offset) as u32, 24);
            let mut block = Vec::new();
            w.finish(&mut block);
            out[locator..locator + 11].copy_from_slice(&block);
        }
    }
    Ok(out)
}

fn metadata(mut data: &[u8]) -> Result<(Info, &[u8])> {
    data = data.strip_prefix(b"tBaK").ok_or("missing TAK signature")?;
    let mut info = None;
    loop {
        let (header, rest) = data.split_at_checked(4).ok_or("missing metadata block")?;
        let size = u32::from_le_bytes(header.try_into().unwrap()) as usize >> 8;
        let (payload, next) = rest.split_at_checked(size).ok_or("truncated metadata")?;
        match header[0] & 127 {
            0 => return Ok((info.ok_or("missing stream info")?, next)),
            1 => {
                let mut r = Reader::new(payload);
                info = Some(Info::read(&mut r)?);
                if !r.finish()?.is_empty() {
                    return Err("unexpected stream info length");
                }
            }
            _ => {}
        }
        data = next;
    }
}

/// Decode a standalone TAK file, checking stream info and frame CRCs.
pub fn decode(data: &[u8]) -> Result<Audio> {
    let (info, mut data) = metadata(data)?;
    let mut samples = Vec::new();
    let mut index = 0;
    loop {
        let mut h = Reader::new(data);
        if h.get(16)? != 0xa0ff {
            return Err("missing frame sync");
        }
        let flags = h.get(3)?;
        if flags & 4 != 0 {
            return Err("unsupported frame metadata");
        }
        if h.get(21)? != index {
            return Err("unexpected frame number");
        }
        index = (index + 1) & 0x1fffff;
        let last = flags & 1 != 0;
        let len = if last {
            h.get(16)? as usize + 1
        } else {
            info.frame_len()
        };
        if len > info.frame_len() {
            return Err("invalid final frame length");
        }
        if flags & 2 != 0 {
            let mut repeated = Info::read(&mut h)?;
            // Streaming encoders can finalize the sample count in metadata only.
            if repeated.count == 0 {
                repeated.count = info.count;
            }
            if repeated != info {
                return Err("inconsistent stream info");
            }
            if h.get(6)? & 1 != 0 {
                h.get(25)?;
            }
        }
        let mut payload = Reader::new(h.finish()?);
        frame::decode(info, len, &mut payload, &mut samples)?;
        data = payload.finish()?;
        let count = (samples.len() / info.channels) as u64;
        if info.count != 0 && (count > info.count || (last && count != info.count)) {
            return Err("sample count mismatch");
        }
        if last {
            break;
        }
    }
    Ok(Audio {
        rate: info.rate,
        channels: info.channels,
        bits: info.bits,
        samples,
    })
}
