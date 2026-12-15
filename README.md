# tak-rs

TAK lossless audio codec in safe Rust with no dependencies. Encodes TAK 2.x and decodes TAK 1.x and 2.x for 8, 16 and 24-bit PCM at 8–192 kHz with up to six channels.

## Usage

```sh
cargo build --release
target/release/tak encode input.wav -o output.tak
target/release/tak info output.tak
target/release/tak verify output.tak
target/release/tak decode output.tak -o restored.wav
target/release/tak decode --start 44100 --samples 22050 output.tak -o clip.wav
```

Use `encode --fast` for speed or `encode --high` for compression. All three settings are lossless. Add `--threads 4` to encode four frames in parallel. The default is one thread.

Full decodes check frame CRCs and any stored audio MD5. They restore up to 1 MiB of WAV metadata from files. Use `--no-wave` to discard it. Clips count samples per channel from zero and use a new WAV header.

`decode --recover` scans a seekable file for the next valid frame header, replaces missing audio with silence and reports affected sample ranges. Missing audio disables whole-file MD5 verification.

Use `encode --cue album.cue` to embed a single-file UTF-8 cue sheet. `tak tags album.tak` lists APEv2 fields, `tak cue album.tak` prints the sheet and `tak decode --track 2 album.tak -o track.wav` extracts a track between consecutive `INDEX 01` positions.

Use `-` for stdin or stdout. Encoding to stdout requires a known length and omits the MD5. Use `encode --ignore-size - -o output.tak` for piped WAV with a placeholder length.

The library provides `Decoder` and `Encoder` for streaming and `decode` and `encode` for complete buffers.

## Tests

Run `cargo test` for regression tests. To compare both directions with TAKC 2.3.3, omit `TAKC_RUNNER` when running natively.

```sh
TAKC=/path/to/Takc.exe TAKC_RUNNER=wine cargo test --release --test interop -- --ignored
```
