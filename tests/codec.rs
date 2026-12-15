// SPDX-License-Identifier: MPL-2.0

use tak::{Audio, decode, encode};

// Synthetic signals encoded by TAKC 2.3.3. The stereo fixture ends with
// 13 raw samples after two full frames with predictor-coded channels.
const STEREO: &[u8] = include_bytes!("data/stereo.tak");
const MONO: &[u8] = include_bytes!("data/bit24.tak");

// Hand-built codec 0 frame checked with TAKC 2.3.3. Only the file header
// declares the sample count. The side channel uses three residual segments.
#[test]
fn legacy_stereo_with_unknown_frame_header_count() {
    let audio = decode(include_bytes!("data/legacy.tak")).unwrap();
    assert_eq!((audio.rate, audio.bits, audio.channels), (44100, 16, 2));
    let expected: Vec<_> = (0..257)
        .flat_map(|i| [3 * i - 900, 3 * i + 5000 - i % 2])
        .collect();
    assert_eq!(audio.samples, expected);
}

#[test]
fn legacy_8_bit_partitions_use_wider_intervals() {
    // At 44.1 kHz the first residual partition ends at 172 for 8-bit PCM.
    // This wrapping ramp was also decoded with TAKC 2.3.3.
    let audio = decode(include_bytes!("data/legacy8.tak")).unwrap();
    assert_eq!((audio.rate, audio.bits, audio.channels), (44100, 8, 1));
    let expected: Vec<_> = (5..262).map(|i| i32::from(i as i8)).collect();
    assert_eq!(audio.samples, expected);
}

#[test]
fn reference_stereo_with_short_final_frame() {
    let samples = (0..1037)
        .flat_map(|i| {
            let a = (i % 512 - 256) * 97;
            [a, a + i % 9 - 4]
        })
        .collect();
    let expected = Audio {
        rate: 44100,
        bits: 16,
        channels: 2,
        samples,
    };
    assert_eq!(decode(STEREO).unwrap(), expected);
}

#[test]
fn reference_24_bit_predictor() {
    let samples = (0..1024).map(|i| i * 31777 % 8388608 - 4194304).collect();
    let expected = Audio {
        rate: 48000,
        bits: 24,
        channels: 1,
        samples,
    };
    assert_eq!(decode(MONO).unwrap(), expected);
}

#[test]
fn round_trip_frame_boundaries_and_extremes() {
    for (rate, bits, len) in [(8000, 16, 751), (44100, 16, 4096), (96000, 24, 8208)] {
        let peak = 1 << (bits - 1);
        let samples = (0..len)
            .flat_map(|i| {
                let v = match i % 257 {
                    0 => -peak,
                    1 => peak - 1,
                    2..50 => 0,
                    _ => i * 3,
                };
                [v, v / 2]
            })
            .collect();
        let audio = Audio {
            rate,
            bits,
            channels: 2,
            samples,
        };
        let encoded = encode(&audio).unwrap();
        assert_eq!(decode(&encoded).unwrap(), audio);
    }
}

#[test]
fn reject_corruption_and_truncation() {
    for n in 0..STEREO.len() {
        assert!(decode(&STEREO[..n]).is_err(), "prefix {n}");
    }
    // A payload CRC error must fail even when the samples are readable.
    let mut damaged = STEREO.to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(matches!(decode(&damaged), Err(tak::Error::CrcMismatch)));
}

#[test]
fn reject_out_of_range_pcm() {
    let audio = Audio {
        rate: 44100,
        bits: 16,
        channels: 1,
        samples: vec![32768],
    };
    assert!(encode(&audio).is_err());
}

#[test]
fn reference_surround_reorders_channels_and_restores_mid_side_pairs() {
    // TAKC 2.3.3 -p4m encodes these five signals as two mid/side pairs
    // and a third channel referencing one member of the first pair.
    let expected: Vec<_> = (0..257)
        .flat_map(|i| {
            (1..=5).map(move |c| {
                let phase = (f64::from(i + c) * 0.8).sin();
                let common = (f64::from(i) * 0.25).sin();
                (phase * 32767.0 * 0.7 + common * 32767.0 * 0.2) as i32
            })
        })
        .collect();
    let audio = decode(include_bytes!("data/surround.tak")).unwrap();
    assert_eq!(audio.channels, 5);
    assert_eq!(audio.samples, expected);
    assert_eq!(decode(&encode(&audio).unwrap()).unwrap(), audio);
}
