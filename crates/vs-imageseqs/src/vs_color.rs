use vapoursynth4_rs::frame::VideoFrameMut;
use vapoursynth4_rs::map::{AppendMode, Value};
use vapoursynth4_rs::{ColorFamily, ffi, key};

use crate::{
    color::{ChromaLocation, Cicp, SourceIndices},
    decoder::ImageInfo,
    error::{ImgSeqError, Result},
    pixel::PixelFormat,
};

/// The `_Primaries` `cicp` states, or `None` when it states none.
#[must_use]
pub const fn vs_primaries(cicp: &Cicp) -> Option<ffi::VSColorPrimaries> {
    use ffi::VSColorPrimaries as P;
    Some(match cicp.primaries {
        1 => P::VSC_PRIMARIES_BT709,
        4 => P::VSC_PRIMARIES_BT470_M,
        5 => P::VSC_PRIMARIES_BT470_BG,
        6 => P::VSC_PRIMARIES_ST170_M,
        7 => P::VSC_PRIMARIES_ST240_M,
        8 => P::VSC_PRIMARIES_FILM,
        9 => P::VSC_PRIMARIES_BT2020,
        10 => P::VSC_PRIMARIES_ST428,
        11 => P::VSC_PRIMARIES_ST431_2,
        12 => P::VSC_PRIMARIES_ST432_1,
        22 => P::VSC_PRIMARIES_EBU3213_E,
        // Unspecified, and every code VapourSynth defines no property for.
        _ => return None,
    })
}

/// The `_Transfer` `cicp` states, or `None` when it states none.
#[must_use]
pub const fn vs_transfer(cicp: &Cicp) -> Option<ffi::VSTransferCharacteristics> {
    use ffi::VSTransferCharacteristics as T;
    Some(match cicp.transfer {
        1 => T::VSC_TRANSFER_BT709,
        4 => T::VSC_TRANSFER_BT470_M,
        5 => T::VSC_TRANSFER_BT470_BG,
        6 => T::VSC_TRANSFER_BT601,
        7 => T::VSC_TRANSFER_ST240_M,
        8 => T::VSC_TRANSFER_LINEAR,
        9 => T::VSC_TRANSFER_LOG_100,
        10 => T::VSC_TRANSFER_LOG_316,
        11 => T::VSC_TRANSFER_IEC_61966_2_4,
        13 => T::VSC_TRANSFER_IEC_61966_2_1,
        14 => T::VSC_TRANSFER_BT2020_10,
        15 => T::VSC_TRANSFER_BT2020_12,
        16 => T::VSC_TRANSFER_ST2084,
        18 => T::VSC_TRANSFER_ARIB_B67,
        // Unspecified, 3, 12, 17 and every code VapourSynth has no property
        // for: the enum stops at 18 and has no room for the dci transfer.
        _ => return None,
    })
}

/// The `_Matrix` `cicp` states, or `None` when it states none.
#[must_use]
pub const fn vs_matrix(cicp: &Cicp) -> Option<ffi::VSMatrixCoefficients> {
    use ffi::VSMatrixCoefficients as M;
    Some(match cicp.matrix {
        0 => M::VSC_MATRIX_RGB,
        1 => M::VSC_MATRIX_BT709,
        4 => M::VSC_MATRIX_FCC,
        5 => M::VSC_MATRIX_BT470_BG,
        6 => M::VSC_MATRIX_ST170_M,
        7 => M::VSC_MATRIX_ST240_M,
        8 => M::VSC_MATRIX_YCGCO,
        9 => M::VSC_MATRIX_BT2020_NCL,
        10 => M::VSC_MATRIX_BT2020_CL,
        12 => M::VSC_MATRIX_CHROMATICITY_DERIVED_NCL,
        13 => M::VSC_MATRIX_CHROMATICITY_DERIVED_CL,
        14 => M::VSC_MATRIX_ICTCP,
        // Unspecified, 3, 11, 15 and everything above the enum.
        _ => return None,
    })
}

/// The `_Range` `cicp` states.
#[must_use]
pub const fn vs_range(cicp: &Cicp) -> ffi::VSRange {
    if cicp.full_range {
        ffi::VSRange::VSC_RANGE_FULL
    } else {
        ffi::VSRange::VSC_RANGE_LIMITED
    }
}

/// The VapourSynth `_ChromaLocation` for a [`ChromaLocation`].
#[must_use]
pub const fn vs_chroma_location(location: ChromaLocation) -> ffi::VSChromaLocation {
    match location {
        ChromaLocation::Left => ffi::VSChromaLocation::VSC_CHROMA_LEFT,
        ChromaLocation::Center => ffi::VSChromaLocation::VSC_CHROMA_CENTER,
        ChromaLocation::TopLeft => ffi::VSChromaLocation::VSC_CHROMA_TOP_LEFT,
        ChromaLocation::Top => ffi::VSChromaLocation::VSC_CHROMA_TOP,
        ChromaLocation::BottomLeft => ffi::VSChromaLocation::VSC_CHROMA_BOTTOM_LEFT,
        ChromaLocation::Bottom => ffi::VSChromaLocation::VSC_CHROMA_BOTTOM,
    }
}

/// Attaches the source metadata of `image` to a frame of `format`.
///
/// `format` is the pixel format of the clip that owns the frame, so an alpha
/// clip is never described as RGB, `indices` is what the source-property names
/// report, and `alpha_marker` is only set when the frame belongs to an alpha
/// clip.
pub fn set_frame_properties(
    frame: &mut VideoFrameMut,
    image: &ImageInfo,
    indices: SourceIndices,
    format: PixelFormat,
    alpha_marker: Option<bool>,
    export_icc_profile: bool,
) -> Result<()> {
    let Some(mut properties) = frame.properties_mut() else {
        return Err(ImgSeqError::new("VapourSynth frame has no property map"));
    };
    let path = image.label_path().to_string_lossy();
    let file = i64::try_from(indices.file)
        .map_err(|_| ImgSeqError::new("the file index does not fit in an Int property"))?;
    let animation = indices
        .animation
        .map(|animation| {
            i64::try_from(animation).map_err(|_| {
                ImgSeqError::new("the animation index does not fit in an Int property")
            })
        })
        .transpose()?;
    let original_color_type = image.original_color_type.label();
    properties
        .set(key!(c"ImgSeqPath"), Value::Utf8(&path), AppendMode::Replace)
        .map_err(ImgSeqError::from_display)?;
    properties
        .set(key!(c"ImgSeqIndex"), Value::Int(file), AppendMode::Replace)
        .map_err(ImgSeqError::from_display)?;
    // Only an animated file has a picture position within it to report: a still
    // contributes one frame, which the file's own index already names.
    if let Some(animation) = animation {
        properties
            .set(
                key!(c"ImgSeqAnimationIndex"),
                Value::Int(animation),
                AppendMode::Replace,
            )
            .map_err(ImgSeqError::from_display)?;
    }
    properties
        .set(
            key!(c"ImgSeqOriginalColorType"),
            Value::Utf8(original_color_type),
            AppendMode::Replace,
        )
        .map_err(ImgSeqError::from_display)?;
    properties
        .set(
            key!(c"ImgSeqHasICC"),
            Value::Int(i64::from(image.has_icc_profile)),
            AppendMode::Replace,
        )
        .map_err(ImgSeqError::from_display)?;
    if export_icc_profile && let Some(profile) = image.icc_profile.as_deref() {
        properties
            .set(
                key!(c"ICCProfile"),
                Value::Data(profile),
                AppendMode::Replace,
            )
            .map_err(ImgSeqError::from_display)?;
    }
    properties
        .set(
            key!(c"ImgSeqOrientation"),
            Value::Int(i64::from(image.orientation.to_exif())),
            AppendMode::Replace,
        )
        .map_err(ImgSeqError::from_display)?;
    properties
        .set(key!(c"_FieldBased"), Value::Int(0), AppendMode::Replace)
        .map_err(ImgSeqError::from_display)?;

    // The file states its colour or the property is not written at all, which is
    // the whole rule of `docs/improvements/08-color-metadata.md`. Primaries and
    // transfer describe any family, not only yuv: a png that states sRGB is
    // describing the r,g,b this frame holds.
    if let Some(cicp) = image.cicp {
        if let Some(primaries) = vs_primaries(&cicp) {
            properties
                .set(
                    key!(c"_Primaries"),
                    Value::Int(i64::from(primaries as i32)),
                    AppendMode::Replace,
                )
                .map_err(ImgSeqError::from_display)?;
        }
        if let Some(transfer) = vs_transfer(&cicp) {
            properties
                .set(
                    key!(c"_Transfer"),
                    Value::Int(i64::from(transfer as i32)),
                    AppendMode::Replace,
                )
                .map_err(ImgSeqError::from_display)?;
        }
    }

    // Rgb frames are what an image file means, and the decoder converts yuv to
    // rgb with the bt.601 matrix the vp8 specification defines for the limited
    // range, which is also what ffmpeg assumes for the same bitstreams. So the
    // planes this plugin hands out for a lossy webp are the ones that matrix
    // and range describe, whichever of the two paths produced the frame.
    //
    // A file that states its own matrix and range for the yuv it holds overrides
    // that default, because those are the planes in the frame. An rgb or gray
    // frame keeps the family default whatever the flag says: the flag describes
    // the coded yuv the file may not even have, and the conversion the decoder
    // ran has already applied the matrix it names.
    let (matrix, range) = match crate::clip::vs_color_family(format.color_family()) {
        ColorFamily::YUV => match image.cicp {
            Some(cicp) => (
                vs_matrix(&cicp).unwrap_or(ffi::VSMatrixCoefficients::VSC_MATRIX_BT470_BG),
                vs_range(&cicp),
            ),
            None => (
                ffi::VSMatrixCoefficients::VSC_MATRIX_BT470_BG,
                ffi::VSRange::VSC_RANGE_LIMITED,
            ),
        },
        _ => (
            ffi::VSMatrixCoefficients::VSC_MATRIX_RGB,
            ffi::VSRange::VSC_RANGE_FULL,
        ),
    };
    if matches!(
        crate::clip::vs_color_family(format.color_family()),
        ColorFamily::RGB | ColorFamily::YUV
    ) {
        properties
            .set(
                key!(c"_Matrix"),
                Value::Int(i64::from(matrix as i32)),
                AppendMode::Replace,
            )
            .map_err(ImgSeqError::from_display)?;
    }
    properties
        .set(
            key!(c"_Range"),
            Value::Int(i64::from(range as i32)),
            AppendMode::Replace,
        )
        .map_err(ImgSeqError::from_display)?;

    // The position of the chroma samples is a statement about a subsampled yuv
    // frame, and a file that does not name one leaves the property unset rather
    // than claiming the samples sit where they do not.
    if format.sub_sampling() != (0, 0)
        && let Some(location) = image.chroma_location
    {
        properties
            .set(
                key!(c"_ChromaLocation"),
                Value::Int(i64::from(vs_chroma_location(location) as i32)),
                AppendMode::Replace,
            )
            .map_err(ImgSeqError::from_display)?;
    }

    if let Some(alpha) = alpha_marker {
        properties
            .set(
                key!(c"ImgSeqAlpha"),
                Value::Int(i64::from(alpha)),
                AppendMode::Replace,
            )
            .map_err(ImgSeqError::from_display)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code points VapourSynth has a `_Primaries` for.
    const PRIMARIES: [u8; 11] = [1, 4, 5, 6, 7, 8, 9, 10, 11, 12, 22];

    /// The code points it has a `_Transfer` for.
    const TRANSFER: [u8; 14] = [1, 4, 5, 6, 7, 8, 9, 10, 11, 13, 14, 15, 16, 18];

    /// The code points it has a `_Matrix` for.
    const MATRIX: [u8; 12] = [0, 1, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14];

    /// A file that states nothing but the code under test.
    const fn stating(code: u8) -> Cicp {
        Cicp {
            primaries: code,
            transfer: code,
            matrix: code,
            full_range: false,
        }
    }

    /// A code point VapourSynth has a property for becomes that integer code;
    /// every other one is refused so that `set_frame_properties` leaves the
    /// property unset rather than writing a code with no meaning.
    #[test]
    fn only_the_codes_vapoursynth_names_a_property_become_one() {
        for code in 0..=u8::MAX {
            let cicp = stating(code);
            let primaries = vs_primaries(&cicp).map(|value| value as i32);
            let transfer = vs_transfer(&cicp).map(|value| value as i32);
            let matrix = vs_matrix(&cicp).map(|value| value as i32);
            if PRIMARIES.contains(&code) {
                assert_eq!(primaries, Some(i32::from(code)));
            } else {
                assert_eq!(primaries, None, "primaries {code}");
            }
            if TRANSFER.contains(&code) {
                assert_eq!(transfer, Some(i32::from(code)));
            } else {
                assert_eq!(transfer, None, "transfer {code}");
            }
            if MATRIX.contains(&code) {
                assert_eq!(matrix, Some(i32::from(code)));
            } else {
                assert_eq!(matrix, None, "matrix {code}");
            }
        }
    }

    /// The rule this module exists for: code 2 is "unspecified" in every family
    /// and leaves every property unset rather than writing a value.
    #[test]
    fn unspecified_states_nothing() {
        let cicp = stating(crate::color::UNSPECIFIED);
        assert_eq!(vs_primaries(&cicp), None);
        assert_eq!(vs_transfer(&cicp), None);
        assert_eq!(vs_matrix(&cicp), None);
    }

    #[test]
    fn a_property_carries_the_code_the_file_states() {
        let cicp = Cicp {
            primaries: 9,
            transfer: 16,
            matrix: 9,
            full_range: false,
        };
        assert_eq!(
            vs_primaries(&cicp),
            Some(ffi::VSColorPrimaries::VSC_PRIMARIES_BT2020)
        );
        assert_eq!(
            vs_transfer(&cicp),
            Some(ffi::VSTransferCharacteristics::VSC_TRANSFER_ST2084)
        );
        assert_eq!(
            vs_matrix(&cicp),
            Some(ffi::VSMatrixCoefficients::VSC_MATRIX_BT2020_NCL)
        );
    }

    #[test]
    fn the_range_follows_the_flag() {
        let full = Cicp {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: true,
        };
        assert_eq!(vs_range(&full) as i32, ffi::VSRange::VSC_RANGE_FULL as i32);
        let limited = Cicp {
            full_range: false,
            ..full
        };
        assert_eq!(
            vs_range(&limited) as i32,
            ffi::VSRange::VSC_RANGE_LIMITED as i32
        );
    }
}
