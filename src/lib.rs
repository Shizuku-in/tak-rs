// SPDX-License-Identifier: MPL-2.0

//! Encode and decode lossless TAK audio.
//!
//! Use [`encode`] and [`decode`] for recordings that fit in memory. Use [`Encoder`] and [`Decoder`] to stream larger files or work with metadata.
//!
//! # In-memory round trip
//!
//! ```
//! use tak::{Audio, decode, encode};
//!
//! let audio = Audio {
//!     rate: 44_100,
//!     channels: 2,
//!     bits: 16,
//!     samples: vec![10, -10, 20, -20],
//! };
//! let bytes = encode(&audio)?;
//! assert_eq!(decode(&bytes)?, audio);
//! # Ok::<(), tak::Error>(())
//! ```
//!
//! # PCM and positions
//!
//! Samples are signed, unscaled `i32` values at 8, 16 or 24 bits. Stereo buffers alternate left and right. The four values above represent **two samples per channel**.
//!
//! [`Decoder::seek`] and [`StreamInfo::total_samples`] count samples per channel. [`Decoder::read_samples`] returns the number of interleaved values written.
//!
//! # Encoding formats
//!
//! | Format | Codec ID | Channels | Sample rate |
//! | --- | --- | --- | --- |
//! | TAK 2.x (default) | 2 | 1–2 | 8–192 kHz |
//! | TAK 2.x multichannel | 4 | 3–6 | 8–192 kHz |
//! | [TAK 1.x](EncoderConfig::legacy) | 0 | 1–2 | 8–96 kHz |
//!
//! # Guides
//!
//! - [Configure compression and parallel encoding](EncoderConfig)
//! - [Stream audio without seeking](Encoder::streaming)
//! - [Convert a WAV channel mask](PcmLayout::from_mask)
//! - [Read a clip at an exact sample position](Decoder::seek)
//! - [Recover damaged audio](Decoder::new_recovering)
//! - [Write `APEv2` tags](ApeTag) and [locate CUE tracks](cue_tracks)
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod ape;
mod bits;
mod container;
mod cue;
mod decoder;
mod encoder;
mod error;
mod frame;
mod legacy;
mod md5;
mod parallel;
mod predict;
mod residual;
mod seek;
mod stereo;

pub use ape::{ApeItem, ApeTag, ApeValue};
pub use container::{Metadata, PcmLayout, StreamInfo, WaveMetadata};
pub use cue::{CueTrack, cue_tracks};
pub use decoder::{Decoder, Frame};
pub use encoder::{Compression, Encoder, EncoderConfig};
pub use error::{Error, Result};
use std::io::Cursor;

const MAX_CHANNELS: usize = 6;

/// Integer PCM format shared by all channels.
///
/// Supply signed values in the range `-128..=127` for 8-bit PCM, `-32768..=32767` for 16-bit PCM or `-8388608..=8388607` for 24-bit PCM. Convert unsigned 8-bit WAV bytes with `i32::from(byte) - 128`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    /// Samples per second per channel.
    pub rate: u32,
    /// Number of interleaved channels, from 1 to 6.
    pub channels: usize,
    /// Storage width of each sample, 8, 16 or 24 bits.
    pub bits: u32,
}

impl Format {
    /// Check whether the decoder can represent this PCM format.
    ///
    /// Older files can use rates outside the [encoder's limits](crate#encoding-formats).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] for rates outside 6,000–262,144 Hz, channel counts outside 1–6 or bit depths other than 8, 16 or 24.
    pub fn validate(self) -> Result<()> {
        if !(6000..=262144).contains(&self.rate) {
            return Err(Error::Unsupported("unsupported sample rate"));
        }
        if !(1..=MAX_CHANNELS).contains(&self.channels) || !matches!(self.bits, 8 | 16 | 24) {
            return Err(Error::Unsupported(
                "expected 1 to 6 channels of 8/16/24-bit PCM",
            ));
        }
        Ok(())
    }

    fn in_range(self, samples: &[i32]) -> bool {
        let limit = 1 << (self.bits - 1);
        samples.iter().all(|s| (-limit..limit).contains(s))
    }
}

/// A complete PCM recording in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audio {
    /// Sample rate in Hz.
    pub rate: u32,
    /// Number of interleaved channels.
    pub channels: usize,
    /// Storage width in bits per sample.
    pub bits: u32,
    /// Interleaved, sign-extended, unscaled PCM.
    pub samples: Vec<i32>,
}

impl Audio {
    /// PCM format without the sample buffer.
    pub fn format(&self) -> Format {
        Format {
            rate: self.rate,
            channels: self.channels,
            bits: self.bits,
        }
    }
}

/// Encode a complete [`Audio`] buffer as a TAK 2.x file with an audio MD5.
///
/// Uses [`Compression::Balanced`] on one thread. For other settings, pass an [`EncoderConfig`] to [`Encoder::new`].
///
/// # Errors
///
/// Returns [`Error::Unsupported`] for unsupported formats or [`Error::InvalidInput`] for empty, out-of-range or incomplete interleaved PCM, or a recording longer than `2^35 - 1` samples per channel.
pub fn encode(audio: &Audio) -> Result<Vec<u8>> {
    let mut encoder = Encoder::new(Cursor::new(Vec::new()), audio.format())?;
    encoder.write_samples(&audio.samples)?;
    Ok(encoder.finish()?.into_inner())
}

/// Decode a complete TAK file into memory, checking frame CRCs and any stored audio MD5.
///
/// [`Audio`] contains the PCM and its format. Use [`Decoder`] to access the original WAV metadata, speaker layout or trailing tags.
///
/// # Errors
///
/// Returns the first header, frame or checksum error. Truncated input can produce [`Error::Io`] with [`std::io::ErrorKind::UnexpectedEof`].
pub fn decode(data: &[u8]) -> Result<Audio> {
    let mut decoder = Decoder::new(data)?;
    let Format {
        rate,
        channels,
        bits,
    } = decoder.info().format;
    let mut samples = Vec::new();
    while let Some(frame) = decoder.next_frame()? {
        samples.extend_from_slice(frame);
    }
    Ok(Audio {
        rate,
        channels,
        bits,
        samples,
    })
}
