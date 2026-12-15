// SPDX-License-Identifier: MPL-2.0

use crate::{
    Error::InvalidData,
    Metadata, Result, StreamInfo,
    bits::Reader,
    container::{self, FrameHeader, INDEX_MASK, MAX_SAMPLES},
    frame,
    md5::Md5,
};
use std::io::{BufReader, Read};

/// A frame-at-a-time decoder with a reusable, interleaved PCM buffer.
pub struct Decoder<R> {
    input: BufReader<R>,
    info: StreamInfo,
    metadata: Metadata,
    samples: Vec<i32>,
    position: u64,
    offset: u64,
    done: bool,
    md5: Option<Md5>,
}

impl<R: Read> Decoder<R> {
    /// Read the TAK file header and check metadata CRCs.
    pub fn new(input: R) -> Result<Self> {
        let mut input = BufReader::new(input);
        let (info, metadata) = container::metadata(&mut input)?;
        Ok(Self {
            input,
            info,
            md5: metadata.md5.map(|_| Md5::new()),
            metadata,
            samples: Vec::with_capacity(info.frame_samples() * info.format.channels),
            position: 0,
            offset: 0,
            done: false,
        })
    }

    pub fn info(&self) -> StreamInfo {
        self.info
    }

    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Current sample position per channel.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Return one checked frame of interleaved, signed PCM. An error or the
    /// final frame ends iteration. Trailing tags are left in the reader.
    pub fn next_frame(&mut self) -> Result<Option<&[i32]>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let h = FrameHeader::read(&mut self.input, self.info)?;
        let index = self.position / self.info.frame_samples() as u64;
        if h.index != index as u32 & INDEX_MASK {
            return Err(InvalidData("unexpected frame number"));
        }
        let end = self.position + h.len as u64;
        if end > MAX_SAMPLES
            || self
                .info
                .total_samples
                .is_some_and(|n| end > n || h.last != (end == n))
        {
            return Err(InvalidData("sample count mismatch"));
        }
        self.samples.clear();
        let mut payload = Reader::new(&mut self.input);
        frame::decode(self.info, h.len, &mut payload, &mut self.samples)?;
        let bytes = h.bytes + payload.finish()?;
        if !self.info.format.in_range(&self.samples) {
            return Err(InvalidData("decoded PCM out of range"));
        }
        if h.last
            && self
                .metadata
                .last
                .is_some_and(|loc| loc != (self.offset, bytes as u32))
        {
            return Err(InvalidData("inconsistent last-frame locator"));
        }
        if let Some(md5) = &mut self.md5 {
            md5.update_pcm(&self.samples, self.info.format.bits);
            if h.last && self.md5.take().map(Md5::finish) != self.metadata.md5 {
                return Err(crate::Error::Md5Mismatch);
            }
        }
        self.offset += bytes;
        self.position = end;
        self.done = h.last;
        Ok(Some(&self.samples))
    }

    /// Recover the input, including any bytes buffered beyond the last frame.
    pub fn into_inner(self) -> BufReader<R> {
        self.input
    }
}
