# AV2-in-AVIF round-trip

status: AV2 still decoding implemented; grid, sequence, and other cases remain open.

A standalone Cargo project in `target/bench/av2/` encodes and decodes the same
image using [maroontree](https://github.com/awxkee/maroontree) 0.1.18 and
[tealdust](https://github.com/awxkee/tealdust) 0.1.8. Both dependencies are
pinned in that project's manifest. The generated input is a 192x128 RGBA
rainbow, resized from the synthetic rainbow used in [52](52-hpvcd-heic-benchmark.md),
and does not contain a sandbox image. The source, files and decoded PNGs are
in `target/bench/av2/output/`. The encoder is not in the plugin or wheel; tealdust is now a plugin dependency.

The harness uses `maroontree::av2_image`, not the crate's root-level AV1
encoder. For alpha it calls `encode_rgba8_with_alpha`: `encode_rgba8` discards
the alpha. It passes the resulting AVIF bytes directly to
`tealdust::AvifDecoder`, inspects metadata and writes the decoded planes.

## results

On macOS with an Apple M4 and Rust 1.100.1:

| case | result |
| --- | --- |
| 8-bit lossless 4:4:4 identity RGB with alpha | Every R, G, B and A sample matched the source (24,576 samples per plane). |
| 10-bit lossless 4:4:4 identity RGB with alpha | Every R, G, B and A sample matched the generated 10-bit source, including nonzero low bits. |
| 12-bit lossless 4:4:4 identity RGB with alpha | Every R, G, B and A sample matched the generated 12-bit source, including nonzero low bits. |
| 8-bit lossy 4:2:0, 4:2:2 and 4:4:4 with alpha | All decoded with the requested layout; every alpha sample matched the original. |
| 8-bit lossy 4:4:4 without alpha | Decoded successfully and reported no alpha. |

The lossless 8-bit image is `output/444-alpha-q0.avif` and the decoded PNG is
`output/decoded-lossless.png`. The three AV2 alpha images have `av02` items and
`av2C` codec configuration; the generated file's `ftyp` declares `avif` and
`av2f`. The lossy 4:4:4 PNG is converted from tealdust's YUV planes using the
file's full-range BT.601 matrix in a small Python script; its 46.35 dB RGB PSNR
is specific to this image, that conversion and quality 80, not a codec
comparison.

To rerun the core experiment from the repository root:

```sh
cargo build --release --manifest-path target/bench/av2/Cargo.toml
./target/bench/av2/target/release/imageseqs-av2-experiment 444 alpha 0
./target/bench/av2/target/release/imageseqs-av2-experiment 420 alpha 80
./target/bench/av2/target/release/imageseqs-av2-experiment 422 alpha 80
./target/bench/av2/target/release/imageseqs-av2-experiment 444 alpha 80
./target/bench/av2/target/release/depth 10
./target/bench/av2/target/release/depth 12
```

The high-depth harness forms its input from eight-bit values with deliberately
varying low bits; it is a precision test rather than native HDR content. The
image was small and encoded with one thread, so these timings and files are not
a throughput benchmark.

## plugin and compatibility

The release plugin tested before integration refused the generated AV2 file at probe with `no
reader here knows its format`. The installed libheif 1.23.7 and libavif 1.4.2
also cannot open this AV2 sample. The two Rust crates have the same author; a
successful round-trip alone is not independent AV2 conformance or evidence
that unrelated AV2 encoders are compatible.

The new decoder identifies `av02` and `av2C`, retains the coded depth,
orientation, ICC and color metadata, and decodes alpha only when requested.
AV2 grids, sequences, clean apertures, premultiplied alpha, color YUV without a
named matrix, and dimensions incompatible with subsampling remain unsupported.
Independent AV2 samples and cross-platform conformance tests are still needed.

The committed `tests/fixtures/av2-*` files use the same 192x128 rainbow. The
lossless RGB and gray+alpha files cover 8, 10 and 12 bits; high-depth samples
are `(value << (depth - 8)) | ((pixel_index * 5 + channel) & ((1 << (depth -
8)) - 1))`, with channel 0 for red/gray and 3 for alpha. The YUV fixtures use
quality 80 with lossless alpha at each of the three subsampling layouts and
three depths. The rotated fixture adds an `irot` property and the existing
`icc-srgb.icc`. `tests/readalpha.vpy` compares every lossless sample and checks
the layout, metadata and alpha; Rust tests also compare the decoded YUV planes
against tealdust's standalone AVIF API and verify that a color-only read skips
a broken alpha item. The local generators are in `target/bench/av2/src/bin/`.
