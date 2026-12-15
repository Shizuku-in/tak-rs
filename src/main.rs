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
use tak::{
    ApeItem, ApeTag, ApeValue, Compression, Decoder, Encoder, EncoderConfig, Error::InvalidInput,
    Frame, Result, cue_tracks,
};

const USAGE: &str =
    "Usage: tak encode [--fast|--high] [--legacy] [--threads N] [--no-wave] [--ignore-size] [--cue FILE] INPUT.wav -o OUTPUT.tak
       tak decode [--no-wave] [--recover] [--start N] [--samples N] INPUT.tak -o OUTPUT.wav
       tak decode --track N [--cue FILE] INPUT.tak -o TRACK.wav
       tak info INPUT.tak
       tak verify INPUT.tak
       tak tags INPUT.tak
       tak cue INPUT.tak

Use - for stdin or stdout. --no-wave discards the original WAV metadata.
--legacy writes TAK 1.x for mono or stereo at 8–96 kHz.
--ignore-size reads PCM until EOF and requires a seekable output file.
--recover scans for intact headers and mutes damaged frames in a seekable file.
--start and --samples count samples per channel, starting at zero.";

#[derive(Default)]
struct Options {
    compression: Compression,
    legacy: bool,
    threads: Option<u8>,
    no_wave: bool,
    ignore_size: bool,
    recover: bool,
    start: u64,
    samples: Option<u64>,
    cue: Option<OsString>,
    track: Option<u8>,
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
            Some("--fast" | "--high")
                if cmd == "encode" && out.compression == Compression::Balanced =>
            {
                out.compression = if opt == "--fast" {
                    Compression::Fast
                } else {
                    Compression::High
                };
            }
            Some("--no-wave") => out.no_wave = true,
            Some("--legacy") if cmd == "encode" => out.legacy = true,
            Some("--threads") if cmd == "encode" && out.threads.is_none() => {
                out.threads = Some(
                    args.next()
                        .and_then(|v| v.to_str()?.parse().ok())
                        .filter(|&n| n > 0)
                        .ok_or(InvalidInput("expected a thread count from 1 to 255"))?,
                );
            }
            Some("--ignore-size") if cmd == "encode" => out.ignore_size = true,
            Some("--recover") if cmd == "decode" => out.recover = true,
            Some("--start") if cmd == "decode" => out.start = number()?,
            Some("--samples") if cmd == "decode" => out.samples = Some(number()?),
            Some("--cue") => {
                out.cue = Some(
                    args.next()
                        .ok_or(InvalidInput("expected a CUE path"))?
                        .clone(),
                )
            }
            Some("--track") if cmd == "decode" => {
                let n = number()?;
                if !(1..=255).contains(&n) {
                    return Err(InvalidInput("invalid track number"));
                }
                out.track = Some(n as u8);
            }
            _ => return Err(InvalidInput(USAGE)),
        }
    }
    if out.track.is_some() && (out.start != 0 || out.samples.is_some()) {
        return Err(InvalidInput(
            "--track cannot be combined with a sample range",
        ));
    }
    if cmd == "decode" && out.cue.is_some() && out.track.is_none() {
        return Err(InvalidInput("decoding with --cue requires --track"));
    }
    Ok(out)
}

fn read_cue(path: &OsStr) -> Result<String> {
    let mut sheet = String::new();
    File::open(path)?
        .take(ApeTag::MAX_SIZE as u64 + 1)
        .read_to_string(&mut sheet)?;
    if sheet.len() > ApeTag::MAX_SIZE - 64 {
        return Err(InvalidInput("cue sheet too large"));
    }
    Ok(sheet)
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

fn encode(input: &OsStr, output: &OsStr, opt: Options) -> Result<()> {
    let ignore_size = opt.ignore_size;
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
        let wave = if !opt.no_wave && !ignore_size {
            header.metadata(&mut file)?
        } else {
            None
        };
        (header, wave, Box::new(file))
    };
    let config = EncoderConfig {
        format: header.format,
        compression: opt.compression,
        legacy: opt.legacy,
        threads: opt.threads.unwrap_or(1),
        // TAK 1.x can preserve the layout only inside the original WAV header.
        layout: if opt.legacy { None } else { header.layout },
        wave,
    };
    let tags = opt
        .cue
        .map(|path| read_cue(&path))
        .transpose()?
        .map(|sheet| ApeTag {
            items: vec![ApeItem {
                key: "CUESHEET".into(),
                value: ApeValue::Text(sheet),
                read_only: false,
            }],
            read_only: false,
        });
    if output == "-" {
        let len = header.samples.ok_or(InvalidInput(
            "encoding to stdout requires a known WAV data size",
        ))?;
        let encoder = Encoder::streaming(BufWriter::new(io::stdout().lock()), config, len)?;
        header.encode(&mut source, encoder, tags.as_ref())
    } else {
        create_output(output, |file| {
            let output = BufWriter::new(file);
            let encoder = match header.samples {
                Some(n) => Encoder::with_sample_count(output, config, n)?,
                None => Encoder::new(output, config)?,
            };
            header.encode(&mut source, encoder, tags.as_ref())
        })
    }
}

fn select_track(opt: &mut Options, info: tak::StreamInfo, tags: Option<ApeTag>) -> Result<()> {
    let Some(number) = opt.track else {
        return Ok(());
    };
    let external = opt.cue.as_deref().map(read_cue).transpose()?;
    let sheet = external
        .as_deref()
        .or_else(|| tags.as_ref()?.text("CUESHEET"))
        .ok_or(InvalidInput("no cue sheet found"))?;
    let track = cue_tracks(sheet, info)?
        .into_iter()
        .find(|t| t.number == number)
        .ok_or(InvalidInput("track not found"))?;
    opt.start = track.start;
    opt.samples = track.end.map(|end| end - track.start);
    opt.no_wave = true;
    Ok(())
}

fn decode(input: &OsStr, output: &OsStr, mut opt: Options) -> Result<()> {
    if input == "-" {
        if opt.recover {
            return Err(InvalidInput("--recover requires a seekable input file"));
        }
        if opt.track.is_some() && opt.cue.is_none() {
            return Err(InvalidInput(
                "track selection from stdin requires --cue FILE",
            ));
        }
        let decoder = Decoder::new(io::stdin().lock())?;
        select_track(&mut opt, decoder.info(), None)?;
        decode_to(decoder, output, opt, checked)
    } else {
        let file = File::open(input)?;
        let mut decoder = if opt.recover {
            let (decoder, warning) = Decoder::new_recovering(file)?;
            if let Some(error) = warning {
                eprintln!("tak: recovered stream from frame headers ({error})");
            }
            decoder
        } else {
            Decoder::new(file)?
        };
        let tags = if opt.track.is_some() && opt.cue.is_none() {
            decoder.read_tags()?
        } else {
            None
        };
        select_track(&mut opt, decoder.info(), tags)?;
        if opt.recover {
            decode_to(decoder, output, opt, Decoder::next_frame_or_gap)
        } else {
            decoder.seek(opt.start)?;
            decode_to(decoder, output, opt, checked)
        }
    }
}

fn tags(input: &OsStr, cue: bool) -> Result<()> {
    let tag = if input == "-" {
        let mut decoder = Decoder::new(io::stdin().lock())?;
        while checked(&mut decoder)?.is_some() {}
        let mut tail = Vec::new();
        decoder
            .into_inner()
            .take(ApeTag::MAX_SIZE as u64 + 160)
            .read_to_end(&mut tail)?;
        ApeTag::read(&mut io::Cursor::new(tail))?
    } else {
        Decoder::new(File::open(input)?)?.read_tags()?
    }
    .ok_or(InvalidInput("no APEv2 tag found"))?;
    let mut out = io::stdout().lock();
    if cue {
        out.write_all(
            tag.text("CUESHEET")
                .ok_or(InvalidInput("no embedded cue sheet"))?
                .as_bytes(),
        )?;
    } else {
        for item in tag.items {
            write!(out, "{}: ", item.key)?;
            match item.value {
                ApeValue::Text(s) => writeln!(out, "{s:?}")?,
                ApeValue::Binary(bytes) => writeln!(out, "<{} bytes>", bytes.len())?,
                ApeValue::External(s) => writeln!(out, "external {s:?}")?,
            }
        }
    }
    Ok(())
}

type NextFrame<R> = fn(&mut Decoder<R>) -> Result<Option<Frame<'_>>>;

fn checked<R: Read>(decoder: &mut Decoder<R>) -> Result<Option<Frame<'_>>> {
    let sample = decoder.position();
    let index = sample / decoder.info().frame_samples() as u64;
    let frame = decoder.next_frame().inspect_err(|error| {
        if !matches!(error, tak::Error::Md5Mismatch) {
            eprintln!("tak: stopped at frame {index}, sample {sample}");
        }
    })?;
    Ok(frame.map(Frame::Samples))
}

fn decode_to<R: Read>(
    decoder: Decoder<R>,
    output: &OsStr,
    opt: Options,
    next: NextFrame<R>,
) -> Result<()> {
    if output == "-" {
        wave::decode(
            decoder,
            &mut BufWriter::new(io::stdout().lock()),
            opt,
            false,
            next,
        )?;
        Ok(())
    } else {
        create_output(output, |file| {
            let patch = wave::decode(decoder, &mut BufWriter::new(&mut *file), opt, true, next)?;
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
    if let Some((stride, points)) = meta.seek_table() {
        writeln!(out, "Seek points: {} (every {stride} frames)", points.len())?;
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
    while checked(&mut decoder)?.is_some() {}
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
        [cmd, input] if cmd == "tags" || cmd == "cue" => tags(input, cmd == "cue")?,
        [cmd, opts @ .., input, flag, output] if flag == "-o" => {
            let opt = options(cmd, opts)?;
            match cmd.to_str() {
                Some("encode") => encode(input, output, opt)?,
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
