// SPDX-License-Identifier: MPL-2.0

#![forbid(unsafe_code)]
use std::{env, fs, io::Write, process::ExitCode};
mod wave;
use wave::{read_wave, write_wave};

fn run() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = "usage: tak encode input.wav -o output.tak | tak decode input.tak -o output.wav";
    let [cmd, input, flag, output] = args.as_slice() else {
        return Err(usage.into());
    };
    if flag != "-o" {
        return Err(usage.into());
    }
    let bytes = match cmd.to_str() {
        Some("encode") => tak::encode(&read_wave(&fs::read(input)?)?)?,
        Some("decode") => write_wave(tak::decode(&fs::read(input)?)?)?,
        _ => return Err(usage.into()),
    };
    fs::File::create_new(output)?.write_all(&bytes)?;
    Ok(())
}

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("tak: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
