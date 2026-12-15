// SPDX-License-Identifier: MPL-2.0

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn tak() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tak"))
}

#[test]
fn clip_crosses_frame_boundary_and_rewrites_wav_sizes() {
    let output = tak()
        .args([
            "decode",
            "--start",
            "510",
            "--samples",
            "5",
            "tests/data/stereo.tak",
            "-o",
            "-",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let wave = output.stdout;
    assert_eq!(wave.len(), 64);
    assert_eq!(&wave[4..8], &56u32.to_le_bytes());
    assert_eq!(&wave[40..44], &20u32.to_le_bytes());
    let samples: Vec<_> = wave[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&x| i16::from_le_bytes(x))
        .collect();
    let full = tak::decode(include_bytes!("data/stereo.tak")).unwrap();
    assert!(
        samples
            .iter()
            .map(|&x| i32::from(x))
            .eq(full.samples[1020..1030].iter().copied())
    );
}

#[test]
fn wav_metadata_pipes_and_failed_outputs() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("wav-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    // Odd-length 8-bit PCM, a nonzero pad byte and an extra chunk.
    let wav = b"RIFF4\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0data\x03\0\0\0\0\x80\xff\x7fJUNK\x04\0\0\0test";
    fs::write(dir.join("in.wav"), wav).unwrap();
    let encoded = tak()
        .current_dir(&dir)
        .args(["encode", "in.wav", "-o", "-"])
        .output()
        .unwrap();
    assert!(encoded.status.success());
    let mut child = tak()
        .args(["decode", "-", "-o", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&encoded.stdout)
        .unwrap();
    let decoded = child.wait_with_output().unwrap();
    assert!(decoded.status.success());
    assert_eq!(decoded.stdout, wav);

    let mut broken = encoded.stdout;
    let run = |args: &[&str]| tak().current_dir(&dir).args(args).output().unwrap();
    broken[8] ^= 1;
    fs::write(dir.join("header.tak"), &broken).unwrap();
    assert!(!run(&["decode", "header.tak", "-o", "-"]).status.success());
    let recovered = run(&["decode", "--recover", "header.tak", "-o", "-"]);
    assert!(recovered.status.success());
    assert!(String::from_utf8_lossy(&recovered.stderr).contains("frame headers"));
    assert_eq!(&recovered.stdout[44..47], &wav[44..47]);
    broken[8] ^= 1;
    *broken.last_mut().unwrap() ^= 1;
    fs::write(dir.join("bad.tak"), broken).unwrap();
    let verified = run(&["verify", "bad.tak"]);
    assert!(!verified.status.success());
    assert!(String::from_utf8_lossy(&verified.stderr).contains("frame 0, sample 0"));
    assert!(
        !run(&["decode", "bad.tak", "-o", "bad.wav"])
            .status
            .success()
    );
    assert!(!dir.join("bad.wav").exists());
    let recovered = run(&["decode", "--recover", "bad.tak", "-o", "-"]);
    assert!(recovered.status.success());
    let mut expected = *wav;
    expected[44..47].fill(128);
    assert_eq!(recovered.stdout, expected);
    assert!(String::from_utf8_lossy(&recovered.stderr).contains("muted samples 0..3"));
    fs::write(dir.join("late.cue"), "TRACK 01 AUDIO\nINDEX 01 00:01:00\n").unwrap();
    let invalid = run(&[
        "encode",
        "--ignore-size",
        "--cue",
        "late.cue",
        "in.wav",
        "-o",
        "failed.tak",
    ]);
    assert!(!invalid.status.success());
    assert!(!dir.join("failed.tak").exists());
    assert!(!run(&["encode", "in.wav", "-o", "in.wav"]).status.success());
    assert_eq!(fs::read(dir.join("in.wav")).unwrap(), wav);
    fs::remove_dir_all(dir).unwrap();
}
