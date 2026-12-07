//! Packed/planar buffer conversion helpers and a mutable pixel [`Canvas`].
//!
//! Decoders hand frames out as interleaved buffers, planar slices, strided slabs,
//! row streams, or indexed palettes. [`Canvas`] normalises non-YUV decoded images
//! into an owned interleaved buffer with in-place pixel/row mutation, cropping,
//! blitting, alpha compositing, geometric orientation transforms, and colour-type
//! conversions.

use std::sync::Arc;

use crate::{
    cmyk,
    decoder::{DecodeTimings, DecodedImage, Pixels, PlaneRows, RowSink},
    error::{ImgSeqError, Result},
    layout::ColorType,
    pixel::{ColorFamily, PixelFormat, Transform},
    planar,
};

/// Validates `(width, height, color_type)` geometry and returns `(row_bytes, total_bytes)`.
fn checked_geometry(width: u32, height: u32, color_type: ColorType) -> Result<(usize, usize)> {
    let w = usize::try_from(width)
        .map_err(|_| ImgSeqError::new("canvas width does not fit in memory"))?;
    let h = usize::try_from(height)
        .map_err(|_| ImgSeqError::new("canvas height does not fit in memory"))?;
    let row_bytes = w
        .checked_mul(color_type.bytes_per_pixel())
        .ok_or_else(|| ImgSeqError::new("canvas row size overflows memory"))?;
    let total_bytes = row_bytes
        .checked_mul(h)
        .ok_or_else(|| ImgSeqError::new("canvas byte size overflows memory"))?;
    Ok((row_bytes, total_bytes))
}

/// Validates planar channel count and plane byte length for `(width, height, color_type)`.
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

/// Splits one packed row of `C` channels with `B`-byte samples into planar destination rows.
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
    let (packed_row_bytes, total_packed) = checked_geometry(width, height, color_type)?;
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
            (1, 1) => planar::place8::<1>(packed_row, &mut row_slices),
            (1, 2) => planar::place8::<2>(packed_row, &mut row_slices),
            (1, 3) => planar::place8::<3>(packed_row, &mut row_slices),
            (1, 4) => planar::place8::<4>(packed_row, &mut row_slices),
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
    let (packed_row_bytes, total_packed) = checked_geometry(width, height, color_type)?;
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

/// Mutable packed pixel buffer for image manipulation, conversion, and compositing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Canvas {
    width: u32,
    height: u32,
    color_type: ColorType,
    pixels: Vec<u8>,
}

impl Canvas {
    /// Creates a zero-initialised canvas of `(width, height)` with `color_type`.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when byte dimensions overflow memory.
    pub fn new(width: u32, height: u32, color_type: ColorType) -> Result<Self> {
        let (_, total_bytes) = checked_geometry(width, height, color_type)?;
        Ok(Self {
            width,
            height,
            color_type,
            pixels: vec![0u8; total_bytes],
        })
    }

    /// Creates a canvas filled uniformly with `pixel`.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when `pixel.len()` does not match `color_type.bytes_per_pixel()`
    /// or dimensions overflow.
    pub fn filled(width: u32, height: u32, color_type: ColorType, pixel: &[u8]) -> Result<Self> {
        let mut canvas = Self::new(width, height, color_type)?;
        canvas.fill(pixel)?;
        Ok(canvas)
    }

    /// Wraps an existing tightly packed pixel buffer.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when `pixels.len()` disagrees with `(width, height, color_type)`.
    pub fn from_raw(
        width: u32,
        height: u32,
        color_type: ColorType,
        pixels: Vec<u8>,
    ) -> Result<Self> {
        let (_, total_bytes) = checked_geometry(width, height, color_type)?;
        if pixels.len() != total_bytes {
            return Err(ImgSeqError::new(format!(
                "canvas buffer has {} bytes, expected {total_bytes}",
                pixels.len()
            )));
        }
        Ok(Self {
            width,
            height,
            color_type,
            pixels,
        })
    }

    /// Builds a canvas by packing tightly packed planar channel buffers.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when plane count or sizes disagree with `(width, height, color_type)`.
    pub fn from_planar(
        width: u32,
        height: u32,
        color_type: ColorType,
        planes: &[&[u8]],
    ) -> Result<Self> {
        let pixels = planar_to_packed(planes, color_type, width, height)?;
        Ok(Self {
            width,
            height,
            color_type,
            pixels,
        })
    }

    /// Materialises a [`DecodedImage`] into an owned, transformed [`Canvas`].
    ///
    /// Handles interleaved, planar, strided, indexed palette, and streaming
    /// payloads, applying `decoded.transform`. Subsampled planar YUV images must
    /// be converted to RGB before constructing a [`Canvas`].
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when the decoded image uses planar YUV or has
    /// malformed buffer lengths.
    pub fn from_decoded(decoded: DecodedImage) -> Result<Self> {
        let width = decoded.width;
        let height = decoded.height;
        let format = decoded.format;
        let transform = decoded.transform;

        let mut canvas = match decoded.pixels {
            Pixels::Interleaved { color_type, buffer } => {
                Self::from_raw(width, height, color_type, buffer.to_vec())?
            }
            Pixels::Indexed { palette, indices } => {
                let pixel_count = usize::try_from(width)
                    .ok()
                    .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
                    .ok_or_else(|| ImgSeqError::new("indexed image dimensions overflow"))?;
                if indices.len() != pixel_count {
                    return Err(ImgSeqError::new(format!(
                        "indexed buffer has {} pixels, expected {pixel_count}",
                        indices.len()
                    )));
                }
                let color_type = palette.color_type();
                let bpp = color_type.bytes_per_pixel();
                let mut expanded = Vec::with_capacity(pixel_count * bpp);
                for &idx in indices.iter() {
                    let entry = palette.entry(usize::from(idx)).ok_or_else(|| {
                        ImgSeqError::new(format!(
                            "palette index {idx} out of bounds for {} entries",
                            palette.len()
                        ))
                    })?;
                    expanded.extend_from_slice(entry);
                }
                Self::from_raw(width, height, color_type, expanded)?
            }
            Pixels::Planar { planes, alpha } => {
                let color_type = canvas_color_type_for_format(format, alpha.is_some())?;
                let mut plane_refs: Vec<&[u8]> = planes.iter().map(Vec::as_slice).collect();
                if let Some(ref a) = alpha {
                    plane_refs.push(a.as_slice());
                }
                Self::from_planar(width, height, color_type, &plane_refs)?
            }
            Pixels::Strided {
                planes,
                alpha,
                buffer,
                row_stride,
                plane_stride,
            } => {
                let color_type = canvas_color_type_for_format(format, alpha)?;
                let total_planes = planes + usize::from(alpha);
                let mut slices = Vec::with_capacity(total_planes);
                for p in 0..total_planes {
                    let start = p
                        .checked_mul(plane_stride)
                        .ok_or_else(|| ImgSeqError::new("strided plane offset overflows"))?;
                    let slice = buffer.get(start..).ok_or_else(|| {
                        ImgSeqError::new("strided buffer shorter than plane offsets")
                    })?;
                    slices.push((slice, row_stride));
                }
                let pixels = planar_rows_to_packed(&slices, color_type, width, height)?;
                Self::from_raw(width, height, color_type, pixels)?
            }
            Pixels::Stream(mut stream) => {
                let has_alpha = stream.has_alpha();
                let color_type = canvas_color_type_for_format(format, has_alpha)?;
                let colour_count = format.plane_count();
                let (plane_row_bytes, plane_bytes, _) =
                    checked_plane_geometry(width, height, color_type)?;
                let mut colour_bufs = vec![vec![0u8; plane_bytes]; colour_count];
                let mut alpha_buf = has_alpha.then(|| vec![0u8; plane_bytes]);
                {
                    let colour = colour_bufs
                        .iter_mut()
                        .map(|bytes| PlaneRows {
                            bytes,
                            stride: plane_row_bytes,
                            row_bytes: plane_row_bytes,
                        })
                        .collect();
                    let alpha = alpha_buf.as_mut().map(|bytes| {
                        vec![PlaneRows {
                            bytes,
                            stride: plane_row_bytes,
                            row_bytes: plane_row_bytes,
                        }]
                    });
                    stream.fill(RowSink { colour, alpha })?;
                }
                let mut plane_refs: Vec<&[u8]> = colour_bufs.iter().map(Vec::as_slice).collect();
                if let Some(ref a) = alpha_buf {
                    plane_refs.push(a.as_slice());
                }
                Self::from_planar(width, height, color_type, &plane_refs)?
            }
        };

        if transform != Transform::IDENTITY {
            canvas.apply_transform(transform);
        }
        Ok(canvas)
    }

    /// Canvas width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Canvas height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Pixel layout stored in this canvas.
    #[must_use]
    pub const fn color_type(&self) -> ColorType {
        self.color_type
    }

    /// Byte width of one tightly packed scanline.
    #[must_use]
    pub const fn row_bytes(&self) -> usize {
        self.width as usize * self.color_type.bytes_per_pixel()
    }

    /// Read-only view of the packed pixel bytes in top-to-bottom row-major order.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.pixels
    }

    /// Mutable view of the packed pixel bytes in top-to-bottom row-major order.
    #[must_use]
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.pixels
    }

    /// Consumes the canvas and returns its packed pixel vector.
    #[must_use]
    pub fn into_raw(self) -> Vec<u8> {
        self.pixels
    }

    /// Read-only slice of row `y`, or `None` if out of bounds.
    #[must_use]
    pub fn row(&self, y: u32) -> Option<&[u8]> {
        if y >= self.height {
            return None;
        }
        let rb = self.row_bytes();
        let start = y as usize * rb;
        self.pixels.get(start..start + rb)
    }

    /// Mutable slice of row `y`, or `None` if out of bounds.
    #[must_use]
    pub fn row_mut(&mut self, y: u32) -> Option<&mut [u8]> {
        if y >= self.height {
            return None;
        }
        let rb = self.row_bytes();
        let start = y as usize * rb;
        self.pixels.get_mut(start..start + rb)
    }

    /// Read-only byte slice of pixel `(x, y)`, or `None` if out of bounds.
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> Option<&[u8]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let bpp = self.color_type.bytes_per_pixel();
        let start = (y as usize * self.width as usize + x as usize) * bpp;
        self.pixels.get(start..start + bpp)
    }

    /// Overwrites pixel `(x, y)` with `sample`.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when `(x, y)` is out of bounds or `sample.len()` disagrees
    /// with `color_type.bytes_per_pixel()`.
    pub fn set_pixel(&mut self, x: u32, y: u32, sample: &[u8]) -> Result<()> {
        let bpp = self.color_type.bytes_per_pixel();
        if sample.len() != bpp {
            return Err(ImgSeqError::new(format!(
                "pixel sample has {} bytes, expected {bpp}",
                sample.len()
            )));
        }
        if x >= self.width || y >= self.height {
            return Err(ImgSeqError::new(format!(
                "pixel coordinate ({x}, {y}) out of bounds for {}x{}",
                self.width, self.height
            )));
        }
        let start = (y as usize * self.width as usize + x as usize) * bpp;
        self.pixels[start..start + bpp].copy_from_slice(sample);
        Ok(())
    }

    /// Fills every pixel in the canvas with `sample`.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when `sample.len()` disagrees with `color_type.bytes_per_pixel()`.
    pub fn fill(&mut self, sample: &[u8]) -> Result<()> {
        let bpp = self.color_type.bytes_per_pixel();
        if sample.len() != bpp {
            return Err(ImgSeqError::new(format!(
                "fill sample has {} bytes, expected {bpp}",
                sample.len()
            )));
        }
        for chunk in self.pixels.chunks_exact_mut(bpp) {
            chunk.copy_from_slice(sample);
        }
        Ok(())
    }

    /// Extracts a rectangular sub-canvas `[x .. x + width, y .. y + height)`.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when the crop rectangle exceeds the canvas bounds.
    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Result<Self> {
        let end_x = x
            .checked_add(width)
            .ok_or_else(|| ImgSeqError::new("crop X range overflows"))?;
        let end_y = y
            .checked_add(height)
            .ok_or_else(|| ImgSeqError::new("crop Y range overflows"))?;
        if end_x > self.width || end_y > self.height {
            return Err(ImgSeqError::new(format!(
                "crop rectangle ({x}, {y}) {width}x{height} exceeds {}x{}",
                self.width, self.height
            )));
        }
        let mut out = Self::new(width, height, self.color_type)?;
        let bpp = self.color_type.bytes_per_pixel();
        let src_rb = self.row_bytes();
        let dst_rb = out.row_bytes();
        let x_bytes = x as usize * bpp;
        for row in 0..height as usize {
            let src_start = (y as usize + row) * src_rb + x_bytes;
            let dst_start = row * dst_rb;
            out.pixels[dst_start..dst_start + dst_rb]
                .copy_from_slice(&self.pixels[src_start..src_start + dst_rb]);
        }
        Ok(out)
    }

    /// Copies pixels from `src` onto `self` at `(dst_x, dst_y)`, clipping cleanly to bounds.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when `src.color_type()` differs from `self.color_type()`.
    pub fn blit(&mut self, src: &Self, dst_x: i32, dst_y: i32) -> Result<()> {
        if src.color_type != self.color_type {
            return Err(ImgSeqError::new(format!(
                "cannot blit {:?} onto {:?}",
                src.color_type, self.color_type
            )));
        }
        let Some((sx0, sy0, dx0, dy0, copy_w, copy_h)) =
            overlap_rect(self.width, self.height, src.width, src.height, dst_x, dst_y)
        else {
            return Ok(());
        };
        let bpp = self.color_type.bytes_per_pixel();
        let copy_bytes = copy_w * bpp;
        let dst_rb = self.row_bytes();
        let src_rb = src.row_bytes();
        for row in 0..copy_h {
            let dst_start = (dy0 + row) * dst_rb + dx0 * bpp;
            let src_start = (sy0 + row) * src_rb + sx0 * bpp;
            self.pixels[dst_start..dst_start + copy_bytes]
                .copy_from_slice(&src.pixels[src_start..src_start + copy_bytes]);
        }
        Ok(())
    }

    /// Alpha-composites straight-alpha `src` over `self` (`source OVER dst`) at `(dst_x, dst_y)`.
    ///
    /// Supports `La8`, `Rgba8`, `La16`, `Rgba16`, `La32F`, and `Rgba32F`.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when `src.color_type()` differs from `self.color_type()`
    /// or the format does not carry straight alpha.
    pub fn alpha_composite(&mut self, src: &Self, dst_x: i32, dst_y: i32) -> Result<()> {
        if src.color_type != self.color_type {
            return Err(ImgSeqError::new(format!(
                "cannot composite {:?} onto {:?}",
                src.color_type, self.color_type
            )));
        }
        let channels = match self.color_type {
            ColorType::La8 | ColorType::La16 | ColorType::La32F => 2,
            ColorType::Rgba8 | ColorType::Rgba16 | ColorType::Rgba32F => 4,
            other => {
                return Err(ImgSeqError::new(format!(
                    "alpha_composite requires an alpha RGB/Gray format, got {other:?}"
                )));
            }
        };
        let Some((sx0, sy0, dx0, dy0, copy_w, copy_h)) =
            overlap_rect(self.width, self.height, src.width, src.height, dst_x, dst_y)
        else {
            return Ok(());
        };
        let bps = self.color_type.bytes_per_sample();
        let bpp = channels * bps;
        let dst_rb = self.row_bytes();
        let src_rb = src.row_bytes();
        for row in 0..copy_h {
            for col in 0..copy_w {
                let ds = (dy0 + row) * dst_rb + (dx0 + col) * bpp;
                let ss = (sy0 + row) * src_rb + (sx0 + col) * bpp;
                let dpx = &mut self.pixels[ds..ds + bpp];
                let spx = &src.pixels[ss..ss + bpp];
                blend_over_pixel(dpx, spx, bps, channels);
            }
        }
        Ok(())
    }

    /// Applies an 8-way dihedral [`Transform`] (flip/rotate) in place.
    pub fn apply_transform(&mut self, transform: Transform) {
        if transform == Transform::IDENTITY || self.width == 0 || self.height == 0 {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let (out_w, out_h) = if transform.transposes() {
            (h, w)
        } else {
            (w, h)
        };
        let bpp = self.color_type.bytes_per_pixel();
        let mut out = vec![0u8; self.pixels.len()];

        for dy in 0..out_h {
            for dx in 0..out_w {
                let (sx, sy) = transform.source_of(dx, dy, out_w, out_h);
                let src_off = (sy * w + sx) * bpp;
                let dst_off = (dy * out_w + dx) * bpp;
                out[dst_off..dst_off + bpp].copy_from_slice(&self.pixels[src_off..src_off + bpp]);
            }
        }
        self.width = out_w as u32;
        self.height = out_h as u32;
        self.pixels = out;
    }

    /// Converts pixels to `target` [`ColorType`].
    ///
    /// Uses SIMD CMYK → RGB conversion when converting from CMYK/CMYKA, and preserves
    /// or adds opaque alpha (`255` / `65535` / `1.0`) when expanding channels.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when targeting CMYK/CMYKA from another model (unsupported
    /// without ICC profiles).
    pub fn convert(&self, target: ColorType) -> Result<Self> {
        if self.color_type == target {
            return Ok(self.clone());
        }
        if matches!(
            target,
            ColorType::Cmyk8 | ColorType::Cmyka8 | ColorType::Cmyk16 | ColorType::Cmyka16
        ) {
            return Err(ImgSeqError::new(format!(
                "converting to CMYK ({target:?}) is not supported without a colour profile"
            )));
        }

        // Convert CMYK/CMYKA to its matching SIMD RGB/RGBA layout first, then chain if needed.
        if let Some(mid_type) = match self.color_type {
            ColorType::Cmyk8 => Some(ColorType::Rgb8),
            ColorType::Cmyka8 => Some(ColorType::Rgba8),
            ColorType::Cmyk16 => Some(ColorType::Rgb16),
            ColorType::Cmyka16 => Some(ColorType::Rgba16),
            _ => None,
        } {
            let mut mid_pixels =
                vec![0u8; self.width as usize * self.height as usize * mid_type.bytes_per_pixel()];
            cmyk::convert_into(self.color_type, &self.pixels, &mut mid_pixels);
            let mid = Self::from_raw(self.width, self.height, mid_type, mid_pixels)?;
            return if mid_type == target {
                Ok(mid)
            } else {
                mid.convert(target)
            };
        }

        let pixel_count = self.width as usize * self.height as usize;
        let src_bpp = self.color_type.bytes_per_pixel();
        let dst_bpp = target.bytes_per_pixel();
        let mut out = vec![0u8; pixel_count * dst_bpp];

        for i in 0..pixel_count {
            let rgba = read_pixel_f32(self.color_type, &self.pixels[i * src_bpp..]);
            write_pixel_f32(target, rgba, &mut out[i * dst_bpp..]);
        }

        Self::from_raw(self.width, self.height, target, out)
    }

    /// Splits this canvas into tightly packed planar channel buffers.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] on geometry overflow.
    pub fn to_planar(&self) -> Result<Vec<Vec<u8>>> {
        packed_to_planar(&self.pixels, self.color_type, self.width, self.height)
    }

    /// Consumes the canvas into an interleaved [`DecodedImage`].
    #[must_use]
    pub fn into_decoded(self, format: PixelFormat) -> DecodedImage {
        DecodedImage {
            width: self.width,
            height: self.height,
            format,
            transform: Transform::IDENTITY,
            pixels: Pixels::Interleaved {
                color_type: self.color_type,
                buffer: Arc::from(self.pixels),
            },
            timings: DecodeTimings::default(),
        }
    }
}

fn canvas_color_type_for_format(format: PixelFormat, has_alpha: bool) -> Result<ColorType> {
    let family = format.color_family();
    let bps = format.bytes_per_sample();
    match (family, bps, has_alpha) {
        (ColorFamily::Gray, 1, false) => Ok(ColorType::L8),
        (ColorFamily::Gray, 1, true) => Ok(ColorType::La8),
        (ColorFamily::Gray, 2, false) => Ok(ColorType::L16),
        (ColorFamily::Gray, 2, true) => Ok(ColorType::La16),
        (ColorFamily::Gray, 4, false) => Ok(ColorType::L32F),
        (ColorFamily::Gray, 4, true) => Ok(ColorType::La32F),
        (ColorFamily::Rgb, 1, false) => Ok(ColorType::Rgb8),
        (ColorFamily::Rgb, 1, true) => Ok(ColorType::Rgba8),
        (ColorFamily::Rgb, 2, false) => Ok(ColorType::Rgb16),
        (ColorFamily::Rgb, 2, true) => Ok(ColorType::Rgba16),
        (ColorFamily::Rgb, 4, false) => Ok(ColorType::Rgb32F),
        (ColorFamily::Rgb, 4, true) => Ok(ColorType::Rgba32F),
        (ColorFamily::Yuv, _, _) => Err(ImgSeqError::new(format!(
            "cannot build interleaved Canvas directly from YUV format {}; convert YUV to RGB first",
            format.name()
        ))),
        _ => Err(ImgSeqError::new(format!(
            "unsupported canvas format {}",
            format.name()
        ))),
    }
}

/// Intersection rectangle `(src_x0, src_y0, dst_x0, dst_y0, width, height)` in destination bounds.
fn overlap_rect(
    dst_w: u32,
    dst_h: u32,
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
) -> Option<(usize, usize, usize, usize, usize, usize)> {
    let dw = i64::from(dst_w);
    let dh = i64::from(dst_h);
    let sw = i64::from(src_w);
    let sh = i64::from(src_h);
    let x0 = i64::from(dst_x).max(0);
    let y0 = i64::from(dst_y).max(0);
    let x1 = (i64::from(dst_x) + sw).min(dw);
    let y1 = (i64::from(dst_y) + sh).min(dh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let sx0 = (x0 - i64::from(dst_x)) as usize;
    let sy0 = (y0 - i64::from(dst_y)) as usize;
    Some((
        sx0,
        sy0,
        x0 as usize,
        y0 as usize,
        (x1 - x0) as usize,
        (y1 - y0) as usize,
    ))
}

fn blend_over_pixel(dst: &mut [u8], src: &[u8], bps: usize, channels: usize) {
    let a_idx = channels - 1;
    let read_ch = |buf: &[u8], ch: usize| -> f32 {
        let off = ch * bps;
        match bps {
            1 => f32::from(buf[off]) / 255.0,
            2 => f32::from(u16::from_ne_bytes([buf[off], buf[off + 1]])) / 65535.0,
            4 => f32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]),
            _ => 0.0,
        }
    };
    let sa = read_ch(src, a_idx).clamp(0.0, 1.0);
    if sa <= 0.0 {
        return;
    }
    if sa >= 1.0 {
        dst.copy_from_slice(src);
        return;
    }
    let da = read_ch(dst, a_idx).clamp(0.0, 1.0);
    let out_a = sa + da * (1.0 - sa);
    let mut out_vals = [0.0f32; 4];
    for (ch, slot) in out_vals.iter_mut().enumerate().take(a_idx) {
        let sc = read_ch(src, ch);
        let dc = read_ch(dst, ch);
        *slot = if out_a > 0.0 {
            (sc * sa + dc * da * (1.0 - sa)) / out_a
        } else {
            0.0
        };
    }
    out_vals[a_idx] = out_a;
    for (ch, &val) in out_vals.iter().enumerate().take(channels) {
        let off = ch * bps;
        match bps {
            1 => {
                dst[off] = (val.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
            2 => {
                let word = (val.clamp(0.0, 1.0) * 65535.0).round() as u16;
                dst[off..off + 2].copy_from_slice(&word.to_ne_bytes());
            }
            4 => {
                dst[off..off + 4].copy_from_slice(&val.to_ne_bytes());
            }
            _ => {}
        }
    }
}

fn read_pixel_f32(color_type: ColorType, src: &[u8]) -> [f32; 4] {
    let read_u16 = |idx: usize| -> f32 {
        f32::from(u16::from_ne_bytes([src[idx * 2], src[idx * 2 + 1]])) / 65535.0
    };
    let read_f32 = |idx: usize| -> f32 {
        f32::from_ne_bytes([
            src[idx * 4],
            src[idx * 4 + 1],
            src[idx * 4 + 2],
            src[idx * 4 + 3],
        ])
    };
    match color_type {
        ColorType::L8 => {
            let l = f32::from(src[0]) / 255.0;
            [l, l, l, 1.0]
        }
        ColorType::La8 => {
            let l = f32::from(src[0]) / 255.0;
            [l, l, l, f32::from(src[1]) / 255.0]
        }
        ColorType::Rgb8 => [
            f32::from(src[0]) / 255.0,
            f32::from(src[1]) / 255.0,
            f32::from(src[2]) / 255.0,
            1.0,
        ],
        ColorType::Rgba8 => [
            f32::from(src[0]) / 255.0,
            f32::from(src[1]) / 255.0,
            f32::from(src[2]) / 255.0,
            f32::from(src[3]) / 255.0,
        ],
        ColorType::L16 => {
            let l = read_u16(0);
            [l, l, l, 1.0]
        }
        ColorType::La16 => {
            let l = read_u16(0);
            [l, l, l, read_u16(1)]
        }
        ColorType::Rgb16 => [read_u16(0), read_u16(1), read_u16(2), 1.0],
        ColorType::Rgba16 => [read_u16(0), read_u16(1), read_u16(2), read_u16(3)],
        ColorType::L32F => {
            let l = read_f32(0);
            [l, l, l, 1.0]
        }
        ColorType::La32F => {
            let l = read_f32(0);
            [l, l, l, read_f32(1)]
        }
        ColorType::Rgb32F => [read_f32(0), read_f32(1), read_f32(2), 1.0],
        ColorType::Rgba32F => [read_f32(0), read_f32(1), read_f32(2), read_f32(3)],
        ColorType::Cmyk8 | ColorType::Cmyka8 | ColorType::Cmyk16 | ColorType::Cmyka16 => {
            unreachable!("CMYK handled prior to scalar RGBA path")
        }
    }
}

fn write_pixel_f32(color_type: ColorType, [r, g, b, a]: [f32; 4], dst: &mut [u8]) {
    let luma = 0.299 * r + 0.587 * g + 0.114 * b;
    let to_u8 = |v: f32| -> u8 { (v.clamp(0.0, 1.0) * 255.0).round() as u8 };
    let to_u16 =
        |v: f32| -> [u8; 2] { ((v.clamp(0.0, 1.0) * 65535.0).round() as u16).to_ne_bytes() };
    match color_type {
        ColorType::L8 => dst[0] = to_u8(luma),
        ColorType::La8 => {
            dst[0] = to_u8(luma);
            dst[1] = to_u8(a);
        }
        ColorType::Rgb8 => {
            dst[0] = to_u8(r);
            dst[1] = to_u8(g);
            dst[2] = to_u8(b);
        }
        ColorType::Rgba8 => {
            dst[0] = to_u8(r);
            dst[1] = to_u8(g);
            dst[2] = to_u8(b);
            dst[3] = to_u8(a);
        }
        ColorType::L16 => dst[0..2].copy_from_slice(&to_u16(luma)),
        ColorType::La16 => {
            dst[0..2].copy_from_slice(&to_u16(luma));
            dst[2..4].copy_from_slice(&to_u16(a));
        }
        ColorType::Rgb16 => {
            dst[0..2].copy_from_slice(&to_u16(r));
            dst[2..4].copy_from_slice(&to_u16(g));
            dst[4..6].copy_from_slice(&to_u16(b));
        }
        ColorType::Rgba16 => {
            dst[0..2].copy_from_slice(&to_u16(r));
            dst[2..4].copy_from_slice(&to_u16(g));
            dst[4..6].copy_from_slice(&to_u16(b));
            dst[6..8].copy_from_slice(&to_u16(a));
        }
        ColorType::L32F => dst[0..4].copy_from_slice(&luma.to_ne_bytes()),
        ColorType::La32F => {
            dst[0..4].copy_from_slice(&luma.to_ne_bytes());
            dst[4..8].copy_from_slice(&a.to_ne_bytes());
        }
        ColorType::Rgb32F => {
            dst[0..4].copy_from_slice(&r.to_ne_bytes());
            dst[4..8].copy_from_slice(&g.to_ne_bytes());
            dst[8..12].copy_from_slice(&b.to_ne_bytes());
        }
        ColorType::Rgba32F => {
            dst[0..4].copy_from_slice(&r.to_ne_bytes());
            dst[4..8].copy_from_slice(&g.to_ne_bytes());
            dst[8..12].copy_from_slice(&b.to_ne_bytes());
            dst[12..16].copy_from_slice(&a.to_ne_bytes());
        }
        ColorType::Cmyk8 | ColorType::Cmyka8 | ColorType::Cmyk16 | ColorType::Cmyka16 => {
            unreachable!("CMYK targets rejected before pixel conversion")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{Canvas, packed_to_planar, packed_to_planar_into, planar_to_packed};
    use crate::{
        decoder::{DecodeTimings, DecodedImage, Pixels, PlaneRows, RowSink, RowStream},
        layout::{ColorType, Orientation},
        pixel::{Palette, PaletteFormat, PixelFormat, Transform},
    };

    #[test]
    fn packed_and_planar_round_trip_across_depths() {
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
    }

    #[test]
    fn packed_to_planar_into_respects_destination_stride() {
        let packed = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let mut r = vec![0xAAu8; 8];
        let mut g = vec![0xBBu8; 8];
        let mut b = vec![0xCCu8; 8];
        {
            let mut planes = [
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
            packed_to_planar_into(&packed, ColorType::Rgb8, 2, 2, &mut planes)
                .expect("strided planar write");
        }
        assert_eq!(r, vec![1, 4, 0xAA, 0xAA, 7, 10, 0xAA, 0xAA]);
        assert_eq!(g, vec![2, 5, 0xBB, 0xBB, 8, 11, 0xBB, 0xBB]);
        assert_eq!(b, vec![3, 6, 0xCC, 0xCC, 9, 12, 0xCC, 0xCC]);
    }

    #[test]
    fn from_decoded_materialises_indexed_strided_stream_and_transform() {
        // Indexed with Rotate90 transform
        let palette =
            Palette::new(PaletteFormat::Rgb8, vec![255, 0, 0, 0, 255, 0]).expect("palette");
        let decoded = DecodedImage {
            width: 2,
            height: 1,
            format: PixelFormat::Rgb8,
            transform: Transform::from_orientation(Orientation::Rotate90),
            pixels: Pixels::Indexed {
                palette,
                indices: Arc::from([0u8, 1]),
            },
            timings: DecodeTimings::default(),
        };
        let canvas = Canvas::from_decoded(decoded).expect("indexed canvas");
        assert_eq!((canvas.width(), canvas.height()), (1, 2));
        assert_eq!(canvas.pixel(0, 0), Some(&[255, 0, 0][..]));
        assert_eq!(canvas.pixel(0, 1), Some(&[0, 255, 0][..]));

        // Strided planar RGB + alpha (plane_stride = 8, row_stride = 4, image = 2x2)
        let strided = DecodedImage {
            width: 2,
            height: 2,
            format: PixelFormat::Rgb8,
            transform: Transform::IDENTITY,
            pixels: Pixels::Strided {
                planes: 3,
                alpha: true,
                buffer: vec![
                    10, 20, 0, 0, 30, 40, 0, 0, // R
                    11, 21, 0, 0, 31, 41, 0, 0, // G
                    12, 22, 0, 0, 32, 42, 0, 0, // B
                    255, 128, 0, 0, 64, 0, 0, 0, // A
                ],
                row_stride: 4,
                plane_stride: 8,
            },
            timings: DecodeTimings::default(),
        };
        let sc = Canvas::from_decoded(strided).expect("strided canvas");
        assert_eq!(sc.color_type(), ColorType::Rgba8);
        assert_eq!(sc.pixel(1, 0), Some(&[20, 21, 22, 128][..]));

        // Stream
        #[derive(Clone, Debug)]
        struct DummyStream;
        impl RowStream for DummyStream {
            fn has_alpha(&self) -> bool {
                false
            }
            fn fill(&mut self, mut sink: RowSink<'_>) -> crate::error::Result<DecodeTimings> {
                sink.colour[0].row(0).copy_from_slice(&[7, 8]);
                Ok(DecodeTimings::default())
            }
            fn duplicate(&self) -> Box<dyn RowStream> {
                Box::new(self.clone())
            }
        }
        let stream_img = DecodedImage {
            width: 2,
            height: 1,
            format: PixelFormat::Gray8,
            transform: Transform::IDENTITY,
            pixels: Pixels::Stream(Box::new(DummyStream)),
            timings: DecodeTimings::default(),
        };
        let gc = Canvas::from_decoded(stream_img).expect("stream canvas");
        assert_eq!(gc.data(), &[7, 8]);
    }

    #[test]
    fn mutates_crops_blits_composites_and_converts() {
        let mut dst = Canvas::filled(4, 4, ColorType::Rgba8, &[0, 0, 255, 255]).expect("dst");
        let src = Canvas::filled(2, 2, ColorType::Rgba8, &[255, 0, 0, 255]).expect("src");
        dst.blit(&src, 3, -1).expect("clipped blit");
        assert_eq!(dst.pixel(3, 0), Some(&[255, 0, 0, 255][..]));
        assert_eq!(dst.pixel(2, 0), Some(&[0, 0, 255, 255][..]));

        let semi = Canvas::filled(2, 2, ColorType::Rgba8, &[0, 255, 0, 128]).expect("semi");
        let mut base = Canvas::filled(4, 4, ColorType::Rgba8, &[0, 0, 0, 255]).expect("base");
        base.alpha_composite(&semi, 1, 1).expect("composite");
        let px = base.pixel(1, 1).expect("px");
        assert!(px[0] == 0 && px[1] > 120 && px[1] < 135 && px[2] == 0 && px[3] == 255);

        let cropped = dst.crop(3, 0, 1, 2).expect("crop");
        assert_eq!(cropped.width(), 1);
        assert_eq!(cropped.pixel(0, 0), Some(&[255, 0, 0, 255][..]));
        assert_eq!(cropped.pixel(0, 1), Some(&[0, 0, 255, 255][..]));

        // CMYK8 -> RGB8 (SIMD path) and chain to L8
        let cmyk = Canvas::filled(2, 1, ColorType::Cmyk8, &[0, 255, 255, 0]).expect("cmyk");
        let rgb = cmyk.convert(ColorType::Rgb8).expect("cmyk -> rgb");
        assert_eq!(rgb.pixel(0, 0), Some(&[255, 0, 0][..]));
        let luma = rgb.convert(ColorType::L8).expect("rgb -> luma");
        assert_eq!(luma.pixel(0, 0), Some(&[76][..]));
    }
}
