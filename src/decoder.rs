// SPDX-License-Identifier: MPL-2.0

use crate::{
    Error::{InvalidData, InvalidInput},
    Metadata, Result, StreamInfo,
    bits::Reader,
    container::{self, FrameHeader, INDEX_MASK, MAX_SAMPLES},
    frame,
    md5::Md5,
};
use std::io::{BufReader, Read, Seek, SeekFrom};

enum State {
    Ready,
    End,
    Failed,
}

/// A frame-at-a-time decoder with a reusable, interleaved PCM buffer.
pub struct Decoder<R> {
    input: BufReader<R>,
    info: StreamInfo,
    metadata: Metadata,
    samples: Vec<i32>,
    scratch: frame::Scratch,
    index: crate::seek::Index,
    position: u64,
    offset: u64,
    state: State,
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
            scratch: frame::Scratch::default(),
            index: crate::seek::Index::default(),
            position: 0,
            offset: 0,
            state: State::Ready,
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
        if !matches!(self.state, State::Ready) {
            return Ok(None);
        }
        self.state = State::Failed;
        let h = FrameHeader::read(&mut self.input, self.info)?;
        let frame_size = self.info.frame_samples() as u64;
        let index = self.position / frame_size;
        let skip = (self.position % frame_size) as usize;
        if h.index != index as u32 & INDEX_MASK {
            return Err(InvalidData("unexpected frame number"));
        }
        let end = index * frame_size + h.len as u64;
        if end > MAX_SAMPLES
            || self
                .info
                .total_samples
                .is_some_and(|n| end > n || h.last != (end == n))
        {
            return Err(InvalidData("sample count mismatch"));
        }
        let mut payload = Reader::new(&mut self.input);
        self.scratch
            .decode(self.info, h.len, &mut payload, &mut self.samples)?;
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
        if self.metadata.table.is_none() {
            self.index.record(index, self.offset);
        }
        self.offset += bytes;
        self.position = end;
        self.state = if h.last { State::End } else { State::Ready };
        Ok(Some(&self.samples[skip * self.info.format.channels..]))
    }

    /// Recover the input, including any bytes buffered beyond the last frame.
    pub fn into_inner(self) -> BufReader<R> {
        self.input
    }
}

impl<R: Read + Seek> Decoder<R> {
    /// Read trailing APEv2 metadata without changing the current audio position.
    pub fn read_tags(&mut self) -> Result<Option<crate::ApeTag>> {
        crate::ApeTag::read(&mut self.input)
    }

    /// Seek to an exact sample per channel. The next frame starts at that
    /// sample. Seeking to zero restarts MD5 verification. Other seeks check
    /// frame CRCs only, since some of the audio may have been skipped.
    pub fn seek(&mut self, sample: u64) -> Result<()> {
        if matches!(self.state, State::Failed) {
            return Err(InvalidInput("decoder has failed"));
        }
        if sample > self.info.total_samples.unwrap_or(MAX_SAMPLES) {
            return Err(InvalidInput("sample position past end"));
        }
        if sample == self.position {
            return Ok(());
        }
        let previous = self.input.stream_position()?;
        let start = previous
            .checked_sub(self.offset)
            .ok_or(InvalidData("invalid stream position"))?;
        let size = self.info.frame_samples() as u64;
        // A boundary may be EOF even when the stream did not declare its length.
        let possible_end = self.info.total_samples.is_none_or(|n| n == sample);
        let index = sample.saturating_sub(u64::from(possible_end)) / size;
        let result = crate::seek::locate(
            &mut self.input,
            self.info,
            &self.metadata,
            &mut self.index,
            start,
            index,
        )
        .and_then(|offset| {
            self.input.seek(SeekFrom::Start(offset))?;
            let h = FrameHeader::read(&mut self.input, self.info)?;
            if h.index != index as u32 & INDEX_MASK {
                return Err(InvalidData("unexpected frame number"));
            }
            let end = index * size + h.len as u64;
            if sample > end {
                return Err(InvalidInput("sample position past end"));
            }
            self.input.seek_relative(-(h.bytes as i64))?;
            Ok((offset, end))
        });
        let (offset, end) = match result {
            Ok(found) => found,
            Err(e) => {
                self.input.seek(SeekFrom::Start(previous))?;
                return Err(e);
            }
        };
        self.offset = offset - start;
        self.position = sample;
        self.md5 = self
            .metadata
            .md5
            .filter(|_| sample == 0)
            .map(|_| Md5::new());
        self.state = State::Ready;
        if sample == end {
            self.position = index * size;
            self.next_frame()?;
        }
        Ok(())
    }
}
