// SPDX-License-Identifier: MPL-2.0

use crate::{
    Error::{self, InvalidData, InvalidInput},
    Metadata, Result, StreamInfo,
    bits::Reader,
    container::{self, FrameHeader, INDEX_MASK, MAX_SAMPLES},
    frame,
    md5::Md5,
};
use std::{
    io::{self, BufReader, Read, Seek, SeekFrom},
    ops::Range,
};

/// A checked frame or a gap found by [`Decoder::next_frame_or_gap`].
#[derive(Debug)]
pub enum Frame<'a> {
    /// Interleaved, signed PCM.
    Samples(&'a [i32]),
    /// Missing samples per channel. An empty range indicates skipped junk bytes.
    Gap {
        /// Half-open range in the original stream.
        samples: Range<u64>,
        /// The first decoding error in this gap.
        error: Error,
    },
}

enum State {
    Ready,
    End,
    Failed,
}

/// A streaming decoder with a reusable, interleaved PCM buffer.
///
/// [`new`](Self::new) accepts any [`Read`] source. Borrow audio with [`next_frame`](Self::next_frame) or fill a caller-owned buffer with [`read_samples`](Self::read_samples). [Seeking](Self::seek), [tag access](Self::read_tags) and [recovery](Self::new_recovering) also require [`Seek`].
///
/// Reading through the final frame verifies the audio MD5 when available. Stopping early checks only the frames read so far.
pub struct Decoder<R> {
    input: BufReader<R>,
    info: StreamInfo,
    metadata: Metadata,
    samples: Vec<i32>,
    scratch: frame::Scratch,
    index: crate::seek::Index,
    // The input is at the next frame. A buffered suffix is still unread by the caller.
    position: u64,
    unread: usize,
    offset: u64,
    state: State,
    md5: Option<Md5>,
}

impl<R: Read> Decoder<R> {
    /// Read the TAK file header and check metadata CRCs.
    ///
    /// # Errors
    ///
    /// Fails on malformed or unsupported stream information, a bad metadata CRC or an input error. For a damaged file, try [`new_recovering`](Self::new_recovering).
    pub fn new(input: R) -> Result<Self> {
        let mut input = BufReader::new(input);
        let mut header = container::FileHeader::default();
        let info = container::metadata(&mut input, &mut header)?;
        Ok(Self::from_header(input, info, header.metadata))
    }

    fn from_header(input: BufReader<R>, info: StreamInfo, metadata: Metadata) -> Self {
        Self {
            input,
            info,
            md5: metadata.md5.map(|_| Md5::new()),
            metadata,
            samples: Vec::with_capacity(info.frame_samples() * info.format.channels),
            scratch: frame::Scratch::default(),
            index: crate::seek::Index::default(),
            position: 0,
            unread: 0,
            offset: 0,
            state: State::Ready,
        }
    }

    /// Coding parameters read from the file header.
    pub fn info(&self) -> StreamInfo {
        self.info
    }

    /// Header metadata. Use [`read_tags`](Self::read_tags) for trailing `APEv2` fields.
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Zero-based position of the next sample per channel, excluding buffered but unread PCM.
    pub fn position(&self) -> u64 {
        self.position - self.unread as u64
    }

    /// Fill a buffer of interleaved PCM, spanning frame boundaries as needed.
    ///
    /// Returns the number of `i32` values copied. At EOF or with an empty buffer, returns `Ok(0)`. A short read leaves the rest of the buffer unchanged. See [`seek`](Self::seek) for an example.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidInput`] without consuming audio if the buffer length is not a multiple of the channel count. A [frame error](Self::next_frame) can leave a partial result. [`position`](Self::position) counts only the successfully copied audio.
    pub fn read_samples(&mut self, out: &mut [i32]) -> Result<usize> {
        let channels = self.info.format.channels;
        if !out.len().is_multiple_of(channels) {
            return Err(InvalidInput("incomplete PCM channel group"));
        }
        let mut written = 0;
        while written < out.len() {
            let Some(start) = self.read_frame(true)? else {
                break;
            };
            let pcm = &self.samples[start..];
            let n = pcm.len().min(out.len() - written);
            out[written..written + n].copy_from_slice(&pcm[..n]);
            written += n;
            self.unread = (pcm.len() - n) / channels;
        }
        Ok(written)
    }

    /// Borrow the next checked frame of interleaved, signed PCM.
    ///
    /// After [`seek`](Self::seek) or a partial [`read_samples`](Self::read_samples), the slice starts at the first unread sample. Returns `Ok(None)` after the last frame and leaves trailing tags in the reader.
    ///
    /// # Errors
    ///
    /// A read, format or checksum error ends iteration. The final frame can return [`Error::Md5Mismatch`] even if all frame CRCs pass. To recover gaps, use [`next_frame_or_gap`](Self::next_frame_or_gap) from the start.
    pub fn next_frame(&mut self) -> Result<Option<&[i32]>> {
        Ok(self.read_frame(true)?.map(|i| &self.samples[i..]))
    }

    fn read_frame(&mut self, check_locator: bool) -> Result<Option<usize>> {
        if self.unread != 0 {
            let values = std::mem::take(&mut self.unread) * self.info.format.channels;
            return Ok(Some(self.samples.len() - values));
        }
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
        if end <= self.position
            || end > MAX_SAMPLES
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
        if check_locator
            && h.last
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
                return Err(Error::Md5Mismatch);
            }
        }
        if self.metadata.table.is_none() {
            self.index.record(index, self.offset);
        }
        self.offset += bytes;
        self.position = end;
        self.state = if h.last { State::End } else { State::Ready };
        Ok(Some(skip * self.info.format.channels))
    }

    /// Return the reader with any bytes buffered beyond the last decoded frame. Unread PCM within that frame is discarded.
    pub fn into_inner(self) -> BufReader<R> {
        self.input
    }
}

impl<R: Read + Seek> Decoder<R> {
    /// Open a seekable stream, falling back to checked frame headers if the file header is damaged.
    ///
    /// The second value is `None` for a valid header or the original error after recovery. Recovery discards the embedded WAV metadata and seek offsets. It may scan the entire input to determine the length.
    ///
    /// # Examples
    ///
    /// Report missing samples separately from the PCM that survived.
    ///
    /// ```
    /// use std::io::Cursor;
    /// use tak::{Audio, Decoder, Frame};
    ///
    /// let audio = Audio { rate: 44_100, channels: 1, bits: 16, samples: vec![7; 4100] };
    /// let mut bytes = tak::encode(&audio)?;
    /// bytes[0] ^= 1; // Damage the file signature.
    /// bytes.pop();   // Truncate the final frame.
    ///
    /// let (mut decoder, warning) = Decoder::new_recovering(Cursor::new(bytes))?;
    /// assert!(warning.is_some());
    /// let mut decoded = 0;
    /// let mut gaps = Vec::new();
    /// while let Some(frame) = decoder.next_frame_or_gap()? {
    ///     match frame {
    ///         Frame::Samples(pcm) => decoded += pcm.len(),
    ///         Frame::Gap { samples, .. } => gaps.push(samples),
    ///     }
    /// }
    /// assert_eq!(decoded, decoder.info().frame_samples());
    /// assert_eq!(gaps, [decoded as u64..4100]);
    /// # Ok::<(), tak::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the original error if no usable frame header is found. Propagates I/O errors while searching.
    pub fn new_recovering(input: R) -> Result<(Self, Option<Error>)> {
        let mut input = BufReader::new(input);
        let start = input.stream_position()?;
        let mut file = container::FileHeader::default();
        match container::metadata(&mut input, &mut file) {
            Ok(info) => Ok((Self::from_header(input, info, file.metadata), None)),
            Err(Error::Io(e)) if e.kind() != io::ErrorKind::UnexpectedEof => Err(e.into()),
            Err(error) => {
                let Some(info) = crate::seek::recover_header(&mut input, file.info, start)? else {
                    return Err(error);
                };
                // The original byte offsets and embedded WAV sizes may no longer apply.
                let metadata = Metadata {
                    md5: file.metadata.md5,
                    encoder_version: file.metadata.encoder_version,
                    ..Metadata::default()
                };
                Ok((Self::from_header(input, info, metadata), Some(error)))
            }
        }
    }

    /// Recover from frame damage by scanning for the next checked frame header.
    ///
    /// [`Frame::Gap`] advances the position without inserting silence. Lost samples disable MD5 verification. An empty gap reports skipped bytes with no lost samples. See [`new_recovering`](Self::new_recovering) for an example.
    ///
    /// # Errors
    ///
    /// Returns an error for a damaged tail of unknown length, an I/O failure or an [MD5 mismatch](Error::Md5Mismatch) that cannot be localized.
    pub fn next_frame_or_gap(&mut self) -> Result<Option<Frame<'_>>> {
        let start = self.input.stream_position()?;
        let error = match self.read_frame(false) {
            Ok(frame) => return Ok(frame.map(|i| Frame::Samples(&self.samples[i..]))),
            Err(e @ (InvalidData(_) | Error::CrcMismatch | Error::Unsupported(_))) => e,
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => e.into(),
            Err(e) => return Err(e),
        };
        let before = self.position;
        if let Some((offset, sample)) = self.resync(start)? {
            self.input.seek(SeekFrom::Start(offset))?;
            self.offset += offset - start;
            self.position = sample;
            self.state = State::Ready;
        } else if let Some(total) = self.info.total_samples {
            self.offset += self.input.stream_position()? - start;
            self.position = total;
            self.state = State::End;
        } else {
            return Err(error);
        }
        // Insertions or deletions invalidate the original byte offsets.
        self.metadata.last = None;
        self.metadata.table = None;
        if before != self.position {
            self.md5 = None;
        }
        Ok(Some(Frame::Gap {
            samples: before..self.position,
            error,
        }))
    }

    fn resync(&mut self, start: u64) -> Result<Option<(u64, u64)>> {
        let size = self.info.frame_samples() as u64;
        let current = self.position / size;
        // A failed payload may have consumed part of the next frame, or a
        // missing frame may leave its successor exactly at the failed offset.
        let mut from = self.input.seek(SeekFrom::Start(start))?;
        while let Some((offset, h)) = crate::seek::scan(&mut self.input, self.info, from, u64::MAX)?
        {
            let delta = h.index.wrapping_sub(current as u32) & INDEX_MASK;
            let sample = (current + u64::from(delta)) * size;
            let end = sample + h.len as u64;
            // Across a wrap, a repeated earlier header is not evidence of
            // nearly 2^21 missing frames. Prefer the nearest frame number.
            if (offset > start || delta != 0)
                && delta <= INDEX_MASK / 2
                && end > self.position
                && end <= MAX_SAMPLES
                && self
                    .info
                    .total_samples
                    .is_none_or(|n| end <= n && h.last == (end == n))
            {
                return Ok(Some((offset, sample.max(self.position))));
            }
            from = offset + h.bytes;
        }
        Ok(None)
    }

    /// Read trailing [`APEv2` metadata](crate::ApeTag) without changing the current audio position.
    ///
    /// Returns `Ok(None)` when no tag is present. See [`cue_tracks`](crate::cue_tracks) for track selection.
    ///
    /// # Errors
    ///
    /// Propagates tag parsing and I/O errors from [`ApeTag::read`](crate::ApeTag::read).
    pub fn read_tags(&mut self) -> Result<Option<crate::ApeTag>> {
        crate::ApeTag::read(&mut self.input)
    }

    /// Seek to a zero-based sample position per channel. Seeking to the stream length selects EOF.
    ///
    /// Seeking to zero restarts MD5 verification. Moving within unread, already checked PCM preserves verification. Other seeks check frame CRCs only.
    ///
    /// # Examples
    ///
    /// Read two stereo pairs starting at the second sample per channel.
    ///
    /// ```
    /// use std::io::Cursor;
    /// use tak::{Audio, Decoder};
    ///
    /// let audio = Audio {
    ///     rate: 44_100, channels: 2, bits: 16,
    ///     samples: vec![10, -10, 20, -20, 30, -30, 40, -40],
    /// };
    /// let mut decoder = Decoder::new(Cursor::new(tak::encode(&audio)?))?;
    /// decoder.seek(1)?;
    /// let mut clip = [0; 4];
    /// assert_eq!(decoder.read_samples(&mut clip)?, 4);
    /// assert_eq!(clip, [20, -20, 30, -30]);
    /// assert_eq!(decoder.position(), 3);
    /// assert_eq!(decoder.next_frame()?.unwrap(), [40, -40]);
    /// # Ok::<(), tak::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Fails if the position is past EOF, a previous frame read failed, the target frame cannot be located or the underlying reader returns an error.
    pub fn seek(&mut self, sample: u64) -> Result<()> {
        if matches!(self.state, State::Failed) {
            return Err(InvalidInput("decoder has failed"));
        }
        if sample > self.info.total_samples.unwrap_or(MAX_SAMPLES) {
            return Err(InvalidInput("sample position past end"));
        }
        if (self.position()..=self.position).contains(&sample) {
            self.unread = (self.position - sample) as usize;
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
        self.unread = 0;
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
