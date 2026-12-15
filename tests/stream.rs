// SPDX-License-Identifier: MPL-2.0

use std::io::{self, Cursor, Read, Seek, Write};
use tak::{Decoder, Encoder, Error, Format, Frame};

const PCM: Format = Format {
    rate: 44100,
    channels: 2,
    bits: 16,
};

struct ShortReads<R>(R, bool);

impl<R: Read> Read for ShortReads<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.1 = !self.1;
        if self.1 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = buf.len().min(1);
        self.0.read(&mut buf[..n])
    }
}

#[test]
fn fragmented_stream_preserves_frame_boundaries_and_trailing_data() {
    let samples: Vec<_> = (0..8192).flat_map(|i| [i, -i]).collect();
    let mut file = Cursor::new(Vec::new());
    file.write_all(b"prefix").unwrap();
    let mut encoder = Encoder::new(file, PCM).unwrap();
    for chunk in samples.chunks(53) {
        encoder.write_samples(chunk).unwrap();
    }
    let mut file = encoder.finish().unwrap();
    file.write_all(b"trailer").unwrap();

    let mut decoder = Decoder::new(ShortReads(&file.get_ref()[6..], false)).unwrap();
    assert_eq!(decoder.info().total_samples, Some(8192));
    for frame in samples.chunks(8192) {
        assert_eq!(decoder.next_frame().unwrap(), Some(frame));
    }
    assert_eq!(decoder.position(), 8192);
    assert!(decoder.next_frame().unwrap().is_none());
    let mut tail = Vec::new();
    decoder.into_inner().read_to_end(&mut tail).unwrap();
    assert_eq!(tail, b"trailer");
}

#[test]
fn buffered_reads_mix_with_frame_reads_and_seeking() {
    let bytes = include_bytes!("data/stereo.tak");
    let pcm = tak::decode(bytes).unwrap().samples;
    let mut decoder = Decoder::new(Cursor::new(bytes)).unwrap();
    let mut buffer = [0; 1030];
    assert!(decoder.read_samples(&mut buffer[..3]).is_err());
    assert_eq!(decoder.position(), 0);
    assert_eq!(decoder.read_samples(&mut buffer).unwrap(), 1030);
    assert_eq!(buffer, pcm[..1030]);
    assert_eq!(decoder.position(), 515);
    decoder.seek(520).unwrap();
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &pcm[1040..2048]);

    assert_eq!(decoder.read_samples(&mut buffer[..6]).unwrap(), 6);
    assert_eq!(decoder.position(), 1027);
    assert!(decoder.seek(1038).is_err());
    let Some(Frame::Samples(tail)) = decoder.next_frame_or_gap().unwrap() else {
        panic!("expected the final buffered samples");
    };
    assert_eq!(tail, &pcm[2054..]);
    assert_eq!(decoder.read_samples(&mut buffer).unwrap(), 0);
    decoder.seek(512).unwrap();
    decoder.read_samples(&mut buffer[..4]).unwrap();
    decoder.seek(1021).unwrap();
    assert_eq!(decoder.read_samples(&mut buffer).unwrap(), 32);
    assert_eq!(&buffer[..32], &pcm[2042..]);
    assert_eq!(decoder.position(), 1037);

    let mut truncated = Decoder::new(&bytes[..bytes.len() - 1]).unwrap();
    assert!(truncated.read_samples(&mut [0; 2074]).is_err());
    assert_eq!(truncated.position(), 1024);
}

#[test]
fn parallel_frames_preserve_bytes_with_uneven_chunks_and_a_short_tail() {
    let mut seed = 19u32;
    let samples: Vec<_> = (0..4096 * 2 * 7 + 6)
        .map(|i| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            if i / 8192 % 2 == 0 {
                (seed as i32) >> 16
            } else {
                0
            }
        })
        .collect();
    let encode = |threads| {
        let mut config = tak::EncoderConfig::from(PCM);
        config.threads = threads;
        let mut encoder = Encoder::new(Cursor::new(Vec::new()), config).unwrap();
        for chunk in samples.chunks(251) {
            encoder.write_samples(chunk).unwrap();
        }
        encoder.finish().unwrap().into_inner()
    };
    let single = encode(1);
    assert_eq!(encode(3), single);
    assert_eq!(encode(9), single);
    assert_eq!(tak::decode(&single).unwrap().samples, samples);
}

#[test]
fn parallel_encoder_stops_after_output_failure() {
    let mut config = tak::EncoderConfig::from(PCM);
    config.threads = 2;
    let mut bytes = [0; 32];
    let mut encoder = Encoder::streaming(&mut bytes[..], config, 4 * 4096).unwrap();
    assert!(matches!(
        encoder.write_samples(&[0; 4 * 8192]),
        Err(Error::Io(_))
    ));
    assert!(encoder.write_samples(&[1, 2]).is_err());
    assert!(encoder.finish().is_err());
}

#[test]
fn high_compression_recovers_a_delayed_inverted_channel() {
    let mut seed = 233u32;
    let noise: Vec<_> = (0..2054)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed as i32) >> 9
        })
        .collect();
    for (legacy, delay) in [(false, 6), (true, 4)] {
        let samples: Vec<_> = (6..noise.len())
            .flat_map(|i| [noise[i], -noise[i - delay]])
            .collect();
        let mut config = tak::EncoderConfig::from(Format { bits: 24, ..PCM });
        config.legacy = legacy;
        config.compression = tak::Compression::High;
        let mut encoder = Encoder::streaming(Vec::new(), config, 2048).unwrap();
        encoder.write_samples(&samples).unwrap();
        let bytes = encoder.finish().unwrap();
        // Independent white noise costs almost three bytes per sample.
        assert!(bytes.len() < samples.len() * 5 / 2);
        assert_eq!(tak::decode(&bytes).unwrap().samples, samples);
    }
}

#[test]
fn surround_uses_a_later_channel_to_predict_scaled_and_delayed_copies() {
    let mut seed = 233u32;
    let mut last = 0;
    let samples: Vec<_> = (0..2048)
        .flat_map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (seed as i32) >> 19;
            let delayed = std::mem::replace(&mut last, v);
            [(v + 4) >> 3, (4 - 3 * v) >> 3, (2 - delayed) >> 2, v]
        })
        .collect();
    let mut config = tak::EncoderConfig::from(Format { channels: 4, ..PCM });
    config.compression = tak::Compression::High;
    let mut encoder = Encoder::streaming(Vec::new(), config, 2048).unwrap();
    encoder.write_samples(&samples).unwrap();
    let bytes = encoder.finish().unwrap();
    // One independent 13-bit signal plus the channel map and filter errors.
    assert!(bytes.len() < 2048 * 3);
    assert_eq!(tak::decode(&bytes).unwrap().samples, samples);
}

#[test]
fn legacy_encoding_preserves_full_scale_stereo_and_a_raw_tail() {
    let mut config = tak::EncoderConfig::from(Format { bits: 24, ..PCM });
    config.legacy = true;
    config.compression = tak::Compression::High;
    let mut encoder = Encoder::new(Cursor::new(Vec::new()), config).unwrap();
    let size = encoder.info().frame_samples();
    let pcm: Vec<_> = (0..size + 7)
        .flat_map(|i| {
            let v = match i % 251 {
                0 => -8388608,
                1 => 8388607,
                _ => (i % 37) as i32 * 51033,
            };
            [v, !v]
        })
        .collect();
    encoder.write_samples(&pcm).unwrap();
    let bytes = encoder.finish().unwrap().into_inner();
    let mut decoder = Decoder::new(Cursor::new(&bytes)).unwrap();
    assert_eq!(decoder.info().codec, 0);
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &pcm[..2 * size]);
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &pcm[2 * size..]);
    decoder.seek((size + 2) as u64).unwrap();
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &pcm[2 * size + 4..]);
}

#[test]
fn isolated_impulses_do_not_force_wide_codes_for_silence() {
    let mut samples = vec![0; 4096];
    for (i, sample) in samples.iter_mut().step_by(73).enumerate() {
        *sample = if i % 2 == 0 { -8388608 } else { 8388607 };
    }
    let format = Format {
        channels: 1,
        bits: 24,
        ..PCM
    };
    for legacy in [false, true] {
        let mut config = tak::EncoderConfig::from(format);
        config.legacy = legacy;
        let mut encoder = Encoder::streaming(Vec::new(), config, 4096).unwrap();
        encoder.write_samples(&samples).unwrap();
        let bytes = encoder.finish().unwrap();
        assert!(bytes.len() < samples.len() / 2);
        assert_eq!(tak::decode(&bytes).unwrap().samples, samples);
    }
}

#[test]
fn encoding_rejects_incompatible_sample_rates_before_writing() {
    for (rate, legacy) in [(7999, false), (192001, false), (96001, true)] {
        let mut output = Vec::new();
        let mut config = tak::EncoderConfig::from(Format { rate, ..PCM });
        config.legacy = legacy;
        assert!(matches!(
            Encoder::streaming(&mut output, config, 1),
            Err(Error::Unsupported(_))
        ));
        assert!(output.is_empty());
    }
}

#[test]
fn nonseekable_stream_requires_exact_sample_count() {
    let mut encoder = Encoder::streaming(Vec::new(), PCM, 1).unwrap();
    encoder.write_samples(&[1]).unwrap();
    assert!(encoder.write_samples(&[2, 3]).is_err());
    assert!(encoder.write_samples(&[32768]).is_err());
    encoder.write_samples(&[-2]).unwrap();
    assert_eq!(
        tak::decode(&encoder.finish().unwrap()).unwrap().samples,
        [1, -2]
    );

    let mut encoder = Encoder::streaming(io::sink(), PCM, 2).unwrap();
    encoder.write_samples(&[1, 2]).unwrap();
    assert!(encoder.finish().is_err());
}

#[test]
fn checks_audio_digest_even_when_all_block_crcs_are_valid() {
    let format = Format {
        channels: 1,
        bits: 8,
        ..PCM
    };
    let encode = |samples: &[i32]| {
        let mut encoder = Encoder::new(Cursor::new(Vec::new()), format).unwrap();
        encoder.write_samples(samples).unwrap();
        encoder.finish().unwrap().into_inner()
    };
    // Signed 8-bit samples map to the RFC 1321 "abc" test vector in WAV.
    let mut bytes = encode(&[-31, -30, -29]);
    let md5 = [
        0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1, 0x7f,
        0x72,
    ];
    let decoder = Decoder::new(bytes.as_slice()).unwrap();
    assert_eq!(decoder.metadata().md5, Some(md5));
    let other = encode(&[0, 1, 2]);
    let offset = bytes.windows(16).position(|w| w == md5).unwrap();
    bytes[offset..offset + 19].copy_from_slice(&other[offset..offset + 19]);
    assert!(matches!(tak::decode(&bytes), Err(Error::Md5Mismatch)));
    let mut decoder = Decoder::new(Cursor::new(&bytes)).unwrap();
    assert!(matches!(
        decoder.next_frame_or_gap(),
        Err(Error::Md5Mismatch)
    ));
}

#[test]
fn recover_length_when_only_the_last_frame_knows_the_count() {
    let samples: Vec<_> = (0..4103).flat_map(|i| [i, -i]).collect();
    let frames = |mut encoder: Encoder<Cursor<Vec<u8>>>| {
        encoder.write_samples(&samples).unwrap();
        let bytes = encoder.finish().unwrap().into_inner();
        let mut decoder = Decoder::new(Cursor::new(&bytes)).unwrap();
        decoder.next_frame().unwrap();
        let last = decoder.into_inner().stream_position().unwrap() as usize;
        (bytes, last)
    };
    let (mut bytes, split) = frames(Encoder::new(Cursor::new(Vec::new()), PCM).unwrap());
    let (known, last) =
        frames(Encoder::with_sample_count(Cursor::new(Vec::new()), PCM, 4103).unwrap());
    bytes[0] ^= 1;
    for replace_last in [false, true] {
        if replace_last {
            bytes.truncate(split);
            bytes.extend_from_slice(&known[last..]);
            bytes.extend([0; 70000]); // The final header may precede a large tag.
        }
        let (mut decoder, warning) = Decoder::new_recovering(Cursor::new(&bytes)).unwrap();
        assert!(warning.is_some());
        assert_eq!(decoder.info().total_samples, Some(4103));
        let mut pcm = vec![0; samples.len()];
        assert_eq!(decoder.read_samples(&mut pcm).unwrap(), samples.len());
        assert_eq!(pcm, samples);
    }
}

#[test]
fn recover_without_file_header_or_first_frame() {
    let bytes = include_bytes!("data/stereo.tak");
    let mut original = Decoder::new(Cursor::new(bytes)).unwrap();
    let info = original.info();
    original.next_frame().unwrap();
    // Frame 1 has no stream info. The final frame supplies it.
    let (mut decoder, warning) = Decoder::new_recovering(original.into_inner()).unwrap();
    assert!(warning.is_some());
    assert_eq!(decoder.info(), info);
    let Some(Frame::Gap { samples, .. }) = decoder.next_frame_or_gap().unwrap() else {
        panic!("expected the missing first frame");
    };
    assert_eq!(samples, 0..512);
    let pcm = tak::decode(bytes).unwrap().samples;
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &pcm[1024..2048]);
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &pcm[2048..]);
    assert!(Decoder::new_recovering(Cursor::new(&bytes[..16])).is_err());
}

#[test]
fn recover_frames_after_crc_damage_deletion_and_inserted_junk() {
    let bytes = include_bytes!("data/stereo.tak");
    let samples = tak::decode(bytes).unwrap().samples;
    let starts: Vec<_> = bytes
        .windows(2)
        .enumerate()
        .filter_map(|(i, w)| (w == [0xff, 0xa0]).then_some(i))
        .collect();
    let mut damaged = bytes.to_vec();
    damaged[starts[1] - 1] ^= 1;
    damaged.drain(starts[1]..starts[2]);
    let mut decoder = Decoder::new(Cursor::new(damaged)).unwrap();
    let Some(Frame::Gap {
        samples: gap,
        error: Error::CrcMismatch,
    }) = decoder.next_frame_or_gap().unwrap()
    else {
        panic!("expected two missing frames");
    };
    assert_eq!(gap, 0..1024);
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &samples[2048..]);

    let mut inserted = bytes.to_vec();
    inserted.splice(starts[1]..starts[1], [0xff, 0xa0, 0, 1, 2, 3, 4, 5]);
    let mut decoder = Decoder::new(Cursor::new(inserted)).unwrap();
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &samples[..1024]);
    let Some(Frame::Gap { samples: gap, .. }) = decoder.next_frame_or_gap().unwrap() else {
        panic!("expected skipped junk");
    };
    assert_eq!(gap, 512..512);
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &samples[1024..2048]);
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &samples[2048..]);
}

#[test]
fn legacy_seek_points_follow_parallel_output_and_include_a_partial_last_frame() {
    let mut config = tak::EncoderConfig::from(Format {
        rate: 8000,
        channels: 1,
        ..PCM
    });
    config.legacy = true;
    config.threads = 3;
    let size = 750;
    for len in [17, 8 * size, 16 * size + 1] {
        let samples: Vec<_> = (0..len).map(|i| (i * 97) as i16 as i32).collect();
        let mut encoder =
            Encoder::with_sample_count(Cursor::new(Vec::new()), config.clone(), len as u64)
                .unwrap();
        encoder.write_samples(&samples).unwrap();
        let data = encoder.finish().unwrap().into_inner();
        let mut decoder = Decoder::new(Cursor::new(&data)).unwrap();
        let (stride, offsets) = decoder.metadata().seek_table().unwrap();
        assert_eq!(stride, 8);
        assert_eq!(offsets.len(), (len - 1) / (8 * size));
        for i in (0..len).step_by(8 * size).rev() {
            decoder.seek(i as u64).unwrap();
            assert_eq!(
                decoder.next_frame().unwrap().unwrap(),
                &samples[i..(i + size).min(len)]
            );
        }
    }
}

#[test]
fn exact_seeks_in_variable_size_frames_without_a_locator() {
    let mut samples = vec![0; 4096 * 2 * 5];
    let mut seed = 3u32;
    samples.extend((0..4096 * 2 * 7 + 30).map(|_| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed as i32) >> 16
    }));
    let len = samples.len() as u64 / 2;
    let mut encoder = Encoder::streaming(Vec::new(), PCM, len).unwrap();
    encoder.write_samples(&samples).unwrap();
    let mut data = encoder.finish().unwrap();
    data.extend_from_slice(b"trailer");
    let mut decoder = Decoder::new(Cursor::new(data)).unwrap();
    for start in [len - 1, 4095, 4096, 24576, 0, len, 12345] {
        decoder.seek(start).unwrap();
        assert_eq!(decoder.position(), start);
        assert!(decoder.seek(len + 1).is_err());
        let frame = decoder.next_frame().unwrap().unwrap_or_default();
        let end = (start + 4096 - start % 4096).min(len);
        assert_eq!(frame, &samples[2 * start as usize..2 * end as usize]);
        assert_eq!(decoder.position(), end);
    }
}

#[test]
fn seeking_skips_damaged_audio_but_rewind_checks_it() {
    let mut bytes = include_bytes!("data/stereo.tak").to_vec();
    let second = bytes
        .windows(2)
        .enumerate()
        .filter(|(_, w)| *w == [0xff, 0xa0])
        .nth(1)
        .unwrap()
        .0;
    bytes[second - 1] ^= 1;
    let mut decoder = Decoder::new(Cursor::new(bytes)).unwrap();
    decoder.seek(513).unwrap();
    let frame = decoder.next_frame().unwrap().unwrap();
    assert_eq!(frame.len(), 511 * 2);
    assert_eq!(frame[0], -255 * 97);
    decoder.seek(0).unwrap();
    assert!(matches!(decoder.next_frame(), Err(Error::CrcMismatch)));
}

#[test]
fn extended_stream_info_preserves_surround_layout_without_wav_metadata() {
    let layout = tak::PcmLayout::from_mask(20, 0x60f).unwrap();
    let mut config = tak::EncoderConfig::from(Format {
        rate: 48000,
        channels: 6,
        bits: 24,
    });
    config.layout = Some(layout);
    let mut encoder = Encoder::new(Cursor::new(Vec::new()), config).unwrap();
    let signal: Vec<_> = (0..4103)
        .flat_map(|i| [i << 4, -i << 4, i << 5, 0, 16, -16])
        .collect();
    encoder.write_samples(&signal).unwrap();
    let mut file = encoder.finish().unwrap();
    file.set_position(0);
    let mut decoder = Decoder::new(file).unwrap();
    assert_eq!(decoder.info().codec, 4);
    assert_eq!(decoder.info().layout, Some(layout));
    assert_eq!(layout.speakers, [1, 2, 3, 4, 10, 11]);
    assert_eq!(layout.channel_mask(), Some(0x60f));
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &signal[..4096 * 6]);
    assert_eq!(decoder.next_frame().unwrap().unwrap(), &signal[4096 * 6..]);
}
