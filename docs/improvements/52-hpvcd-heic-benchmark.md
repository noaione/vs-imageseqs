# hpvcd HEIC benchmark

status: experiment, not integrated into the distributed plugin.

[hpvcd](https://github.com/awxkee/hpvcd) 0.3.6 at revision
`37b56dc3558fc409e02cc348b880542216fa4f23` can return native YUV planes.
An isolated copy of the workspace in `target/bench/hpvcd/project` tries it on
unrotated, alpha-free, eight-bit gray and YUV stills. It checks the coded chroma
and clean aperture before decoding, copies the visible rows, and falls back to
libheif if the file or output is unsuitable. The experiment uses one hpvcd
thread per frame; the existing prefetch pool can already decode several frames.
The normal workspace, its dependency graph and its wheels are unchanged.

## measurements

Apple M4, macOS, Rust release builds, local libheif 1.23.7. Two images were
encoded with `heif-enc --no-alpha -q 80 -p x265:pools=4` from
`sandbox/png/snek - p001.png` (colour) and `p003.png` (gray); both are
3672x5274. A third was encoded from `p000.png` (3312x4717), whose odd height
forces the existing 4:4:4 libheif output. `target/bench/hpvcd/plugin-bench.py`
creates a new `Read` clip for each frame with `prefetch=0` and
`apply_rotation=False`, alternates the two plugin binaries over three rounds,
and times `get_frame`. These are the best of three, in seconds:

| image | libheif | experimental plugin | speedup |
| --- | ---: | ---: | ---: |
| colour, YUV420P8 | 0.4711 | 0.2875 | 1.64x |
| gray, Gray8 | 0.3918 | 0.2479 | 1.58x |
| odd-sized colour, libheif fallback | 0.4483 | 0.4555 | 0.98x |

The script hashes every returned plane and checks the format and dimensions;
all three images matched between builds in every round. This is a small corpus,
not proof that the decoders agree for all HEVC streams. The first adapter tried
the decode before checking the coded chroma: the odd-sized file was decoded
twice and took 0.70–0.79 s. Checking the header first avoids that regression.

A separate decoder-level test, `target/bench/hpvcd/src/main.rs`, includes file
reading and copies the visible native YUV planes. On the even-sized colour image,
all samples matched; three passes took 0.462–0.468 s with libheif,
0.266–0.277 s with one hpvcd thread, and 0.089–0.090 s with four hpvcd threads.
The four-thread result is not a plugin throughput result and does not establish
that four threads per frame helps alongside prefetch workers.

## validation and next steps

The unmodified `tests/readalpha.vpy` fails on both builds at
`heic-yuv400p16.heic`: the installed libheif reports that the decoded depth
and signaled depth disagree. A local copy of the validator that excludes the
four `p16` fixtures passes on both builds, including the fourteen-bit, alpha,
rotation and animation checks. Those exclusions are specific to this machine;
they do not establish that the full validator passes.

Before shipping this adapter, test more real-world HEIC files and compare every
plane and property, including crops, orientation, malformed inputs, and the
`ReadAlpha` path. The support check below expands the initial 8-bit comparison. hpvcd rejects
14-bit input, so libheif must remain available. Check that unsupported files
fall back without first paying for a full decode, measure peak memory and
prefetch throughput, and test all wheel targets. The experimental code's safety
and fallback behavior have not been audited for release, and its skipped
formats are not evidence that hpvcd can replace libheif. A shipped dependency
also needs its license text and notices included in the wheel.

## support check

A follow-up check compared hpvcd's native planes with libheif 1.23.7, using
`target/bench/hpvcd/src/bin/support.rs`. It ignores libheif's container
transformations so both decoders are compared on the stored picture. Samples
are compared as integers at their native depth, with every visible row checked.
The generated images use the local x265 through `heif-enc`; `target/bench/hpvcd/support`
holds them and the logs are in `support-results.txt` and
`support-extra-results.txt` in the parent directory.

| case | result |
| --- | --- |
| 8/10/12-bit 4:2:0, 4:2:2 and 4:4:4 | Every native sample matched on each of nine generated 536x768 even-sized images and nine padded images with a clean aperture. |
| 10/12-bit monochrome | Every native sample matched on the generated 536x768 images and the two existing small fixtures. |
| 14-bit monochrome, 4:2:0, 4:2:2 and 4:4:4 | hpvcd rejected each existing fixture with `Unsupported bit depth 14`. |
| 16-bit fixtures | hpvcd rejected all four with `Unsupported bit depth 16`. On this machine libheif also fails the monochrome fixture as described above. |
| Alpha | Every native alpha and color sample matched on the existing 8-bit gray and color fixtures, and generated 8/10/12-bit color images. The generated alpha was constant; the existing fixtures vary alpha. |
| Tiled grid | Color planes matched for generated 8/10/12-bit 4:2:0 3x3 grids, including an odd-width edge. A grid with varying alpha did not: see below. |
| Identity-matrix RGB | Every sample of a generated lossless 8-bit image matched after mapping HEVC's GBR plane order to libheif's RGB planes. The primary still in `animation.heic` also matched in stored plane order, including alpha. This does not test its sequence track. |
| AV1 in a HEIC container | hpvcd rejected `heic-av1.heic` because it has no HEVC `hvcC` property; libheif's AV1 path is still needed. |
| ICC and nclx | On one generated file containing both, the 588 ICC bytes matched libheif and hpvcd reported the encoded BT.2020/PQ/matrix-9/limited-range values. |

A generated 8-bit lossless 3x3 grid with a varying alpha ramp exposes an
alpha-grid error. libheif returned every one of the 411,648 original alpha
samples; hpvcd differed at 344,784 samples. At pixel (256, 0), the original and
libheif are 0 while hpvcd is 255. The comparison is in
`target/bench/hpvcd/src/bin/alpha_truth.rs`. A non-grid image of the same ramp
matched libheif. The earlier grid's color-plane match does not establish alpha
support, and a grid with alpha must fall back until this is fixed or handled.

A clean aperture and orientation need special care. For `alpha-rgba8.heic`,
hpvcd's native and RGB APIs returned 64x64 and exposed the clean-aperture
metadata; the displayed image is 3x2. A caller must crop it. The raw YUV API
also leaves orientation to its caller. Its RGB API applies orientation, but
has a reproducible mirroring error on these generated files: a horizontal flip
is reported and applied as vertical, and vice versa; a horizontal flip plus a
90-degree rotation is treated as a rotation alone. Using lossless RGB removes
color conversion from the comparison: the untransformed and 90-degree rotated
images matched libheif exactly, whereas the two single flips differed in
1,189,042 of 1,234,944 channel samples and the combined transform differed in
1,041,828. `target/bench/hpvcd/src/bin/display.rs` performs this comparison.
The existing plugin reads the container orientation separately and could use
that instead of hpvcd's, but any adapter must handle crop and transforms before
using these files.

These tests show that 10/12-bit and alpha support are viable candidates for an
adapter; they do not yet implement those paths in the experimental plugin.
They also do not establish HEIC sequence playback support: hpvcd's still API
was checked only on the sequence file's primary item, and its video API takes
HEVC elementary streams, not the HEIF sample table and timeline.
