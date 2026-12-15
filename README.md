# tak-rs

TAK lossless audio codec in safe Rust with no dependencies. Encodes and decodes TAK 1.x and 2.x for 8, 16 and 24-bit PCM.

## Usage

```sh
cargo build --release
target/release/tak encode input.wav -o output.tak
target/release/tak info output.tak
target/release/tak verify output.tak
target/release/tak decode output.tak -o restored.wav
target/release/tak decode --start 44100 --samples 22050 output.tak -o clip.wav
```

The default TAK 2.x encoder supports up to six channels at 8–192 kHz. Use `encode --legacy` for TAK 1.x mono or stereo at 8–96 kHz. Legacy files preserve speaker assignments only in the original WAV header.

Use `--fast` for speed or `--high` for compression. Add `--threads 4` to encode four frames in parallel. The default is one thread.

Full decodes check frame CRCs and any stored audio MD5. File encoding preserves up to 1 MiB of WAV metadata unless you pass `--no-wave`. Clips count samples per channel from zero and use a new WAV header.

`decode --recover` can rebuild stream information from intact frame headers in a seekable file. It replaces missing audio with silence, reports the affected sample ranges and skips MD5 verification if samples were lost.

Use `encode --cue album.cue` to embed a single-file UTF-8 cue sheet. `tak tags album.tak` lists APEv2 fields, `tak cue album.tak` prints the sheet and `tak decode --track 2 album.tak -o track.wav` extracts a track between consecutive `INDEX 01` positions.

Use `-` for stdin or stdout. Encoding to stdout requires a known length and omits the MD5 and legacy seek table. Use `encode --ignore-size - -o output.tak` for piped WAV with a placeholder length.

Use `Decoder` and `Encoder` for streaming or `decode` and `encode` for complete buffers. `Decoder::read_samples` fills an interleaved PCM buffer and `next_frame` borrows a frame. Run `cargo doc --open` for the Rust API.

## Tests

Run `cargo test` for regression tests. To compare both directions with TAKC 2.3.3, omit `TAKC_RUNNER` when running natively.

```sh
TAKC=/path/to/Takc.exe TAKC_RUNNER=wine cargo test --release --test interop -- --ignored
```
