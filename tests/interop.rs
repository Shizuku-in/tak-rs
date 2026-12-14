// SPDX-License-Identifier: MPL-2.0

use std::{env, fs, path::Path, process::Command};
use tak::Audio;

#[path = "../src/wave.rs"]
mod wave;

fn signal(rate: u32, channels: usize, bits: u32) -> Audio {
    let peak = 1i32 << (bits - 1);
    let mut seed = 233u32;
    let mut samples = Vec::new();
    for i in 0..16391 {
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
        if channels == 2 {
            samples.push(if i % 503 == 0 { peak - 1 } else { a / 2 });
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
        (8000, 1, 16),
        (44100, 2, 16),
        (48000, 2, 24),
        (96000, 1, 24),
    ] {
        let input = signal(rate, channels, bits);
        fs::write(
            dir.join("input.wav"),
            wave::write_wave(input.clone()).unwrap(),
        )
        .unwrap();
        let check = |file: &str| {
            let path = dir.join(file);
            let decoded = wave::read_wave(&fs::read(&path).unwrap()).unwrap();
            assert!(
                decoded == input,
                "{file} mismatch at {rate} Hz, {channels} channels, {bits} bits"
            );
            fs::remove_file(path).unwrap();
        };
        for preset in ["-p0", "-p1", "-p2", "-p3", "-p4m"] {
            run(reference(), &["-e", "-v", preset, "input.wav", "ref.tak"]);
            run(rust(), &["decode", "ref.tak", "-o", "rust.wav"]);
            check("rust.wav");
            fs::remove_file(dir.join("ref.tak")).unwrap();
        }
        run(rust(), &["encode", "input.wav", "-o", "rust.tak"]);
        run(reference(), &["-d", "rust.tak", "ref.wav"]);
        check("ref.wav");
        fs::remove_file(dir.join("rust.tak")).unwrap();
    }
    fs::remove_dir_all(dir).unwrap();
}
