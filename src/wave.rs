// SPDX-License-Identifier: MPL-2.0

use tak::{Audio, Result};
pub(crate) fn read_wave(data: &[u8]) -> Result<Audio> {
    if !data.starts_with(b"RIFF") || data.get(8..12) != Some(b"WAVE") {
        return Err("expected RIFF/WAVE");
    }
    let size = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    let mut chunks = data[8..].get(4..size).ok_or("invalid RIFF size")?;
    let mut format = None;
    while !chunks.is_empty() {
        let (header, rest) = chunks.split_at_checked(8).ok_or("incomplete WAV header")?;
        let len = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        let (payload, tail) = rest.split_at_checked(len).ok_or("truncated WAV chunk")?;
        match &header[..4] {
            b"fmt " => {
                if len < 16 || !payload.starts_with(&[1, 0]) {
                    return Err("expected integer PCM WAV");
                }
                let channels = u16::from_le_bytes(payload[2..4].try_into().unwrap()) as usize;
                let rate = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                let bits = u16::from_le_bytes(payload[14..16].try_into().unwrap()) as u32;
                if !matches!(bits, 16 | 24)
                    || !matches!(channels, 1 | 2)
                    || u16::from_le_bytes([payload[12], payload[13]]) as usize
                        != channels * bits as usize / 8
                {
                    return Err("expected 16/24-bit mono or stereo PCM");
                }
                format = Some((channels, rate, bits));
            }
            b"data" => {
                let (channels, rate, bits) = format.ok_or("missing WAV format")?;
                let width = bits as usize / 8;
                if !len.is_multiple_of(width * channels) {
                    return Err("partial PCM sample");
                }
                let samples = payload
                    .chunks_exact(width)
                    .map(|bytes| {
                        let mut word = [0; 4];
                        word[4 - width..].copy_from_slice(bytes);
                        i32::from_le_bytes(word) >> (32 - bits)
                    })
                    .collect();
                return Ok(Audio {
                    channels,
                    rate,
                    bits,
                    samples,
                });
            }
            _ => {}
        }
        chunks = tail.get(len % 2..).ok_or("missing WAV padding")?;
    }
    Err("missing WAV data")
}

pub(crate) fn write_wave(audio: Audio) -> Result<Vec<u8>> {
    let width = audio.bits as usize / 8;
    let align = (width * audio.channels) as u16;
    let len = audio
        .samples
        .len()
        .checked_mul(width)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or("WAV too large")?;
    let size = 36u32
        .checked_add(len)
        .and_then(|n| n.checked_add(len % 2))
        .ok_or("WAV too large")?;
    let mut out = b"RIFF".to_vec();
    out.extend(size.to_le_bytes());
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0");
    out.extend((audio.channels as u16).to_le_bytes());
    out.extend(audio.rate.to_le_bytes());
    out.extend((audio.rate * u32::from(align)).to_le_bytes());
    out.extend(align.to_le_bytes());
    out.extend((audio.bits as u16).to_le_bytes());
    out.extend(b"data");
    out.extend(len.to_le_bytes());
    for sample in audio.samples {
        out.extend(&sample.to_le_bytes()[..width]);
    }
    if len % 2 == 1 {
        out.push(0);
    }
    Ok(out)
}
