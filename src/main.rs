// SPDX-License-Identifier: MPL-2.0

#![forbid(unsafe_code)]

mod wave;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufWriter, Read, Seek, Write},
    process::ExitCode,
};
use tak::{Decoder, Encoder, EncoderConfig, Error::InvalidInput, Result};

const USAGE: &str = "Usage: tak encode [--no-wave] [--ignore-size] INPUT.wav -o OUTPUT.tak
       tak decode [--no-wave] [--start N] [--samples N] INPUT.tak -o OUTPUT.wav
       tak info INPUT.tak
       tak verify INPUT.tak

Use - for stdin or stdout. --no-wave discards the original WAV metadata.
--ignore-size reads PCM until EOF and requires a seekable output file.
--start and --samples count samples per channel, starting at zero.";

#[derive(Default)]
struct Options {
    no_wave: bool,
    ignore_size: bool,
    start: u64,
    samples: Option<u64>,
}

fn options(cmd: &OsStr, args: &[OsString]) -> Result<Options> {
    let mut out = Options::default();
    let mut args = args.iter();
    while let Some(opt) = args.next() {
        let mut number = || {
            args.next()
                .and_then(|v| v.to_str()?.parse().ok())
                .ok_or(InvalidInput("expected a sample count"))
        };
        match opt.to_str() {
            Some("--no-wave") => out.no_wave = true,
            Some("--ignore-size") if cmd == "encode" => out.ignore_size = true,
            Some("--start") if cmd == "decode" => out.start = number()?,
            Some("--samples") if cmd == "decode" => out.samples = Some(number()?),
            _ => return Err(InvalidInput(USAGE)),
        }
    }
    Ok(out)
}

fn open_input(path: &OsStr) -> Result<Box<dyn Read>> {
    Ok(if path == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(File::open(path)?)
    })
}

fn create_output(path: &OsStr, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let mut file = File::create_new(path)?;
    let result = write(&mut file);
    if result.is_err() {
        drop(file);
        fs::remove_file(path)?;
    }
    result
}

fn encode(input: &OsStr, output: &OsStr, preserve: bool, ignore_size: bool) -> Result<()> {
    let (header, wave, mut source): (_, _, Box<dyn Read>) = if input == "-" {
        let mut stdin = io::stdin().lock();
        (
            wave::Header::read(&mut stdin, ignore_size)?,
            None,
            Box::new(stdin),
        )
    } else {
        let mut file = File::open(input)?;
        let header = wave::Header::read(&mut file, ignore_size)?;
        let wave = if preserve && !ignore_size {
            header.metadata(&mut file)?
        } else {
            None
        };
        (header, wave, Box::new(file))
    };
    let config = EncoderConfig {
        format: header.format,
        layout: header.layout,
        wave,
    };
    if output == "-" {
        let len = header.samples.ok_or(InvalidInput(
            "encoding to stdout requires a known WAV data size",
        ))?;
        let encoder = Encoder::streaming(BufWriter::new(io::stdout().lock()), config, len)?;
        header.encode(&mut source, encoder)
    } else {
        create_output(output, |file| {
            let encoder = Encoder::new(BufWriter::new(file), config)?;
            header.encode(&mut source, encoder)
        })
    }
}

fn decode(input: &OsStr, output: &OsStr, opt: Options) -> Result<()> {
    if input == "-" {
        decode_to(Decoder::new(io::stdin().lock())?, output, opt)
    } else {
        let mut decoder = Decoder::new(File::open(input)?)?;
        decoder.seek(opt.start)?;
        decode_to(decoder, output, opt)
    }
}

fn decode_to(decoder: Decoder<impl Read>, output: &OsStr, opt: Options) -> Result<()> {
    if output == "-" {
        wave::decode(
            decoder,
            &mut BufWriter::new(io::stdout().lock()),
            opt,
            false,
        )?;
        Ok(())
    } else {
        create_output(output, |file| {
            let patch = wave::decode(decoder, &mut BufWriter::new(&mut *file), opt, true)?;
            if let Some(header) = patch {
                file.rewind()?;
                file.write_all(&header)?;
            }
            Ok(())
        })
    }
}

fn info(input: &OsStr) -> Result<()> {
    let decoder = Decoder::new(open_input(input)?)?;
    let info = decoder.info();
    let format = info.format;
    let meta = decoder.metadata();
    let mut out = io::stdout().lock();
    writeln!(out, "Codec: {}", info.codec)?;
    writeln!(out, "Sample rate: {} Hz", format.rate)?;
    writeln!(out, "Channels: {}", format.channels)?;
    writeln!(out, "Bits per sample: {}", format.bits)?;
    if let Some(layout) = info.layout {
        writeln!(out, "Valid bits: {}", layout.valid_bits)?;
        if let Some(mask) = layout.channel_mask() {
            writeln!(out, "Channel mask: {mask:#x}")?;
        }
    }
    writeln!(out, "Frame samples: {}", info.frame_samples())?;
    if let Some(n) = info.total_samples {
        writeln!(out, "Samples per channel: {n}")?;
        writeln!(out, "Duration: {:.3} s", n as f64 / f64::from(format.rate))?;
    }
    if let Some([a, b, c]) = meta.encoder_version {
        writeln!(out, "Encoder: TAK {a}.{b}.{c}")?;
    }
    if let Some(wave) = &meta.wave {
        writeln!(out, "WAV header: {} bytes", wave.head.len())?;
        writeln!(out, "WAV trailer: {} bytes", wave.tail.len())?;
    }
    if let Some(md5) = meta.md5 {
        write!(out, "MD5: ")?;
        for byte in md5 {
            write!(out, "{byte:02x}")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn verify(input: &OsStr) -> Result<()> {
    let mut decoder = Decoder::new(open_input(input)?)?;
    while decoder.next_frame()?.is_some() {}
    let checks = if decoder.metadata().md5.is_some() {
        "CRC and MD5"
    } else {
        "CRC"
    };
    writeln!(
        io::stdout().lock(),
        "OK ({} samples per channel, {checks})",
        decoder.position()
    )?;
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd] if cmd == "--help" || cmd == "-h" => writeln!(io::stdout().lock(), "{USAGE}")?,
        [cmd] if cmd == "--version" => {
            writeln!(io::stdout().lock(), "tak {}", env!("CARGO_PKG_VERSION"))?
        }
        [cmd, input] if cmd == "info" => info(input)?,
        [cmd, input] if cmd == "verify" => verify(input)?,
        [cmd, opts @ .., input, flag, output] if flag == "-o" => {
            let opt = options(cmd, opts)?;
            match cmd.to_str() {
                Some("encode") => encode(input, output, !opt.no_wave, opt.ignore_size)?,
                Some("decode") => decode(input, output, opt)?,
                _ => return Err(InvalidInput(USAGE)),
            }
        }
        _ => return Err(InvalidInput(USAGE)),
    }
    Ok(())
}

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("tak: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
