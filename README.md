# tak-rs

TAK lossless audio codec for 16-bit and 24-bit mono or stereo PCM. Encodes TAK 2.x and decodes TAK 1.x and 2.x.

## Usage

```sh
cargo build --release
target/release/tak encode input.wav -o output.tak
target/release/tak decode output.tak -o restored.wav
```

The CLI loads the entire file into memory and preserves only PCM samples. It discards tags and other metadata.

## Tests

Run `cargo test` for regression tests. To compare both codec directions with TAKC 2.3.3, set `TAKC` to the executable path and omit `TAKC_RUNNER` when running natively.

```sh
TAKC=/path/to/Takc.exe TAKC_RUNNER=wine cargo test --release --test interop -- --ignored
```
