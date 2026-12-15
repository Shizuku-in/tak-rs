# tak-rs

TAK lossless audio codec. Supports 8-, 16-, and 24-bit PCM.

| Encoder | Channels | Sample rate |
| --- | --- | --- |
| TAK 2.x (default) | 1–6 | 8–192 kHz |
| TAK 1.x (`--legacy`) | 1–2 | 8–96 kHz |

See the [unofficial TAK format draft](docs/format.md) for decoding rules and test vectors.

## Quick start

Build with Rust 1.94 or later.

```sh
cargo build --release
target/release/tak encode input.wav -o output.tak
target/release/tak verify output.tak
target/release/tak decode output.tak -o restored.wav
```

`verify` checks frame CRCs and the audio MD5 when present. Run `target/release/tak --help` for all commands.

## Common options

| Option | Effect |
| --- | --- |
| `encode --fast` or `--high` | Favor speed or smaller files. |
| `encode --threads N` | Encode up to N frames in parallel. |
| `--no-wave` | Discard the original WAV metadata. |
| `encode --cue album.cue` | Embed a single-file UTF-8 cue sheet. |
| `decode --track 2` | Extract track 2 from the cue sheet. |
| `decode --start 44100 --samples 22050` | Extract audio from 1.0 to 1.5 s at 44.1 kHz. Both values count samples per channel. |
| `decode --recover` | Scan a seekable file for intact headers and replace missing audio with silence. |

Use `-` for stdin or stdout. Encoding to stdout requires a known length and omits the MD5 and legacy seek table. For piped WAV with an unknown length, use `encode --ignore-size - -o output.tak`.

## Rust API

Use `tak::Encoder` and `tak::Decoder` for streaming, or `tak::encode` and `tak::decode` for complete buffers. Run `cargo doc --open` for examples.

## Tests

Run `cargo test` for the standard suite. For the optional TAKC 2.3.3 interoperability test, omit `TAKC_RUNNER` when running natively.

```sh
TAKC=/path/to/Takc.exe TAKC_RUNNER=wine cargo test --release --test interop -- --ignored
```
