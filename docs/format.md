# TAK bitstream

<!-- SPDX-License-Identifier: MPL-2.0 -->

This unofficial draft describes integer PCM in TAK 1.x (codec 0) and TAK 2.x (codecs 2 and 4). It follows independent analysis of TAK files and the decoder in `tak-rs` 0.1.0.

Limits describe the supported subset. **Observed** marks results from specific tools, **Writer** marks choices made by `tak-rs`, and **Unknown** marks unresolved fields.

[Container](#container) · [Frames](#frames) · [Codecs 2 and 4](#codecs-2-and-4) · [Codec 0](#codec-0) · [Seeking](#seeking) · [Test vectors](#test-vectors)

## Bit conventions

Read fields in the order shown, starting at the least significant bit of each byte. The first bit read has weight 1. Fields can cross byte boundaries. Aligned multibyte integers are little-endian. All indices and byte offsets start at zero.

| Notation | Meaning |
| --- | --- |
| `U(n)`, `S(n)` | Read `n` unsigned or two's-complement bits. `U(0)` consumes nothing and returns 0. |
| `Z(k)` | Count zero bits until a one or `k` zeros. Consume the one only if fewer than `k` zeros were read. |
| `shift()` | Read `U(1)`. Zero gives 0, one gives `1 + U(4)`. |
| `a[i..j]` | Zero-based slice, excluding `j`. |
| `//`, `ceildiv` | Floor and ceiling division. `>>` on signed values is arithmetic. |
| `i16(x)` | Keep the low 16 bits and interpret them as signed. |
| `unfold(x)` | `x // 2` for even `x`, `-1 - x // 2` for odd `x`. This maps 0, 1, 2, 3 to 0, −1, 1, −2. |

Use wrapping signed 32-bit arithmetic for signal reconstruction, including filter products and sums. Use wide, checked arithmetic for bit counts, positions, lengths and offsets. Sample positions and lengths always count samples **per channel**.

### CRC-24

Each protected region ends on a byte boundary. Fill any unused high bits of its last byte with zeros. Include that byte in the CRC, then store the low, middle and high bytes of the result. Reset the CRC for each region.

```text
r = 0xb704ce
for byte in region
    r = r XOR (byte << 16)
    repeat 8 times
        top = r & 0x800000
        r = (r << 1) & 0xffffff
        if top != 0
            r = r XOR 0x864cfb
```

ASCII `123456789` gives `0x21cf02`, stored as `02 cf 21`. The CRC processes each byte high bit first even though fields are packed low bit first.

## Container

```text
74 42 61 4b       "tBaK"
metadata blocks
00 00 00 00       end of metadata
audio frames      through the frame with the last flag
optional tags     e.g. APEv2 followed by an optional ID3v1 tag
```

A metadata header consists of `U(7)` ID, one bit of **unknown** meaning and `U(24)` byte length. Mask the ID with `0x7f` when reading the first byte. The length counts everything after the four-byte header up to the next block. For IDs 1–4, 6 and 7 it includes a three-byte CRC computed over the body alone. Skip unrecognized IDs by length. Require exactly one stream information block before the terminator.

| ID | Body in wire order, excluding CRC |
| --- | --- |
| 0 | Terminator. Length zero, no CRC. |
| 1 | [Stream information](#stream-information), zero-padded to a byte. |
| 2 | `U(21)` entry count, `U(11) + 1` stride in frames, then one `U(40)` byte offset per entry. See [seeking](#seeking). |
| 3 | `U(24)` header length, `U(24)` trailer length, then those two byte strings from the original WAV. The trailer includes any PCM padding. |
| 4 | At least three bytes in patch, minor, major order. Extra bytes are encoder-specific. |
| 5 | **Writer** fills unused space with zeros. The reader skips the full length without a CRC check. |
| 6 | 16-byte MD5 digest of the decoded PCM. |
| 7 | `U(40)` offset of the last frame from the first frame, then `U(24)` total bytes in the last frame, including both CRCs. |

For the MD5, interleave channels in output order. Serialize each signed PCM value as `x + 128` for 8 bits, or as the low two or three bytes in little-endian order for 16 or 24 bits. Exclude WAV headers, padding, trailers and tags. For example, signed 8-bit values `[-31, -30, -29]` hash as the three bytes `61 62 63`.

### Stream information

The fixed part is 80 bits. Offsets are relative to its first bit, including when embedded in a frame header.

| Bit | Width | Field |
| --- | --- | --- |
| 0 | 6 | Codec ID. 0 selects the legacy syntax, 2 mono or stereo, 4 mapped channels. |
| 6 | 4 | Encoder preset hint. See the observation below. |
| 10 | 4 | Frame size code `f`. |
| 14 | 35 | Total samples `T`. Zero means unknown. |
| 49 | 3 | Sample type. Only 0, integer PCM, is covered. |
| 52 | 18 | Sample rate `R` in Hz minus 6000. |
| 70 | 5 | Storage width `B` in bits minus 8. |
| 75 | 4 | Channel count `C` minus 1. |
| 79 | 1 | Extended layout present. |

If the layout bit is set, read the significant bit count as `U(5) + 1`, at most `B`, then a speaker assignment flag `U(1)`. If that flag is one, read `C` speaker IDs of six bits each in channel order. Zero means unspecified. ID `n` corresponds to WAV mask bit `n - 1` where representable. The PCM storage width stays `B`.

The decoder accepts `R` from 6000 through 262144, `B` of 8, 16 or 24, and `C` from 1 through 6. Codecs 0 and 2 allow at most two channels. Reject `f > 9` or a nominal frame length `F > 16384`.

| `f` | `F` in samples per channel |
| --- | --- |
| 0, 1, 2, 3 | `(R * [3, 4, 6, 8][f]) // 32` |
| 4, 5, 6 | 4096, 8192, 16384 respectively |
| 7, 8, 9 | 512, 1024, 2048 respectively |

**Observed** — For fixed frame sizes, TAKC 2.3.3 rejected nominal durations above 250 ms, even for a one-sample file. Keep `4 * F <= R`. For example, a 4096-sample frame worked at 16384 Hz and failed at 16383 Hz.

**Observed** — Across all 15 TAKC 2.3.3 preset combinations, bits 6–9 equal the preset number (0–4). Block 4 contains `03 03 02` followed by `preset + 16 * level`, with levels 0, 1 and 2 for the default, `e` and `m` respectively. For example, `-p4m` gives `03 03 02 24`. Neither hint selects the payload syntax.

## Frames

Each frame has two independently checked regions. There is no general compressed payload length field. Decode the specified number of samples to find the payload end.

| Order | Header field |
| --- | --- |
| 1 | `U(16) = 0xa0ff`, bytes `ff a0`. |
| 2 | `U(3)` flags. Bit 0 marks the last frame, bit 1 repeats stream information, bit 2 is unsupported. |
| 3 | `U(21)` frame number, starting at zero and wrapping modulo `2^21`. |
| 4 | If last, read `N = U(14) + 1` followed by two bits. Write them as zero. Require `N <= F`. Otherwise `N = F` and all 16 bits are absent. |
| 5 | If bit 1 is set, read stream information directly, then `e = U(6)`. If `e & 1` is set, consume another 25 bits. |
| 6 | Zero padding and CRC-24 over the entire header starting at `ff a0`. |

Repeated stream information has no block header, alignment or separate CRC. A zero repeated count can inherit `T` from metadata. The other decoded stream parameters must agree. For compatibility, include a known total in the file header when possible.

**Observed** — TAKC 2.3.3 decoded the same PCM for all four settings of the two bits after the final length in codecs 0, 2 and 4. The `tak-rs` 0.1.0 reader treats the whole field as a 16-bit length minus one, so it requires the upper two bits to be zero.

**Unknown** — The meaning of those two bits, the optional 25 bits and the syntax selected by flag bit 2 remain unresolved. TAKC 2.3.3 accepted `e = 0` and `e = 1` in the [example file](#a-55-byte-file) but rejected each of bits 1–5 set alone. The writer uses `e = 0`.

The payload begins immediately after the header CRC and ends with its own zero padding and CRC-24. There is no alignment between channels or subframes. Frame `j` starts at sample `j * F` using the unwrapped index. Require `j * F + N < 2^35`. With a known total, require `j * F + N <= T` and the last flag exactly when equality holds. The final frame can be full.

### Reconstructing PCM

For **all codecs**, when `N < 16`, read `N` values of `S(B)` for each channel in ascending order. This raw path has no map, shift, predictor or stereo fields. Even 8-bit values are signed here.

For longer frames, decode each channel into a plane of `N` integers. The first value is stored separately. Channel transforms only affect the remaining `M = N - 1` values, called the tail. All prediction history is local to the frame. After channel reconstruction, check each sample fits `S(B)` and interleave the planes by sample, then channel.

Both codec families undo finite differences with the following operation. The first value of each lower-order difference is already in place.

```text
integrate(a, d)
    for k from d down to 1
        for i from k to len(a) - 1
            a[i] = a[i] + a[i - 1]
```

## Codecs 2 and 4

Set `A = 8 * ceildiv(R, 2048)`. All subframe and stereo cuts below are **absolute offsets into the tail** in units of `A`. At 44100 Hz, `A = 176`. A cut of 1 starts the next part at plane index 177.

- For codec 2, read one [channel](#channel) per plane in order. For stereo, read the [pair transforms](#pair-transforms) after both channels. Mono has no pair bits.
- For codec 4, follow the [channel map](#channel-map). The map supplies all pair transforms.

After restoring all pairs, apply `integrate(plane, d)` to each whole plane, including its first value. Then left-shift every value by that channel's stored shift.

### Channel map

Read `U(1)`. Zero gives one independent entry per channel in order. Otherwise read `U(4) + 1` entries, at most `C`. Read the entire map before any channel data.

Each entry starts with target index `t = U(4)`. If the next bit is zero, mode 0 codes only `t`. Otherwise select `mode = [1, 3, 4, 6][U(2)]` and read source index `s = U(4)`. Indices must be below `C`.

| Mode | Planes to read in this entry | Required state |
| --- | --- | --- |
| 0 | `t` | `t` is new |
| 3 | `s` then `t` | Both distinct and new |
| 1, 4, 6 | `t` only | `s` already restored, `t` new |

Process entries in map order. For each nonzero mode, read any filter parameters immediately after the target channel. Restore the pair of tails using `s` as left and `t` as right. All channels must be supplied exactly once. Defer integration until all references have been used.

For example, [surround.tak](../tests/data/surround.tak) has three entries `(t, mode, s)` equal to `(1, 3, 2)`, `(3, 1, 2)` and `(4, 3, 0)`. Read planes 2, 1, 3, 0, 4 in that order. Restore the first pair before using channel 2 to reconstruct channel 3.

### Channel

Read `z = shift()` with `z < B`, the first sample `S(B - z)` and integration order `d = U(2)`. Read `K = U(3) + 1` subframes. Read all `K - 1` cuts as `U(6) * A`. Append the implicit final end `M`. Ends must increase strictly from zero.

For each subframe of length `L`, read a predictor bit. Zero gives [residuals](#modern-residuals) of length `L` directly. For one, read in this order.

1. Select order `P` by `U(4)` into `[4, 8, 12, 16, 24, 32, 48, 64, 80, 96, 128, 160, 192, 224, 256]`. Index 15 is invalid.
2. Only for a noninitial subframe, read a reuse bit. If set, use the last `P` reconstructed values from the immediately preceding subframe, which must contain at least `P` values.
3. Without reuse, require `L > P`. Read `w = U(2)` in 0–2, decode `P` residuals and integrate them at order `w`. These warmup values occupy the first `P` positions of this subframe.
4. Read predictor shift `h = shift()` and the [coefficients](#reflection-coefficients). Decode `L` residuals with reuse or `L - P` otherwise.
5. Restore in time order. Each new value is `predict(history, taps, h, q) - residual`. Use the preceding `P` reconstructed tail values, oldest first. The separately stored first sample never enters this history.

### Reflection coefficients

Read `p = 5 + U(1)`. If the next bit is zero, set `r = 0`. Otherwise read `r = 1 + U(3)` and reject 8. Set `q = 10 - r`.

Read `P` reflection coefficients `k` in order. The first two are `S(10)`. The next two are `S(p + 1) << (9 - p)`. If `P > 4`, read `base = p + 1 - U(1)` once. For each remaining group of four, read `width = base - U(2)` followed by four values of `S(width) << (9 - p)`.

Expand the coefficients using the **previous** row for both members of each symmetric pair. Round at every iteration.

```text
a = []
for i from 0 to P - 1
    old = copy(a)
    for j from 0 to i - 1
        a[j] = old[j] + ((old[i - 1 - j] * k[i] + 256) >> 9)
    append k[i] << 6 to a
for j from 0 to P - 1
    taps[j] = -((a[P - 1 - j] + (16 << r)) >> (5 + r))

predict(x, taps, h, q)
    sum = 1 << (q - 1)
    for j from 0 to len(taps) - 1
        sum = sum + i16(x[j] >> h) * taps[j]
    return clamp(sum >> q, -8192, 8191) << h
```

### Modern residuals

Each call decodes a known length `L`. Warmup and prediction errors have separate calls. Read a partition bit. Zero selects one partition. For one, let `k` be the number of thresholds in `[11025, 22050, 44100]` strictly greater than `R`. Set `D = (4 * ceildiv(R, 2048)) << k` and `J = (L + D // 2) // D`. Require `2 <= J <= 128`. The first `J - 1` partitions contain `D` values each. The last takes the remainder and can be longer than `D`.

Read the first mode as `U(6)`. Read **all mode changes before any values**. For each later partition, read `n = Z(6)`.

| `n` | Next mode |
| --- | --- |
| 0, 1, 2 | Previous mode plus 0, −1, +1 respectively |
| 3, 4, 5 | Add `n - 1` if `U(1)` is zero, subtract it otherwise |
| 6 | Replace with `U(6)` |

Require every mode `m` in 0–50. Mode 0 emits zeros without consuming value bits. Other modes define a prefix width `w`, short count `s` and tail group size `g`. For `m >= 5` let `t = (m - 5) // 2`.

| `m` | `w` | `s` | `g` |
| --- | --- | --- | --- |
| 1 | 1 | 1 | 1 |
| 2 | 2 | 3 | 1 |
| 3 | 3 | 5 | 2 |
| 4 | 3 | 3 | 3 |
| 5–49 odd | `4 + t` | `11 << t` | `4 << t` |
| 6–50 even | `4 + t` | `6 << t` | `6 << t` |

Decode each value as follows. The extension bit is absent for a short prefix. Reject overflow of the unsigned 32-bit code before unfolding.

```text
x = U(w)
if x < s
    return unfold(x)
if U(1) == 0
    return unfold(x)
b = 1 << w
if x >= b - g
    q = Z(9)
    if q == 9
        a = U(3)
        if a == 7
            a = 7 + U(5)
        require a <= 29
        if a != 0
            q = 10 + U(a)
    x = x + g * q
return unfold(x + b - s)
```

### Pair transforms

In codec 2 stereo, read one split bit. If set, read `cut = U(6) * A` with `0 < cut < M`. Process `[0..cut]` then `[cut..M]`, or the entire tail when unsplit. Read `mode = U(3)` and its parameters for each part before starting the next. Codec 4 obtains the mode from the map and has no split bit.

For modes 0–3, the following equations use the **encoded** left and right values `a` and `b` at the same position.

| Mode | Left output | Right output |
| --- | --- | --- |
| 0 | `a` | `b` |
| 1 | `a` | `a + b` |
| 2 | `b - a` | `b` |
| 3 | `l = a - (b >> 1)` | `l + b` |

For modes 4–7 the source `x` is left for even modes and right for odd modes. Leave it unchanged. Read `h = shift()` and restore the other side `y`.

- **4, 5** — Read `k = S(10)`. At each position set `v = i16(x[i] >> h)` and `y[i] = (((v * k + 128) >> 8) << h) - y[i]`.
- **6, 7** — Read `P = 8 << U(1)`, then one prefix bit and one suffix bit. Require the part length `L >= P`. For each group of four taps read `w = 14 - U(3)` and four `S(w)` values. Use these taps directly in `predict` with `q = 10`.

For a centered filter let `H = P // 2`. For `H <= i <= L - H`, set `y[i] = predict(x[i-H..i+H], taps, h, 10) - y[i]`. At the first `H` positions and the last `H - 1` positions, add `x[i]` to `y[i]` when the corresponding prefix or suffix bit is set. Otherwise keep `y[i]`.

**Observed** — TAKC 2.3.3 requires at least 64 values per part for weighted prediction (4, 5) and 256 for centered FIR prediction (6, 7) with either tap count. The first sample is separate. For an unsplit pair this means `N >= 65` or `N >= 257` respectively. The same limits apply to modes 4 and 6 in a codec 4 map. The `tak-rs` decoder also accepts shorter parts, including files written by 0.1.0.

## Codec 0

The TAK 1.x syntax below applies when `N >= 16`. It has its own channel order, filter arithmetic and residual codes. Mono begins with a channel. Stereo begins with `mode = U(3)`, then the channels in the order below. The mode numbers differ from codec 2.

| Mode | Wire order | Restore the tails |
| --- | --- | --- |
| 0 | Left, right | Independent |
| 1 | Left, cross filter, right | Predict right from left |
| 2 | Right, cross filter, left | Predict left from right |
| 3 | Left, right | `right += left` |
| 4 | Right, left | `left = right - left` |
| 5 | Left, right | `left -= right >> 1`, then `right += left` |

For modes 1 and 2 require `N >= 257`. Between channels read the prefix and suffix bits, `h = U(4)`, `U(2) = 1` and a [legacy filter](#legacy-filters) of order 8. Apply the centered window and edge rules from [pair transforms](#pair-transforms) with `H = 4` and the legacy predictor.

After restoring the pair, apply each optional channel-wide filter to its own tail, leaving the first four tail values as history. Finally run `integrate(plane, 1)` on each complete plane and left-shift by the channel shift `z`.

### Legacy channels

Read `z = shift()` with `z < B`, the first sample `S(B - z)` and one filter-present bit. If set, read `h = U(4)`, `U(2) = 0` and the order-4 channel-wide filter. Save it for the step above.

Read `K = U(3) + 1` in 1–5, then `K - 1` six-bit cut indices `i`. Set each end to `boundary(i, 256, 8)` and the last end to `M`. All ends are absolute offsets into the tail and must increase strictly from zero. Round each position independently.

```text
boundary(i, divisor, alignment)
    t = (i * R) // divisor
    return ((t + alignment // 2) // alignment) * alignment
```

A legacy warmup of length `L` reads `w = U(2)` in 0–2, decodes `L` [legacy residuals](#legacy-residuals), then integrates that slice at order `w`.

For each subframe, read a predictor bit. Zero uses a warmup for the entire subframe. For one, read `h = U(4)` then index `[4, 8, 12, 16, 24, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256]` by `U(4)` to obtain `P`. Require `P` smaller than the subframe length. Read a warmup of length `P`, a legacy filter of order `P`, then legacy residuals for the remaining positions. Predict each from the preceding `P` values within the subframe.

### Legacy filters

The caller supplies `P` and `h`. Read `q = 10 - U(3)`. Only for `P >= 12` read a differential bit. Only for `P > 16` read `max_width = U(4)` and `delta_width = 2 + U(1)`.

For each group of four taps, read `width = U(4)` if `P <= 16`, otherwise `width = max_width - U(delta_width)`. Require a positive width. Read four `S(width)` taps in oldest-to-newest order. If differential coding is set, update `taps[i] -= taps[i - 1]` in ascending order from 1 through `P - 1`, using the already updated predecessor.

```text
legacy_predict(x, taps, h, q)
    sum = 0
    for j from 0 to len(taps) - 1
        v = sign(x[j]) * (abs(x[j]) >> h)
        sum = sum + v * taps[j]
    a = (abs(sum) + (1 << (q - 1))) >> q
    return (sign(sum) * min(a, 8191)) << h
```

Take magnitudes in unsigned arithmetic. The input division truncates toward zero and the prediction rounds the magnitude before restoring the sign. For subframe, channel and cross filters the reconstructed value is `legacy_predict(...) - residual`.

**Writer** uses at least two bits for a group containing −1. TAKC 1.0.4 can interpret a one-bit tap group as all zeros.

### Legacy residuals

Start with a split bit. For zero, read a single mode `m = U(6)` and, only when `m != 0`, a width field `b = U(5)`. For one, derive the partitions below, read the entire mode list, then read one shared `b = U(5)`. Finally decode each partition's values. Valid modes are 0–50. Mode 0 fills a partition with zeros and consumes no value bits. Nonzero modes require `b <= 28`.

For a split sequence of length `L`, count how many thresholds are less than or equal to `R`. Use `[16000, 32000, 48000]` for 8-bit PCM and `[11025, 22050, 44100]` otherwise. Set `divisor = 64 << count`. Starting at `i = 1`, add cuts at `boundary(i, divisor, 4)` while at least four values remain after each cut. Stop after 127 cuts. Require at least one cut and append the end `L`. At 44100 Hz the first cut is 172 for 8-bit PCM and 88 for 16-bit PCM.

For the split mode list read `kind = U(2)` and `base = U(6)`.

| Kind | Modes in partition order |
| --- | --- |
| 0 | Read `w = U(3) + 1`. For every partition, including the first, read `base + U(w)`. |
| 1 | First mode is `base`. Each later mode uses change magnitude `n = Z(9)`. |
| 2 | First mode is `base`. For each later mode read `U(2)`. Codes 1, 2, 3 add 0, −1, +1 to the previous mode. Code 0 uses `n = 2 + Z(7)`. |
| 3 | Unsupported. |

For a change magnitude `n`, zero keeps the previous mode. Nine replaces it with `U(6)`. Otherwise read a sign bit and add `n` for zero or subtract `n` for one.

The escape formulas use `limit = 0` when `b = 0`, otherwise `limit = 1 << b`. Define `bits(n)` as zero for `n <= 0` and `max(1, ceil(log2(n)))` otherwise. Widths must be nonnegative.

#### Modes 1–3

Set `p = 1 << (m - 1)` and `e = b - 1` for an unsplit sequence or `e = bits(limit - p - 3)` for split partitions.

```text
x = U(m)
if 1 <= x <= p
    return x - 1
if x > p
    return p - x
n = Z(4)
a = p + n
if n == 4
    a = a + U(e)
return a if U(1) == 0 else -a
```

#### Modes 4–50

For `m >= 7` use `t = (m - 7) // 2`.

| `m` | Width `w` | Short count `s` | Tail start `u` | Base `v` | Stride `g` |
| --- | --- | --- | --- | --- | --- |
| 4 | 3 | 4 | 6 | 4 | 2 |
| 5 | 4 | 10 | 14 | 9 | 2 |
| 6 | 4 | 4 | 12 | 10 | 4 |
| 7–49 odd | `5 + t` | `22 << t` | `28 << t` | `17 << t` | `4 << t` |
| 8–50 even | `5 + t` | `12 << t` | `26 << t` | `20 << t` | `6 << t` |

For an unsplit sequence set `e = b - 10`. For split partitions set `a = v + 9 * g`. Use `e = 0` if `limit < a + g`, otherwise `e = bits((limit - a) // g + 1)`. Here the sign bit precedes the unary code and a negative result uses the bitwise complement.

```text
x = U(w)
if x < s
    return unfold(x)
negative = U(1)
if x < u
    y = x - s // 2
else
    q = Z(9)
    if q == 9
        q = q + U(e)
    y = x - u + v + g * q
return -1 - y if negative else y
```

## Seeking

Let `base` be the byte position immediately after the metadata terminator. All type 2 and type 7 offsets are relative to `base`. Frame zero has implicit offset zero. For stride `s`, seek table entry `i` points to frame `(i + 1) * s`. Offsets must be positive and strictly increasing. A table can have zero entries.

To seek to sample `p` before EOF, locate frame `j = p // F`. Start at the nearest preceding table entry or frame zero. For the last frame, block 7 can supply the exact position. Validate the frame header and decode the whole target frame, then discard `p % F` samples per channel. When `T` is known, `p = T` selects EOF.

For resynchronization, treat `ff a0` as a candidate only. Check the header CRC, stream parameters, frame number and length. If the file header is missing, a frame with repeated stream information can establish the format. A 21-bit index alone cannot distinguish different wraps. Follow consecutive checked headers from a known position when necessary. A gap or a seek that skips unverified PCM prevents whole-stream MD5 verification.

**Writer** — `tak-rs` repeats stream information in the first frame, at roughly two-second intervals and in the last frame. Seekable output includes blocks 6 and 7, plus block 2 for codec 0. Non-seekable output omits all three.

## Test vectors

### A 55-byte file

This complete file decodes to 16 mono samples from −7 through 8 at 44100 Hz, 16 bits. Both TAKC 2.3.3 and `tak-rs` 0.1.0 produced PCM MD5 `902357fb035fb070ee76d5887eee4596`. Save the bytes with `xxd -r -p` to reproduce it.

```text
74 42 61 4b
01 0d 00 00 02 10 04 00 00 00 40 4d 09 02 2f 73 fd
00 00 00 00
ff a0 03 00 00 0f 00 02 10 04 00 00 00 40 4d 09 02 00 53 2c 66
f2 ff 05 c1 01 00 64 88 d4
```

- At byte 8, the stream information gives codec 2, `f = 4`, `F = 4096` and `T = 16`. Its CRC is `2f 73 fd`.
- At byte 25, flags 3 mark frame 0 as final with repeated stream information. The length field is 15. Header CRC is `53 2c 66`.
- At byte 46, the payload has `z = 0`, first sample −7, `d = 2`, one subframe and no predictor. The unsplit residual mode is 1. These fields consume 30 bits.
- The next three bits `111` encode +1. The prefix and extension are both 1, `Z(9) = 0` and `unfold(2) = 1`. Fourteen zero bits give fourteen zero residuals. One padding bit completes the sixth byte before CRC `64 88 d4`.
- Integration at `k = 2` turns the tail into fifteen ones. The pass at `k = 1` reconstructs the ramp.

### Repository fixtures

The digests below cover PCM only, whether or not the file stores an MD5. The expected signals are defined in [the codec tests](../tests/codec.rs).

| File | Codec | Samples per channel | PCM MD5 |
| --- | --- | --- | --- |
| [legacy.tak](../tests/data/legacy.tak) | 0 | 257 | `492851523e64d9d2cc363471cb6ebf15` |
| [legacy8.tak](../tests/data/legacy8.tak) | 0 | 257 | `4cc3996e82454c412507d3514288574a` |
| [stereo.tak](../tests/data/stereo.tak) | 2 | 1037 | `9906a18b48f65abd16ee9a26ee27c06f` |
| [bit24.tak](../tests/data/bit24.tak) | 2 | 1024 | `b6c6aac3c0e66b289611214307187bab` |
| [surround.tak](../tests/data/surround.tak) | 4 | 257 | `bade44e8aec7aa1d9faa672f3cc92dd3` |

In `stereo.tak` the three frames start at bytes 51, 109 and 156. Block 7 gives offset 105 and size 76. The last frame starts at `51 + 105 = 156` and ends at EOF, byte offset 232. Its 21-byte header precedes 13 left samples, 13 right samples and a three-byte payload CRC. Seeking to sample 1024 should yield the stereo pair `(-24832, -24829)`.
