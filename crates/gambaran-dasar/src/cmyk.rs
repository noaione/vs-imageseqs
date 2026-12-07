//! CMYK/CMYKA to RGB/RGBA conversion with SIMD kernels.
//!
//! Computes `(max - ink) * (1.0 - black / max)` in IEEE `f32` truncated toward
//! zero, matching the TIFF CMYK conversion bit for bit on both 8-bit and 16-bit
//! samples.

use crate::{
    error::{ImgSeqError, Result},
    layout::ColorType,
};

/// Converts packed 8-bit CMYK (`src`, 4 bytes per pixel) into packed RGB (`dst`, 3 bytes per pixel).
pub(crate) fn cmyk8_to_rgb8(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline ISA.
        unsafe { neon::cmyk8_to_rgb8(src, dst) };
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support was just verified dynamically.
        unsafe { avx2::cmyk8_to_rgb8(src, dst) };
        return;
    }
    #[allow(unreachable_code)]
    cmyk8_to_rgb8_scalar(src, dst);
}

/// Converts packed 8-bit CMYKA (`src`, 5 bytes per pixel) into packed RGBA (`dst`, 4 bytes per pixel).
pub(crate) fn cmyka8_to_rgba8(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline ISA.
        unsafe { neon::cmyka8_to_rgba8(src, dst) };
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support was just verified dynamically.
        unsafe { avx2::cmyka8_to_rgba8(src, dst) };
        return;
    }
    #[allow(unreachable_code)]
    cmyka8_to_rgba8_scalar(src, dst);
}

/// Converts packed native-endian 16-bit CMYK (`src`, 8 bytes/px) into packed RGB16 (`dst`, 6 bytes/px).
pub(crate) fn cmyk16_to_rgb16(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline ISA.
        unsafe { neon::cmyk16_to_rgb16(src, dst) };
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support was just verified dynamically.
        unsafe { avx2::cmyk16_to_rgb16(src, dst) };
        return;
    }
    #[allow(unreachable_code)]
    cmyk16_to_rgb16_scalar(src, dst);
}

/// Converts packed native-endian 16-bit CMYKA (`src`, 10 bytes/px) into packed RGBA16 (`dst`, 8 bytes/px).
pub(crate) fn cmyka16_to_rgba16(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline ISA.
        unsafe { neon::cmyka16_to_rgba16(src, dst) };
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support was just verified dynamically.
        unsafe { avx2::cmyka16_to_rgba16(src, dst) };
        return;
    }
    #[allow(unreachable_code)]
    cmyka16_to_rgba16_scalar(src, dst);
}

/// Dispatches `color_type` CMYK/CMYKA to its RGB/RGBA conversion into `dst`.
pub(crate) fn convert_into(color_type: ColorType, src: &[u8], dst: &mut [u8]) {
    match color_type {
        ColorType::Cmyk8 => cmyk8_to_rgb8(src, dst),
        ColorType::Cmyka8 => cmyka8_to_rgba8(src, dst),
        ColorType::Cmyk16 => cmyk16_to_rgb16(src, dst),
        ColorType::Cmyka16 => cmyka16_to_rgba16(src, dst),
        _ => unreachable!("convert_into called for non-CMYK color type"),
    }
}

/// Converts packed CMYK/CMYKA pixels (`0 = paper`, `max = full ink`) into a
/// caller-provided packed RGB/RGBA buffer using SIMD kernels.
///
/// Returns the resulting RGB/RGBA [`ColorType`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when `color_type` is not CMYK/CMYKA, `src.len()` is
/// not a whole number of pixels, or `dst.len()` disagrees with the output size.
pub fn convert_cmyk_into(color_type: ColorType, src: &[u8], dst: &mut [u8]) -> Result<ColorType> {
    let (target, in_channels, out_channels, sample_bytes) = match color_type {
        ColorType::Cmyk8 => (ColorType::Rgb8, 4usize, 3usize, 1usize),
        ColorType::Cmyka8 => (ColorType::Rgba8, 5usize, 4usize, 1usize),
        ColorType::Cmyk16 => (ColorType::Rgb16, 4usize, 3usize, 2usize),
        ColorType::Cmyka16 => (ColorType::Rgba16, 5usize, 4usize, 2usize),
        other => {
            return Err(ImgSeqError::new(format!(
                "convert_cmyk_into expects CMYK/CMYKA color type, got {other:?}"
            )));
        }
    };
    let in_stride = in_channels * sample_bytes;
    if !src.len().is_multiple_of(in_stride) {
        return Err(ImgSeqError::new(
            "the CMYK buffer does not hold whole pixels",
        ));
    }
    let expected = (src.len() / in_stride) * out_channels * sample_bytes;
    if dst.len() != expected {
        return Err(ImgSeqError::new(format!(
            "destination buffer has {} bytes, expected {expected}",
            dst.len()
        )));
    }
    convert_into(color_type, src, dst);
    Ok(target)
}

#[inline]
pub(crate) fn ink_to_byte(ink: u8, black: u8) -> u8 {
    let factor = 1. - f32::from(black) / 255.;
    ((255. - f32::from(ink)) * factor) as u8
}

#[inline]
pub(crate) fn ink_to_word(ink: u16, black: u16) -> u16 {
    let factor = 1. - f32::from(black) / 65535.;
    ((65535. - f32::from(ink)) * factor) as u16
}

fn cmyk8_to_rgb8_scalar(src: &[u8], dst: &mut [u8]) {
    for (px, out) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<3>().0)
    {
        let black = px[3];
        out[0] = ink_to_byte(px[0], black);
        out[1] = ink_to_byte(px[1], black);
        out[2] = ink_to_byte(px[2], black);
    }
}

fn cmyka8_to_rgba8_scalar(src: &[u8], dst: &mut [u8]) {
    for (px, out) in src
        .as_chunks::<5>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0)
    {
        let black = px[3];
        out[0] = ink_to_byte(px[0], black);
        out[1] = ink_to_byte(px[1], black);
        out[2] = ink_to_byte(px[2], black);
        out[3] = px[4];
    }
}

fn cmyk16_to_rgb16_scalar(src: &[u8], dst: &mut [u8]) {
    for (px, out) in src
        .as_chunks::<8>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<6>().0)
    {
        let c = u16::from_ne_bytes([px[0], px[1]]);
        let m = u16::from_ne_bytes([px[2], px[3]]);
        let y = u16::from_ne_bytes([px[4], px[5]]);
        let k = u16::from_ne_bytes([px[6], px[7]]);
        out[0..2].copy_from_slice(&ink_to_word(c, k).to_ne_bytes());
        out[2..4].copy_from_slice(&ink_to_word(m, k).to_ne_bytes());
        out[4..6].copy_from_slice(&ink_to_word(y, k).to_ne_bytes());
    }
}

fn cmyka16_to_rgba16_scalar(src: &[u8], dst: &mut [u8]) {
    for (px, out) in src
        .as_chunks::<10>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<8>().0)
    {
        let c = u16::from_ne_bytes([px[0], px[1]]);
        let m = u16::from_ne_bytes([px[2], px[3]]);
        let y = u16::from_ne_bytes([px[4], px[5]]);
        let k = u16::from_ne_bytes([px[6], px[7]]);
        out[0..2].copy_from_slice(&ink_to_word(c, k).to_ne_bytes());
        out[2..4].copy_from_slice(&ink_to_word(m, k).to_ne_bytes());
        out[4..6].copy_from_slice(&ink_to_word(y, k).to_ne_bytes());
        out[6..8].copy_from_slice(&px[8..10]);
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use std::arch::aarch64::{
        float32x4_t, uint8x16_t, uint8x16x3_t, uint8x16x4_t, uint16x4_t, uint16x8_t, uint16x8x3_t,
        uint16x8x4_t, uint32x4_t, vcombine_u8, vcombine_u16, vcvtq_f32_u32, vcvtq_u32_f32,
        vdivq_f32, vdupq_n_f32, vget_high_u8, vget_high_u16, vget_low_u8, vget_low_u16, vld1q_u8,
        vld1q_u16, vld4q_u8, vld4q_u16, vmovl_u8, vmovl_u16, vmovn_u16, vmovn_u32, vmulq_f32,
        vst3q_u8, vst3q_u16, vst4q_u8, vst4q_u16, vsubq_f32,
    };

    #[inline]
    unsafe fn factor_f32(k: uint32x4_t, one: float32x4_t, max: float32x4_t) -> float32x4_t {
        // Matches `1.0 - f32::from(black) / max` bit for bit without fusing.
        unsafe {
            let kf = vcvtq_f32_u32(k);
            vsubq_f32(one, vdivq_f32(kf, max))
        }
    }

    #[inline]
    unsafe fn channel_u32(ink: uint32x4_t, factor: float32x4_t, max: float32x4_t) -> uint32x4_t {
        unsafe {
            let inkf = vcvtq_f32_u32(ink);
            let scaled = vmulq_f32(vsubq_f32(max, inkf), factor);
            vcvtq_u32_f32(scaled)
        }
    }

    #[inline]
    unsafe fn convert_u16x8(
        c: uint16x8_t,
        m: uint16x8_t,
        y: uint16x8_t,
        k: uint16x8_t,
        max: float32x4_t,
    ) -> (uint16x8_t, uint16x8_t, uint16x8_t) {
        unsafe {
            let one = vdupq_n_f32(1.0);
            let k_lo = vmovl_u16(vget_low_u16(k));
            let k_hi = vmovl_u16(vget_high_u16(k));
            let f_lo = factor_f32(k_lo, one, max);
            let f_hi = factor_f32(k_hi, one, max);

            let convert_chan = |chan: uint16x8_t| -> uint16x8_t {
                let lo = channel_u32(vmovl_u16(vget_low_u16(chan)), f_lo, max);
                let hi = channel_u32(vmovl_u16(vget_high_u16(chan)), f_hi, max);
                let lo16: uint16x4_t = vmovn_u32(lo);
                let hi16: uint16x4_t = vmovn_u32(hi);
                vcombine_u16(lo16, hi16)
            };

            (convert_chan(c), convert_chan(m), convert_chan(y))
        }
    }

    #[inline]
    unsafe fn convert_u8x16(
        c: uint8x16_t,
        m: uint8x16_t,
        y: uint8x16_t,
        k: uint8x16_t,
    ) -> (uint8x16_t, uint8x16_t, uint8x16_t) {
        unsafe {
            let max = vdupq_n_f32(255.0);
            let k_lo = vmovl_u8(vget_low_u8(k));
            let k_hi = vmovl_u8(vget_high_u8(k));
            let (r_lo, g_lo, b_lo) = convert_u16x8(
                vmovl_u8(vget_low_u8(c)),
                vmovl_u8(vget_low_u8(m)),
                vmovl_u8(vget_low_u8(y)),
                k_lo,
                max,
            );
            let (r_hi, g_hi, b_hi) = convert_u16x8(
                vmovl_u8(vget_high_u8(c)),
                vmovl_u8(vget_high_u8(m)),
                vmovl_u8(vget_high_u8(y)),
                k_hi,
                max,
            );
            (
                vcombine_u8(vmovn_u16(r_lo), vmovn_u16(r_hi)),
                vcombine_u8(vmovn_u16(g_lo), vmovn_u16(g_hi)),
                vcombine_u8(vmovn_u16(b_lo), vmovn_u16(b_hi)),
            )
        }
    }

    pub(crate) unsafe fn cmyk8_to_rgb8(src: &[u8], dst: &mut [u8]) {
        let pixels = src.len() / 4;
        debug_assert_eq!(dst.len(), pixels * 3);
        let blocks = pixels / 16;
        for i in 0..blocks {
            // SAFETY: block bounds are checked above and byte pointers need no alignment beyond 1.
            unsafe {
                let loaded = vld4q_u8(src.as_ptr().add(i * 16 * 4));
                let (r, g, b) = convert_u8x16(loaded.0, loaded.1, loaded.2, loaded.3);
                vst3q_u8(dst.as_mut_ptr().add(i * 16 * 3), uint8x16x3_t(r, g, b));
            }
        }
        let done = blocks * 16;
        if done < pixels {
            super::cmyk8_to_rgb8_scalar(&src[done * 4..], &mut dst[done * 3..]);
        }
    }

    pub(crate) unsafe fn cmyka8_to_rgba8(src: &[u8], dst: &mut [u8]) {
        let pixels = src.len() / 5;
        debug_assert_eq!(dst.len(), pixels * 4);
        let blocks = pixels / 16;
        for i in 0..blocks {
            let chunk = &src[i * 16 * 5..(i + 1) * 16 * 5];
            let mut c = [0u8; 16];
            let mut m = [0u8; 16];
            let mut y = [0u8; 16];
            let mut k = [0u8; 16];
            let mut a = [0u8; 16];
            for j in 0..16 {
                let p = &chunk[j * 5..j * 5 + 5];
                c[j] = p[0];
                m[j] = p[1];
                y[j] = p[2];
                k[j] = p[3];
                a[j] = p[4];
            }
            // SAFETY: stack arrays are 16 bytes long and byte pointers are valid.
            unsafe {
                let (r, g, b) = convert_u8x16(
                    vld1q_u8(c.as_ptr()),
                    vld1q_u8(m.as_ptr()),
                    vld1q_u8(y.as_ptr()),
                    vld1q_u8(k.as_ptr()),
                );
                let av = vld1q_u8(a.as_ptr());
                vst4q_u8(dst.as_mut_ptr().add(i * 16 * 4), uint8x16x4_t(r, g, b, av));
            }
        }
        let done = blocks * 16;
        if done < pixels {
            super::cmyka8_to_rgba8_scalar(&src[done * 5..], &mut dst[done * 4..]);
        }
    }

    pub(crate) unsafe fn cmyk16_to_rgb16(src: &[u8], dst: &mut [u8]) {
        let pixels = src.len() / 8;
        debug_assert_eq!(dst.len(), pixels * 6);
        let max = unsafe { vdupq_n_f32(65535.0) };
        let aligned =
            src.as_ptr().cast::<u16>().is_aligned() && dst.as_mut_ptr().cast::<u16>().is_aligned();
        if aligned {
            let blocks = pixels / 8;
            for i in 0..blocks {
                // SAFETY: alignment and block bounds are verified above.
                unsafe {
                    let loaded = vld4q_u16(src.as_ptr().add(i * 8 * 8).cast::<u16>());
                    let (r, g, b) = convert_u16x8(loaded.0, loaded.1, loaded.2, loaded.3, max);
                    vst3q_u16(
                        dst.as_mut_ptr().add(i * 8 * 6).cast::<u16>(),
                        uint16x8x3_t(r, g, b),
                    );
                }
            }
            let done = blocks * 8;
            if done < pixels {
                super::cmyk16_to_rgb16_scalar(&src[done * 8..], &mut dst[done * 6..]);
            }
        } else {
            let blocks = pixels / 8;
            for i in 0..blocks {
                let mut staged_in = [0u16; 32];
                let mut staged_out = [0u16; 24];
                // SAFETY: `staged_in` is 64 bytes and `staged_out` is 48 bytes; bounds are checked.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        src.as_ptr().add(i * 8 * 8),
                        staged_in.as_mut_ptr().cast::<u8>(),
                        64,
                    );
                    let loaded = vld4q_u16(staged_in.as_ptr());
                    let (r, g, b) = convert_u16x8(loaded.0, loaded.1, loaded.2, loaded.3, max);
                    vst3q_u16(staged_out.as_mut_ptr(), uint16x8x3_t(r, g, b));
                    std::ptr::copy_nonoverlapping(
                        staged_out.as_ptr().cast::<u8>(),
                        dst.as_mut_ptr().add(i * 8 * 6),
                        48,
                    );
                }
            }
            let done = blocks * 8;
            if done < pixels {
                super::cmyk16_to_rgb16_scalar(&src[done * 8..], &mut dst[done * 6..]);
            }
        }
    }

    pub(crate) unsafe fn cmyka16_to_rgba16(src: &[u8], dst: &mut [u8]) {
        let pixels = src.len() / 10;
        debug_assert_eq!(dst.len(), pixels * 8);
        let max = unsafe { vdupq_n_f32(65535.0) };
        let aligned_dst = dst.as_mut_ptr().cast::<u16>().is_aligned();
        let blocks = pixels / 8;
        for i in 0..blocks {
            let chunk = &src[i * 8 * 10..(i + 1) * 8 * 10];
            let mut c = [0u16; 8];
            let mut m = [0u16; 8];
            let mut y = [0u16; 8];
            let mut k = [0u16; 8];
            let mut a = [0u16; 8];
            for j in 0..8 {
                let p = &chunk[j * 10..j * 10 + 10];
                c[j] = u16::from_ne_bytes([p[0], p[1]]);
                m[j] = u16::from_ne_bytes([p[2], p[3]]);
                y[j] = u16::from_ne_bytes([p[4], p[5]]);
                k[j] = u16::from_ne_bytes([p[6], p[7]]);
                a[j] = u16::from_ne_bytes([p[8], p[9]]);
            }
            // SAFETY: `[u16; 8]` arrays are aligned and 8 lanes wide.
            unsafe {
                let (r, g, b) = convert_u16x8(
                    vld1q_u16(c.as_ptr()),
                    vld1q_u16(m.as_ptr()),
                    vld1q_u16(y.as_ptr()),
                    vld1q_u16(k.as_ptr()),
                    max,
                );
                let av = vld1q_u16(a.as_ptr());
                if aligned_dst {
                    vst4q_u16(
                        dst.as_mut_ptr().add(i * 8 * 8).cast::<u16>(),
                        uint16x8x4_t(r, g, b, av),
                    );
                } else {
                    let mut staged = [0u16; 32];
                    vst4q_u16(staged.as_mut_ptr(), uint16x8x4_t(r, g, b, av));
                    std::ptr::copy_nonoverlapping(
                        staged.as_ptr().cast::<u8>(),
                        dst.as_mut_ptr().add(i * 8 * 8),
                        64,
                    );
                }
            }
        }
        let done = blocks * 8;
        if done < pixels {
            super::cmyka16_to_rgba16_scalar(&src[done * 10..], &mut dst[done * 8..]);
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::{
        __m256, _mm256_cvtepi32_ps, _mm256_cvttps_epi32, _mm256_div_ps, _mm256_loadu_si256,
        _mm256_mul_ps, _mm256_set1_ps, _mm256_storeu_si256, _mm256_sub_ps,
    };

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn convert_8(
        c: [i32; 8],
        m: [i32; 8],
        y: [i32; 8],
        k: [i32; 8],
        max: __m256,
    ) -> ([i32; 8], [i32; 8], [i32; 8]) {
        unsafe {
            let one = _mm256_set1_ps(1.0);
            let kv = _mm256_cvtepi32_ps(_mm256_loadu_si256(k.as_ptr().cast()));
            let factor = _mm256_sub_ps(one, _mm256_div_ps(kv, max));

            let convert_chan = |chan: [i32; 8]| -> [i32; 8] {
                let iv = _mm256_cvtepi32_ps(_mm256_loadu_si256(chan.as_ptr().cast()));
                let scaled = _mm256_mul_ps(_mm256_sub_ps(max, iv), factor);
                let ints = _mm256_cvttps_epi32(scaled);
                let mut out = [0i32; 8];
                _mm256_storeu_si256(out.as_mut_ptr().cast(), ints);
                out
            };

            (convert_chan(c), convert_chan(m), convert_chan(y))
        }
    }

    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn cmyk8_to_rgb8(src: &[u8], dst: &mut [u8]) {
        let pixels = src.len() / 4;
        let blocks = pixels / 8;
        let max = _mm256_set1_ps(255.0);
        for i in 0..blocks {
            let chunk = &src[i * 32..(i + 1) * 32];
            let mut c = [0i32; 8];
            let mut m = [0i32; 8];
            let mut y = [0i32; 8];
            let mut k = [0i32; 8];
            for j in 0..8 {
                c[j] = i32::from(chunk[j * 4]);
                m[j] = i32::from(chunk[j * 4 + 1]);
                y[j] = i32::from(chunk[j * 4 + 2]);
                k[j] = i32::from(chunk[j * 4 + 3]);
            }
            let (r, g, b) = unsafe { convert_8(c, m, y, k, max) };
            let out = &mut dst[i * 24..(i + 1) * 24];
            for j in 0..8 {
                out[j * 3] = r[j] as u8;
                out[j * 3 + 1] = g[j] as u8;
                out[j * 3 + 2] = b[j] as u8;
            }
        }
        let done = blocks * 8;
        if done < pixels {
            super::cmyk8_to_rgb8_scalar(&src[done * 4..], &mut dst[done * 3..]);
        }
    }

    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn cmyka8_to_rgba8(src: &[u8], dst: &mut [u8]) {
        let pixels = src.len() / 5;
        let blocks = pixels / 8;
        let max = _mm256_set1_ps(255.0);
        for i in 0..blocks {
            let chunk = &src[i * 40..(i + 1) * 40];
            let mut c = [0i32; 8];
            let mut m = [0i32; 8];
            let mut y = [0i32; 8];
            let mut k = [0i32; 8];
            let mut a = [0u8; 8];
            for j in 0..8 {
                c[j] = i32::from(chunk[j * 5]);
                m[j] = i32::from(chunk[j * 5 + 1]);
                y[j] = i32::from(chunk[j * 5 + 2]);
                k[j] = i32::from(chunk[j * 5 + 3]);
                a[j] = chunk[j * 5 + 4];
            }
            let (r, g, b) = unsafe { convert_8(c, m, y, k, max) };
            let out = &mut dst[i * 32..(i + 1) * 32];
            for j in 0..8 {
                out[j * 4] = r[j] as u8;
                out[j * 4 + 1] = g[j] as u8;
                out[j * 4 + 2] = b[j] as u8;
                out[j * 4 + 3] = a[j];
            }
        }
        let done = blocks * 8;
        if done < pixels {
            super::cmyka8_to_rgba8_scalar(&src[done * 5..], &mut dst[done * 4..]);
        }
    }

    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn cmyk16_to_rgb16(src: &[u8], dst: &mut [u8]) {
        let pixels = src.len() / 8;
        let blocks = pixels / 8;
        let max = _mm256_set1_ps(65535.0);
        for i in 0..blocks {
            let chunk = &src[i * 64..(i + 1) * 64];
            let mut c = [0i32; 8];
            let mut m = [0i32; 8];
            let mut y = [0i32; 8];
            let mut k = [0i32; 8];
            for j in 0..8 {
                let p = &chunk[j * 8..j * 8 + 8];
                c[j] = i32::from(u16::from_ne_bytes([p[0], p[1]]));
                m[j] = i32::from(u16::from_ne_bytes([p[2], p[3]]));
                y[j] = i32::from(u16::from_ne_bytes([p[4], p[5]]));
                k[j] = i32::from(u16::from_ne_bytes([p[6], p[7]]));
            }
            let (r, g, b) = unsafe { convert_8(c, m, y, k, max) };
            let out = &mut dst[i * 48..(i + 1) * 48];
            for j in 0..8 {
                out[j * 6..j * 6 + 2].copy_from_slice(&(r[j] as u16).to_ne_bytes());
                out[j * 6 + 2..j * 6 + 4].copy_from_slice(&(g[j] as u16).to_ne_bytes());
                out[j * 6 + 4..j * 6 + 6].copy_from_slice(&(b[j] as u16).to_ne_bytes());
            }
        }
        let done = blocks * 8;
        if done < pixels {
            super::cmyk16_to_rgb16_scalar(&src[done * 8..], &mut dst[done * 6..]);
        }
    }

    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn cmyka16_to_rgba16(src: &[u8], dst: &mut [u8]) {
        let pixels = src.len() / 10;
        let blocks = pixels / 8;
        let max = _mm256_set1_ps(65535.0);
        for i in 0..blocks {
            let chunk = &src[i * 80..(i + 1) * 80];
            let mut c = [0i32; 8];
            let mut m = [0i32; 8];
            let mut y = [0i32; 8];
            let mut k = [0i32; 8];
            let mut a = [[0u8; 2]; 8];
            for j in 0..8 {
                let p = &chunk[j * 10..j * 10 + 10];
                c[j] = i32::from(u16::from_ne_bytes([p[0], p[1]]));
                m[j] = i32::from(u16::from_ne_bytes([p[2], p[3]]));
                y[j] = i32::from(u16::from_ne_bytes([p[4], p[5]]));
                k[j] = i32::from(u16::from_ne_bytes([p[6], p[7]]));
                a[j] = [p[8], p[9]];
            }
            let (r, g, b) = unsafe { convert_8(c, m, y, k, max) };
            let out = &mut dst[i * 64..(i + 1) * 64];
            for j in 0..8 {
                out[j * 8..j * 8 + 2].copy_from_slice(&(r[j] as u16).to_ne_bytes());
                out[j * 8 + 2..j * 8 + 4].copy_from_slice(&(g[j] as u16).to_ne_bytes());
                out[j * 8 + 4..j * 8 + 6].copy_from_slice(&(b[j] as u16).to_ne_bytes());
                out[j * 8 + 6..j * 8 + 8].copy_from_slice(&a[j]);
            }
        }
        let done = blocks * 8;
        if done < pixels {
            super::cmyka16_to_rgba16_scalar(&src[done * 10..], &mut dst[done * 8..]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmyk8_matches_scalar_across_all_byte_pairs() {
        let mut src = Vec::with_capacity(256 * 256 * 4);
        for k in 0u8..=255 {
            for ink in 0u8..=255 {
                src.extend_from_slice(&[ink, ink.wrapping_mul(3), 255 - ink, k]);
            }
        }
        let pixels = src.len() / 4;
        let mut scalar = vec![0u8; pixels * 3];
        let mut simd = vec![0u8; pixels * 3];
        cmyk8_to_rgb8_scalar(&src, &mut scalar);
        cmyk8_to_rgb8(&src, &mut simd);
        assert_eq!(simd, scalar);

        // Odd tail sizes across block boundaries.
        for count in [1, 7, 15, 16, 17, 33] {
            let sub_src = &src[..count * 4];
            let mut sub_scalar = vec![0u8; count * 3];
            let mut sub_simd = vec![0u8; count * 3];
            cmyk8_to_rgb8_scalar(sub_src, &mut sub_scalar);
            cmyk8_to_rgb8(sub_src, &mut sub_simd);
            assert_eq!(sub_simd, sub_scalar, "count={count}");
        }
    }

    #[test]
    fn cmyka8_matches_scalar_across_all_byte_pairs() {
        let mut src = Vec::with_capacity(256 * 256 * 5);
        for k in 0u8..=255 {
            for ink in 0u8..=255 {
                src.extend_from_slice(&[ink, 255 - ink, ink ^ k, k, ink.wrapping_add(k)]);
            }
        }
        let pixels = src.len() / 5;
        let mut scalar = vec![0u8; pixels * 4];
        let mut simd = vec![0u8; pixels * 4];
        cmyka8_to_rgba8_scalar(&src, &mut scalar);
        cmyka8_to_rgba8(&src, &mut simd);
        assert_eq!(simd, scalar);
    }

    #[test]
    fn cmyk16_and_cmyka16_match_scalar_including_unaligned_buffers() {
        let samples = [
            0u16, 1, 2, 127, 128, 255, 256, 4095, 16384, 32767, 32768, 49152, 65534, 65535,
        ];
        let mut src16 = Vec::new();
        let mut srca16 = Vec::new();
        for &k in &samples {
            for &ink in &samples {
                let c = ink;
                let m = 65535 - ink;
                let y = ink ^ k;
                let a = ink.wrapping_mul(17);
                for v in [c, m, y, k] {
                    src16.extend_from_slice(&v.to_ne_bytes());
                }
                for v in [c, m, y, k, a] {
                    srca16.extend_from_slice(&v.to_ne_bytes());
                }
            }
        }
        let pixels = samples.len() * samples.len();
        let mut scalar16 = vec![0u8; pixels * 6];
        let mut simd16 = vec![0u8; pixels * 6];
        cmyk16_to_rgb16_scalar(&src16, &mut scalar16);
        cmyk16_to_rgb16(&src16, &mut simd16);
        assert_eq!(simd16, scalar16);

        // Exercise unaligned source and destination slices (+1 byte offset).
        let mut unaligned_src = vec![0u8; 1];
        unaligned_src.extend_from_slice(&src16);
        let mut unaligned_dst = vec![0u8; 1 + pixels * 6];
        cmyk16_to_rgb16(&unaligned_src[1..], &mut unaligned_dst[1..]);
        assert_eq!(&unaligned_dst[1..], scalar16.as_slice());

        let mut scalara16 = vec![0u8; pixels * 8];
        let mut simda16 = vec![0u8; pixels * 8];
        cmyka16_to_rgba16_scalar(&srca16, &mut scalara16);
        cmyka16_to_rgba16(&srca16, &mut simda16);
        assert_eq!(simda16, scalara16);

        let mut unaligned_asrc = vec![0u8; 1];
        unaligned_asrc.extend_from_slice(&srca16);
        let mut unaligned_adst = vec![0u8; 1 + pixels * 8];
        cmyka16_to_rgba16(&unaligned_asrc[1..], &mut unaligned_adst[1..]);
        assert_eq!(&unaligned_adst[1..], scalara16.as_slice());
    }
}
