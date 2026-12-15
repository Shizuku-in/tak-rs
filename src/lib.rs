// SPDX-License-Identifier: MPL-2.0

//! Lossless TAK audio. Use [Encoder] and [Decoder] to stream PCM, or [encode]
//! and [decode] for complete buffers. Positions are per channel. PCM buffers
//! contain interleaved values for all channels.
//!
//! ```
//! use std::io::Cursor;
//! use tak::{Decoder, Encoder, Format};
//!
//! let format = Format { rate: 44100, channels: 2, bits: 16 };
//! let mut encoder = Encoder::new(Cursor::new(Vec::new()), format)?;
//! encoder.write_samples(&[10, -10, 20, -20])?;
//! let bytes = encoder.finish()?.into_inner();
//!
//! let mut decoder = Decoder::new(Cursor::new(bytes))?;
//! let mut pair = [0; 2];
//! assert_eq!(decoder.read_samples(&mut pair)?, 2);
//! assert_eq!(pair, [10, -10]);
//! assert_eq!(decoder.next_frame()?.unwrap(), [20, -20]);
//! assert!(decoder.next_frame()?.is_none());
//! # Ok::<(), tak::Error>(())
//! ```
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

/// Integer PCM format. All samples in the Rust API are signed and unscaled.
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
    /// Check the PCM representation. Encoding additionally requires 8–192 kHz.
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

/// Encode a nonempty PCM buffer as a standalone TAK file.
pub fn encode(audio: &Audio) -> Result<Vec<u8>> {
    let mut encoder = Encoder::new(Cursor::new(Vec::new()), audio.format())?;
    encoder.write_samples(&audio.samples)?;
    Ok(encoder.finish()?.into_inner())
}

/// Decode a standalone TAK file, checking stream and frame integrity.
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
