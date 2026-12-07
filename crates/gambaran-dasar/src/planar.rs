//! The one pass that takes an interleaved row apart into the planes it belongs
//! in.
//!
//! A decoder hands out a picture as the container stored it -- three or four
//! samples a pixel, side by side -- and a frame holds one plane a channel. The
//! walk between them is the same loop in every reader that buffers a picture
//! (`src/formats/png.rs`'s channel walk, `src/decoder.rs`'s row sinks,
//! `src/pixel.rs`'s `write_channel`), and the shape decides whether it is
//! cheap: reading the row once and writing every channel is one pass, while
//! reading it once per channel is a stride-`C` gather that reads every byte
//! three or four times.
//!
//! Two functions cover the shapes the tree writes, chosen by a channel count
//! and a sample width:
//!
//! * [`place8`] takes an eight bit row apart.
//! * [`place16be`] does it for sixteen bit big-endian samples and folds the
//!   swap into the store, which is what a sixteen bit png and a farbfeld hand
//!   over.
//!
//! Each writes only the leading `planes.len()` channels of the source, because
//! a call that hands out no alpha clip reads the fourth channel and drops it.
//!
//! The scalar walk is one pass and a plane count at a time: a zip over the
//! source's pixels and the plane rows it fills. That is the shape LLVM
//! vectorises on its own -- for three and four channels it emits the same
//! `ld3`/`ld4` a hand kernel would, in a tighter loop -- which is why the
//! aarch64 kernel below is only used for the shapes where it wins, and the
//! measurement is in `docs/improvements/48-decoder-vectorisation.md`:
//!
//! * eight bits, two channels: the kernel is 0.028 ns a pixel against the
//!   walk's 0.041, so it runs.
//! * eight bits, three and four channels: the kernel's own block is 0.101 and
//!   0.086 against the walk's 0.060 and 0.080, so the walk runs and the
//!   kernel is only reached by name from the test.
//! * sixteen bits, big endian: the compiler builds each sample from two
//!   indexed bytes and copies it, so the swap defeats its vectoriser on both
//!   architectures and a kernel wins. aarch64's covers every channel count
//!   (1.3x to 4.3x the walk); x86-64's covers one, two and four, because
//!   twenty-four bytes a pixel has no whole block, and it is 1.34x on a
//!   farbfeld, 1.16x on a gray16 page and nothing visible on a page whose
//!   inflate is most of the frame.
//!
//! The dispatch is a `#[cfg]` per architecture: NEON is in the aarch64
//! baseline, so nothing is probed there, while x86-64 asks the processor for
//! AVX2 and answers zero, which runs the whole-row walk, where it is missing.
//!
//! Both are held to a naive per-channel gather, sample for sample, by the test
//! at the bottom of this file; the kernel is also reachable by name so the test
//! runs it even where the dispatch on this machine would not pick it.

/// Writes `C` interleaved eight bit channels into the leading planes.
///
/// `planes` holds one row of every plane the call hands out, in channel order,
/// and may be shorter than `C`: a channel with no plane is read and dropped.
/// Every plane row is one sample a pixel, so the row is as long as the first.
pub fn place8<const C: usize>(source: &[u8], planes: &mut [&mut [u8]]) {
    debug_assert!((1..=4).contains(&C), "a pixel has at most four channels");
    debug_assert!(planes.len() <= C, "more planes than the row has channels");
    #[cfg(target_arch = "aarch64")]
    if C == 2 {
        // SAFETY: the kernel reads `pixels * 2` bytes from `source`, which the
        // caller sized to the row's own channel count, and writes `pixels`
        // bytes to each plane, which it sized to the row's sample count.
        let done = unsafe { neon::place8::<2>(source, planes) };
        tail8::<C>(source, planes, done);
        return;
    }
    scalar8::<C>(source, planes);
}

/// The eight bit one pass, one plane count at a time.
///
/// A zip per plane count rather than a loop over the planes: the count is
/// small but it is a runtime value, and a zip gives the compiler a fixed
/// number of destination streams to fuse into one `st1` a block.
fn scalar8<const C: usize>(source: &[u8], planes: &mut [&mut [u8]]) {
    let pixels = source.as_chunks::<C>().0.iter();
    match planes.len() {
        0 => {}
        1 => {
            let (first, _) = planes.split_first_mut().unwrap();
            for (pixel, slot) in pixels.zip(first.iter_mut()) {
                *slot = pixel[0];
            }
        }
        2 => {
            let (first, rest) = planes.split_first_mut().unwrap();
            let (second, _) = rest.split_first_mut().unwrap();
            let targets = first.iter_mut().zip(second.iter_mut());
            for (pixel, (a, b)) in pixels.zip(targets) {
                *a = pixel[0];
                *b = pixel[1];
            }
        }
        3 => {
            let (first, rest) = planes.split_first_mut().unwrap();
            let (second, rest) = rest.split_first_mut().unwrap();
            let (third, _) = rest.split_first_mut().unwrap();
            let targets = first
                .iter_mut()
                .zip(second.iter_mut())
                .zip(third.iter_mut());
            for (pixel, ((a, b), c)) in pixels.zip(targets) {
                *a = pixel[0];
                *b = pixel[1];
                *c = pixel[2];
            }
        }
        4 => {
            let (first, rest) = planes.split_first_mut().unwrap();
            let (second, rest) = rest.split_first_mut().unwrap();
            let (third, rest) = rest.split_first_mut().unwrap();
            let (fourth, _) = rest.split_first_mut().unwrap();
            let targets = first
                .iter_mut()
                .zip(second.iter_mut())
                .zip(third.iter_mut())
                .zip(fourth.iter_mut());
            for (pixel, (((a, b), c), d)) in pixels.zip(targets) {
                *a = pixel[0];
                *b = pixel[1];
                *c = pixel[2];
                *d = pixel[3];
            }
        }
        _ => unreachable!("a pixel has at most four channels"),
    }
}

/// Writes `C` interleaved sixteen bit native-order channels into the leading
/// planes.
///
/// The samples are already in the machine's byte order, which is what a
/// buffered decoder hands over, so this is the eight bit walk with two byte
/// samples and no swap to fold in. A hand block does not win here: the swap is
/// what made the big-endian kernel worthwhile, and the one pass is 1.5x to 1.6x
/// the per channel gather it replaces.
pub fn place16<const C: usize>(source: &[u8], planes: &mut [&mut [u8]]) {
    debug_assert!((1..=4).contains(&C), "a pixel has at most four channels");
    debug_assert!(planes.len() <= C, "more planes than the row has channels");
    scalar16::<C>(source, planes);
}

/// The sixteen bit walk, a zip per plane count the way the eight bit one is.
fn scalar16<const C: usize>(source: &[u8], planes: &mut [&mut [u8]]) {
    let pixels = source.chunks_exact(C * 2);
    match planes.len() {
        0 => {}
        1 => {
            let (first, _) = planes.split_first_mut().unwrap();
            let targets = first.as_chunks_mut::<2>().0.iter_mut();
            for (pixel, a) in pixels.zip(targets) {
                a.copy_from_slice(&pixel[..2]);
            }
        }
        2 => {
            let (first, rest) = planes.split_first_mut().unwrap();
            let (second, _) = rest.split_first_mut().unwrap();
            let targets = first
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(second.as_chunks_mut::<2>().0.iter_mut());
            for (pixel, (a, b)) in pixels.zip(targets) {
                a.copy_from_slice(&pixel[..2]);
                b.copy_from_slice(&pixel[2..4]);
            }
        }
        3 => {
            let (first, rest) = planes.split_first_mut().unwrap();
            let (second, rest) = rest.split_first_mut().unwrap();
            let (third, _) = rest.split_first_mut().unwrap();
            let targets = first
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(second.as_chunks_mut::<2>().0.iter_mut())
                .zip(third.as_chunks_mut::<2>().0.iter_mut());
            for (pixel, ((a, b), c)) in pixels.zip(targets) {
                a.copy_from_slice(&pixel[..2]);
                b.copy_from_slice(&pixel[2..4]);
                c.copy_from_slice(&pixel[4..6]);
            }
        }
        4 => {
            let (first, rest) = planes.split_first_mut().unwrap();
            let (second, rest) = rest.split_first_mut().unwrap();
            let (third, rest) = rest.split_first_mut().unwrap();
            let (fourth, _) = rest.split_first_mut().unwrap();
            let targets = first
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(second.as_chunks_mut::<2>().0.iter_mut())
                .zip(third.as_chunks_mut::<2>().0.iter_mut())
                .zip(fourth.as_chunks_mut::<2>().0.iter_mut());
            for (pixel, (((a, b), c), d)) in pixels.zip(targets) {
                a.copy_from_slice(&pixel[..2]);
                b.copy_from_slice(&pixel[2..4]);
                c.copy_from_slice(&pixel[4..6]);
                d.copy_from_slice(&pixel[6..8]);
            }
        }
        _ => unreachable!("a pixel has at most four channels"),
    }
}

/// Writes `C` interleaved sixteen bit big-endian channels into the leading
/// planes, swapping each sample into the machine's byte order as it goes.
///
/// A frame holds a sample the way the machine reads it, so a big-endian source
/// is one swap a sample. The swap rides on the same pass that takes the pixel
/// A frame holds a sample the way the machine reads it, so a big-endian source
/// is one swap a sample. The swap rides on the same pass that takes the pixel
/// apart rather than running over the picture afterwards. aarch64 does it in
/// its vector kernel (`ld4` gives four planes of eight samples and `rev16`
/// puts every word the right way round before the store) and so does x86-64,
/// where the compiler's own loop leaves the swap a byte load and a byte store
/// a sample and a `pshufb` turns it into one shift pair over a block.
pub fn place16be<const C: usize>(source: &[u8], planes: &mut [&mut [u8]]) {
    debug_assert!((1..=4).contains(&C), "a pixel has at most four channels");
    debug_assert!(planes.len() <= C, "more planes than the row has channels");
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: the kernel reads eight pixels of `C` two-byte samples from
        // `source` and writes eight words to each plane, both of which the
        // caller sized for the row.
        let done = unsafe { neon::place16be::<C>(source, planes) };
        tail16be::<C>(source, planes, done);
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: a block is one load of `C` two-byte samples a pixel and one
        // store to a plane, both of which the caller sized for the row.
        let done = unsafe { x86::place16be::<C>(source, planes) };
        if done == 0 {
            // A channel count the block does not cover is the whole row, and
            // the whole-row walk is the one the block was measured against.
            scalar16be::<C>(source, planes);
        } else {
            tail16be::<C>(source, planes, done);
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    scalar16be::<C>(source, planes);
}

/// The scalar sixteen bit big-endian walk a machine without the kernel runs.
#[cfg(not(target_arch = "aarch64"))]
fn scalar16be<const C: usize>(source: &[u8], planes: &mut [&mut [u8]]) {
    for (index, pixel) in source.chunks_exact(C * 2).enumerate() {
        for (channel, plane) in planes.iter_mut().enumerate() {
            let at = channel * 2;
            plane[index * 2] = pixel[at + 1];
            plane[index * 2 + 1] = pixel[at];
        }
    }
}

/// The pixels a block of 16 could not cover, eight bit.
#[cfg(target_arch = "aarch64")]
#[inline]
fn tail8<const C: usize>(source: &[u8], planes: &mut [&mut [u8]], done: usize) {
    let pixels = row_pixels8(planes);
    for index in done..pixels {
        for (channel, plane) in planes.iter_mut().enumerate() {
            plane[index] = source[index * C + channel];
        }
    }
}

/// The pixels a block of 8 could not cover, sixteen bit big endian.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline]
fn tail16be<const C: usize>(source: &[u8], planes: &mut [&mut [u8]], done: usize) {
    let pixels = row_pixels16(planes);
    for index in done..pixels {
        for (channel, plane) in planes.iter_mut().enumerate() {
            let at = (index * C + channel) * 2;
            plane[index * 2] = source[at + 1];
            plane[index * 2 + 1] = source[at];
        }
    }
}

/// Samples in one row of an eight bit plane.
#[cfg(target_arch = "aarch64")]
#[inline]
fn row_pixels8(planes: &[&mut [u8]]) -> usize {
    planes.first().map_or(0, |plane| plane.len())
}

/// Samples in one row of a sixteen bit plane.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline]
fn row_pixels16(planes: &[&mut [u8]]) -> usize {
    planes.first().map_or(0, |plane| plane.len() / 2)
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use std::arch::aarch64::*;

    use super::{row_pixels8, row_pixels16};

    /// Sixteen pixels a block: one `ld1` to `ld4` gives the channels and a
    /// store each puts them down.
    ///
    /// A 128 bit register holds sixteen eight bit samples, so a block is
    /// sixteen pixels whatever the channel count. The plane count may be
    /// shorter than the channel count, which is a colour-only read of a file
    /// with alpha: the load reads every channel and the store skips the ones a
    /// call does not hand out.
    ///
    /// # Safety
    ///
    /// `source` holds `pixels * C` bytes and every plane holds `pixels` bytes,
    /// where `pixels` is a row of `planes[0]`.
    pub(super) unsafe fn place8<const C: usize>(source: &[u8], planes: &mut [&mut [u8]]) -> usize {
        debug_assert!((1..=4).contains(&C));
        debug_assert!(planes.len() <= C);
        let pixels = row_pixels8(planes);
        let mut index = 0usize;
        while index + 16 <= pixels {
            let at = unsafe { source.as_ptr().add(index * C) };
            // SAFETY: the block reads `16 * C` bytes from the row and writes
            // sixteen bytes to every plane the caller sized to `pixels`.
            unsafe {
                match C {
                    1 => store8(planes, 0, index, vld1q_u8(at)),
                    2 => {
                        let pixel = vld2q_u8(at);
                        store8(planes, 0, index, pixel.0);
                        store8(planes, 1, index, pixel.1);
                    }
                    3 => {
                        let pixel = vld3q_u8(at);
                        store8(planes, 0, index, pixel.0);
                        store8(planes, 1, index, pixel.1);
                        store8(planes, 2, index, pixel.2);
                    }
                    4 => {
                        let pixel = vld4q_u8(at);
                        store8(planes, 0, index, pixel.0);
                        store8(planes, 1, index, pixel.1);
                        store8(planes, 2, index, pixel.2);
                        store8(planes, 3, index, pixel.3);
                    }
                    _ => unreachable!(),
                }
            }
            index += 16;
        }
        index
    }

    /// Eight pixels a block, with each sample swapped into the machine's byte
    /// order.
    ///
    /// A 128 bit register holds eight sixteen bit samples, so the block is half
    /// as wide as the eight bit one. `rev16` reverses the bytes of every word
    /// in the register, which is the whole swap.
    ///
    /// # Safety
    ///
    /// `source` holds `pixels * C * 2` bytes and every plane holds
    /// `pixels * 2` bytes, where `pixels` is a row of `planes[0]`.
    pub(super) unsafe fn place16be<const C: usize>(
        source: &[u8],
        planes: &mut [&mut [u8]],
    ) -> usize {
        debug_assert!((1..=4).contains(&C));
        debug_assert!(planes.len() <= C);
        let pixels = row_pixels16(planes);
        let mut index = 0usize;
        while index + 8 <= pixels {
            let at = unsafe { source.as_ptr().add(index * C * 2).cast() };
            // SAFETY: the block reads `8 * C * 2` bytes from the row and writes
            // sixteen bytes to every plane the caller sized to `pixels`.
            unsafe {
                match C {
                    1 => store16be(planes, 0, index, vld1q_u16(at)),
                    2 => {
                        let pixel = vld2q_u16(at);
                        store16be(planes, 0, index, pixel.0);
                        store16be(planes, 1, index, pixel.1);
                    }
                    3 => {
                        let pixel = vld3q_u16(at);
                        store16be(planes, 0, index, pixel.0);
                        store16be(planes, 1, index, pixel.1);
                        store16be(planes, 2, index, pixel.2);
                    }
                    4 => {
                        let pixel = vld4q_u16(at);
                        store16be(planes, 0, index, pixel.0);
                        store16be(planes, 1, index, pixel.1);
                        store16be(planes, 2, index, pixel.2);
                        store16be(planes, 3, index, pixel.3);
                    }
                    _ => unreachable!(),
                }
            }
            index += 8;
        }
        index
    }

    /// Stores one channel's sixteen samples at `index`, skipping a channel the
    /// call hands out no plane for.
    ///
    /// # Safety
    ///
    /// `planes[channel]` holds sixteen bytes from `index`, or there is no such
    /// plane.
    #[inline]
    unsafe fn store8(planes: &mut [&mut [u8]], channel: usize, index: usize, value: uint8x16_t) {
        if let Some(plane) = planes.get_mut(channel) {
            unsafe {
                vst1q_u8(plane.as_mut_ptr().add(index), value);
            }
        }
    }

    /// As [`store8`], for eight words with the swap applied.
    ///
    /// # Safety
    ///
    /// `planes[channel]` holds sixteen bytes from `index * 2`, or there is no
    /// such plane.
    #[inline]
    unsafe fn store16be(planes: &mut [&mut [u8]], channel: usize, index: usize, value: uint16x8_t) {
        if let Some(plane) = planes.get_mut(channel) {
            unsafe {
                vst1q_u8(
                    plane.as_mut_ptr().add(index * 2),
                    vrev16q_u8(vreinterpretq_u8_u16(value)),
                );
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {

    #[cfg(test)]
    use super::Kernel;
    use super::row_pixels16;

    /// The row through the widest block this processor has.
    ///
    /// A block is one thirty-two byte load: sixteen pixels of one channel,
    /// eight of two and four of four, because a pixel is two, four or eight
    /// bytes. Three channels has no whole block, so it answers zero and the
    /// caller's tail walks the whole row.
    ///
    /// # Safety
    ///
    /// `source` holds `pixels * C * 2` bytes and every plane holds
    /// `pixels * 2` bytes, where `pixels` is a row of `planes[0]`.
    pub(super) unsafe fn place16be<const C: usize>(
        source: &[u8],
        planes: &mut [&mut [u8]],
    ) -> usize {
        // SAFETY: a kernel is entered only where the processor reports the
        // feature it was built for, and each one reads and writes inside a
        // row the caller sized in whole pixels.
        unsafe {
            if is_x86_feature_detected!("avx2") {
                avx2::place16be::<C>(source, planes)
            } else {
                0
            }
        }
    }

    /// One kernel by name, for the module's test.
    #[cfg(test)]
    pub(super) unsafe fn forced<const C: usize>(
        kernel: Kernel,
        source: &[u8],
        planes: &mut [&mut [u8]],
    ) -> usize {
        // SAFETY: the caller checks the feature of the kernel it names, and
        // this is only reached from a test on the machine it is built for.
        unsafe {
            match kernel {
                Kernel::Avx2 if is_x86_feature_detected!("avx2") => {
                    avx2::place16be::<C>(source, planes)
                }
                _ => 0,
            }
        }
    }

    mod avx2 {
        use std::arch::x86_64::*;

        use super::row_pixels16;

        /// The pixels one block covers, which is one thirty-two byte load.
        #[inline]
        const fn block<const C: usize>() -> usize {
            match C {
                1 => 16,
                2 => 8,
                _ => 4,
            }
        }

        /// One channel's words out of a block, as a shuffle of the block's
        /// own lanes.
        ///
        /// A pixel's channels sit side by side, so channel `c`'s word is two
        /// bytes in, and a 128 bit lane holds a whole number of pixels: eight
        /// of one channel, four of two and two of four. The bytes a lane
        /// cannot supply stay zero, which the permute after the shuffle
        /// drops.
        const fn mask<const C: usize>(channel: usize) -> [i8; 32] {
            let pixels = 16 / (C * 2);
            let mut bytes = [-1i8; 32];
            let mut pixel = 0;
            while pixel < pixels {
                let from = pixel * C * 2 + channel * 2;
                bytes[pixel * 2] = from as i8;
                bytes[pixel * 2 + 1] = (from + 1) as i8;
                pixel += 1;
            }
            let mut at = 16;
            while at < 32 {
                bytes[at] = bytes[at - 16];
                at += 1;
            }
            bytes
        }

        /// The dword a lane's words are joined at, which is what packs the two
        /// lanes' halves of a plane together.
        ///
        /// A lane holds a whole number of pixels, so its words are one or two
        /// dwords: four pixels of two channels make two, and a four channel
        /// block makes one. The second lane's dwords start at four.
        const fn join<const C: usize>() -> [i32; 8] {
            let dwords = 16 / (C * 2) / 2;
            let mut index = [0i32; 8];
            let mut at = 0;
            while at < dwords {
                index[at] = at as i32;
                at += 1;
            }
            let mut lane = 0;
            while lane < dwords {
                index[dwords + lane] = (4 + lane) as i32;
                lane += 1;
            }
            index
        }

        /// # Safety
        ///
        /// The processor must have AVX2, and the row must be sized the way
        /// [`place16be`](super::place16be) documents.
        #[target_feature(enable = "avx2")]
        pub(super) unsafe fn place16be<const C: usize>(
            source: &[u8],
            planes: &mut [&mut [u8]],
        ) -> usize {
            if !matches!(C, 1 | 2 | 4) {
                return 0;
            }
            let pixels = row_pixels16(planes);
            let block = block::<C>();
            // SAFETY: SSE2 is in the x86-64 baseline, and every index is built
            // from constants the compile time resolves.
            let masks = unsafe {
                [
                    load(mask::<C>(0)),
                    load(mask::<C>(1)),
                    load(mask::<C>(2)),
                    load(mask::<C>(3)),
                ]
            };
            let join = unsafe { load_i32(join::<C>()) };
            let mut index = 0usize;
            while index + block <= pixels {
                // SAFETY: the block reads `block * C * 2` bytes, which is the
                // thirty-two the load takes, and writes `block * 2` to every
                // plane the caller sized to `pixels` samples.
                unsafe {
                    let at = source.as_ptr().add(index * C * 2);
                    let words = swap(_mm256_loadu_si256(at.cast()));
                    if C == 1 {
                        store::<32>(planes, 0, index, words);
                    } else {
                        for (channel, mask) in masks.iter().enumerate().take(planes.len().min(C)) {
                            let plane = _mm256_permutevar8x32_epi32(
                                _mm256_shuffle_epi8(words, *mask),
                                join,
                            );
                            if C == 2 {
                                store::<16>(planes, channel, index, plane);
                            } else {
                                store::<8>(planes, channel, index, plane);
                            }
                        }
                    }
                }
                index += block;
            }
            index
        }

        /// The mask as a vector, which is a load from the constant the
        /// compile time built.
        #[target_feature(enable = "avx2")]
        #[inline]
        unsafe fn load(bytes: [i8; 32]) -> __m256i {
            unsafe { _mm256_loadu_si256(bytes.as_ptr().cast()) }
        }

        /// As [`load`], for the join index.
        #[target_feature(enable = "avx2")]
        #[inline]
        unsafe fn load_i32(index: [i32; 8]) -> __m256i {
            unsafe { _mm256_loadu_si256(index.as_ptr().cast()) }
        }

        /// Puts every word the way the machine reads it. The source states
        /// sixteen bit samples big endian, and a shift pair is that swap.
        #[target_feature(enable = "avx2")]
        #[inline]
        unsafe fn swap(words: __m256i) -> __m256i {
            _mm256_or_si256(_mm256_srli_epi16(words, 8), _mm256_slli_epi16(words, 8))
        }

        /// Writes one channel's block, skipping a channel the call hands out
        /// no plane for.
        ///
        /// # Safety
        ///
        /// `planes[channel]` holds `BYTES` bytes from `index * 2`, or there is
        /// no such plane.
        #[target_feature(enable = "avx2")]
        #[inline]
        unsafe fn store<const BYTES: usize>(
            planes: &mut [&mut [u8]],
            channel: usize,
            index: usize,
            value: __m256i,
        ) {
            let Some(plane) = planes.get_mut(channel) else {
                return;
            };
            let at = unsafe { plane.as_mut_ptr().add(index * 2) };
            // SAFETY: the caller sized the plane to hold the word of every
            // pixel of the row, and this block starts at `index`.
            unsafe {
                match BYTES {
                    32 => _mm256_storeu_si256(at.cast(), value),
                    16 => _mm_storeu_si128(at.cast(), _mm256_castsi256_si128(value)),
                    _ => _mm_storel_epi64(at.cast(), _mm256_castsi256_si128(value)),
                }
            }
        }
    }
}

/// One kernel by name, which is what this module's test uses to run the kernel
/// the dispatch on this machine would not pick.
#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kernel {
    #[cfg(target_arch = "x86_64")]
    Avx2,
    #[cfg(target_arch = "aarch64")]
    Neon,
}

/// Every kernel this architecture can be asked to run by name.
#[cfg(all(test, target_arch = "x86_64"))]
pub const KERNELS: &[(&str, Kernel)] = &[("avx2", Kernel::Avx2)];
#[cfg(all(test, target_arch = "aarch64"))]
pub const KERNELS: &[(&str, Kernel)] = &[("neon", Kernel::Neon)];

/// Runs the named eight bit kernel over the whole row, dispatching nothing.
#[cfg(all(test, target_arch = "aarch64"))]
pub fn place8_forced<const C: usize>(source: &[u8], planes: &mut [&mut [u8]], kernel: Kernel) {
    let Kernel::Neon = kernel;
    // SAFETY: the test sizes `source` and every plane row the way `place8`
    // documents, and this is the only machine the kernel is built for.
    let done = unsafe { neon::place8::<C>(source, planes) };
    tail8::<C>(source, planes, done);
}

/// Runs the named sixteen bit big-endian kernel over the whole row.
#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn place16be_forced<const C: usize>(source: &[u8], planes: &mut [&mut [u8]], kernel: Kernel) {
    // SAFETY: the test sizes `source` and every plane row the way `place16be`
    // documents, and a kernel is entered only where the processor reports the
    // feature it is built for.
    #[cfg(target_arch = "aarch64")]
    let done = {
        let Kernel::Neon = kernel;
        unsafe { neon::place16be::<C>(source, planes) }
    };
    #[cfg(target_arch = "x86_64")]
    let done = unsafe { x86::forced::<C>(kernel, source, planes) };
    tail16be::<C>(source, planes, done);
}

use crate::{
    decoder::PlaneRows,
    error::{ImgSeqError, Result},
    layout::ColorType,
};

fn checked_packed_geometry(
    width: u32,
    height: u32,
    color_type: ColorType,
) -> Result<(usize, usize)> {
    let w = usize::try_from(width)
        .map_err(|_| ImgSeqError::new("image width does not fit in memory"))?;
    let h = usize::try_from(height)
        .map_err(|_| ImgSeqError::new("image height does not fit in memory"))?;
    let row_bytes = w
        .checked_mul(color_type.bytes_per_pixel())
        .ok_or_else(|| ImgSeqError::new("image row size overflows memory"))?;
    let total_bytes = row_bytes
        .checked_mul(h)
        .ok_or_else(|| ImgSeqError::new("image byte size overflows memory"))?;
    Ok((row_bytes, total_bytes))
}

fn checked_plane_geometry(
    width: u32,
    height: u32,
    color_type: ColorType,
) -> Result<(usize, usize, usize)> {
    let w = usize::try_from(width)
        .map_err(|_| ImgSeqError::new("plane width does not fit in memory"))?;
    let h = usize::try_from(height)
        .map_err(|_| ImgSeqError::new("plane height does not fit in memory"))?;
    let bps = color_type.bytes_per_sample();
    let plane_row_bytes = w
        .checked_mul(bps)
        .ok_or_else(|| ImgSeqError::new("plane row size overflows memory"))?;
    let plane_bytes = plane_row_bytes
        .checked_mul(h)
        .ok_or_else(|| ImgSeqError::new("plane byte size overflows memory"))?;
    Ok((plane_row_bytes, plane_bytes, h))
}

fn split_packed_row_words<const B: usize>(packed_row: &[u8], planes: &mut [&mut [u8]]) {
    let channels = planes.len();
    let pixels = packed_row.len() / (channels * B);
    for x in 0..pixels {
        let base = x * channels * B;
        let dst_off = x * B;
        for (ch, plane_row) in planes.iter_mut().enumerate() {
            let src_off = base + ch * B;
            plane_row[dst_off..dst_off + B].copy_from_slice(&packed_row[src_off..src_off + B]);
        }
    }
}

/// Converts a tightly packed interleaved buffer into caller-provided strided planes.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when `planes` count, plane buffer sizes, or `packed.len()`
/// disagree with `(width, height, color_type)`.
pub fn packed_to_planar_into(
    packed: &[u8],
    color_type: ColorType,
    width: u32,
    height: u32,
    planes: &mut [PlaneRows<'_>],
) -> Result<()> {
    let (packed_row_bytes, total_packed) = checked_packed_geometry(width, height, color_type)?;
    if packed.len() != total_packed {
        return Err(ImgSeqError::new(format!(
            "packed buffer has {} bytes, expected {total_packed}",
            packed.len()
        )));
    }
    let channels = color_type.channels();
    if planes.len() != channels {
        return Err(ImgSeqError::new(format!(
            "got {} target planes for {color_type:?} (expected {channels})",
            planes.len()
        )));
    }
    let (plane_row_bytes, _, h) = checked_plane_geometry(width, height, color_type)?;
    for (idx, plane) in planes.iter().enumerate() {
        if plane.row_bytes != plane_row_bytes {
            return Err(ImgSeqError::new(format!(
                "target plane {idx} row_bytes {} != expected {plane_row_bytes}",
                plane.row_bytes
            )));
        }
        if h > 0 {
            let needed = (h - 1)
                .checked_mul(plane.stride)
                .and_then(|s| s.checked_add(plane.row_bytes))
                .ok_or_else(|| ImgSeqError::new("target plane stride overflows memory"))?;
            if plane.bytes.len() < needed {
                return Err(ImgSeqError::new(format!(
                    "target plane {idx} has {} bytes, expected at least {needed}",
                    plane.bytes.len()
                )));
            }
        }
    }

    let bps = color_type.bytes_per_sample();
    let mut row_slices: Vec<&mut [u8]> = Vec::with_capacity(channels);
    for y in 0..h {
        let packed_row = &packed[y * packed_row_bytes..(y + 1) * packed_row_bytes];
        row_slices.clear();
        for plane in planes.iter_mut() {
            let start = y * plane.stride;
            // SAFETY: caller gave non-aliasing `&mut PlaneRows`, each split at disjoint `y`.
            let ptr = plane.bytes[start..start + plane_row_bytes].as_mut_ptr();
            let slice = unsafe { std::slice::from_raw_parts_mut(ptr, plane_row_bytes) };
            row_slices.push(slice);
        }
        match (bps, channels) {
            (1, 1) => place8::<1>(packed_row, &mut row_slices),
            (1, 2) => place8::<2>(packed_row, &mut row_slices),
            (1, 3) => place8::<3>(packed_row, &mut row_slices),
            (1, 4) => place8::<4>(packed_row, &mut row_slices),
            (1, _) => split_packed_row_words::<1>(packed_row, &mut row_slices),
            (2, _) => split_packed_row_words::<2>(packed_row, &mut row_slices),
            (4, _) => split_packed_row_words::<4>(packed_row, &mut row_slices),
            _ => {
                return Err(ImgSeqError::new(format!(
                    "unsupported sample width {bps} for planar conversion"
                )));
            }
        }
    }
    Ok(())
}

/// Splits a tightly packed interleaved buffer into one tightly packed buffer per channel.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when `packed.len()` disagrees with `(width, height, color_type)`.
pub fn packed_to_planar(
    packed: &[u8],
    color_type: ColorType,
    width: u32,
    height: u32,
) -> Result<Vec<Vec<u8>>> {
    let (plane_row_bytes, plane_bytes, _) = checked_plane_geometry(width, height, color_type)?;
    let channels = color_type.channels();
    let mut buffers = vec![vec![0u8; plane_bytes]; channels];
    {
        let mut targets: Vec<PlaneRows<'_>> = buffers
            .iter_mut()
            .map(|bytes| PlaneRows {
                bytes,
                stride: plane_row_bytes,
                row_bytes: plane_row_bytes,
            })
            .collect();
        packed_to_planar_into(packed, color_type, width, height, &mut targets)?;
    }
    Ok(buffers)
}

/// Packs strided planar channel buffers into one tightly packed interleaved buffer.
///
/// Each element of `planes` is `(plane_bytes, row_stride)`.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when `planes` count or lengths disagree with `(width, height, color_type)`.
pub fn planar_rows_to_packed(
    planes: &[(&[u8], usize)],
    color_type: ColorType,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let channels = color_type.channels();
    if planes.len() != channels {
        return Err(ImgSeqError::new(format!(
            "got {} source planes for {color_type:?} (expected {channels})",
            planes.len()
        )));
    }
    let (packed_row_bytes, total_packed) = checked_packed_geometry(width, height, color_type)?;
    let (plane_row_bytes, _, h) = checked_plane_geometry(width, height, color_type)?;
    for (idx, (bytes, stride)) in planes.iter().enumerate() {
        if *stride < plane_row_bytes {
            return Err(ImgSeqError::new(format!(
                "source plane {idx} stride {stride} < row_bytes {plane_row_bytes}"
            )));
        }
        if h > 0 {
            let needed = (h - 1)
                .checked_mul(*stride)
                .and_then(|s| s.checked_add(plane_row_bytes))
                .ok_or_else(|| ImgSeqError::new("source plane stride overflows memory"))?;
            if bytes.len() < needed {
                return Err(ImgSeqError::new(format!(
                    "source plane {idx} has {} bytes, expected at least {needed}",
                    bytes.len()
                )));
            }
        }
    }

    let mut out = vec![0u8; total_packed];
    let w = width as usize;
    let bps = color_type.bytes_per_sample();

    if channels == 1 {
        let (src, stride) = planes[0];
        for y in 0..h {
            let s = &src[y * stride..y * stride + plane_row_bytes];
            out[y * packed_row_bytes..(y + 1) * packed_row_bytes].copy_from_slice(s);
        }
        return Ok(out);
    }

    for y in 0..h {
        let dst_row = &mut out[y * packed_row_bytes..(y + 1) * packed_row_bytes];
        match (bps, channels) {
            (1, 2) => {
                let r0 = &planes[0].0[y * planes[0].1..];
                let r1 = &planes[1].0[y * planes[1].1..];
                for x in 0..w {
                    dst_row[x * 2] = r0[x];
                    dst_row[x * 2 + 1] = r1[x];
                }
            }
            (1, 3) => {
                let r0 = &planes[0].0[y * planes[0].1..];
                let r1 = &planes[1].0[y * planes[1].1..];
                let r2 = &planes[2].0[y * planes[2].1..];
                for x in 0..w {
                    let off = x * 3;
                    dst_row[off] = r0[x];
                    dst_row[off + 1] = r1[x];
                    dst_row[off + 2] = r2[x];
                }
            }
            (1, 4) => {
                let r0 = &planes[0].0[y * planes[0].1..];
                let r1 = &planes[1].0[y * planes[1].1..];
                let r2 = &planes[2].0[y * planes[2].1..];
                let r3 = &planes[3].0[y * planes[3].1..];
                for x in 0..w {
                    let off = x * 4;
                    dst_row[off] = r0[x];
                    dst_row[off + 1] = r1[x];
                    dst_row[off + 2] = r2[x];
                    dst_row[off + 3] = r3[x];
                }
            }
            _ => {
                for x in 0..w {
                    let dst_base = x * channels * bps;
                    let src_off = x * bps;
                    for (ch, (src, stride)) in planes.iter().enumerate() {
                        let row_start = y * *stride + src_off;
                        let dst_off = dst_base + ch * bps;
                        dst_row[dst_off..dst_off + bps]
                            .copy_from_slice(&src[row_start..row_start + bps]);
                    }
                }
            }
        }
    }

    Ok(out)
}

/// Packs tightly packed planar channel buffers into one interleaved buffer.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when `planes` count or lengths disagree with `(width, height, color_type)`.
pub fn planar_to_packed(
    planes: &[&[u8]],
    color_type: ColorType,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let (plane_row_bytes, _, _) = checked_plane_geometry(width, height, color_type)?;
    let strided: Vec<(&[u8], usize)> = planes
        .iter()
        .map(|slice| (*slice, plane_row_bytes))
        .collect();
    planar_rows_to_packed(&strided, color_type, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The naive shape both walks replace: one plane at a time, one sample at
    /// a time. Independent of either, so a shared mistake cannot hide.
    fn reference<const C: usize>(source: &[u8], planes: &mut [&mut [u8]], kind: Kind) {
        let sample_bytes = kind.sample_bytes();
        let pixels = planes.first().map_or(0, |plane| plane.len() / sample_bytes);
        for (channel, plane) in planes.iter_mut().enumerate() {
            for index in 0..pixels {
                let at = (index * C + channel) * sample_bytes;
                match kind {
                    Kind::Eight => plane[index] = source[at],
                    Kind::SixteenBe => {
                        plane[index * 2] = source[at + 1];
                        plane[index * 2 + 1] = source[at];
                    }
                    Kind::Sixteen => {
                        plane[index * 2] = source[at];
                        plane[index * 2 + 1] = source[at + 1];
                    }
                }
            }
        }
    }

    /// The three walks a row can take: eight bit, sixteen bit big endian and
    /// sixteen bit native.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Kind {
        Eight,
        SixteenBe,
        Sixteen,
    }

    impl Kind {
        fn sample_bytes(self) -> usize {
            match self {
                Self::Eight => 1,
                Self::SixteenBe | Self::Sixteen => 2,
            }
        }

        fn label(self) -> &'static str {
            match self {
                Self::Eight => "eight bit",
                Self::SixteenBe => "sixteen bit big endian",
                Self::Sixteen => "sixteen bit native",
            }
        }

        fn place<const C: usize>(self, source: &[u8], planes: &mut [&mut [u8]]) {
            match self {
                Self::Eight => place8::<C>(source, planes),
                Self::SixteenBe => place16be::<C>(source, planes),
                Self::Sixteen => place16::<C>(source, planes),
            }
        }
    }

    /// A row long enough to exercise every block and every tail.
    fn lengths() -> Vec<usize> {
        (0..=40).chain([64, 127, 128, 1029]).collect()
    }

    /// Runs every walk and every named kernel for one shape and compares them
    /// with the reference.
    fn check<const C: usize>(kind: Kind, pixels: usize) {
        let sample_bytes = kind.sample_bytes();
        let source: Vec<u8> = (0..pixels * C * sample_bytes)
            .map(|index| (index % 251) as u8)
            .collect();
        let row = pixels * sample_bytes;
        for count in 0..=C {
            let mut expected = vec![vec![0u8; row]; count];
            {
                let mut planes: Vec<&mut [u8]> = expected
                    .iter_mut()
                    .map(|plane| plane.as_mut_slice())
                    .collect();
                reference::<C>(&source, &mut planes, kind);
            }
            let mut actual = vec![vec![0u8; row]; count];
            let path = format!(
                "{C} channels, {pixels} pixels, {count} planes, {}",
                kind.label()
            );
            {
                let mut planes: Vec<&mut [u8]> = actual
                    .iter_mut()
                    .map(|plane| plane.as_mut_slice())
                    .collect();
                kind.place::<C>(&source, &mut planes);
            }
            assert!(actual[..count] == expected[..count], "public path: {path}");

            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            if matches!(kind, Kind::Eight | Kind::SixteenBe) {
                for (name, kernel) in KERNELS {
                    let mut forced = vec![vec![0u8; row]; count];
                    let mut planes: Vec<&mut [u8]> = forced
                        .iter_mut()
                        .map(|plane| plane.as_mut_slice())
                        .collect();
                    match kind {
                        // The eight bit kernel is aarch64's; x86 has none.
                        #[cfg(target_arch = "aarch64")]
                        Kind::Eight => place8_forced::<C>(&source, &mut planes, *kernel),
                        #[cfg(target_arch = "x86_64")]
                        Kind::Eight => continue,
                        Kind::SixteenBe => place16be_forced::<C>(&source, &mut planes, *kernel),
                        Kind::Sixteen => unreachable!("no named kernel for native samples"),
                    }
                    assert!(
                        forced[..count] == expected[..count],
                        "{name} kernel: {path}"
                    );
                }
            }
        }
    }

    /// Every shape the tree writes, every row length that has a tail, every
    /// plane count a call can hand out, against the naive walk.
    #[test]
    fn a_walk_is_the_naive_gather_sample_for_sample() {
        for pixels in lengths() {
            for kind in [Kind::Eight, Kind::SixteenBe, Kind::Sixteen] {
                check::<1>(kind, pixels);
                check::<2>(kind, pixels);
                check::<3>(kind, pixels);
                check::<4>(kind, pixels);
            }
        }
    }

    /// The kernel must actually take blocks, or the test above proves nothing
    /// about it: a kernel that covers no row is the scalar path compared with
    /// itself.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn a_kernel_covers_a_row_wide_enough_to_have_a_block() {
        for (name, kernel) in KERNELS {
            let source = vec![7u8; 17 * 2];
            let mut plane0 = vec![0u8; 17];
            let mut plane1 = vec![0u8; 17];
            {
                let mut planes: Vec<&mut [u8]> = vec![&mut plane0, &mut plane1];
                place8_forced::<2>(&source, &mut planes, *kernel);
            }
            assert!(
                plane0[..16]
                    .iter()
                    .chain(&plane1[..16])
                    .all(|byte| *byte == 7),
                "{name} filled no 16 pixel block"
            );

            let source = vec![7u8; 24 * 8];
            let mut plane0 = vec![0u8; 24 * 2];
            let mut plane1 = vec![0u8; 24 * 2];
            let mut plane2 = vec![0u8; 24 * 2];
            {
                let mut planes: Vec<&mut [u8]> = vec![&mut plane0, &mut plane1, &mut plane2];
                place16be_forced::<3>(&source, &mut planes, *kernel);
            }
            assert!(
                plane0[..16]
                    .iter()
                    .chain(&plane1[..16])
                    .chain(&plane2[..16])
                    .all(|byte| *byte == 7),
                "{name} filled no 8 pixel block"
            );
        }
    }

    #[test]
    fn packed_and_planar_round_trip_across_depths() {
        use super::{packed_to_planar, packed_to_planar_into, planar_to_packed};
        use crate::{decoder::PlaneRows, layout::ColorType};

        let rgb8 = vec![10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let planes = packed_to_planar(&rgb8, ColorType::Rgb8, 2, 2).expect("packed_to_planar");
        assert_eq!(
            planes,
            vec![
                vec![10, 40, 70, 100],
                vec![20, 50, 80, 110],
                vec![30, 60, 90, 120]
            ]
        );
        let repacked =
            planar_to_packed(&[&planes[0], &planes[1], &planes[2]], ColorType::Rgb8, 2, 2)
                .expect("planar_to_packed");
        assert_eq!(repacked, rgb8);

        let rgba16: Vec<u8> = (0u16..16).flat_map(|v| (v * 1000).to_ne_bytes()).collect();
        let planes16 = packed_to_planar(&rgba16, ColorType::Rgba16, 2, 2).expect("rgba16");
        let refs16: Vec<&[u8]> = planes16.iter().map(Vec::as_slice).collect();
        assert_eq!(
            planar_to_packed(&refs16, ColorType::Rgba16, 2, 2).expect("repack rgba16"),
            rgba16
        );

        let cmyk8 = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let p_cmyk = packed_to_planar(&cmyk8, ColorType::Cmyk8, 2, 1).expect("cmyk8");
        let refs_cmyk: Vec<&[u8]> = p_cmyk.iter().map(Vec::as_slice).collect();
        assert_eq!(
            planar_to_packed(&refs_cmyk, ColorType::Cmyk8, 2, 1).expect("repack cmyk8"),
            cmyk8
        );

        // Respects strided destination planes.
        let mut r = vec![0xAAu8; 8];
        let mut g = vec![0xBBu8; 8];
        let mut b = vec![0xCCu8; 8];
        {
            let mut dst_planes = [
                PlaneRows {
                    bytes: &mut r,
                    stride: 4,
                    row_bytes: 2,
                },
                PlaneRows {
                    bytes: &mut g,
                    stride: 4,
                    row_bytes: 2,
                },
                PlaneRows {
                    bytes: &mut b,
                    stride: 4,
                    row_bytes: 2,
                },
            ];
            packed_to_planar_into(&rgb8, ColorType::Rgb8, 2, 2, &mut dst_planes)
                .expect("strided planar write");
        }
        assert_eq!(r, vec![10, 40, 0xAA, 0xAA, 70, 100, 0xAA, 0xAA]);
        assert_eq!(g, vec![20, 50, 0xBB, 0xBB, 80, 110, 0xBB, 0xBB]);
        assert_eq!(b, vec![30, 60, 0xCC, 0xCC, 90, 120, 0xCC, 0xCC]);
    }
}
