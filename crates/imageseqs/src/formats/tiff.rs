//! TIFF, read through the `tiff` crate rather than through `image`.
//!
//! The plan's row for this format promotes `tiff 0.11.3` from a dependency of
//! `image` to a direct one, so this module is a translation layer rather than a
//! port: the crate reads the container and this file decides what the samples
//! mean and how they reach a frame.
//!
//! Five things are the rule, and the first four are places the obvious reading
//! is wrong:
//!
//! - **The decompressors are named in `Cargo.toml`, not inherited.** The crate's
//!   defaults are `deflate`, `fax`, `jpeg` and `lzw`; this tree takes the crate
//!   without its defaults and names all four, which is not a default.
//!   Naming them makes what this reader can read visible in one place, and the
//!   one feature left out is `webp`, because a tiff is never a webp.
//! - **A four channel file maps to the format of its own depth.** `Rgba8` is
//!   `Rgb8` and `Rgba16` is `Rgb16`; only `Rgba32F` is a float frame. The alpha
//!   itself lands on its own clip, so the colour frame is three channels
//!   whatever the file held.
//! - **`Decoder::read_image` must not be used.** It calls
//!   `result_extent_for_planes(0..1)` -- literally one plane -- so a planar file
//!   comes back as its first sample's plane alone. That has the right shape and
//!   the wrong colours.
//! - **`read_image_to_buffer` is necessary and not sufficient.** It reads every
//!   plane, and it leaves them **laid end to end**: the buffer is
//!   `[plane 0][plane 1][plane 2]`, not `rgb rgb rgb`. The
//!   [`BufferLayoutPreference`] it returns is what says so, through `planes` and
//!   `plane_stride`, and [`interleave`] is what turns that back into a frame.
//!   Reading all the planes and writing them out as if they were already
//!   interleaved gives a picture of the right size with the wrong colours, which
//!   is the failure this reader must not have.
//! - **A palette page is refused by name**, which is what the reader this
//!   replaces did. The refusal happens at *identify*, so the probe cannot
//!   promise a frame the decode would refuse to produce.
//!
//! A gray page whose second sample is alpha is read, at eight, sixteen and
//! thirty-two bits. The pinned decoder names such a page `Multiband` whatever its
//! depth, because it reports every extra sample that way, so the shape is read
//! from the directory instead -- two samples and an `ExtraSamples` value that
//! names alpha -- and the second sample becomes the alpha clip.
//!
//! The sample count is checked against the header before anything is handed out.
//! That is a guard rather than a formality: `read_image_to_buffer` falls back to
//! one plane when the file's own size exceeds the decoder's buffer limit.
//!
//! [`BufferLayoutPreference`]: tiff::decoder::BufferLayoutPreference

use std::path::Path;

use crate::{
    color::Cicp,
    decoder::{
        DecodeTimings, DecodedImage, Demand, ImageInfo, InputReader, Pixels, Source, image_error,
    },
    error::{ImgSeqError, Result},
    layout::{ColorType, Orientation, SourceColorType},
    pixel::{Palette, PaletteFormat, PixelFormat, Transform, cmyk_to_rgb_interleaved},
};

/// What a header's colour type says the samples are.
struct Layout {
    /// Channels one pixel holds in the buffer the decoder fills, which is not
    /// the frame's own count when the samples are separated inks.
    channels: usize,
    /// Bytes one sample occupies.
    sample_bytes: usize,
    /// The layout a frame is written from.
    color_type: ColorType,
    /// The label property's value.
    source: SourceColorType,
    /// Whether the samples are floats rather than integers.
    float: bool,
    /// Whether the samples are separated inks rather than channels, which a
    /// frame holds as rgb and, when there is a fifth sample, as alpha.
    separated: bool,
    /// The width of one index, when the samples are indices into a colour table
    /// rather than colours. The pinned decoder refuses this photometric before it
    /// will name a colour type, so the reader expands the table itself.
    palette: Option<u8>,
    /// The width of one gray sample when the file states fewer than eight bits, which
    /// is the case the pinned decoder hands over packed rather than unpacked.
    /// `None` for every page whose samples are already a whole number of bytes.
    narrow: Option<u8>,
    /// The chroma sampling of a ycbcr page, as the two numbers the file states:
    /// how many pixels share one chroma pair. The pinned decoder refuses a
    /// subsampled page and upsamples the ones it does take, so the raster is read
    /// here and handed out at the sampling the file holds.
    ycbcr: Option<(u8, u8)>,
    /// The colour description a ycbcr page's coefficients and reference levels
    /// state, which is what `_Matrix` and `_Range` come from.
    cicp: Option<Cicp>,
}

/// Whether this module reads `path`.
#[must_use]
pub fn owns(path: &Path) -> bool {
    // Content first: a file whose bytes say it is something else is that
    // something else however it is named, and the extension is the hint a
    // format with no signature of its own has to fall back on. See
    // [`identify::owns`](crate::formats::identify::owns).
    crate::formats::identify::owns(crate::formats::identify::Format::Tiff, path)
}

/// Reads the layout a tiff colour type stands for.
///
/// # Errors
///
/// Returns [`ImgSeqError`] for a colour type this reader does not take, named
/// so that an unported subtype is an error rather than a wrong picture.
fn layout(kind: tiff::ColorType) -> Result<Layout> {
    use tiff::ColorType as Tiff;
    // The sample width is the number the colour type carries, and it is the only
    // thing that decides how wide a sample is.
    let (bits, channels, color_type, source, separated) = match kind {
        // One, two and four bits a sample are expanded to eight by the pinned
        // decoder, which is the width every other gray page here is handed out at
        // and the only narrow width a frame can hold. The eight below is the
        // width the samples arrive at, not the width the file states; the file's
        // own width is what [`layout_gray`] read to decide that.
        Tiff::Gray(1 | 2 | 4) => (8, 1, ColorType::L8, SourceColorType::L8, false),
        Tiff::Gray(bits @ (8 | 16 | 32)) => {
            let (color, source) = match bits {
                8 => (ColorType::L8, SourceColorType::L8),
                _ => (ColorType::L16, SourceColorType::L16),
            };
            (bits, 1, color, source, false)
        }
        Tiff::GrayA(bits @ (8 | 16)) => {
            let (color, source) = if bits == 8 {
                (ColorType::La8, SourceColorType::La8)
            } else {
                (ColorType::La16, SourceColorType::La16)
            };
            (bits, 2, color, source, false)
        }
        Tiff::RGB(bits @ (8 | 16 | 32)) => {
            let (color, source) = match bits {
                8 => (ColorType::Rgb8, SourceColorType::Rgb8),
                16 => (ColorType::Rgb16, SourceColorType::Rgb16),
                _ => (ColorType::Rgb32F, SourceColorType::Rgb32F),
            };
            (bits, 3, color, source, false)
        }
        Tiff::RGBA(bits @ (8 | 16 | 32)) => {
            let (color, source) = match bits {
                8 => (ColorType::Rgba8, SourceColorType::Rgba8),
                16 => (ColorType::Rgba16, SourceColorType::Rgba16),
                _ => (ColorType::Rgba32F, SourceColorType::Rgba32F),
            };
            (bits, 4, color, source, false)
        }
        // Separated inks: c, m, y and k, which a frame holds as three channels.
        // The label is the ink model either way, because that is the encoding the
        // file holds; the alpha of a five sample file is a plane of its own and
        // not part of the label.
        Tiff::CMYK(bits @ (8 | 16)) => {
            let (color, source) = if bits == 8 {
                (ColorType::Rgb8, SourceColorType::Cmyk8)
            } else {
                (ColorType::Rgb16, SourceColorType::Cmyk16)
            };
            (bits, 4, color, source, true)
        }
        Tiff::CMYKA(bits @ (8 | 16)) => {
            let (color, source) = if bits == 8 {
                (ColorType::Rgba8, SourceColorType::Cmyk8)
            } else {
                (ColorType::Rgba16, SourceColorType::Cmyk16)
            };
            (bits, 5, color, source, true)
        }
        Tiff::Palette(_) => {
            return Err(ImgSeqError::new(
                "a palette tiff is not a subtype this reader takes",
            ));
        }
        other => {
            return Err(ImgSeqError::new(format!(
                "the tiff colour type {other:?} is not one this reader takes"
            )));
        }
    };
    Ok(Layout {
        channels,
        sample_bytes: if bits == 32 { 4 } else { usize::from(bits / 8) },
        color_type,
        source,
        float: bits == 32,
        separated,
        palette: None,
        narrow: None,
        ycbcr: None,
        cicp: None,
    })
}

/// The layout a directory states, whether or not the crate will name it.
///
/// A palette is the one photometric the pinned decoder refuses before it names a
/// colour type, and its whole chunk reader goes through that name, so it is
/// recognised from the tag and described here instead.
///
/// # Errors
///
/// Returns [`ImgSeqError`] for a directory this reader cannot describe.
fn layout_of<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    path: &Path,
    action: &str,
) -> Result<Layout> {
    // A compression code this reader does not take is refused here rather than by
    // the crate at the decode: a probe that described a page the decode would
    // refuse is the one thing this reader must never do. The codes below are the
    // ones the crate's own features decode, plus the WebP strip this reader
    // hands to its own webp decoder.
    let compression = compression_of(decoder);
    if !matches!(
        compression,
        1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 32773 | 32946 | WEBP_COMPRESSION
    ) {
        return Err(image_error(
            action,
            path,
            format!("a page compressed with {compression} is not one this reader decodes"),
        ));
    }
    // 3 is `RGBPalette`; see `tiff::tags::PhotometricInterpretation`.
    // 3 is `RGBPalette` and 6 is `YCbCr`; see
    // `tiff::tags::PhotometricInterpretation`. Neither is described by a colour
    // type the pinned decoder names for the shapes read here: it refuses a
    // palette outright, and it refuses a subsampled ycbcr page or upsamples the
    // ones it does take.
    let photometric_tag = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::PhotometricInterpretation)
        .ok();
    match photometric_tag {
        Some(3) => return layout_palette(decoder, path, action),
        Some(6) => return layout_ycbcr(decoder, path, action),
        // 0 is `WhiteIsZero` and 1 is `BlackIsZero`; the narrow gray pages are
        // recognised from the directory rather than from the colour type,
        // because the pinned decoder's error for a predictor it cannot apply is
        // not one this reader should hand out at the decode.
        Some(0) | Some(1) => {
            // The two sample case comes first: `BitsPerSample` is a two value tag
            // there, and `layout_gray` reads it as a single one.
            if let Some(layout) = layout_gray_alpha(decoder, path, action)? {
                return Ok(layout);
            }
            if let Some(layout) = layout_gray(decoder, path, action)? {
                return Ok(layout);
            }
        }
        _ => {}
    }
    layout(
        decoder
            .colortype()
            .map_err(|error| image_error(action, path, error))?,
    )
    .map_err(|error| image_error(action, path, error))
}

/// The layout of a gray page whose second sample is alpha.
///
/// The pinned decoder names such a page `Multiband` whatever its depth or its
/// sample format, because it reports every extra sample that way, so the shape is
/// read from the directory instead: two samples, and an `ExtraSamples` value that
/// says the second one is alpha. `BitsPerSample` is a two value tag here, which is
/// why this runs before [`layout_gray`], which reads it as a single value.
///
/// # Errors
///
/// Returns [`ImgSeqError`] for a two sample gray page that does not say its
/// second sample is alpha, or whose samples are a width this reader does not
/// take.
fn layout_gray_alpha<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    path: &Path,
    action: &str,
) -> Result<Option<Layout>> {
    let samples = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::SamplesPerPixel)
        .unwrap_or(1);
    if samples != 2 {
        return Ok(None);
    }
    // One is unassociated alpha and two is associated alpha; anything else is an
    // extra sample that is not alpha, and this reader does not guess at one.
    let extra = decoder
        .get_tag_u16_vec(tiff::tags::Tag::ExtraSamples)
        .map_err(|error| image_error(action, path, error))?;
    if !matches!(extra.first(), Some(1 | 2)) {
        return Err(image_error(
            action,
            path,
            format!(
                "a gray page of two samples states an extra sample of {extra:?}, which is not alpha"
            ),
        ));
    }
    let bits = decoder
        .get_tag_u16_vec(tiff::tags::Tag::BitsPerSample)
        .map_err(|error| image_error(action, path, error))?;
    let (color_type, source) = match bits.as_slice() {
        [8, 8] => (ColorType::La8, SourceColorType::La8),
        [16, 16] => (ColorType::La16, SourceColorType::La16),
        [32, 32] => (ColorType::La32F, SourceColorType::La32F),
        other => {
            return Err(image_error(
                action,
                path,
                format!("a gray page with alpha of {other:?} bits is not one this reader takes"),
            ));
        }
    };
    // `SampleFormat` defaults to unsigned when the file states none, and a
    // thirty-two bit page that is not float is one the raster reader cannot
    // hand over, so the probe refuses it rather than the decode.
    let sample_format = decoder
        .get_tag_u16_vec(tiff::tags::Tag::SampleFormat)
        .unwrap_or_else(|_| vec![1]);
    let expected = if bits[0] == 32 { 3 } else { 1 };
    if sample_format.iter().any(|value| *value != expected) {
        return Err(image_error(
            action,
            path,
            format!(
                "a gray page with alpha of {bits:?} bits states a sample format of {sample_format:?}"
            ),
        ));
    }
    Ok(Some(Layout {
        channels: 2,
        sample_bytes: if bits[0] == 32 {
            4
        } else {
            usize::from(bits[0] / 8)
        },
        color_type,
        source,
        float: bits[0] == 32,
        separated: false,
        palette: None,
        narrow: None,
        ycbcr: None,
        cicp: None,
    }))
}

/// The layout of a gray page of one, two or four bits a sample.
///
/// Returns `None` for a page eight bits or wider, which is left to
/// [`layout`] because the pinned decoder names those without help and this has
/// nothing to add to them.
///
/// `PhotometricInterpretation` decides which end of the range is black, and the
/// pinned decoder applies that itself while it unpacks, so the two fixtures that
/// differ only in this tag differ only in their picture -- which is what makes
/// the tag worth a fixture rather than a comment.
///
/// `Predictor` is the reason this exists as its own function. A horizontal
/// predictor over a page narrower than a byte is a thing the pinned decoder
/// refuses, and a probe that described it would be promising a frame the decode
/// would not deliver, so it is refused here where the error can name the tag.
///
/// # Errors
///
/// Returns [`ImgSeqError`] for a narrow gray page that states a predictor this
/// reader cannot read, or a width of zero.
fn layout_gray<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    path: &Path,
    action: &str,
) -> Result<Option<Layout>> {
    let bits = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::BitsPerSample)
        .map_err(|error| image_error(action, path, error))?;
    if !matches!(bits, 1 | 2 | 4) {
        return Ok(None);
    }
    let samples = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::SamplesPerPixel)
        .unwrap_or(1);
    if samples != 1 {
        return Err(image_error(
            action,
            path,
            format!("a gray page of {samples} samples at {bits} bits is not one this reader reads"),
        ));
    }
    let predictor = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::Predictor)
        .unwrap_or(1);
    if predictor != 1 {
        return Err(image_error(
            action,
            path,
            format!(
                "a gray page of {bits} bits with predictor {predictor} is not one this reader decodes"
            ),
        ));
    }
    Ok(Some(Layout {
        channels: 1,
        // The unpacking is to eight bits, whatever the file states.
        sample_bytes: 1,
        color_type: ColorType::L8,
        source: SourceColorType::L8,
        float: false,
        separated: false,
        palette: None,
        narrow: Some(bits as u8),
        ycbcr: None,
        cicp: None,
    }))
}

/// The layout of a palette page, from the two tags that describe it.
///
/// `BitsPerSample` is the width of one index and `ColorMap` holds three tables
/// of `2**bits` sixteen-bit entries, red first, so the table has to be exactly
/// three times the entry count. A table of another length states an index that
/// has no colour, which is refused rather than read as though the entries a file
/// left out were black.
fn layout_palette<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    path: &Path,
    action: &str,
) -> Result<Layout> {
    let bits = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::BitsPerSample)
        .map_err(|error| image_error(action, path, error))?;
    let bits = u8::try_from(bits).unwrap_or(0);
    if !palette_supported(bits) {
        return Err(image_error(
            action,
            path,
            format!("a palette of {bits} bit indices is not a width this reader takes"),
        ));
    }
    let entries = 1usize << bits;
    let colour_map = decoder
        .get_tag_u16_vec(tiff::tags::Tag::ColorMap)
        .map_err(|error| image_error(action, path, error))?;
    if colour_map.len() != 3 * entries {
        return Err(image_error(
            action,
            path,
            format!(
                "a palette of {entries} entries states {} colour values",
                colour_map.len()
            ),
        ));
    }
    let depth = palette_depth(bits);
    // The label is the layout the samples decode to rather than the indices the
    // file holds, which is what a palette png already reports: the png reader this
    // tree replaced did not override the type its samples expanded to either.
    let (color_type, source) = if depth == 8 {
        (ColorType::Rgb8, SourceColorType::Rgb8)
    } else {
        (ColorType::Rgb16, SourceColorType::Rgb16)
    };
    Ok(Layout {
        // One index a pixel, which this reader expands itself.
        channels: 1,
        sample_bytes: 1,
        color_type,
        source,
        float: false,
        separated: false,
        palette: Some(bits),
        narrow: None,
        ycbcr: None,
        cicp: None,
    })
}

/// The widths of one index this reader takes.
///
/// One, two, four and eight are the widths a byte divides into and the widths
/// libtiff reads a palette at, and every writer to hand produces one of them:
/// `ImageMagick` writes one bit for two colours, two for four, four for sixteen
/// and eight for anything larger. Three, five, six and seven are widths a byte
/// does not divide into and no writer here produces.
///
/// Sixteen is a legal width and is refused too. No tool on hand writes one, and
/// the one written by hand was refused by libtiff, so the byte order of a
/// sixteen-bit index stream has no reference to be checked against and a wrong
/// answer there would still look like a picture. The same goes for nine to
/// fifteen. Widening this is what makes a wider palette readable, and
/// [`palette_depth`] already names the depth each of those would be handed out
/// at.
fn palette_supported(bits: u8) -> bool {
    matches!(bits, 1 | 2 | 4 | 8)
}

/// The layout of a ycbcr page, from the tags that describe its raster.
///
/// A page states how many pixels share one chroma pair in `ChromaSubsampling`,
/// and the specification's default when it states none is two by two. The pinned
/// decoder refuses a subsampled page unless its compression is JPEG and upsamples
/// the chroma of the ones it does take, so a page is read here at the sampling it
/// holds rather than at the sampling a decoder would leave behind.
fn layout_ycbcr<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    path: &Path,
    action: &str,
) -> Result<Layout> {
    // A page states the width of each of its three samples, or one width for all
    // of them, so this is a list rather than a single number.
    let bits = decoder
        .find_tag_unsigned_vec::<u16>(tiff::tags::Tag::BitsPerSample)
        .map_err(|error| image_error(action, path, error))?
        .unwrap_or_default();
    let samples = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::SamplesPerPixel)
        .map_err(|error| image_error(action, path, error))?;
    // One sample a byte and three samples a pixel. A page of any other shape is
    // one this reader has not been taught and will not guess at.
    if bits.is_empty() || bits.iter().any(|width| *width != 8) || samples != 3 {
        return Err(image_error(
            action,
            path,
            format!(
                "a ycbcr page of {samples} samples at {bits:?} bits is not one this reader takes"
            ),
        ));
    }
    // The specification requires one image plane for ycbcr, so a page that says
    // otherwise is not one this reader has to walk.
    let planar = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::PlanarConfiguration)
        .unwrap_or(1);
    if planar != 1 {
        return Err(image_error(
            action,
            path,
            "a planar ycbcr page is not one this reader takes",
        ));
    }
    // A ycbcr page is decoded here when it is uncompressed, and by the crate when
    // its strip is a jpeg: the crate's chunk reader refuses this photometric, but
    // its whole-picture decode takes it, and what it hands back is ycbcr at full
    // resolution. Any other compression is refused here rather than at the decode,
    // because a probe that described a page the decode would refuse is the one
    // thing this reader must never do.
    let compression = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::Compression)
        .unwrap_or(1);
    if !matches!(compression, 1 | 6 | 7) {
        return Err(image_error(
            action,
            path,
            format!("a ycbcr page compressed with {compression} is not one this reader decodes"),
        ));
    }
    // A jpeg page's chroma is upsampled by the decoder, so the sampling this reader
    // hands out is one sample a pixel whatever the page states its encoder used.
    let subsampling = if matches!(compression, 6 | 7) {
        (1, 1)
    } else {
        let stated = decoder
            .find_tag_unsigned_vec::<u16>(tiff::tags::Tag::ChromaSubsampling)
            .map_err(|error| image_error(action, path, error))?
            .unwrap_or_default();
        match stated.as_slice() {
            // The specification's default for a page that states nothing.
            [] => (2, 2),
            [horiz, vert] => (
                u8::try_from(*horiz).unwrap_or(0),
                u8::try_from(*vert).unwrap_or(0),
            ),
            _ => {
                return Err(image_error(
                    action,
                    path,
                    "the chroma subsampling of a ycbcr page is not two numbers",
                ));
            }
        }
    };
    // One by one, two by one and two by two are the samplings the format
    // defines. Anything else is a page this reader will not read.
    if !matches!(subsampling, (1, 1) | (2, 1) | (2, 2)) {
        return Err(image_error(
            action,
            path,
            format!(
                "a ycbcr page subsampled {}x{} is not one this reader takes",
                subsampling.0, subsampling.1
            ),
        ));
    }
    // A subsampled format's chroma planes are the picture divided down, so a
    // picture that is not a whole number of units is one whose last chroma
    // column or row has nowhere to land: VapourSynth gives a thirty-seven wide
    // yuv422p8 frame eighteen chroma samples a row while the raster stores a
    // whole nineteenth unit. Refused rather than handed out at a size the frame
    // does not have.
    let (width, height) = decoder
        .dimensions()
        .map_err(|error| image_error(action, path, error))?;
    let (across, down) = (u32::from(subsampling.0), u32::from(subsampling.1));
    if width % across != 0 || height % down != 0 {
        return Err(image_error(
            action,
            path,
            format!(
                "a ycbcr page of {width}x{height} is not a whole number of {across}x{down} units"
            ),
        ));
    }
    // A page whose coefficients name no matrix VapourSynth can name is handed
    // out as rgb: `None` here is what says to convert, and it is the only thing
    // that tells the two paths apart.
    let cicp = ycbcr_cicp(decoder, path, action)?;
    // A page whose coefficients cannot be named is converted here, and that
    // conversion is the coefficients applied to a full range byte. A page that
    // leaves headroom would need a rescaling this reader has no reference for,
    // so the pair is refused rather than converted at the wrong range.
    if cicp.is_none() {
        let levels = tag_fractions(decoder, 532, path, action)?;
        let headroom = match levels.as_slice() {
            [y_black, y_white, ..] => {
                fraction(y_black.0, y_black.1) != 0.0 || fraction(y_white.0, y_white.1) != 255.0
            }
            _ => false,
        };
        if headroom {
            return Err(image_error(
                action,
                path,
                "a ycbcr page whose coefficients cannot be named and whose reference levels leave headroom is not one this reader converts",
            ));
        }
    }
    Ok(Layout {
        channels: 3,
        sample_bytes: 1,
        // The label names the three channel arrangement the page holds rather
        // than a colour space, which is what this tree's readers report for
        // another container's planes too.
        color_type: ColorType::Rgb8,
        source: SourceColorType::Rgb8,
        float: false,
        separated: false,
        palette: None,
        narrow: None,
        ycbcr: Some(subsampling),
        cicp,
    })
}

/// The colour description a ycbcr page's coefficients and reference levels state.
///
/// The specification gives a page that states neither the bt.601 coefficients nor
/// the range of its reference levels the bt.601 pair and the full range, so an
/// absent tag is that rather than an unknown. A page whose coefficients are not
/// one VapourSynth names is refused here: this reader hands the frame out as its
/// own planes, and a plane labelled with a matrix no graph can read would be a
/// guess written into a property.
fn ycbcr_cicp<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    path: &Path,
    action: &str,
) -> Result<Option<Cicp>> {
    // 529 is `YCbCrCoefficients` and 532 is `ReferenceBlackWhite`; the tag enum
    // names neither, which is why `image_info` reads the profile by number too.
    let coefficients = tag_fractions(decoder, 529, path, action)?;
    let matrix = match coefficients.as_slice() {
        // The specification's default is the bt.601 pair of equations.
        [] => 5,
        [(red, red_den), (green, green_den), (blue, blue_den)] => {
            let (red, green, blue) = (
                fraction(*red, *red_den),
                fraction(*green, *green_den),
                fraction(*blue, *blue_den),
            );
            // The rounded spellings of both sets are written by real encoders,
            // so the comparison is to a thousandth rather than to equality.
            if near(red, 0.299) && near(green, 0.587) && near(blue, 0.114) {
                5
            } else if near(red, 0.2126) && near(green, 0.7152) && near(blue, 0.0722) {
                1
            } else {
                // No matrix VapourSynth names, so the caller converts the page
                // to rgb with these coefficients rather than labelling planes
                // nothing can read. `None` is what says so.
                return Ok(None);
            }
        }
        _ => {
            return Err(image_error(
                action,
                path,
                "the ycbcr coefficients of a page are not three numbers",
            ));
        }
    };
    let levels = tag_fractions(decoder, 532, path, action)?;
    // The three pairs are luma, cb and cr, each a reference black and a
    // reference white. A page that states nothing has no headroom at all, which
    // is the specification's default pair of zero and the maximum sample.
    let full_range = if levels.is_empty() {
        true
    } else if levels.len() == 6 {
        fraction(levels[0].0, levels[0].1) == 0.0 && fraction(levels[1].0, levels[1].1) == 255.0
    } else {
        return Err(image_error(
            action,
            path,
            "the reference levels of a ycbcr page are not three pairs",
        ));
    };
    // Nothing here states primaries or a transfer function, so those are left
    // for the graph to decide and the matrix is the one this page does state.
    Ok(Some(Cicp {
        primaries: 2,
        transfer: 2,
        matrix,
        full_range,
    }))
}

/// One rational tag value as the number it stands for.
fn fraction(numerator: u32, denominator: u32) -> f64 {
    if denominator == 0 {
        return 0.0;
    }
    f64::from(numerator) / f64::from(denominator)
}

/// Whether a coefficient is the one a name is given for.
fn near(value: f64, named: f64) -> bool {
    (value - named).abs() < 0.005
}

/// One tag's values as fractions, for a tag whose type is rational.
fn tag_fractions<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    tag: u16,
    path: &Path,
    action: &str,
) -> Result<Vec<(u32, u32)>> {
    let value = decoder
        .find_tag(tiff::tags::Tag::Unknown(tag))
        .map_err(|error| image_error(action, path, error))?;
    let mut fractions = Vec::new();
    if let Some(value) = value {
        collect_fractions(&value, &mut fractions);
    }
    Ok(fractions)
}

/// Every fraction inside one tag value, in the order the file wrote them.
fn collect_fractions(value: &tiff::decoder::ifd::Value, out: &mut Vec<(u32, u32)>) {
    use tiff::decoder::ifd::Value;
    match value {
        Value::Rational(numerator, denominator) => out.push((*numerator, *denominator)),
        Value::List(items) => items.iter().for_each(|item| collect_fractions(item, out)),
        // A tag of another type is not one of the two read here, and the caller
        // sees the value it did not get.
        _ => {}
    }
}

/// The depth a palette of `bits`-wide indices is handed out at.
///
/// The colormap holds sixteen-bit values whatever the width of an index is, so
/// a frame is written at the narrowest depth that names the entries: eight for
/// indices of eight bits or fewer, then ten, twelve and sixteen for the widths
/// between. Only the first is reachable while [`palette_supported`] admits the
/// widths a byte divides into, which is the point of keeping the answer here:
/// admitting a width needs no other change.
fn palette_depth(bits: u8) -> u32 {
    match bits {
        0..=8 => 8,
        9..=10 => 10,
        11..=12 => 12,
        _ => 16,
    }
}

/// One tag's values as numbers, at whichever width the file wrote them.
///
/// A tiff may state an offset or a count as a short or as a long, so the value
/// is flattened rather than asked for at one width.
fn tag_numbers<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    tag: tiff::tags::Tag,
    path: &Path,
    action: &str,
) -> Result<Vec<u64>> {
    let value = decoder
        .get_tag(tag)
        .map_err(|error| image_error(action, path, error))?;
    let mut numbers = Vec::new();
    flatten(&value, &mut numbers);
    Ok(numbers)
}

/// Every number inside one tag value, in the order the file wrote them.
fn flatten(value: &tiff::decoder::ifd::Value, out: &mut Vec<u64>) {
    use tiff::decoder::ifd::Value;
    match value {
        Value::Byte(number) => out.push(u64::from(*number)),
        Value::Short(number) => out.push(u64::from(*number)),
        Value::Unsigned(number) => out.push(u64::from(*number)),
        Value::UnsignedBig(number) => out.push(*number),
        Value::List(items) => items.iter().for_each(|item| flatten(item, out)),
        // A rational or a float in a tag this reads is a directory that does not
        // describe a raster, and the caller sees the value it did not get.
        _ => {}
    }
}

/// The format a frame is written from.
///
/// A four channel source is separated into a three channel frame and an alpha
/// clip, so the alpha's existence does not make the colour frame a wider one.
fn format(layout: &Layout) -> PixelFormat {
    // A ycbcr page is handed out as its own planes at the sampling it holds,
    // which is one of the three formats below rather than a combination of them.
    if let (Some((horiz, vert)), Some(_)) = (layout.ycbcr, layout.cicp) {
        return match (horiz, vert) {
            // A unit of one pixel holds a chroma pair of its own, so all three
            // planes are the size of the picture.
            (1, _) => PixelFormat::Yuv444P8,
            (2, 1) => PixelFormat::Yuv422P8,
            _ => PixelFormat::Yuv420P8,
        };
    }
    let base = match (layout.color_type, layout.sample_bytes) {
        (ColorType::L8 | ColorType::La8, _) => PixelFormat::Gray8,
        (ColorType::L16 | ColorType::La16, 4) => PixelFormat::Gray32F,
        (ColorType::L16 | ColorType::La16, _) => PixelFormat::Gray16,
        (ColorType::La32F, _) => PixelFormat::Gray32F,
        (ColorType::Rgb8 | ColorType::Rgba8, _) => PixelFormat::Rgb8,
        (ColorType::Rgb16 | ColorType::Rgba16, _) => PixelFormat::Rgb16,
        _ => PixelFormat::Rgb32F,
    };
    // A palette's indices are their own width whatever the table holds, so the
    // depth a frame is written at comes from the table rather than the sample.
    match layout.palette {
        Some(bits) => base.at_depth(palette_depth(bits)),
        None => base,
    }
}

/// Opens a tiff and reports what it states.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the file is one of ours and cannot be read.
pub fn image_info(
    source: &Source,
    apply_rotation: bool,
    route: Option<crate::formats::identify::Format>,
    file: &mut InputReader,
) -> Result<Option<ImageInfo>> {
    let label = source.label_path();
    if !crate::formats::identify::route_agrees_source(
        route,
        crate::formats::identify::Format::Tiff,
        source,
    ) {
        return Ok(None);
    }
    // The file itself, not a header buffer: a tiff's IFD can sit anywhere in the
    // file and the crate seeks to it, so a truncated head reads as "failed to
    // fill whole buffer". Handing it the reader means the crate reads only the
    // directory and the tags it needs, which is less work than a whole-file read
    // and less than this module could work out for itself.
    use std::io::{Read, Seek};
    file.rewind()
        .map_err(|error| image_error("open", label, error))?;
    let mut signature = [0u8; 4];
    let _ = file.read(&mut signature);
    file.rewind()
        .map_err(|error| image_error("open", label, error))?;
    // The signature is what decides, not the extension, so a `.tiff` that is
    // not one is declined rather than refused.
    // The central table, not a second copy of it: this gate accepted only the
    // classic signature, so a BigTIFF -- which the pinned crate decodes -- was
    // declined here however `identify` had routed it. A separate table is a
    // separate answer, which is how a probe and a decode drift apart.
    if crate::formats::identify::identify(&signature)
        != Some(crate::formats::identify::Format::Tiff)
    {
        return Ok(None);
    }

    let mut decoder = tiff::decoder::Decoder::new(&mut *file)
        .map_err(|error| image_error("identify", label, error))?;
    let (width, height) = decoder
        .dimensions()
        .map_err(|error| image_error("identify", label, error))?;
    let layout = layout_of(&mut decoder, label, "identify")?;
    if width == 0 || height == 0 {
        return Err(ImgSeqError::new("the header states no pixels"));
    }

    // The orientation tag and the ICC profile are already in the directory the
    // crate read for the dimensions, so neither costs a second pass. Both were
    // being dropped: the plan records a file that states orientation 6 and
    // carries a profile coming out as orientation 1 with no profile.
    let orientation = decoder
        .get_tag_u32(tiff::tags::Tag::Orientation)
        .ok()
        .and_then(|code| u8::try_from(code).ok())
        .and_then(Orientation::from_exif)
        .unwrap_or(Orientation::NoTransforms);
    // 34675 is `InterColorProfile`, which the tag enum does not name.
    // The crate hands a byte array back as a list of single bytes, and a
    // one-byte profile as the byte itself.
    let icc_profile: Option<std::sync::Arc<[u8]>> = decoder
        .get_tag(tiff::tags::Tag::Unknown(34675))
        .ok()
        .and_then(|value| match value {
            tiff::decoder::ifd::Value::List(items) => items
                .into_iter()
                .map(|item| match item {
                    tiff::decoder::ifd::Value::Byte(byte) => Some(byte),
                    _ => None,
                })
                .collect::<Option<Vec<u8>>>(),
            tiff::decoder::ifd::Value::Byte(byte) => Some(vec![byte]),
            _ => None,
        })
        .filter(|bytes| !bytes.is_empty())
        .map(std::sync::Arc::from);

    let dpi = tiff_dpi(&mut decoder);

    Ok(Some(ImageInfo {
        route: None,
        subimage: None,
        source: source.clone(),
        width,
        height,
        color_type: layout.color_type,
        original_color_type: layout.source,
        has_icc_profile: icc_profile.is_some(),
        icc_profile,
        dpi,
        has_exif: false,
        exif: None,
        cicp: layout.cicp,
        chroma_location: None,
        orientation,
        transform: if apply_rotation {
            Transform::from_orientation(orientation)
        } else {
            Transform::IDENTITY
        },
        format: format(&layout),
    }))
}

/// Reads horizontal and vertical DPI from TIFF IFD tags 282, 283, and 296.
fn tiff_dpi<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
) -> Option<(f64, f64)> {
    let rational = |decoder: &mut tiff::decoder::Decoder<R>, tag| -> Option<f64> {
        match decoder.get_tag(tag).ok()? {
            tiff::decoder::ifd::Value::Rational(num, den) if den != 0 => {
                Some(f64::from(num) / f64::from(den))
            }
            tiff::decoder::ifd::Value::List(items) => match items.first()? {
                tiff::decoder::ifd::Value::Rational(num, den) if *den != 0 => {
                    Some(f64::from(*num) / f64::from(*den))
                }
                _ => None,
            },
            _ => None,
        }
    };
    let x = rational(decoder, tiff::tags::Tag::XResolution)?;
    let y = rational(decoder, tiff::tags::Tag::YResolution)?;
    if !(x > 0.0 && y > 0.0 && x.is_finite() && y.is_finite()) {
        return None;
    }
    let unit = decoder
        .get_tag_u32(tiff::tags::Tag::ResolutionUnit)
        .ok()
        .unwrap_or(2);
    let factor = match unit {
        2 => 1.0,
        3 => 2.54,
        _ => return None,
    };
    Some((x * factor, y * factor))
}

/// The same, from an open of its own, which is what a caller that did not come
/// through a probe has.
#[cfg(test)]
pub fn image_info_at(
    path: &Path,
    apply_rotation: bool,
    route: Option<crate::formats::identify::Format>,
) -> Result<Option<ImageInfo>> {
    let source = Source::from_path(path);
    let mut reader = source.open_reader()?;
    image_info(&source, apply_rotation, route, &mut reader)
}

/// Decodes a tiff into one interleaved buffer.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the file cannot be read or is malformed.
#[inline(never)]
pub fn decode(info: &ImageInfo, demand: Demand) -> Result<DecodedImage> {
    let label = info.label_path();
    let open_started = std::time::Instant::now();
    let data = info.source.read_all()?;
    let open = open_started.elapsed();

    let mut decoder = tiff::decoder::Decoder::new(std::io::Cursor::new(&*data))
        .map_err(|error| image_error("decode", label, error))?;
    let (width, height) = decoder
        .dimensions()
        .map_err(|error| image_error("decode", label, error))?;
    let layout = layout_of(&mut decoder, label, "decode")?;
    if (width, height) != (info.width, info.height) {
        return Err(ImgSeqError::new(format!(
            "image '{}' changed after probing (was {}x{}, now {}x{})",
            label.display(),
            info.width,
            info.height,
            width,
            height,
        )));
    }

    let read_started = std::time::Instant::now();
    // A ycbcr page is handed out as its own planes at the sampling it holds,
    // which is a different shape of answer from the interleaved one below.
    // A page whose coefficients name no matrix VapourSynth can name is converted
    // to rgb here, because a frame of planes nothing can label is of no use.
    if let (Some((horiz, vert)), None) = (layout.ycbcr, layout.cicp) {
        let planes = ycbcr_planes(&mut decoder, &data, label, width, height, horiz, vert)?;
        let coefficients = tag_fractions(&mut decoder, 529, label, "decode")?;
        let buffer = ycbcr_to_rgb(
            &planes,
            width as usize,
            height as usize,
            usize::from(horiz),
            usize::from(vert),
            &coefficients,
        );
        return Ok(DecodedImage {
            width,
            height,
            format: info.format,
            transform: info.transform,
            pixels: Pixels::Interleaved {
                color_type: ColorType::Rgb8,
                buffer: buffer.into(),
            },
            timings: DecodeTimings {
                open,
                metadata: std::time::Duration::ZERO,
                buffer: std::time::Duration::ZERO,
                read: read_started.elapsed(),
            },
        });
    }
    if let Some((horiz, vert)) = layout.ycbcr {
        let planes = ycbcr_planes(&mut decoder, &data, label, width, height, horiz, vert)?;
        return Ok(DecodedImage {
            width,
            height,
            format: info.format,
            transform: info.transform,
            pixels: Pixels::Planar {
                planes,
                alpha: None,
            },
            timings: DecodeTimings {
                open,
                metadata: std::time::Duration::ZERO,
                buffer: std::time::Duration::ZERO,
                read: read_started.elapsed(),
            },
        });
    }
    // A palette and a WebP strip are both read here rather than by the decoder: the
    // crate refuses the photometric of the first and has no reader for the
    // compression of the second.
    if let Some(bits) = layout.palette
        && demand.preserve_palette
        && bits <= 8
    {
        let pixels = palette_indexed(&mut decoder, &data, label, width, height, bits)?;
        let read = read_started.elapsed();
        return Ok(DecodedImage {
            width,
            height,
            format: info.format,
            transform: info.transform,
            pixels,
            timings: DecodeTimings {
                open,
                metadata: std::time::Duration::ZERO,
                buffer: std::time::Duration::ZERO,
                read,
            },
        });
    }
    let mut buffer = if let Some(bits) = layout.palette {
        palette_buffer(&mut decoder, &data, label, width, height, bits)?
    } else if compression_of(&mut decoder) == WEBP_COMPRESSION {
        webp_buffer(&mut decoder, &data, label, width, height, layout.channels)?
    } else {
        // Every plane, not the first one: see the note at the head of the file.
        let mut result = match (layout.sample_bytes, layout.float) {
            (1, _) => tiff::decoder::DecodingResult::U8(Vec::new()),
            (2, _) => tiff::decoder::DecodingResult::U16(Vec::new()),
            _ => tiff::decoder::DecodingResult::F32(Vec::new()),
        };
        let preference = decoder
            .read_image_to_buffer(&mut result)
            .map_err(|error| image_error("decode", label, error))?;
        let expected = (width as usize) * (height as usize) * layout.channels;
        let result = match layout.narrow {
            None => result,
            Some(bits) => expand_narrow(
                result,
                bits,
                width,
                height,
                preference.row_stride.map_or(0, std::num::NonZeroUsize::get),
                label,
            )?,
        };
        let mut buffer = to_bytes(result, &layout, expected)
            .map_err(|error| image_error("decode", label, error))?;
        if preference.planes > 1 {
            let stride = preference
                .plane_stride
                .map_or(0, std::num::NonZeroUsize::get);
            // A frame is written from either planes or one interleaved buffer.
            // The planes the decoder laid out are already one per channel, so a
            // three channel file is handed over with the decoder's own stride:
            // the frame writer takes each plane out of the buffer where it
            // already is, which is where splitting it into a buffer a plane and
            // then copying that was costing a whole picture of allocation and a
            // whole picture of traffic. Interleaving the planes instead and letting
            // the frame writer separate the channels again is a transpose either
            // way, so neither shape pays twice. The separated inks of a four
            // channel file are not three channels and still take that route.
            if layout.channels == 3 && !layout.separated {
                let in_place = planes_in_place(&buffer, &layout, stride, height)
                    .map_err(|error| image_error("decode", label, error))?;
                return Ok(DecodedImage {
                    width,
                    height,
                    format: info.format,
                    transform: info.transform,
                    pixels: Pixels::Strided {
                        planes: layout.channels,
                        alpha: false,
                        buffer,
                        row_stride: in_place.row_stride,
                        plane_stride: in_place.plane_stride,
                    },
                    timings: DecodeTimings {
                        open,
                        metadata: std::time::Duration::ZERO,
                        buffer: std::time::Duration::ZERO,
                        read: read_started.elapsed(),
                    },
                });
            }
            // The planes arrive one after another, and a frame is interleaved.
            // This is the step that separates a correct picture from one of the
            // right size.
            buffer = interleave(&buffer, &layout, stride)
                .map_err(|error| image_error("decode", label, error))?;
        }
        buffer
    };
    let color_type = if layout.separated && demand.preserve_cmyk {
        match (layout.sample_bytes, layout.channels) {
            (1, 5) => ColorType::Cmyka8,
            (1, _) => ColorType::Cmyk8,
            (2, 5) => ColorType::Cmyka16,
            _ => ColorType::Cmyk16,
        }
    } else if layout.separated {
        buffer = inks_to_channels(&buffer, &layout)
            .map_err(|error| image_error("decode", label, error))?;
        layout.color_type
    } else {
        layout.color_type
    };
    let read = read_started.elapsed();

    Ok(DecodedImage {
        width,
        height,
        format: info.format,
        transform: info.transform,
        pixels: Pixels::Interleaved {
            color_type,
            buffer: buffer.into(),
        },
        timings: DecodeTimings {
            open,
            metadata: std::time::Duration::ZERO,
            buffer: std::time::Duration::ZERO,
            read,
        },
    })
}

/// Expands a gray page of fewer than eight bits a sample to eight.
///
/// The pinned decoder hands such a page over **packed**: a 16x8 bilevel page
/// arrives as sixteen bytes, one per eight pixels, where a hundred and twenty
/// eight samples belong. `target/bench/probe-agreement.py` says so in its own
/// words -- "the raster holds 16 samples where 128 belong" -- which is what makes
/// this a row walk rather than a match arm in [`layout`].
///
/// A sample of `n` bits is widened by `value * 255 / (2**n - 1)`, which is what
/// puts one bit at 0 or 255 rather than 0 or 1. libtiff widens the same way, and
/// it is the only widening that leaves the two values of a bilevel page where a
/// viewer expects them.
///
/// `PhotometricInterpretation` needs nothing here. The pinned decoder inverts a
/// page that says zero is white on this path as on every other, and an earlier
/// version of this function inverted a second time on the belief that it did
/// not -- which `tests/fixtures/tiff-gray1-white.tiff` caught, because that
/// fixture differs from its black-is-zero twin in this tag alone.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the packed buffer is shorter than the stride and
/// the row count account for, or when the decoder hands such a page over as
/// something other than bytes.
fn expand_narrow(
    result: tiff::decoder::DecodingResult,
    bits: u8,
    width: u32,
    height: u32,
    row_stride: usize,
    path: &Path,
) -> Result<tiff::decoder::DecodingResult> {
    use tiff::decoder::DecodingResult as D;

    let D::U8(packed) = result else {
        return Err(image_error(
            "decode",
            path,
            format!("a page of {bits} bit samples is not handed over as bytes"),
        ));
    };
    let pixels = usize::try_from(width).unwrap_or(0);
    let rows = usize::try_from(height).unwrap_or(0);
    let per_byte = usize::from(8 / bits);
    let row_bytes = pixels.div_ceil(per_byte).max(1).min(row_stride);
    if packed.len() < row_bytes * rows {
        return Err(ImgSeqError::new(format!(
            "a page of {bits} bit samples is {} bytes where {} belong",
            packed.len(),
            row_bytes * rows
        )));
    }
    let max = (1u16 << bits) - 1;
    let mut samples = Vec::with_capacity(pixels * rows);
    for row in 0..rows {
        let start = row * row_stride;
        for pixel in 0..pixels {
            let byte = packed[start + pixel / per_byte];
            let offset = u32::try_from(pixel % per_byte).unwrap_or(0);
            let shift = 8 - u32::from(bits) * (offset + 1);
            let value = (u16::from(byte) >> shift) & max;
            let wide = (value * 255 / max) as u8;
            samples.push(wide);
        }
    }
    Ok(D::U8(samples))
}

/// Turns the crate samples into the native-endian bytes a frame is written
/// from.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the samples are a type or a count the header did
/// not describe, which means the reader fell back to one plane.
fn to_bytes(
    result: tiff::decoder::DecodingResult,
    layout: &Layout,
    expected: usize,
) -> Result<Vec<u8>> {
    use tiff::decoder::DecodingResult as D;
    let counted = match &result {
        D::U8(samples) => samples.len(),
        D::U16(samples) => samples.len(),
        D::F32(samples) => samples.len(),
        _ => 0,
    };
    if counted != expected {
        return Err(ImgSeqError::new(format!(
            "the raster holds {counted} samples where {expected} belong, so it was read as one plane"
        )));
    }
    match (result, layout.sample_bytes, layout.float) {
        (D::U8(samples), 1, false) => Ok(samples),
        (D::U16(samples), 2, false) => Ok(samples
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect::<Vec<u8>>()),
        (D::F32(samples), 4, true) => Ok(samples
            .into_iter()
            .flat_map(f32::to_ne_bytes)
            .collect::<Vec<u8>>()),
        (other, _, _) => Err(ImgSeqError::new(format!(
            "the raster holds samples the header did not describe: {other:?}"
        ))),
    }
}

/// Reorders plane-major samples into the interleaved order a frame is written
/// from.
///
/// The buffer holds one plane after another, each `stride` bytes of samples in
/// row-major order, and a frame holds the channels of one pixel together. For a
/// three channel picture the first reads `rrr...ggg...bbb...` and the second
/// wants `rgb rgb rgb ...`, which is a transpose of the sample grid rather than
/// a copy.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when a plane does not hold a whole picture, which
/// means the stride and the header disagree.
fn interleave(buffer: &[u8], layout: &Layout, stride: usize) -> Result<Vec<u8>> {
    let channels = layout.channels;
    let width = layout.sample_bytes;
    let samples = buffer.len() / (channels * width);
    if stride < samples * width || stride * channels > buffer.len() {
        return Err(ImgSeqError::new(
            "a plane does not hold a whole picture, so the stride and the header disagree",
        ));
    }
    let mut out = vec![0u8; buffer.len()];
    for channel in 0..channels {
        let plane = &buffer[channel * stride..channel * stride + samples * width];
        for sample in 0..samples {
            let from = sample * width;
            let to = (sample * channels + channel) * width;
            out[to..to + width].copy_from_slice(&plane[from..from + width]);
        }
    }
    Ok(out)
}

/// The strides a separate-planar page is read with, when the decoder's buffer
/// already holds it in that shape.
///
/// The stride the decoder reports is the size of one plane when the planes it
/// laid out are contiguous, which is what makes the buffer a whole picture of
/// planes with nothing copied out of it. This is [`interleave`]'s other half:
/// where that one turns a plane-major buffer into an interleaved one, this one
/// says the buffer already is the planes and the frame writer can read it.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when a plane does not hold a whole picture, which
/// means the stride and the header disagree.
fn planes_in_place(
    buffer: &[u8],
    layout: &Layout,
    stride: usize,
    height: u32,
) -> Result<PlaneStrides> {
    let sample_bytes = layout.sample_bytes;
    let samples = buffer.len() / (layout.channels * sample_bytes);
    let plane_bytes = samples * sample_bytes;
    if stride < plane_bytes || stride * layout.channels > buffer.len() {
        return Err(ImgSeqError::new(
            "a plane does not hold a whole picture, so the stride and the header disagree",
        ));
    }
    let height = usize::try_from(height)
        .map_err(|_| ImgSeqError::new("image height does not fit in memory"))?;
    if height == 0 {
        return Err(ImgSeqError::new(
            "a plane of no rows holds no picture, so the stride and the header disagree",
        ));
    }
    Ok(PlaneStrides {
        row_stride: stride / height,
        plane_stride: stride,
    })
}

/// The two strides one plane-major buffer is read with.
struct PlaneStrides {
    row_stride: usize,
    plane_stride: usize,
}

/// Expands a palette page's indices into the channels a frame holds.
///
/// The indices come from the strips here because the decoder refuses this
/// photometric before it can describe a chunk. A row of them is padded to a byte
/// boundary, and the colormap's entries are sixteen-bit values, so a frame at
/// eight bits takes the high byte of each -- which is what libtiff hands out and
/// what Pillow reads from the same file -- while a frame at a wider depth keeps
/// the whole value for the frame writer to move down.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the raster cannot be read or the table does not
/// describe every entry.
fn palette_indexed<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    data: &[u8],
    path: &Path,
    width: u32,
    height: u32,
    bits: u8,
) -> Result<Pixels> {
    let indices = palette_indices(decoder, data, path, width, height, bits)?;
    let indices: Vec<u8> = indices
        .into_iter()
        .map(|index| u8::try_from(index).expect("<= 8-bit palette index fits in u8"))
        .collect();
    let colour_map = decoder
        .get_tag_u16_vec(tiff::tags::Tag::ColorMap)
        .map_err(|error| image_error("decode", path, error))?;
    let entries = 1usize << bits;
    if colour_map.len() != 3 * entries {
        return Err(image_error(
            "decode",
            path,
            "the colour table is not three times the entries the palette states",
        ));
    }
    let depth = palette_depth(bits);
    let sample_bytes = if depth == 8 { 1 } else { 2 };
    let shift = 16 - depth;
    let format = if sample_bytes == 1 {
        PaletteFormat::Rgb8
    } else {
        PaletteFormat::Rgb16
    };
    let mut table = Vec::with_capacity(entries * 3 * sample_bytes);
    for index in 0..entries {
        for channel in 0..3 {
            let value = colour_map[channel * entries + index] >> shift;
            if sample_bytes == 1 {
                table.push(u8::try_from(value).expect("eight bits of a sixteen bit entry"));
            } else {
                table.extend_from_slice(&value.to_ne_bytes());
            }
        }
    }
    let palette = Palette::new(format, table)?;
    Ok(Pixels::Indexed {
        palette,
        indices: indices.into(),
    })
}

fn palette_buffer<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    data: &[u8],
    path: &Path,
    width: u32,
    height: u32,
    bits: u8,
) -> Result<Vec<u8>> {
    let indices = palette_indices(decoder, data, path, width, height, bits)?;
    let indices: Vec<u8> = indices
        .into_iter()
        .map(|index| u8::try_from(index).expect("<= 8-bit palette index fits in u8"))
        .collect();
    let colour_map = decoder
        .get_tag_u16_vec(tiff::tags::Tag::ColorMap)
        .map_err(|error| image_error("decode", path, error))?;
    let entries = 1usize << bits;
    if colour_map.len() != 3 * entries {
        return Err(image_error(
            "decode",
            path,
            "the colour table is not three times the entries the palette states",
        ));
    }
    let depth = palette_depth(bits);
    let sample_bytes = if depth == 8 { 1 } else { 2 };
    // An entry is sixteen bits and the frame names the depth it is written at,
    // so the bits at or above that depth are the ones a frame holds.
    let shift = 16 - depth;
    let mut out = Vec::with_capacity(indices.len() * 3 * sample_bytes);
    for index in &indices {
        // An index is `bits` wide and the table is three tables of `entries`,
        // so both reads below are inside it.
        let index = usize::from(*index);
        for channel in 0..3 {
            let value = colour_map[channel * entries + index] >> shift;
            if sample_bytes == 1 {
                out.push(u8::try_from(value).expect("eight bits of a sixteen bit entry"));
            } else {
                out.extend_from_slice(&value.to_ne_bytes());
            }
        }
    }
    Ok(out)
}

/// The compression code a page states, or `1` when it states none.
fn compression_of<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
) -> u16 {
    decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::Compression)
        .unwrap_or(1)
}

/// The compression code libtiff gives a strip that holds a webp bitstream.
const WEBP_COMPRESSION: u16 = 50001;

/// Decodes the WebP strips of a page into one interleaved buffer.
///
/// A strip holds a whole webp bitstream, and the crate has no reader for one: each
/// strip is handed to the webp module's own decode here, which is the decoder
/// the webp files already go through. The samples are the ones the uncompressed
/// spelling of the same page holds, because the strips are read at the depth the
/// page states.
///
/// # Errors
///
/// Returns [`ImgSeqError`] for a strip table that does not match the file, a
/// strip that runs past its end, and a strip the decoder refuses.
fn webp_buffer<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    data: &[u8],
    path: &Path,
    width: u32,
    height: u32,
    channels: usize,
) -> Result<Vec<u8>> {
    let offsets = tag_numbers(decoder, tiff::tags::Tag::StripOffsets, path, "decode")?;
    let counts = tag_numbers(decoder, tiff::tags::Tag::StripByteCounts, path, "decode")?;
    if offsets.is_empty() || offsets.len() != counts.len() {
        return Err(image_error(
            "decode",
            path,
            "the strip table does not hold one count for every offset",
        ));
    }
    let rows_per_strip = decoder
        .get_tag_unsigned::<u32>(tiff::tags::Tag::RowsPerStrip)
        .unwrap_or(height)
        .max(1);
    let row = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(channels))
        .ok_or_else(|| image_error("decode", path, "the image row is too large"))?;
    let rows = usize::try_from(height).unwrap_or(0);
    let mut buffer = vec![0u8; row.saturating_mul(rows)];
    let mut at = 0usize;
    for (offset, count) in offsets.iter().zip(&counts) {
        if at >= rows {
            break;
        }
        let start = usize::try_from(*offset).unwrap_or(usize::MAX);
        let end = start.saturating_add(usize::try_from(*count).unwrap_or(usize::MAX));
        let Some(strip) = data.get(start..end) else {
            return Err(image_error(
                "decode",
                path,
                "a strip runs past the end of the file",
            ));
        };
        let covered = usize::try_from(rows_per_strip)
            .unwrap_or(rows)
            .min(rows - at);
        let size = row.saturating_mul(covered);
        let Some(target) = buffer.get_mut(at * row..at * row + size) else {
            return Err(image_error(
                "decode",
                path,
                "the strips hold more rows than the image states",
            ));
        };
        // A strip is decoded into a buffer of its own and its rows are copied
        // from there, because the page's row length is this buffer's: the
        // decoder's own row is exactly `row` bytes for the channels the page
        // states, so the two line up sample for sample.
        let (strip_width, strip_height, pixels) =
            crate::formats::webp::decode_packed(strip, channels, width.saturating_mul(height))
                .map_err(|error| image_error("decode", path, error))?;
        if usize::try_from(strip_width).unwrap_or(usize::MAX)
            != usize::try_from(width).unwrap_or(usize::MAX)
        {
            return Err(image_error(
                "decode",
                path,
                "a webp strip is not the width of the page",
            ));
        }
        if usize::try_from(strip_height).unwrap_or(0) < covered {
            return Err(image_error(
                "decode",
                path,
                "a webp strip holds fewer rows than the page states",
            ));
        }
        for index in 0..covered {
            let Some(source) = pixels.get(index * row..index * row + row) else {
                return Err(image_error(
                    "decode",
                    path,
                    "a webp strip is shorter than the rows it covers",
                ));
            };
            target[index * row..index * row + row].copy_from_slice(source);
        }
        at += covered;
    }
    if at != rows {
        return Err(image_error(
            "decode",
            path,
            "the strips hold fewer rows than the image states",
        ));
    }
    Ok(buffer)
}

/// One index a pixel, in row order, from the strips of a palette page.
///
/// The raster is read here rather than by the decoder, which refuses this
/// photometric, so only an uncompressed strip is read: a compression this
/// reader does not decode is refused rather than read as though it were not
/// compressed. The strips are walked in the order the directory lists them and
/// the last one is not required to be full, which is what a file whose height
/// does not divide by its rows a strip states looks like.
///
/// # Errors
///
/// Returns [`ImgSeqError`] for a compressed or tiled palette, a strip that runs
/// past the end of the file, and a raster with fewer rows than the image states.
fn palette_indices<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    data: &[u8],
    path: &Path,
    width: u32,
    height: u32,
    bits: u8,
) -> Result<Vec<u16>> {
    let compression = decoder
        .get_tag_unsigned::<u16>(tiff::tags::Tag::Compression)
        .unwrap_or(1);
    if compression != 1 {
        return Err(image_error(
            "decode",
            path,
            format!("a palette compressed with {compression} is not one this reader decodes"),
        ));
    }
    let offsets = tag_numbers(decoder, tiff::tags::Tag::StripOffsets, path, "decode")?;
    let counts = tag_numbers(decoder, tiff::tags::Tag::StripByteCounts, path, "decode")?;
    if offsets.is_empty() || offsets.len() != counts.len() {
        return Err(image_error(
            "decode",
            path,
            "the strip table does not hold one count for every offset",
        ));
    }
    let rows_per_strip = decoder
        .get_tag_unsigned::<u32>(tiff::tags::Tag::RowsPerStrip)
        .unwrap_or(height)
        .max(1) as usize;
    // A row of indices is padded to a byte boundary, however narrow an index is.
    let row_bits = (width as usize)
        .checked_mul(usize::from(bits))
        .ok_or_else(|| {
            image_error(
                "decode",
                path,
                "a row of indices is wider than this platform can count",
            )
        })?;
    let row_bytes = row_bits.div_ceil(8);
    let mut indices = Vec::new();
    let mut row = 0usize;
    for (offset, count) in offsets.iter().zip(&counts) {
        if row >= height as usize {
            break;
        }
        let offset = usize::try_from(*offset).unwrap_or(usize::MAX);
        let count = usize::try_from(*count).unwrap_or(usize::MAX);
        let strip = data
            .get(offset..offset.saturating_add(count))
            .ok_or_else(|| image_error("decode", path, "a strip runs past the end of the file"))?;
        let rows = rows_per_strip.min(height as usize - row);
        let needed = rows.checked_mul(row_bytes).ok_or_else(|| {
            image_error(
                "decode",
                path,
                "a strip is larger than this platform can count",
            )
        })?;
        if strip.len() < needed {
            return Err(image_error(
                "decode",
                path,
                "a strip holds fewer rows than the directory says it covers",
            ));
        }
        for inside in 0..rows {
            let start = inside * row_bytes;
            unpack_row(
                &strip[start..start + row_bytes],
                width as usize,
                bits,
                &mut indices,
            );
            row += 1;
        }
    }
    if row < height as usize {
        return Err(image_error(
            "decode",
            path,
            "the strips hold fewer rows than the image states",
        ));
    }
    Ok(indices)
}

/// Appends one row of packed indices, most significant bit first.
///
/// An index narrower than a byte is packed into the bits above the one before
/// it and the row is padded to a byte boundary, which is the order the
/// specification gives a one bit fax. The caller sized the row to hold every
/// index, so the reads below are inside it and a row that was shorter would read
/// as zero rather than panicking.
fn unpack_row(row: &[u8], width: usize, bits: u8, out: &mut Vec<u16>) {
    let bits = u32::from(bits);
    let mut at = 0usize;
    for _ in 0..width {
        let mut value = 0u16;
        for _ in 0..bits {
            let byte = row.get(at / 8).copied().unwrap_or(0);
            let shift = 7 - (at % 8);
            value = (value << 1) | u16::from((byte >> shift) & 1);
            at += 1;
        }
        out.push(value);
    }
}

/// The three planes of a jpeg-compressed ycbcr page.
///
/// The crate decodes the strip's jpeg and hands back interleaved ycbcr at full
/// resolution: the sampling the page states is the encoder's, and the samples this
/// reader gets have already been upsampled, which is why the format the probe
/// records for such a page is one sample a pixel.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the strip does not decode or does not hold three
/// eight bit samples for every pixel the directory states.
fn jpeg_ycbcr_planes<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    path: &Path,
    width: u32,
    height: u32,
) -> Result<Vec<Vec<u8>>> {
    let image = decoder
        .read_image()
        .map_err(|error| image_error("decode", path, error))?;
    let tiff::decoder::DecodingResult::U8(samples) = image else {
        return Err(image_error(
            "decode",
            path,
            "a jpeg ycbcr page did not decode to eight bit samples",
        ));
    };
    let pixels = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(usize::try_from(height).ok()?))
        .ok_or_else(|| image_error("decode", path, "the image is too large to decode"))?;
    if samples.len() < pixels.saturating_mul(3) {
        return Err(image_error(
            "decode",
            path,
            "a jpeg ycbcr page holds fewer samples than its directory states",
        ));
    }
    let mut planes: Vec<Vec<u8>> = (0..3).map(|_| Vec::with_capacity(pixels)).collect();
    for pixel in samples.as_chunks::<3>().0.iter().take(pixels) {
        for (plane, value) in planes.iter_mut().zip(*pixel) {
            plane.push(value);
        }
    }
    Ok(planes)
}

/// The three planes of a ycbcr page, at the sampling the file states.
///
/// A coding unit holds every luma sample it covers and then one chroma pair.
/// The units of one unit row are walked left to right, and a unit that hangs off
/// the right or bottom edge of the picture holds samples with no pixel to land in
/// which are read and dropped rather than written out of a plane. The chroma
/// planes are one horizontal factor and one vertical factor smaller than the luma
/// one, one horizontal factor and one vertical factor down, which is the size a
/// subsampled VapourSynth format gives a plane.
///
/// The raster is read here because the decoder refuses this shape of page, so
/// only an uncompressed strip is read: a compression this reader does not decode
/// is refused rather than read as though it were not compressed.
///
/// # Errors
///
/// Returns [`ImgSeqError`] for a compressed page, a strip that runs past the end
/// of the file, and a raster with fewer unit rows than the image states.
fn ycbcr_planes<R: std::io::Read + std::io::Seek>(
    decoder: &mut tiff::decoder::Decoder<R>,
    data: &[u8],
    path: &Path,
    width: u32,
    height: u32,
    horiz: u8,
    vert: u8,
) -> Result<Vec<Vec<u8>>> {
    // A jpeg strip is not a raster this reader can walk: the crate decodes it and
    // hands back interleaved ycbcr, so that is where its planes come from.
    if matches!(compression_of(decoder), 6 | 7) {
        return jpeg_ycbcr_planes(decoder, path, width, height);
    }
    let offsets = tag_numbers(decoder, tiff::tags::Tag::StripOffsets, path, "decode")?;
    let counts = tag_numbers(decoder, tiff::tags::Tag::StripByteCounts, path, "decode")?;
    if offsets.is_empty() || offsets.len() != counts.len() {
        return Err(image_error(
            "decode",
            path,
            "the strip table does not hold one count for every offset",
        ));
    }
    let rows_per_strip = decoder
        .get_tag_unsigned::<u32>(tiff::tags::Tag::RowsPerStrip)
        .unwrap_or(height)
        .max(1) as usize;
    let (picture_width, picture_height) = (width as usize, height as usize);
    let (across, down) = (usize::from(horiz), usize::from(vert));
    // The chroma planes are the picture divided down, which is what a subsampled
    // VapourSynth format names, and the caller refuses a picture that is not a
    // whole number of units so the two are the same size. A unit is `across *
    // down` luma samples and a chroma pair, and every sample is one byte, so a
    // unit row is already a whole number of bytes and needs no padding.
    let chroma_width = picture_width.div_ceil(across);
    let chroma_height = picture_height.div_ceil(down);
    let unit = across * down + 2;
    let rows_of_units = picture_height.div_ceil(down);
    let unit_row_bytes = picture_width.div_ceil(across) * unit;
    let mut luma = vec![0u8; picture_width * picture_height];
    let mut blue = vec![0u8; chroma_width * chroma_height];
    let mut red = vec![0u8; chroma_width * chroma_height];
    let mut picture_row = 0usize;
    let mut unit_row = 0usize;
    for (offset, count) in offsets.iter().zip(&counts) {
        if unit_row >= rows_of_units {
            break;
        }
        let offset = usize::try_from(*offset).unwrap_or(usize::MAX);
        let count = usize::try_from(*count).unwrap_or(usize::MAX);
        let strip = data
            .get(offset..offset.saturating_add(count))
            .ok_or_else(|| image_error("decode", path, "a strip runs past the end of the file"))?;
        let rows = rows_per_strip.min(picture_height - picture_row);
        let units = rows.div_ceil(down).min(rows_of_units - unit_row);
        let needed = units.checked_mul(unit_row_bytes).ok_or_else(|| {
            image_error(
                "decode",
                path,
                "a strip is larger than this platform can count",
            )
        })?;
        if strip.len() < needed {
            return Err(image_error(
                "decode",
                path,
                "a strip holds fewer rows than the directory says it covers",
            ));
        }
        let mut at = 0usize;
        for _ in 0..units {
            let top = unit_row * down;
            for unit_x in 0..picture_width.div_ceil(across) {
                let x0 = unit_x * across;
                for dy in 0..down {
                    for dx in 0..across {
                        let sample = strip.get(at).copied().unwrap_or(0);
                        at += 1;
                        let (x, y) = (x0 + dx, top + dy);
                        if x < picture_width && y < picture_height {
                            luma[y * picture_width + x] = sample;
                        }
                    }
                }
                for plane in [&mut blue, &mut red] {
                    let sample = strip.get(at).copied().unwrap_or(0);
                    at += 1;
                    let (x, y) = (unit_x, unit_row);
                    if x < chroma_width && y < chroma_height {
                        plane[y * chroma_width + x] = sample;
                    }
                }
            }
            unit_row += 1;
            if unit_row >= rows_of_units {
                break;
            }
        }
        picture_row += rows;
    }
    if unit_row < rows_of_units {
        return Err(image_error(
            "decode",
            path,
            "the strips hold fewer rows than the image states",
        ));
    }
    Ok(vec![luma, blue, red])
}

/// One rgb frame from a ycbcr page whose matrix no VapourSynth code names.
///
/// The coefficients a page states are the pair of equations its samples are
/// defined by, and the arithmetic below is the one libtiff uses: `tiff2rgba` on
/// the same files reproduces it sample for sample, at all three samplings and for
/// the coefficients of both named matrices alike. That is what says this is the
/// format's own conversion rather than one that merely looks reasonable.
///
/// The chroma planes are smaller than the luma one, so every pixel of a unit
/// takes that unit's chroma sample: the planes are widened by repeating a sample,
/// which is also what libtiff does for these pages.
fn ycbcr_to_rgb(
    planes: &[Vec<u8>],
    width: usize,
    height: usize,
    horiz: usize,
    vert: usize,
    coefficients: &[(u32, u32)],
) -> Vec<u8> {
    let (red_k, green_k, blue_k) = match coefficients {
        [(red, red_den), (green, green_den), (blue, blue_den)] => (
            fraction(*red, *red_den),
            fraction(*green, *green_den),
            fraction(*blue, *blue_den),
        ),
        // The caller converts only a page whose coefficients it could read, and
        // a page that states none is bt.601, the specification's default.
        _ => (0.299, 0.587, 0.114),
    };
    let chroma_width = width.div_ceil(horiz);
    let chroma_height = height.div_ceil(vert);
    let (luma, blue, red) = (&planes[0], &planes[1], &planes[2]);
    let mut out = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let at = (y / vert).min(chroma_height - 1) * chroma_width
                + (x / horiz).min(chroma_width - 1);
            let level = f64::from(luma[y * width + x]);
            // The two chroma channels are centred on the middle of their range,
            // which is what a luma of the same value means: no colour at all.
            let cb = f64::from(blue[at]) - 128.0;
            let cr = f64::from(red[at]) - 128.0;
            let r = level + (2.0 - 2.0 * red_k) * cr;
            let b = level + (2.0 - 2.0 * blue_k) * cb;
            let g = level
                - (2.0 - 2.0 * blue_k) * blue_k / green_k * cb
                - (2.0 - 2.0 * red_k) * red_k / green_k * cr;
            for channel in [r, g, b] {
                out.push(nearest_byte(channel));
            }
        }
    }
    out
}

/// One channel computed from a ycbcr page, as the byte a frame holds.
///
/// The value is rounded to the nearest byte and held at either end of the range
/// rather than wrapped, which is what libtiff's tables do: a channel computed
/// past white is white rather than black.
fn nearest_byte(value: f64) -> u8 {
    let rounded = value.round();
    if rounded <= 0.0 {
        0
    } else if rounded >= 255.0 {
        255
    } else {
        rounded as u8
    }
}

/// Writes separated ink samples as the channels a frame holds.
///
/// This is the conversion the reader this tree replaced made, in the same `f32`
/// arithmetic and with the same truncation, so a cmyk tiff that was read before
/// that reader went reads the same now: `channel = (maximum - ink) * (maximum -
/// k) / maximum`, where zero is paper and the maximum is all of the ink. A fifth
/// sample is the alpha channel, which is a plane of its own and is copied rather
/// than converted.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the buffer does not hold whole pixels.
fn inks_to_channels(buffer: &[u8], layout: &Layout) -> Result<Vec<u8>> {
    let cmyk_type = match (layout.sample_bytes, layout.channels) {
        (1, 5) => ColorType::Cmyka8,
        (1, 4) => ColorType::Cmyk8,
        (2, 5) => ColorType::Cmyka16,
        (2, 4) => ColorType::Cmyk16,
        _ => {
            return Err(ImgSeqError::new(
                "unsupported separated ink layout for CMYK conversion",
            ));
        }
    };
    Ok(cmyk_to_rgb_interleaved(cmyk_type, buffer)?.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> std::path::PathBuf {
        crate::fixture(name)
    }

    /// A ycbcr page whose strip is a jpeg is decoded by the crate, which hands back
    /// ycbcr at full resolution, so the page is handed out as three planes of one
    /// sample a pixel each -- the sampling the page states is its encoder's.
    #[test]
    fn a_jpeg_ycbcr_page_is_handed_out_as_full_resolution_planes() {
        let (info, planes) = planes("tiff-jpeg-ycbcr.tiff");
        assert_eq!((info.width, info.height), (3, 2));
        assert_eq!(info.format, PixelFormat::Yuv444P8);
        assert!(planes.iter().all(|plane| plane.len() == 6));
        // The luma rises across the row and the two chroma planes are the flat
        // pair the encoder wrote, which is what the jpeg decodes to.
        assert_eq!(planes[0], [16, 49, 77, 108, 141, 169]);
        assert_eq!(planes[1], [135; 6]);
        assert_eq!(planes[2], [122; 6]);
    }

    /// The planes one fixture decodes to, however the decode handed them over.
    ///
    /// A planar page is either split into one buffer a plane or handed over in
    /// the decoder's own plane-major buffer, and the tests here compare pictures
    /// rather than which of those two shapes a decode chose.
    fn planes(name: &str) -> (ImageInfo, Vec<Vec<u8>>) {
        let info = image_info_at(&fixture(name), true, None)
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .unwrap_or_else(|| panic!("{name} is taken over"));
        let decoded = decode(&info, Demand::ALL).unwrap_or_else(|error| panic!("{name}: {error}"));
        match decoded.pixels {
            Pixels::Interleaved { .. } => panic!("{name} hands out one interleaved buffer"),
            Pixels::Planar { planes, alpha } => {
                assert!(alpha.is_none(), "{name} states no alpha of its own");
                (info, planes)
            }
            Pixels::Strided {
                alpha: says_alpha,
                planes,
                buffer,
                row_stride,
                plane_stride,
            } => {
                assert!(!says_alpha, "{name} states no alpha of its own");
                let height = usize::try_from(decoded.height).expect("height");
                let mut out = Vec::with_capacity(planes);
                for plane in 0..planes {
                    let start = plane * plane_stride;
                    out.push(
                        buffer[start..start + row_stride * height]
                            .chunks(row_stride)
                            .flat_map(<[u8]>::to_vec)
                            .collect(),
                    );
                }
                (info, out)
            }
            Pixels::Stream(_) => panic!("{name} streams its rows"),
            Pixels::Indexed { .. } => panic!("{name} hands out indexed pixels"),
        }
    }

    /// A page of one, two or four bits a sample is expanded to the eight bits a
    /// frame holds, and the expansion is the widening libtiff does.
    ///
    /// The fixture is a 16x8 page over every value its width can hold, so a
    /// packed read, a widening that saturates instead of scales, or a row that
    /// starts at the wrong stride all show up as different numbers rather than as
    /// a plausible picture. The expected values are what Pillow and libtiff read
    /// from the same files, which `target/bench/lowbit-gray-parity.py` checks
    /// against the library rather than against this tree.
    #[test]
    fn a_narrow_gray_page_is_expanded_to_the_width_libtiff_widens_it_to() {
        for (name, first, at_eight, last, second_row) in [
            ("tiff-gray1.tiff", 255u8, 0, 0, 255),
            ("tiff-gray1-lzw.tiff", 255, 0, 0, 255),
            ("tiff-gray2.tiff", 0, 0, 255, 85),
            ("tiff-gray4.tiff", 0, 136, 255, 17),
        ] {
            let info = image_info_at(&fixture(name), true, None)
                .unwrap_or_else(|error| panic!("{name}: {error}"))
                .unwrap_or_else(|| panic!("{name} is taken over"));
            assert_eq!((info.width, info.height), (16, 8), "{name}");
            assert_eq!(
                info.format.name(),
                "Gray8",
                "{name} is handed out at eight bits"
            );
            let picture = read(name);
            assert_eq!(picture.len(), 16 * 8, "{name}: one sample a pixel");
            assert_eq!(picture[0], first, "{name}: the first sample");
            assert_eq!(
                picture[8], at_eight,
                "{name}: the first sample of the fifth byte"
            );
            assert_eq!(
                picture[15], last,
                "{name}: the last sample of the first row"
            );
            // The row stride is the one thing this walk can get wrong without
            // disturbing the first row, because every row is read from
            // `row * row_stride`. A walk that read row 0 for every row would
            // pass all three assertions above, which is what this one is for.
            assert_eq!(
                picture[16], second_row,
                "{name}: the first sample of the second row"
            );
        }
    }

    /// A page that says zero is white is inverted, and the pinned decoder does
    /// that itself rather than leaving it to this reader.
    ///
    /// This fixture differs from `tiff-gray1.tiff` in one tag and nothing else,
    /// which is what makes it worth a file: a reader that expands the samples and
    /// then forgets the tag produces the *same picture as its twin*, and no
    /// comparison against this tree would notice. An earlier version of
    /// `expand_narrow` inverted a second time on the belief that the pinned
    /// decoder did not, and this is the fixture that said otherwise.
    #[test]
    fn a_narrow_gray_page_that_says_zero_is_white_comes_back_inverted() {
        let black = read("tiff-gray1.tiff");
        let white = read("tiff-gray1-white.tiff");
        assert_ne!(black, white, "the tag changes the picture");
        assert_eq!(white[0], 0, "a one where the black-is-zero twin is white");
        assert_eq!(
            white[15], 255,
            "a zero where the black-is-zero twin is black"
        );
        for (index, (a, b)) in black.iter().zip(white.iter()).enumerate() {
            assert_eq!(
                (a, b),
                (&(255 - b), &(255 - a)),
                "sample {index} is the inverse"
            );
        }
    }

    /// A narrow gray page the pinned decoder cannot read is refused by the probe,
    /// naming the tag, rather than described and then refused at the decode.
    ///
    /// This is the shape every refusal in this file has to take: a probe that
    /// describes a page the decode will not deliver is the one failure the
    /// `probe-agreement` check exists to catch.
    #[test]
    fn a_narrow_gray_page_with_a_predictor_is_refused_by_the_probe() {
        let error = image_info_at(&fixture("tiff-gray1-pred.tiff"), true, None)
            .expect_err("a horizontal predictor over a sub-byte page is refused");
        assert!(
            error.to_string().contains("predictor"),
            "the error names the tag: {error}"
        );
    }

    /// The picture one fixture decodes to, in one buffer. A decode hands over
    /// either that buffer or the planes it already was, and the tests here
    /// compare pictures rather than the shape a format chose.
    fn read(name: &str) -> Vec<u8> {
        let info = image_info_at(&fixture(name), true, None)
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .unwrap_or_else(|| panic!("{name} is taken over"));
        let sample_bytes = info.format.bytes_per_sample();
        let decoded = decode(&info, Demand::ALL).unwrap_or_else(|error| panic!("{name}: {error}"));
        match decoded.pixels {
            Pixels::Interleaved { buffer, .. } => buffer.to_vec(),
            _ => {
                let (info, planes) = planes(name);
                let channels = planes.len();
                let samples = planes.first().map_or(0, Vec::len) / sample_bytes;
                let mut joined = vec![0u8; samples * channels * sample_bytes];
                for (channel, plane) in planes.iter().enumerate() {
                    for sample in 0..samples {
                        let from = sample * sample_bytes;
                        let to = (sample * channels + channel) * sample_bytes;
                        joined[to..to + sample_bytes]
                            .copy_from_slice(&plane[from..from + sample_bytes]);
                    }
                }
                assert_eq!(info.format, decoded.format, "{name}");
                joined
            }
        }
    }

    /// Every fixture, and the layout its header asks for. A four channel file
    /// reports four channels and a three channel frame, which is the rule.
    #[test]
    fn the_fixtures_state_the_layouts_the_baseline_recorded() {
        for (name, width, height, color_type, source) in [
            (
                "tiff-gray8.tiff",
                37,
                23,
                ColorType::L8,
                SourceColorType::L8,
            ),
            (
                "tiff-gray16.tiff",
                37,
                23,
                ColorType::L16,
                SourceColorType::L16,
            ),
            (
                "tiff-rgb8.tiff",
                37,
                23,
                ColorType::Rgb8,
                SourceColorType::Rgb8,
            ),
            (
                "tiff-rgb16.tiff",
                37,
                23,
                ColorType::Rgb16,
                SourceColorType::Rgb16,
            ),
            // Four channels in the buffer, and the writer splits off the alpha.
            (
                "tiff-rgba8.tiff",
                37,
                23,
                ColorType::Rgba8,
                SourceColorType::Rgba8,
            ),
            (
                "alpha-rgba32f.tiff",
                3,
                2,
                ColorType::Rgba32F,
                SourceColorType::Rgba32F,
            ),
            // A gray page whose second sample is alpha. The buffer holds two
            // samples a pixel and the frame is one gray plane.
            (
                "tiff-graya8.tiff",
                16,
                8,
                ColorType::La8,
                SourceColorType::La8,
            ),
            (
                "tiff-graya16.tiff",
                16,
                8,
                ColorType::La16,
                SourceColorType::La16,
            ),
            (
                "tiff-graya32f.tiff",
                16,
                8,
                ColorType::La32F,
                SourceColorType::La32F,
            ),
            (
                "tiff-graya32f-associated.tiff",
                16,
                8,
                ColorType::La32F,
                SourceColorType::La32F,
            ),
            // Every compression the fixtures carry, which must not change the
            // header's meaning. These are the three that `default-features =
            // false` silently drops.
            (
                "tiff-none.tiff",
                37,
                23,
                ColorType::Rgb8,
                SourceColorType::Rgb8,
            ),
            (
                "tiff-lzw.tiff",
                37,
                23,
                ColorType::Rgb8,
                SourceColorType::Rgb8,
            ),
            (
                "tiff-deflate.tiff",
                37,
                23,
                ColorType::Rgb8,
                SourceColorType::Rgb8,
            ),
            (
                "tiff-packbits.tiff",
                37,
                23,
                ColorType::Rgb8,
                SourceColorType::Rgb8,
            ),
            // Tiled and planar storage are the container's business, not the
            // frame's, so they are the same layout as the interleaved one.
            (
                "tiff-tiled.tiff",
                37,
                23,
                ColorType::Rgb8,
                SourceColorType::Rgb8,
            ),
            (
                "tiff-planar.tiff",
                37,
                23,
                ColorType::Rgb8,
                SourceColorType::Rgb8,
            ),
            // The separated inks, which a frame holds as rgb whatever the
            // file's own sample count is. A five sample file keeps its alpha
            // plane, so its frame layout carries one.
            (
                "tiff-cmyk8.tiff",
                4,
                2,
                ColorType::Rgb8,
                SourceColorType::Cmyk8,
            ),
            (
                "tiff-cmyk16.tiff",
                4,
                2,
                ColorType::Rgb16,
                SourceColorType::Cmyk16,
            ),
            (
                "tiff-cmyka8.tiff",
                4,
                2,
                ColorType::Rgba8,
                SourceColorType::Cmyk8,
            ),
            (
                "tiff-cmyk8-planar.tiff",
                4,
                2,
                ColorType::Rgb8,
                SourceColorType::Cmyk8,
            ),
        ] {
            let info = image_info_at(&fixture(name), true, None)
                .unwrap_or_else(|error| panic!("{name}: {error}"))
                .unwrap_or_else(|| panic!("{name} is taken over"));
            assert_eq!((info.width, info.height), (width, height), "{name}");
            assert_eq!(info.color_type, color_type, "{name}");
            assert_eq!(info.original_color_type, source, "{name}");
            assert_eq!(info.transform, Transform::IDENTITY, "{name}");
            let buffer = read(name);
            // The buffer holds the channels the *source* states at the width its
            // samples are, whatever the frame is built from.
            let expected = match color_type {
                ColorType::L8 => (width * height) as usize,
                ColorType::L16 => (width * height) as usize * 2,
                ColorType::Rgb8 => (width * height) as usize * 3,
                ColorType::Rgb16 => (width * height) as usize * 6,
                ColorType::Rgba8 => (width * height) as usize * 4,
                ColorType::La8 => (width * height) as usize * 2,
                ColorType::La16 => (width * height) as usize * 4,
                ColorType::La32F => (width * height) as usize * 8,
                _ => (width * height) as usize * 16,
            };
            assert_eq!(buffer.len(), expected, "{name}");
        }
    }

    /// The two planes of a gray+alpha page, split out of the one buffer the
    /// decode hands over.
    fn gray_alpha_planes(name: &str) -> (ImageInfo, Vec<Vec<u8>>) {
        let info = image_info_at(&fixture(name), true, None)
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .unwrap_or_else(|| panic!("{name} is taken over"));
        let decoded = decode(&info, Demand::ALL).unwrap_or_else(|error| panic!("{name}: {error}"));
        let Pixels::Interleaved { buffer, .. } = decoded.pixels else {
            panic!("{name} hands out one interleaved buffer");
        };
        let sample_bytes = info.format.bytes_per_sample();
        let mut planes = vec![Vec::new(), Vec::new()];
        for pixel in buffer.chunks_exact(sample_bytes * 2) {
            planes[0].extend_from_slice(&pixel[..sample_bytes]);
            planes[1].extend_from_slice(&pixel[sample_bytes..]);
        }
        (info, planes)
    }

    /// A gray page whose second sample is alpha hands the two samples over as
    /// they are: the first is the colour plane and the second is the alpha clip.
    ///
    /// The pinned decoder names such a page `Multiband` whatever its depth, so
    /// this is the case that reads the shape from the directory instead. Every
    /// page has a one sample twin written by the same writer, so the two planes
    /// are the twins' pictures sample for sample -- and Pillow reads the twins at
    /// every width, which is what `tests/readalpha.vpy` repeats against Pillow
    /// itself.
    #[test]
    fn a_gray_page_whose_second_sample_is_alpha_hands_over_both_samples() {
        for (name, format, source, gray, alpha) in [
            (
                "tiff-graya8.tiff",
                PixelFormat::Gray8,
                SourceColorType::La8,
                "tiff-graya8-gray.tiff",
                "tiff-graya8-alpha.tiff",
            ),
            (
                "tiff-graya16.tiff",
                PixelFormat::Gray16,
                SourceColorType::La16,
                "tiff-graya16-gray.tiff",
                "tiff-graya16-alpha.tiff",
            ),
            (
                "tiff-graya32f.tiff",
                PixelFormat::Gray32F,
                SourceColorType::La32F,
                "tiff-graya32f-gray.tiff",
                "tiff-graya32f-alpha.tiff",
            ),
            (
                "tiff-graya32f-associated.tiff",
                PixelFormat::Gray32F,
                SourceColorType::La32F,
                "tiff-graya32f-gray.tiff",
                "tiff-graya32f-alpha.tiff",
            ),
        ] {
            let (info, planes) = gray_alpha_planes(name);
            assert_eq!((info.width, info.height), (16, 8), "{name}");
            assert_eq!(info.format, format, "{name}: the colour clip's format");
            assert_eq!(info.format.plane_count(), 1, "{name}: one colour plane");
            assert_eq!(info.original_color_type, source, "{name}");
            assert_eq!(planes.len(), 2, "{name}");
            assert_eq!(
                planes[0],
                read(gray),
                "{name}: the first sample is the colour"
            );
            assert_eq!(
                planes[1],
                read(alpha),
                "{name}: the second sample is the alpha"
            );
        }

        // A page of two samples whose extra sample does not say it is alpha is
        // refused by name rather than guessed at.
        let error = image_info_at(&fixture("tiff-graya-noalpha.tiff"), true, None)
            .expect_err("a two sample page with no alpha is refused");
        assert!(error.to_string().contains("which is not alpha"), "{error}");
    }

    /// A compressed file reads to the same picture as an uncompressed one,
    /// which is what says the decompressor ran rather than that the header was
    /// parsed.
    #[test]
    fn every_compression_reads_to_the_same_picture() {
        let plain = read("tiff-none.tiff");
        for name in [
            "tiff-lzw.tiff",
            "tiff-deflate.tiff",
            "tiff-packbits.tiff",
            "tiff-tiled.tiff",
        ] {
            assert_eq!(read(name), plain, "{name}");
        }
    }

    /// The planar file reads to the same picture as the interleaved one. This is
    /// the assertion that fails when the planes are not reordered: the samples
    /// are all there, so only the *order* distinguishes the two, and a picture
    /// of the right size with the wrong colours passes every other check here.
    #[test]
    fn a_planar_file_is_reordered_into_a_frame() {
        assert_eq!(
            read("tiff-planar.tiff"),
            read("tiff-rgb8.tiff"),
            "the planar and interleaved spellings of one picture are one picture"
        );
    }

    /// The planar page is handed over in the layout the decoder produced rather
    /// than copied into one buffer a channel, which is the whole point of the
    /// stride a decode carries.
    ///
    /// This asserts the shape as well as the picture: the copy is not wrong, it is
    /// a whole picture of allocation and traffic spent on the same picture, so a
    /// decode that quietly went back to splitting passes
    /// [`a_planar_file_is_reordered_into_a_frame`] and fails here.
    #[test]
    fn a_planar_page_keeps_the_decoder_buffer_and_its_strides() {
        let info = image_info_at(&fixture("tiff-planar.tiff"), true, None)
            .unwrap_or_else(|error| panic!("tiff-planar.tiff: {error}"))
            .unwrap_or_else(|| panic!("tiff-planar.tiff is taken over"));
        let decoded = decode(&info, Demand::ALL).expect("the page is decoded");
        let Pixels::Strided {
            alpha,
            planes,
            buffer,
            row_stride,
            plane_stride,
        } = decoded.pixels
        else {
            panic!("a separate-planar page keeps the decoder's buffer");
        };
        assert_eq!(planes, 3, "one plane per channel, in one buffer");
        assert!(!alpha, "a three channel page has no alpha plane of its own");
        assert_eq!(
            buffer.len(),
            plane_stride * planes,
            "the buffer is exactly its planes and nothing else"
        );
        assert_eq!(
            row_stride,
            usize::try_from(decoded.width).expect("width"),
            "a row of the buffer is one row of the picture"
        );
        assert_eq!(
            plane_stride,
            row_stride * usize::try_from(decoded.height).expect("height"),
            "a plane of the buffer is one plane of the picture"
        );
    }

    /// The planes a strided page holds are the interleaved page's own samples,
    /// which is what the write out of one buffer has to reproduce. This reads the
    /// buffer by stride rather than by copy, so a wrong plane stride or a wrong
    /// row stride changes the picture here rather than only in the frame.
    #[test]
    fn the_strides_of_a_planar_page_address_its_own_picture() {
        let (_, from_planar) = planes("tiff-planar.tiff");
        let mut rejoined = Vec::with_capacity(from_planar[0].len() * 3);
        for sample in 0..from_planar[0].len() {
            for channel in from_planar.iter().take(3) {
                rejoined.push(channel[sample]);
            }
        }
        assert_eq!(
            rejoined,
            read("tiff-rgb8.tiff"),
            "the three planes, read by stride, are the interleaved picture"
        );
    }

    /// The separated inks become the colour the file states, by the arithmetic
    /// the reader this tree replaced used, which is `f32` and truncates.
    ///
    /// The inks are the ones `tests/make-tiff-cmyk-fixtures.py` writes, and the
    /// expected bytes are that arithmetic worked out by hand. One pixel is worth
    /// reading twice: its `k` is 128 and every other ink is zero, so the colour
    /// is `255 * (1 - 128 / 255)`, which is exactly 127, and in `f32` the factor
    /// lands a hair below it and truncates to 126. An implementation using exact
    /// rational arithmetic would answer 127 there and pass everything else here.
    #[test]
    fn the_separated_inks_become_the_colour_they_state() {
        assert_eq!(
            read("tiff-cmyk8.tiff"),
            [
                255, 255, 255, // no ink at all is paper
                0, 0, 0, // all of it, and black alone, are both black
                0, 0, 0, //
                127, 255, 255, // cyan alone
                126, 126, 126, // black alone, and the truncation above
                119, 179, 209, // four different inks
                0, 255, 255, // cyan and magenta
                206, 198, 189, // and a little of everything
            ]
        );
    }

    /// The same inks at sixteen bits, so the conversion scales with the sample
    /// rather than reusing the byte one.
    #[test]
    fn the_sixteen_bit_inks_scale_with_the_sample() {
        let bytes = read("tiff-cmyk16.tiff");
        let (samples, rest) = bytes.as_chunks::<2>();
        assert!(rest.is_empty(), "a sixteen bit sample is two bytes");
        let words: Vec<u16> = samples
            .iter()
            .map(|word| u16::from_ne_bytes(*word))
            .collect();
        assert_eq!(
            words,
            [
                65535, 65535, 65535, //
                0, 0, 0, //
                0, 0, 0, //
                32639, 65535, 65535, //
                32638, 32638, 32638, // the same truncation, one word up
                30591, 46007, 53715, //
                0, 65535, 65535, //
                53088, 50921, 48754,
            ]
        );
    }

    /// A planar separated file is the same picture as the chunky one. This is
    /// the assertion that fails when four links are not reordered: every sample
    /// is there either way, so only the order tells the two apart, and a picture
    /// of the right size with the wrong colours passes every other check.
    #[test]
    fn a_planar_separated_file_reorders_to_the_same_picture() {
        assert_eq!(read("tiff-cmyk8-planar.tiff"), read("tiff-cmyk8.tiff"));
    }

    /// A fifth sample is alpha rather than a fifth ink: the colour of every
    /// pixel is the four ink file's, so the sample never reached the conversion.
    #[test]
    fn a_fifth_sample_is_alpha_and_not_an_ink() {
        let four = read("tiff-cmyk8.tiff");
        let five = read("tiff-cmyka8.tiff");
        let (rgb, half) = four.as_chunks::<3>();
        let (rgba, quarter) = five.as_chunks::<4>();
        assert!(
            half.is_empty() && quarter.is_empty(),
            "both files hold whole pixels"
        );
        assert_eq!(
            rgb.len(),
            rgba.len(),
            "one channel more, not one pixel more"
        );
        for (pixel, (three, four)) in rgb.iter().zip(rgba).enumerate() {
            assert_eq!(&four[..3], three, "pixel {pixel}");
        }
    }

    /// A buffer that is not whole pixels is refused rather than read past its
    /// end, which is what a header disagreeing with its strips would ask for.
    #[test]
    fn separated_samples_that_are_not_whole_pixels_are_refused() {
        let layout = Layout {
            channels: 4,
            sample_bytes: 1,
            color_type: ColorType::Rgb8,
            source: SourceColorType::Cmyk8,
            float: false,
            separated: true,
            palette: None,
            narrow: None,
            ycbcr: None,
            cicp: None,
        };
        assert!(inks_to_channels(&[0; 7], &layout).is_err());
        assert!(
            inks_to_channels(&[], &layout).is_ok(),
            "no pixels is not half a pixel"
        );
    }

    /// The reorder is a transpose of the sample grid, checked on a buffer whose
    /// answer can be written out by hand.
    #[test]
    fn the_reorder_is_a_transpose_and_not_a_copy() {
        let layout = Layout {
            channels: 3,
            sample_bytes: 1,
            color_type: ColorType::Rgb8,
            source: SourceColorType::Rgb8,
            float: false,
            separated: false,
            palette: None,
            narrow: None,
            ycbcr: None,
            cicp: None,
        };
        // Two pixels, three channels, held as three planes of two samples.
        let planes = [10u8, 11, 20, 21, 30, 31];
        let interleaved = interleave(&planes, &layout, 2).expect("a whole picture");
        assert_eq!(interleaved, [10, 20, 30, 11, 21, 31]);
        // A stride that cannot hold a picture is refused rather than read.
        assert!(interleave(&planes, &layout, 1).is_err());
        assert!(interleave(&planes, &layout, 4).is_err());
    }

    /// A palette page is expanded through its colour table, and the four widths a
    /// byte divides into read the same way.
    ///
    /// The indices come from the strips here because the crate refuses this
    /// photometric before it can describe a chunk, so the expansion is this
    /// reader's own: a row of indices is padded to a byte boundary and an index
    /// narrower than a byte is packed into the bits above the one before it. The
    /// expected colours are what libtiff hands Pillow for the same files at the
    /// same positions, which is what says the bit order and the padding are the
    /// ones the format means rather than ones that happen to look plausible.
    #[test]
    fn a_palette_page_is_expanded_through_its_colour_table() {
        // (x, y, r, g, b), for each width, read out of the same file by Pillow.
        for (name, samples) in [
            (
                "tiff-palette-1bit.tiff",
                [(0, 0, 197, 0, 58), (1, 5, 197, 0, 58), (18, 11, 64, 0, 191)],
            ),
            (
                "tiff-palette-2bit.tiff",
                [
                    (0, 0, 197, 0, 58),
                    (1, 5, 197, 0, 58),
                    (18, 11, 128, 0, 128),
                ],
            ),
            (
                "tiff-palette.tiff",
                [
                    (0, 0, 244, 0, 11),
                    (1, 5, 209, 0, 46),
                    (18, 11, 110, 0, 145),
                ],
            ),
            (
                "tiff-palette-8bit.tiff",
                [(0, 0, 255, 0, 0), (1, 5, 197, 0, 58), (18, 11, 128, 0, 128)],
            ),
        ] {
            let info = image_info_at(&fixture(name), true, None)
                .unwrap_or_else(|error| panic!("{name}: {error}"))
                .unwrap_or_else(|| panic!("{name} is taken over"));
            assert_eq!((info.width, info.height), (37, 23), "{name}");
            assert_eq!(info.color_type, ColorType::Rgb8, "{name}");
            // The label is the layout the samples expand to rather than the
            // indices the file holds, which is what a palette png reports.
            assert_eq!(info.original_color_type, SourceColorType::Rgb8, "{name}");
            assert_eq!(info.format, PixelFormat::Rgb8, "{name}");
            // Every one of these is 37 samples wide and 23 rows tall.
            let width = 37usize;
            let buffer = read(name);
            for (x, y, r, g, b) in samples {
                let at = (y * width + x) * 3;
                assert_eq!(&buffer[at..at + 3], [r, g, b], "{name} at ({x}, {y})");
            }
        }
    }

    /// A page whose indices are not a width this reader takes is refused by the
    /// *probe*, so the probe cannot promise a frame the decode would refuse.
    ///
    /// Three bits an index is a legal width and one a byte does not divide
    /// into. Nothing here writes one and libtiff will not read the sixteen bit
    /// page that was written by hand to find out, so the widths that are read
    /// are the ones a reference implementation reads too.
    #[test]
    fn a_palette_width_that_is_not_read_is_refused_at_identify() {
        let error = image_info_at(&fixture("tiff-palette-3bit.tiff"), true, None)
            .expect_err("a three bit palette is refused");
        assert!(error.to_string().contains("3 bit"), "{error}");
    }

    /// A file that is not a tiff is declined rather than refused, and a path with
    /// no file behind it falls back on the extension, which is the hint a format
    /// with a signature can do without.
    #[test]
    fn a_file_that_is_not_a_tiff_is_declined() {
        assert!(!owns(Path::new("a.png")));
        assert!(owns(Path::new("a.tif")));
        assert!(owns(Path::new("a.TIFF")));
        assert!(
            image_info_at(&fixture("cicp-rgb8.png"), true, None)
                .expect("a png is not ours")
                .is_none()
        );
    }

    /// A file that states orientation 6 and carries a profile keeps both.
    ///
    /// Plan 34 records the probe reporting "orientation 1, no ICC" for such a
    /// file: the adapter built its `ImageInfo` with both hardcoded away, so a
    /// picture that should be turned was handed out stored. The directory the
    /// crate reads for the dimensions holds both tags, so neither costs a pass.
    #[test]
    fn the_orientation_and_the_profile_are_read_from_the_directory() {
        let info = image_info_at(&fixture("tiff-orient6-icc.tiff"), true, None)
            .expect("a tiff is ours")
            .expect("the fixture is taken over");
        assert_eq!(info.orientation, Orientation::Rotate90, "orientation 6");
        assert!(info.has_icc_profile, "the file carries a profile");
        let profile = info.icc_profile.expect("the bytes are kept");
        assert_eq!(profile.len(), 588, "the same profile the fixture embeds");
        // The probe reports the size the file stores and the transform carries the
        // turn; the writer is what hands the stored 2x3 out as 3x2.
        assert_eq!((info.width, info.height), (2, 3));
        assert_ne!(
            info.transform,
            Transform::IDENTITY,
            "a quarter turn is applied when rotation is asked for"
        );
    }

    /// A ycbcr page is handed out as its own planes at the sampling it states.
    ///
    /// The three fixtures hold the same luma, stepping by eight across and
    /// thirty-two down, and a flat chroma of 128. A unit read in the wrong order,
    /// a unit row read at the wrong stride or a chroma plane of the wrong size
    /// therefore shows up here as a sample where the file states another one.
    /// libtiff reads the same three to neutral greys at exactly these levels,
    /// which is what says the packing is the format's and not this reader's.
    #[test]
    fn a_ycbcr_page_is_handed_out_at_the_sampling_it_states() {
        for (name, format, size, chroma) in [
            (
                "tiff-ycbcr-444.tiff",
                PixelFormat::Yuv444P8,
                (37, 23),
                (37, 23),
            ),
            (
                "tiff-ycbcr-422.tiff",
                PixelFormat::Yuv422P8,
                (36, 22),
                (18, 22),
            ),
            (
                "tiff-ycbcr-420.tiff",
                PixelFormat::Yuv420P8,
                (36, 22),
                (18, 11),
            ),
        ] {
            let (info, planes) = planes(name);
            assert_eq!(info.format, format, "{name}");
            assert_eq!((info.width, info.height), size, "{name}");
            assert_eq!(planes.len(), 3, "{name} hands out three planes");
            for (plane, samples) in planes.iter().enumerate() {
                if plane == 0 {
                    assert_eq!(
                        samples.len(),
                        size.0 as usize * size.1 as usize,
                        "{name} luma plane"
                    );
                } else {
                    assert_eq!(
                        samples.len(),
                        chroma.0 as usize * chroma.1 as usize,
                        "{name} chroma plane {plane}"
                    );
                    assert!(
                        samples.iter().all(|sample| *sample == 128),
                        "{name} chroma plane {plane} is flat"
                    );
                }
            }
            // The first row of the luma, and the first sample of the second row,
            // which is where a wrong unit order or a wrong stride moves one to.
            assert_eq!(&planes[0][..8], [16, 24, 32, 40, 48, 56, 64, 72], "{name}");
            assert_eq!(planes[0][info.width as usize], 48, "{name}");
        }
    }

    /// The coefficients and the reference levels decide `_Matrix` and `_Range`.
    ///
    /// A page that states neither is bt.601 at full range, which is what the
    /// specification gives it, so an absent tag is a value rather than an
    /// unknown.
    #[test]
    fn a_ycbcr_page_states_its_matrix_and_range() {
        for (name, matrix, full_range) in [
            ("tiff-ycbcr-444.tiff", 5, true),
            ("tiff-ycbcr-stated.tiff", 5, true),
            ("tiff-ycbcr-709.tiff", 1, true),
            ("tiff-ycbcr-limited.tiff", 5, false),
        ] {
            let (info, _) = planes(name);
            let cicp = info
                .cicp
                .unwrap_or_else(|| panic!("{name} states a colour"));
            assert_eq!(cicp.matrix, matrix, "{name}");
            assert_eq!(cicp.full_range, full_range, "{name}");
        }
    }

    /// A page this reader cannot take is refused by the *probe*, so the probe
    /// cannot promise a frame the decode would refuse to produce.
    #[test]
    fn a_ycbcr_page_this_reader_cannot_take_is_refused_at_identify() {
        for (name, said) in [
            ("tiff-ycbcr-16bit.tiff", "16"),
            ("tiff-ycbcr-lzw.tiff", "compressed"),
        ] {
            let error = image_info_at(&fixture(name), true, None).expect_err("the page is refused");
            assert!(error.to_string().contains(said), "{name}: {error}");
        }
    }

    /// A page whose coefficients name no matrix VapourSynth can name is converted
    /// to rgb rather than handed out as planes no graph can label.
    ///
    /// The conversion is the coefficients the page states applied to a full range
    /// byte, with each chroma sample widened over the unit it covers. The expected
    /// channels are libtiff's own output for the same file, sample for sample, so
    /// this says the arithmetic is the format's rather than one that merely looks
    /// reasonable.
    #[test]
    fn a_page_whose_coefficients_cannot_be_named_is_converted() {
        let info = image_info_at(&fixture("tiff-ycbcr-rgb.tiff"), true, None)
            .unwrap_or_else(|error| panic!("{error}"))
            .unwrap_or_else(|| panic!("the page is taken over"));
        assert_eq!(info.format, PixelFormat::Rgb8);
        assert_eq!(info.color_type, ColorType::Rgb8);
        // An rgb frame states no matrix of its own, whatever the page said.
        assert!(info.cicp.is_none());
        let buffer = read("tiff-ycbcr-rgb.tiff");
        for (index, colour) in [
            (0, [0, 184, 0]),
            (1, [0, 150, 0]),
            (2, [0, 116, 32]),
            (3, [0, 82, 96]),
        ] {
            let at = index * 3;
            assert_eq!(&buffer[at..at + 3], colour, "pixel {index}");
        }
        // The last pixel of the page, which is where a wrong chroma step or a
        // wrong row stride lands.
        let last = (37 * 23 - 1) * 3;
        assert_eq!(&buffer[last..last + 3], [112, 196, 0], "the last pixel");
    }
}
