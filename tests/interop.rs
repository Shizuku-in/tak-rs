// SPDX-License-Identifier: MPL-2.0

use std::{env, fs, path::Path, process::Command};
use tak::Audio;

fn wave(audio: &Audio) -> Vec<u8> {
    let width = audio.bits as usize / 8;
    let align = (width * audio.channels) as u16;
    let len = (audio.samples.len() * width) as u32;
    let mut out = b"RIFF".to_vec();
    out.extend((36 + len + (len & 1)).to_le_bytes());
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0");
    out.extend((audio.channels as u16).to_le_bytes());
    out.extend(audio.rate.to_le_bytes());
    out.extend((audio.rate * u32::from(align)).to_le_bytes());
    out.extend(align.to_le_bytes());
    out.extend((audio.bits as u16).to_le_bytes());
    out.extend(b"data");
    out.extend(len.to_le_bytes());
    for &sample in &audio.samples {
        if width == 1 {
            out.push((sample + 128) as u8);
        } else {
            out.extend(&sample.to_le_bytes()[..width]);
        }
    }
    if len & 1 != 0 {
        out.push(0);
    }
    out
}

fn signal(rate: u32, channels: usize, bits: u32) -> Audio {
    let peak = 1i32 << (bits - 1);
    let mut seed = 233u32;
    let mut samples = Vec::new();
    // At 44.1 kHz, --high ends with 256 samples for both codecs 2 and 4.
    // Only 255 remain for the delayed channel, one short of TAKC's FIR limit.
    let len = if rate == 44100 {
        3 * (44100 / 8) + 256
    } else {
        16391
    };
    for i in 0..len {
        let a = match i {
            0..1200 => 0,
            1200..4096 => (i % 256 - 128) * (peak / 128),
            4096..8192 => [0, peak - 1, 0, 1 - peak][i as usize % 4],
            _ => {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed as i32) >> (32 - bits)
            }
        };
        samples.push(a);
        if channels >= 2 {
            // Exercise cross-channel prediction at full scale and across a delay.
            let right = match i {
                8192..12288 => a / 2,
                12288.. => samples[samples.len() - 1 - 6 * channels],
                _ if i % 503 == 0 => peak - 1,
                _ => a / 2,
            };
            samples.push(right);
            for c in 2..channels as i32 {
                samples.push(match c {
                    2 => a,
                    3 => 0,
                    4 => -(a / 2),
                    _ => a / 4,
                });
            }
        }
    }
    Audio {
        rate,
        channels,
        bits,
        samples,
    }
}

#[test]
#[ignore = "requires TAKC"]
fn interop() {
    let takc = fs::canonicalize(env::var_os("TAKC").expect("set TAKC to the reference executable"))
        .unwrap();
    let reference = || match env::var_os("TAKC_RUNNER") {
        Some(runner) => {
            let mut cmd = Command::new(runner);
            cmd.arg(&takc);
            cmd
        }
        None => Command::new(&takc),
    };
    let rust = || Command::new(env!("CARGO_BIN_EXE_tak"));
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("interop-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let run = |mut cmd: Command, args: &[&str]| {
        let output = cmd.current_dir(&dir).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    };
    for (rate, channels, bits) in [
        (11025, 1, 8),
        (8000, 1, 16),
        (44100, 2, 16),
        (48000, 2, 24),
        (96000, 1, 24),
        (192000, 2, 24),
        (44100, 4, 16),
        (48000, 6, 24),
    ] {
        let input = wave(&signal(rate, channels, bits));
        fs::write(dir.join("input.wav"), &input).unwrap();
        let check = |file: &str| {
            let path = dir.join(file);
            let decoded = fs::read(&path).unwrap();
            assert!(
                decoded == input,
                "{file} mismatch at {rate} Hz, {channels} channels, {bits} bits"
            );
            fs::remove_file(path).unwrap();
        };
        for preset in ["-p0", "-p1", "-p2", "-p3", "-p4m"] {
            run(
                reference(),
                &["-e", "-v", "-md5", preset, "input.wav", "ref.tak"],
            );
            run(rust(), &["decode", "ref.tak", "-o", "rust.wav"]);
            check("rust.wav");
            fs::remove_file(dir.join("ref.tak")).unwrap();
        }
        for legacy in [false, true] {
            if legacy && (channels > 2 || rate > 96000) {
                continue;
            }
            for flags in [&[][..], &["--fast"], &["--high", "--threads", "3"]] {
                let mut encoder = rust();
                encoder.arg("encode").args(flags);
                if legacy {
                    encoder.arg("--legacy");
                }
                run(encoder, &["input.wav", "-o", "rust.tak"]);
                run(reference(), &["-d", "rust.tak", "ref.wav"]);
                check("ref.wav");
                fs::remove_file(dir.join("rust.tak")).unwrap();
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
