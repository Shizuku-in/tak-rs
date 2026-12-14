// SPDX-License-Identifier: MPL-2.0

use tak::{Audio, decode, encode};

// Synthetic signals encoded by TAKC 2.3.3. The stereo fixture ends with
// 13 raw samples after two full frames with predictor-coded channels.
const STEREO: &[u8] = include_bytes!("data/stereo.tak");
const MONO: &[u8] = include_bytes!("data/bit24.tak");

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
    assert_eq!(decode(&damaged), Err("CRC mismatch"));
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
