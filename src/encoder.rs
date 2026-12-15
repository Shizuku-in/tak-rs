// SPDX-License-Identifier: MPL-2.0

use crate::{
    Error::InvalidInput,
    Format, PcmLayout, Result, StreamInfo, WaveMetadata,
    bits::{Writer, crc24},
    container::{INDEX_MASK, MAX_SAMPLES, SeekTable},
    md5::Md5,
    parallel::{Packet, Queue},
};
use std::io::{self, Seek, SeekFrom, Write};

/// Encoder effort. All settings preserve the original PCM samples.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Compression {
    /// Short predictors and one subframe per channel.
    Fast,
    /// Adaptive prediction and optional subframe splitting. This is the default.
    #[default]
    Balanced,
    /// Search additional channel transforms, longer filters and more splits.
    High,
}

/// Compression, threading and metadata settings for [`Encoder`].
///
/// Passing a [`Format`] selects TAK 2.x, [`Compression::Balanced`], one thread and no extra metadata.
///
/// # Parallel encoding
///
/// Workers compress independent frames. The encoder writes them in the original order.
///
/// ```
/// use std::io::Cursor;
/// use tak::{Compression, Encoder, EncoderConfig, Format};
///
/// let format = Format { rate: 48_000, channels: 1, bits: 16 };
/// let mut config = EncoderConfig::from(format);
/// config.compression = Compression::High;
/// config.threads = 2;
///
/// let pcm: Vec<i32> = (0..12_000).collect();
/// let mut encoder = Encoder::with_sample_count(Cursor::new(Vec::new()), config, 12_000)?;
/// for chunk in pcm.chunks(1024) {
///     encoder.write_samples(chunk)?;
/// }
/// let bytes = encoder.finish()?.into_inner();
/// assert_eq!(tak::decode(&bytes)?.samples, pcm);
/// # Ok::<(), tak::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// Format of the interleaved input samples.
    pub format: Format,
    /// Compression effort for each frame.
    pub compression: Compression,
    /// Write TAK 1.x codec 0 for mono or stereo at 8–96 kHz. Defaults to TAK 2.x.
    pub legacy: bool,
    /// Frames to compress concurrently, from 1 to 255. A value of 1 uses only the calling thread.
    pub threads: u8,
    /// Significant bits and speaker assignments for TAK 2.x. Leave this as `None` for [legacy](Self::legacy) encoding.
    pub layout: Option<PcmLayout>,
    /// Original WAV header and trailer, up to [1 MiB](WaveMetadata::MAX_SIZE) combined.
    pub wave: Option<WaveMetadata>,
}

impl From<Format> for EncoderConfig {
    fn from(format: Format) -> Self {
        Self {
            format,
            compression: Compression::default(),
            legacy: false,
            threads: 1,
            layout: None,
            wave: None,
        }
    }
}

struct FileHeader<W> {
    start: u64,
    seek: fn(&mut W, SeekFrom) -> io::Result<u64>,
    md5: Md5,
}

// TAK 1.0 players need block 2 even to seek within the first frame.
// With unknown input length, reserve a fixed area and thin it as needed.
struct LegacyIndex {
    table: SeekTable,
    slots: usize,
    frame: u64,
}

impl LegacyIndex {
    fn new(info: StreamInfo) -> Self {
        let mut stride = 8;
        let slots = match info.total_samples {
            Some(n) => {
                let last = (n - 1) / info.frame_samples() as u64;
                while last / stride > u64::from(INDEX_MASK) {
                    stride *= 2;
                }
                (last / stride) as usize
            }
            None => 600,
        };
        Self {
            table: SeekTable {
                stride,
                offsets: Vec::new(),
            },
            slots,
            frame: 0,
        }
    }

    fn record(&mut self, offset: u64) {
        let frame = self.frame;
        self.frame += 1;
        let SeekTable { stride, offsets } = &mut self.table;
        if frame == 0 || !frame.is_multiple_of(*stride) {
            return;
        }
        if offsets.len() == self.slots {
            if *stride == 2048 {
                return;
            }
            *stride *= 2;
            for i in 0..offsets.len() / 2 {
                offsets[i] = offsets[2 * i + 1];
            }
            offsets.truncate(offsets.len() / 2);
        }
        if frame.is_multiple_of(*stride) {
            offsets.push(offset);
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        self.table.write(out);
        let unused = self.slots - self.table.offsets.len();
        if unused > 0 {
            let padding = unused * 5 - 4;
            out.push(5);
            out.extend_from_slice(&(padding as u32).to_le_bytes()[..3]);
            out.resize(out.len() + padding, 0);
        }
    }
}

#[test]
fn thinning_a_legacy_index_keeps_offsets_aligned_and_header_size_fixed() {
    let mut index = LegacyIndex {
        frame: 0,
        slots: 4,
        table: SeekTable {
            stride: 8,
            offsets: Vec::new(),
        },
    };
    let mut before = Vec::new();
    index.write(&mut before);
    for frame in 0..=100 {
        index.record(frame * frame);
    }
    let mut after = Vec::new();
    index.write(&mut after);
    assert_eq!(before.len(), after.len());
    assert_eq!(index.table.stride, 32);
    assert_eq!(index.table.offsets, [32 * 32, 64 * 64, 96 * 96]);
}

/// Incremental TAK encoder for interleaved PCM.
///
/// | Constructor | Output | Samples per channel |
/// | --- | --- | --- |
/// | [`Encoder::new`] | `Write + Seek` | Counted as you write |
/// | [`Encoder::with_sample_count`] | `Write + Seek` | Known in advance |
/// | [`Encoder::streaming`] | `Write` | Known in advance |
///
/// Feed [`write_samples`](Self::write_samples) as often as needed, then call [`finish`](Self::finish). Dropping the encoder leaves the final frame unwritten.
///
/// All constructors accept a [`Format`] or [`EncoderConfig`]. The stream must contain between 1 and `2^35 - 1` samples per channel.
#[must_use = "call finish to complete the stream"]
pub struct Encoder<W> {
    output: W,
    info: StreamInfo,
    compression: Compression,
    threads: u8,
    queue: Queue,
    packet: Packet,
    values: u64,
    bytes: u64,
    failed: bool,
    file: Option<FileHeader<W>>,
    index: Option<LegacyIndex>,
}

impl<W: Write + Seek> Encoder<W> {
    /// Start a file at the current position without specifying its length.
    ///
    /// [`finish`](Self::finish) fills in the sample count, last-frame locator and audio MD5. Legacy files reserve space for 600 seek points.
    ///
    /// # Errors
    ///
    /// Returns [`Unsupported`](crate::Error::Unsupported) for an incompatible format or legacy layout, [`InvalidInput`] for invalid settings, or [`Io`](crate::Error::Io) if the output position or header write fails.
    pub fn new(output: W, config: impl Into<EncoderConfig>) -> Result<Self> {
        Self::file(output, config.into(), None)
    }

    /// Start a seekable file with an exact sample count per channel.
    ///
    /// This reserves exactly enough space for the legacy seek table. For stereo, pass half the number of interleaved values.
    ///
    /// # Errors
    ///
    /// In addition to [`new`](Self::new) errors, returns [`InvalidInput`] if `total_samples` is zero or exceeds `2^35 - 1`.
    pub fn with_sample_count(
        output: W,
        config: impl Into<EncoderConfig>,
        total_samples: u64,
    ) -> Result<Self> {
        Self::file(output, config.into(), Some(total_samples))
    }

    fn file(mut output: W, config: EncoderConfig, total_samples: Option<u64>) -> Result<Self> {
        let file = FileHeader {
            start: output.stream_position()?,
            seek: W::seek,
            md5: Md5::new(),
        };
        Self::start(output, config, total_samples, Some(file))
    }
}

impl<W: Write> Encoder<W> {
    /// Stream information. [`StreamInfo::total_samples`] is `None` when constructed with [`new`](Self::new).
    pub fn info(&self) -> StreamInfo {
        self.info
    }

    /// Start a stream without seeking. Supply the exact sample count per channel.
    ///
    /// Frame CRCs are included. The stream omits the seek table, last-frame locator and audio MD5.
    ///
    /// # Examples
    ///
    /// ```
    /// use tak::{Decoder, Encoder, Format};
    ///
    /// let format = Format { rate: 44_100, channels: 2, bits: 16 };
    /// let mut encoder = Encoder::streaming(Vec::new(), format, 2)?;
    /// encoder.write_samples(&[10, -10])?;
    /// encoder.write_samples(&[20, -20])?;
    /// let bytes = encoder.finish()?;
    ///
    /// let mut decoder = Decoder::new(bytes.as_slice())?;
    /// let mut peak = 0;
    /// while let Some(frame) = decoder.next_frame()? {
    ///     for sample in frame {
    ///         peak = peak.max(sample.abs());
    ///     }
    /// }
    /// assert_eq!(peak, 20);
    /// assert_eq!(decoder.position(), 2);
    /// # Ok::<(), tak::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Fails for an unsupported format, invalid settings or a header write error. The count must be in the same range as [`with_sample_count`](Self::with_sample_count).
    pub fn streaming(
        output: W,
        config: impl Into<EncoderConfig>,
        total_samples: u64,
    ) -> Result<Self> {
        Self::start(output, config.into(), Some(total_samples), None)
    }

    fn start(
        output: W,
        config: EncoderConfig,
        total_samples: Option<u64>,
        file: Option<FileHeader<W>>,
    ) -> Result<Self> {
        if config.threads == 0 {
            return Err(InvalidInput("expected a positive thread count"));
        }
        let info = StreamInfo::new(
            config.format,
            config.layout,
            total_samples,
            config.compression,
            config.legacy,
        )?;
        let mut encoder = Self {
            output,
            info,
            compression: config.compression,
            threads: config.threads,
            queue: Queue::default(),
            packet: Packet::default(),
            values: 0,
            bytes: 0,
            failed: false,
            index: (config.legacy && file.is_some()).then(|| LegacyIndex::new(info)),
            file,
        };
        let mut header = encoder.header(encoder.file.as_ref().map(|_| (0, [0; 16])));
        if let Some(wave) = config.wave {
            wave.write(&mut header)?;
        }
        header.extend([0; 4]);
        encoder.output.write_all(&header)?;
        Ok(encoder)
    }

    fn header(&self, file: Option<(usize, [u8; 16])>) -> Vec<u8> {
        let mut out = b"tBaK\x01\0\0\0".to_vec();
        let mut stream = Writer::default();
        self.info.write(&mut stream);
        stream.finish(&mut out);
        out[5] = (out.len() - 8) as u8;
        if let Some((last_len, md5)) = file {
            if let Some(index) = &self.index {
                index.write(&mut out);
            }
            out.extend([7, 11, 0, 0]);
            let offset = self.bytes - last_len as u64;
            let mut w = Writer::default();
            w.put(offset as u32, 32);
            w.put((offset >> 32) as u32, 8);
            w.put(last_len as u32, 24);
            w.finish(&mut out);
            out.extend([6, 19, 0, 0]);
            out.extend(md5);
            out.extend(crc24(&md5));
        }
        out
    }

    /// Append interleaved signed PCM. Calls can split frames or channel groups.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidInput`] before accepting any values if the slice exceeds the sample limit or contains an [out-of-range value](Format). After a worker or output failure, discard the encoder and its partial output.
    pub fn write_samples(&mut self, mut samples: &[i32]) -> Result<()> {
        if self.failed {
            return Err(InvalidInput("encoder has failed"));
        }
        let format = self.info.format;
        let count = self.values + samples.len() as u64;
        if count > self.info.total_samples.unwrap_or(MAX_SAMPLES) * format.channels as u64 {
            return Err(InvalidInput("too many samples"));
        }
        if !format.in_range(samples) {
            return Err(InvalidInput("sample out of range"));
        }

        // Keep one full frame pending until another sample proves it isn't last.
        let size = self.info.frame_samples() * format.channels;
        while !samples.is_empty() {
            if self.packet.samples.len() == size {
                self.write_frame(false)?;
            }
            let n = samples.len().min(size - self.packet.samples.len());
            self.packet.samples.extend_from_slice(&samples[..n]);
            self.values += n as u64;
            samples = &samples[n..];
        }
        Ok(())
    }

    fn write_frame(&mut self, last: bool) -> Result<usize> {
        let channels = self.info.format.channels;
        let first = (self.values - self.packet.samples.len() as u64) / channels as u64;
        let index = first / self.info.frame_samples() as u64;
        let mut h = Writer::default();
        // Include stream information at roughly two-second intervals and at EOF.
        let interval = 2 * u64::from(self.info.format.rate) / self.info.frame_samples() as u64;
        let repeat = last || index.is_multiple_of(interval);
        h.put(0xa0ff, 16);
        h.put((u32::from(repeat) << 1) | u32::from(last), 3);
        h.put(index as u32, 21);
        if last {
            h.put((self.packet.samples.len() / channels - 1) as u32, 16);
        }
        if repeat {
            self.info.write(&mut h);
            h.put(0, 6);
        }
        h.finish(&mut self.packet.bytes);
        self.failed = true;
        let mut len = 0;
        if self
            .queue
            .submit(&mut self.packet, self.info, self.compression, self.threads)?
        {
            len = self.flush_packet()?;
        }
        self.failed = false;
        Ok(len)
    }

    fn flush_packet(&mut self) -> Result<usize> {
        let len = self.packet.bytes.len();
        self.output.write_all(&self.packet.bytes)?;
        if let Some(index) = &mut self.index {
            index.record(self.bytes);
        }
        if let Some(file) = &mut self.file {
            file.md5
                .update_pcm(&self.packet.samples, self.info.format.bits);
        }
        self.bytes += len as u64;
        self.packet.samples.clear();
        self.packet.bytes.clear();
        Ok(len)
    }

    /// Finalize a nonempty stream, flush it and return the underlying writer.
    ///
    /// The writer is positioned after the final frame, ready for an optional [`APEv2` tag](crate::ApeTag::write).
    ///
    /// # Errors
    ///
    /// Returns [`InvalidInput`] for an empty stream, an incomplete channel group, a count mismatch or a previous encoder failure. Worker, seek, write and flush errors are propagated.
    pub fn finish(mut self) -> Result<W> {
        let channels = self.info.format.channels as u64;
        if self.failed {
            return Err(InvalidInput("encoder has failed"));
        }
        if self.values == 0 || !self.values.is_multiple_of(channels) {
            return Err(InvalidInput("empty or incomplete PCM"));
        }
        if self
            .info
            .total_samples
            .is_some_and(|n| self.values != n * channels)
        {
            return Err(InvalidInput("sample count mismatch"));
        }
        let mut len = self.write_frame(true)?;
        while let Some(packet) = self.queue.next()? {
            self.packet = packet;
            len = self.flush_packet()?;
        }
        if let Some(file) = self.file.take() {
            self.info.total_samples = Some(self.values / channels);
            let header = self.header(Some((len, file.md5.finish())));
            let end = (file.seek)(&mut self.output, SeekFrom::Current(0))?;
            (file.seek)(&mut self.output, SeekFrom::Start(file.start))?;
            self.output.write_all(&header)?;
            (file.seek)(&mut self.output, SeekFrom::Start(end))?;
        }
        self.output.flush()?;
        Ok(self.output)
    }
}
