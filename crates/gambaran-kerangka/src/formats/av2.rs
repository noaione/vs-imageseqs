//! AV2 still images in AVIF containers.

use crate::{
    color::Cicp,
    decoder::{
        DecodeTimings, DecodedImage, Demand, ImageInfo, InputReader, Pixels, Source, image_error,
    },
    error::Result,
    layout::{ColorType, Orientation},
    pixel::{PixelFormat, Transform},
};
use std::{
    io::{Read, Seek},
    sync::Arc,
    time::Instant,
};
use tealdust::{AvifDecoder, AvifItem, Data, Decoder, ItemType, Picture, PixelLayout, Settings};

fn description(
    source: &Source,
    bytes: &[u8],
    apply_rotation: bool,
    orientation: Orientation,
) -> Option<ImageInfo> {
    let reader = AvifDecoder::new(bytes).ok()?;
    let header = reader.image_info().ok()?;
    if header.item_type != ItemType::Av02
        || header.width == 0
        || header.height == 0
        || header.clean_aperture.is_some()
        || header.premultiplied_alpha
    {
        return None;
    }

    let bits = header.bits_per_component;
    let matrix = header.color_info.map(|c| c.matrix_coefficients as u8);
    let rgb = header.pixel_layout == PixelLayout::I444 && matrix == Some(0);
    let gray = header.pixel_layout == PixelLayout::I400;
    let color_type = match (gray, header.has_alpha, bits) {
        (true, false, 8) => ColorType::L8,
        (true, true, 8) => ColorType::La8,
        (true, false, 10 | 12) => ColorType::L16,
        (true, true, 10 | 12) => ColorType::La16,
        (false, false, 8) => ColorType::Rgb8,
        (false, true, 8) => ColorType::Rgba8,
        (false, false, 10 | 12) => ColorType::Rgb16,
        (false, true, 10 | 12) => ColorType::Rgba16,
        _ => return None,
    };

    let format = if gray || rgb {
        PixelFormat::from_color_type(color_type)?.at_depth(u32::from(bits))
    } else {
        if !matches!(matrix, Some(1 | 4..=10 | 12..=14)) {
            return None;
        }
        match (header.pixel_layout, bits) {
            (PixelLayout::I420, 8) => PixelFormat::Yuv420P8,
            (PixelLayout::I422, 8) => PixelFormat::Yuv422P8,
            (PixelLayout::I444, 8) => PixelFormat::Yuv444P8,
            (PixelLayout::I420, 10) => PixelFormat::Yuv420P10,
            (PixelLayout::I422, 10) => PixelFormat::Yuv422P10,
            (PixelLayout::I444, 10) => PixelFormat::Yuv444P10,
            (PixelLayout::I420, 12) => PixelFormat::Yuv420P12,
            (PixelLayout::I422, 12) => PixelFormat::Yuv422P12,
            (PixelLayout::I444, 12) => PixelFormat::Yuv444P12,
            _ => return None,
        }
    };

    if !format.fits(header.width, header.height) {
        return None;
    }

    let cicp = header.color_info.map(|c| Cicp {
        primaries: c.color_primaries as u8,
        transfer: c.transfer_characteristics as u8,
        matrix: c.matrix_coefficients as u8,
        full_range: c.full_range,
    });
    let chroma_position = reader
        .container()
        .primary_item()?
        .codec_config
        .as_ref()?
        .chroma_sample_position;

    Some(ImageInfo {
        route: None,
        subimage: None,
        source: source.clone(),
        width: header.width,
        height: header.height,
        color_type,
        original_color_type: color_type.into(),
        has_icc_profile: header.icc_profile.is_some(),
        icc_profile: header.icc_profile.map(Arc::from),
        dpi: None,
        has_exif: false,
        exif: None,
        cicp,
        chroma_location: crate::color::chroma_location(chroma_position),
        orientation,
        transform: if apply_rotation {
            Transform::from_orientation(orientation)
        } else {
            Transform::IDENTITY
        },
        format,
    })
}

pub(super) fn image_info(
    source: &Source,
    apply_rotation: bool,
    file: &mut InputReader,
    orientation: Orientation,
) -> Option<ImageInfo> {
    file.rewind().ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    description(source, &bytes, apply_rotation, orientation)
}

fn picture(item: &AvifItem, bytes: &[u8], label: &std::path::Path) -> Result<Picture> {
    let error = |e| image_error("decode", label, e);

    if item.item_type != ItemType::Av02 {
        return Err(error("not an AV2 item"));
    }

    let config = item
        .codec_config
        .as_ref()
        .ok_or_else(|| error("missing AV2 configuration"))?;
    let mut coded = config.config_obus.clone();
    for &(offset, length) in &item.iloc_extents {
        let start = usize::try_from(offset).map_err(|_| error("invalid item offset"))?;
        let len = usize::try_from(length).map_err(|_| error("invalid item length"))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| error("item range overflow"))?;
        let part = bytes
            .get(start..end)
            .ok_or_else(|| error("item range outside file"))?;
        coded
            .try_reserve(part.len())
            .map_err(|_| error("item is too large"))?;
        coded.extend_from_slice(part);
    }

    if coded.is_empty() {
        return Err(error("empty AV2 item"));
    }

    let settings = Settings {
        run_decode: true,
        max_frame_delay: 1,
        ..Settings::default()
    };

    let mut decoder = Decoder::open(&settings).map_err(|e| image_error("decode", label, e))?;
    decoder
        .send_data(Some(Data::wrap(coded)))
        .map_err(|e| image_error("decode", label, e))?;
    decoder
        .send_data(None)
        .map_err(|e| image_error("decode", label, e))?;

    let picture = decoder
        .get_picture()
        .map_err(|e| image_error("decode", label, e))?;
    if picture.p.layout != config.pixel_layout()
        || picture.p.bpc != i32::from(config.bits_per_component())
    {
        return Err(error("AV2 picture does not match its codec configuration"));
    }
    Ok(picture)
}

fn copy_plane(
    picture: &Picture,
    plane: usize,
    width: usize,
    height: usize,
    bytes_per_sample: usize,
    label: &std::path::Path,
) -> Result<Vec<u8>> {
    let row = width
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| image_error("decode", label, "plane size overflow"))?;
    let size = row
        .checked_mul(height)
        .ok_or_else(|| image_error("decode", label, "plane size overflow"))?;
    let stride = picture.stride[usize::from(plane != 0)].unsigned_abs();
    let data = picture
        .plane_bytes(plane)
        .ok_or_else(|| image_error("decode", label, "missing plane"))?;

    if stride < row {
        return Err(image_error("decode", label, "plane stride too small"));
    }

    let mut result = vec![0; size];
    for (y, target) in result.chunks_exact_mut(row).enumerate() {
        let start = y
            .checked_mul(stride)
            .ok_or_else(|| image_error("decode", label, "plane offset overflow"))?;
        let source = data
            .get(
                start
                    ..start
                        .checked_add(row)
                        .ok_or_else(|| image_error("decode", label, "plane offset overflow"))?,
            )
            .ok_or_else(|| image_error("decode", label, "short plane"))?;
        target.copy_from_slice(source);
    }

    Ok(result)
}

pub(super) fn decode(info: &ImageInfo, demand: Demand) -> Result<DecodedImage> {
    #[cfg(target_env = "musl")]
    {
        decode_with_stack(info, demand)
    }
    #[cfg(not(target_env = "musl"))]
    {
        decode_inner(info, demand)
    }
}

#[cfg(any(target_env = "musl", test))]
fn decode_with_stack(info: &ImageInfo, demand: Demand) -> Result<DecodedImage> {
    // tealdust needs more than musl's 128 KiB default pthread stack.
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("imgseqs-av2".into())
            .stack_size(2 * 1024 * 1024)
            .spawn_scoped(scope, || decode_inner(info, demand))
            .map_err(|error| image_error("start AV2 decoder for", info.label_path(), error))?;
        worker
            .join()
            .map_err(|_| image_error("decode", info.label_path(), "AV2 decoder worker panicked"))?
    })
}

fn decode_inner(info: &ImageInfo, demand: Demand) -> Result<DecodedImage> {
    let started = Instant::now();
    let bytes = info.source.read_all()?;
    let label = info.label_path();
    let container = AvifDecoder::new(&bytes).map_err(|e| image_error("decode", label, e))?;
    let current = description(
        &info.source,
        &bytes,
        info.transform != Transform::IDENTITY,
        info.orientation,
    )
    .ok_or_else(|| image_error("decode", label, "unsupported AV2 image"))?;

    if (
        current.width,
        current.height,
        current.format,
        current.color_type,
    ) != (info.width, info.height, info.format, info.color_type)
    {
        return Err(image_error("decode", label, "image changed after probing"));
    }

    let primary = container
        .container()
        .primary_item()
        .ok_or_else(|| image_error("decode", label, "missing primary item"))?;
    let decoded = picture(primary, &bytes, label)?;
    if decoded.p.w != info.width as i32 || decoded.p.h != info.height as i32 {
        return Err(image_error(
            "decode",
            label,
            "picture dimensions do not match container",
        ));
    }

    let width = info.width as usize;
    let height = info.height as usize;
    let size = info.format.bytes_per_sample();
    let order: &[usize] = if info.format.color_family() == crate::pixel::ColorFamily::Rgb {
        &[2, 0, 1]
    } else if info.format.plane_count() == 1 {
        &[0]
    } else {
        &[0, 1, 2]
    };

    let mut planes = Vec::new();
    for (target, &index) in order.iter().enumerate() {
        let (w, h) = info.format.plane_dimensions(target, width, height);
        planes.push(copy_plane(&decoded, index, w, h, size, label)?);
    }

    let alpha = if demand.alpha && crate::pixel::alpha_channel(info.color_type).is_some() {
        let item = container
            .container()
            .alpha_item()
            .ok_or_else(|| image_error("decode", label, "missing alpha item"))?;
        let picture = picture(item, &bytes, label)?;
        if picture.p.w != info.width as i32
            || picture.p.h != info.height as i32
            || picture.p.layout != PixelLayout::I400
            || picture.p.bpc != info.format.bits_per_sample()
        {
            return Err(image_error(
                "decode",
                label,
                "alpha picture does not match color",
            ));
        }
        Some(copy_plane(&picture, 0, width, height, size, label)?)
    } else {
        None
    };

    Ok(DecodedImage {
        width: info.width,
        height: info.height,
        format: info.format,
        transform: info.transform,
        pixels: Pixels::Planar { planes, alpha },
        timings: DecodeTimings {
            read: started.elapsed(),
            ..Default::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yuv_planes_match_the_standalone_decoder() {
        for depth in [8, 10, 12] {
            for chroma in [420, 422, 444] {
                let path = crate::fixture(&format!("av2-yuv{chroma}p{depth}.avif"));
                let bytes = std::fs::read(path).unwrap();
                let reference = AvifDecoder::new(&bytes).unwrap().decode().unwrap();
                let info =
                    crate::decoder::probe_source(Source::from_bytes(bytes), true, false).unwrap();
                let actual = crate::decoder::decode(&info, Demand::ALL).unwrap();
                let Pixels::Planar {
                    planes,
                    alpha: Some(alpha),
                } = actual.pixels
                else {
                    panic!("expected color and alpha planes");
                };
                assert_eq!(planes, reference.planes, "{chroma}p{depth} color");
                assert_eq!(
                    alpha,
                    reference.alpha.unwrap().data,
                    "{chroma}p{depth} alpha"
                );
            }
        }
    }

    #[test]
    fn decoding_succeeds_from_a_small_caller_stack() {
        let info =
            crate::decoder::probe(&crate::fixture("av2-rgba8-lossless.avif"), true, false).unwrap();
        let expected = decode_inner(&info, Demand::ALL).unwrap();
        let actual = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || decode_with_stack(&info, Demand::ALL))
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        let Pixels::Planar {
            planes: expected_planes,
            alpha: expected_alpha,
        } = expected.pixels
        else {
            panic!("expected planar pixels");
        };
        let Pixels::Planar { planes, alpha } = actual.pixels else {
            panic!("expected planar pixels");
        };
        assert_eq!(planes, expected_planes);
        assert_eq!(alpha, expected_alpha);
    }

    #[test]
    fn av02_major_brand_routes_by_content() {
        let mut bytes = std::fs::read(crate::fixture("av2-rgba8-lossless.avif")).unwrap();
        bytes[8..12].copy_from_slice(b"av02");
        let info = crate::decoder::probe_source(Source::from_bytes(bytes), true, false).unwrap();
        assert_eq!(info.format, PixelFormat::Rgb8);
        assert!(crate::decoder::decode(&info, Demand::ALL).is_ok());
    }

    #[test]
    fn colour_only_read_skips_a_broken_alpha_item() {
        let path = crate::fixture("av2-rgba8-lossless.avif");
        let mut bytes = std::fs::read(path).unwrap();
        let reader = AvifDecoder::new(&bytes).unwrap();
        let alpha = reader.container().alpha_item().unwrap();
        let ranges = alpha.iloc_extents.clone();
        for (start, size) in ranges {
            bytes[start as usize..(start + size) as usize].fill(0);
        }
        let info = crate::decoder::probe_source(Source::from_bytes(bytes), true, false).unwrap();
        let colour = crate::decoder::decode(&info, Demand::COLOR).unwrap();
        assert!(matches!(colour.pixels, Pixels::Planar { alpha: None, .. }));
        assert!(crate::decoder::decode(&info, Demand::ALL).is_err());
    }
}
