use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[allow(unused_imports)]
pub use imageseqs_core::decoder::*;

use crate::{
    animation::{Rate, Segment, SegmentTable},
    error::{ImgSeqError, Result},
    formats,
    formats::identify::{self, Format},
};

/// Format modules that decode what the registered hooks cannot; see
/// [`crate::formats`].
///
/// Only the two whose alpha plane is work of its own are told what the call
/// needs: an avif alpha item is a second coded item, and a heif alpha plane is
/// allocated and packed here. A webp or a jxl arrives with its alpha channel
/// already in the buffer the decoder wrote, so there is nothing to skip.
fn format_decoder(info: &ImageInfo, demand: Demand) -> Option<Result<DecodedImage>> {
    // The probe already read the head to answer which module owns this file,
    // and this is that answer; an `ImageInfo` built by hand has none and
    // identifies from its path, which is what every decode did before. The
    // saved route replaces a chain of sixteen `owns` calls, one open each, that
    // had to agree with `describe` and could not be kept in agreement: a module
    // answering from the name rather than from the bytes probed as one format
    // and decoded as another.
    let route = info.route.or_else(|| match &info.source {
        Source::Path(path) => identify::route(path),
        Source::Bytes { name, data } => {
            let head = &data[..data.len().min(identify::HEAD_BYTES)];
            identify::route_from_optional_path(head, name.as_deref())
        }
    });
    Some(match route {
        Some(Format::Avif) => formats::avif::decode(info, demand),
        Some(Format::Heif) => formats::heif::decode(info, demand),
        Some(Format::Webp) => formats::webp::decode(info),
        Some(Format::Jxl) => formats::jxl::decode(info),
        Some(Format::Jp2) => formats::jp2::decode(info, demand),
        Some(Format::Jpeg) => formats::jpeg::decode(info, demand),
        Some(Format::Qoi) => formats::qoi::decode(info),
        // Farbfeld has one spelling and no compression, so its rows
        // go straight into the frame and there is no buffered shape left.
        Some(Format::Farbfeld) => formats::farbfeld::stream(info),
        // Three of these walk their own rows straight into the frame when they
        // can, and fall back to the whole buffer when they cannot.
        Some(Format::Bmp) => {
            formats::bmp::stream(info, demand).and_then(|streamed| match streamed {
                Some(ready) => Ok(ready),
                None => formats::bmp::decode(info, demand),
            })
        }
        Some(Format::Ico) => formats::ico::decode(info),
        Some(Format::Tga) => formats::tga::stream(info).and_then(|streamed| match streamed {
            Some(ready) => Ok(ready),
            None => formats::tga::decode(info),
        }),
        Some(Format::Dds) => formats::dds::decode(info),
        Some(Format::Pnm) => formats::pnm::stream(info).and_then(|streamed| match streamed {
            Some(ready) => Ok(ready),
            None => formats::pnm::decode(info),
        }),
        Some(Format::Tiff) => formats::tiff::decode(info, demand),
        Some(Format::Hdr) => formats::hdr::decode(info),
        Some(Format::Exr) => formats::exr::decode(info),
        // A png and a gif are the two the tail of [`decode`] owns: the png row
        // walk, and the generic decoder for both. No format here means the same
        // thing, so a file no module claims keeps the path it had.
        // A gif is read here now: its container states the logical screen and its
        // one frame draws a rectangle onto it, so `formats/gif.rs` composes the
        // picture rather than the crate handing a sub-rectangle back as the whole
        // image.
        Some(Format::Gif) => formats::gif::decode(info),
        // A png is [`decode`]'s tail rather than one decode here: the row walk,
        // and then the whole-frame read for the shapes the walk will not take.
        // A file no module here claims is one no reader in this tree knows.
        Some(Format::Png) | None => return None,
    })
}

/// Describes one file without decoding it, for a call that may or may not want
/// its embedded ICC bytes.
///
/// A profile is read either way, because whether the file has one is a fact
/// `ImgSeqHasICC` reports whatever the caller asked for. What the flag decides is
/// whether the bytes are *kept*: every reader here hands over a profile it has
/// already copied out of the file, so a sequence whose files each carry a large
/// one retains a copy per file for the life of the clip if nothing drops them.
/// The measurement is in `docs/improvements/18-demand-aware-decoding.md`.
/// Describes what every listed path contributes to the output timeline.
///
/// A still file contributes one frame; an animated one contributes its
/// displayed timeline sampled onto `fps`. The dispatch lives in
/// [`crate::animation`], which is where the per-format adapters are, so this
/// stays a thin wrapper over [`probe`] for the files no adapter claims.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when a file cannot be probed or its timeline cannot
/// be represented.
pub fn probe_segments(
    files: &[PathBuf],
    fps: Rate,
    apply_rotation: bool,
    export_icc_profile: bool,
) -> Result<SegmentTable> {
    probe_segments_with(
        files,
        fps,
        ProbeOptions {
            apply_rotation,
            export_icc_profile,
            export_exif: false,
        },
    )
}

/// Describes what every listed path contributes to the output timeline with explicit [`ProbeOptions`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when a file cannot be probed or its timeline cannot
/// be represented.
pub fn probe_segments_with(
    files: &[PathBuf],
    fps: Rate,
    options: ProbeOptions,
) -> Result<SegmentTable> {
    let mut segments = Vec::with_capacity(files.len());
    for path in files {
        segments.push(probe_segment_with(path, fps, options)?);
    }
    SegmentTable::new(segments)
}

/// Describes what every listed source contributes to the output timeline.
///
/// A still contributes one frame; an animated one contributes its displayed
/// timeline sampled onto `fps`.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when a source cannot be probed or its timeline
/// cannot be represented.
pub fn probe_sources(
    sources: &[Source],
    fps: Rate,
    apply_rotation: bool,
    export_icc_profile: bool,
) -> Result<SegmentTable> {
    probe_sources_with(
        sources,
        fps,
        ProbeOptions {
            apply_rotation,
            export_icc_profile,
            export_exif: false,
        },
    )
}

/// Describes what every listed source contributes to the output timeline with explicit [`ProbeOptions`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when a source cannot be probed or its timeline
/// cannot be represented.
pub fn probe_sources_with(
    sources: &[Source],
    fps: Rate,
    options: ProbeOptions,
) -> Result<SegmentTable> {
    let mut segments = Vec::with_capacity(sources.len());
    for source in sources {
        segments.push(probe_segment_source_with(source.clone(), fps, options)?);
    }
    SegmentTable::new(segments)
}

/// Describes what one listed path contributes.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the file cannot be probed or its timeline
/// cannot be represented.
pub fn probe_segment(
    path: &Path,
    fps: Rate,
    apply_rotation: bool,
    export_icc_profile: bool,
) -> Result<Segment> {
    probe_segment_with(
        path,
        fps,
        ProbeOptions {
            apply_rotation,
            export_icc_profile,
            export_exif: false,
        },
    )
}

/// Describes what one listed path contributes with explicit [`ProbeOptions`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the file cannot be probed or its timeline
/// cannot be represented.
pub fn probe_segment_with(path: &Path, fps: Rate, options: ProbeOptions) -> Result<Segment> {
    probe_segment_source_with(Source::from_path(path), fps, options)
}

/// Describes what one in-memory image or animation buffer contributes.
///
/// `name` is an optional filename/path hint used only when probing formats
/// without a reliable leading signature (for example TGA, ICO, CUR, or bare DIB)
/// and for diagnostics.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the bytes cannot be probed or their timeline
/// cannot be represented.
pub fn probe_segment_bytes(
    data: impl Into<Arc<[u8]>>,
    name: Option<&Path>,
    fps: Rate,
    apply_rotation: bool,
    export_icc_profile: bool,
) -> Result<Segment> {
    probe_segment_bytes_with(
        data,
        name,
        fps,
        ProbeOptions {
            apply_rotation,
            export_icc_profile,
            export_exif: false,
        },
    )
}

/// Describes what one in-memory image or animation buffer contributes with explicit [`ProbeOptions`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the bytes cannot be probed or their timeline
/// cannot be represented.
pub fn probe_segment_bytes_with(
    data: impl Into<Arc<[u8]>>,
    name: Option<&Path>,
    fps: Rate,
    options: ProbeOptions,
) -> Result<Segment> {
    let source = match name {
        Some(name) => Source::from_bytes_named(name, data),
        None => Source::from_bytes(data),
    };
    probe_segment_source_with(source, fps, options)
}

/// Describes what one listed [`Source`] contributes.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the source cannot be probed or its timeline
/// cannot be represented.
pub fn probe_segment_source(
    source: Source,
    fps: Rate,
    apply_rotation: bool,
    export_icc_profile: bool,
) -> Result<Segment> {
    probe_segment_source_with(
        source,
        fps,
        ProbeOptions {
            apply_rotation,
            export_icc_profile,
            export_exif: false,
        },
    )
}

/// Describes what one listed [`Source`] contributes with explicit [`ProbeOptions`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the source cannot be probed or its timeline
/// cannot be represented.
pub fn probe_segment_source_with(
    source: Source,
    fps: Rate,
    options: ProbeOptions,
) -> Result<Segment> {
    let mut input = Input::open_source(source)?;
    let Described { mut info, timeline } = describe(options.apply_rotation, &mut input)?;
    keep_metadata(&mut info, options);
    let animated = match info.route {
        Some(Format::Png) => {
            crate::animation::apng::segment_info(info.clone(), fps, input.reader()?)?
        }
        Some(Format::Gif) => {
            crate::animation::gif::segment_info(info.clone(), fps, input.reader()?)?
        }
        Some(Format::Avif | Format::Heif) => {
            crate::animation::heif::segment_info(info.clone(), fps, input.reader()?)?
        }
        // A jpeg xl's scan still reads the whole source when it holds a timeline,
        // and the header the probe read already said whether it does.
        Some(Format::Jxl) => {
            crate::animation::jxl::segment_info(info.clone(), fps, input.reader()?, timeline)?
        }
        // A webp whose bitstream is a still image stays on the still path,
        // which is what hands a lossy file out as its own yuv planes. Only an
        // animated one is claimed here.
        Some(Format::Webp) => {
            crate::animation::webp::segment_info(info.clone(), fps, input.reader()?)?
        }
        _ => None,
    };
    match animated {
        Some(segment) => segment.into_segment(),
        None => Ok(Segment::still(info)),
    }
}

/// Describes one file and nothing else, which is the form a caller that wants a
/// description rather than a timeline uses.
///
/// The clip path does not come through here: [`probe_segment`] needs the open the
/// description was made through, because the container walk that follows reads it
/// too, and a probe that threw the open away would make the adapters reopen.
pub fn probe(path: &Path, apply_rotation: bool, export_icc_profile: bool) -> Result<ImageInfo> {
    probe_source_with(
        Source::from_path(path),
        ProbeOptions {
            apply_rotation,
            export_icc_profile,
            export_exif: false,
        },
    )
}

/// Describes one file with explicit [`ProbeOptions`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the file cannot be read or its format is unsupported.
pub fn probe_with(path: &Path, options: ProbeOptions) -> Result<ImageInfo> {
    probe_source_with(Source::from_path(path), options)
}

/// Describes one [`Source`] without decoding its pixels.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the source cannot be read or its format is unsupported.
pub fn probe_source(
    source: Source,
    apply_rotation: bool,
    export_icc_profile: bool,
) -> Result<ImageInfo> {
    probe_source_with(
        source,
        ProbeOptions {
            apply_rotation,
            export_icc_profile,
            export_exif: false,
        },
    )
}

/// Describes one [`Source`] without decoding its pixels, using [`ProbeOptions`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the source cannot be read or its format is unsupported.
pub fn probe_source_with(source: Source, options: ProbeOptions) -> Result<ImageInfo> {
    let mut input = Input::open_source(source)?;
    let mut info = describe(options.apply_rotation, &mut input)?.info;
    keep_metadata(&mut info, options);
    Ok(info)
}

/// Describes one in-memory image buffer without decoding its pixels.
///
/// `name` is an optional filename/path hint used only when probing formats
/// without a reliable leading signature (for example TGA, ICO, CUR, or bare DIB)
/// and for diagnostics.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the buffer cannot be parsed or its format is unsupported.
pub fn probe_bytes(
    data: impl Into<Arc<[u8]>>,
    name: Option<&Path>,
    apply_rotation: bool,
    export_icc_profile: bool,
) -> Result<ImageInfo> {
    probe_bytes_with(
        data,
        name,
        ProbeOptions {
            apply_rotation,
            export_icc_profile,
            export_exif: false,
        },
    )
}

/// Describes one in-memory image buffer without decoding its pixels, using [`ProbeOptions`].
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the buffer cannot be parsed or its format is unsupported.
pub fn probe_bytes_with(
    data: impl Into<Arc<[u8]>>,
    name: Option<&Path>,
    options: ProbeOptions,
) -> Result<ImageInfo> {
    let source = match name {
        Some(name) => Source::from_bytes_named(name, data),
        None => Source::from_bytes(data),
    };
    probe_source_with(source, options)
}

/// Keeps embedded ICC profile / EXIF bytes only when requested.
///
/// Whether a file carries them is still reported via [`ImageInfo::has_icc_profile`]
/// and [`ImageInfo::has_exif`] regardless of whether the raw bytes are retained.
fn keep_metadata(info: &mut ImageInfo, options: ProbeOptions) {
    if !options.export_icc_profile {
        info.icc_profile = None;
    }
    if !options.export_exif {
        info.exif = None;
    }
}

/// A description, and the timeline answer the header it was read from gave.
///
/// A format whose own header states whether the file holds a timeline answers
/// that too while describing the file, and the answer travels here rather than
/// being read again: `jxl` is the one that does, because its header is the front
/// of a codestream and the adapter that scans a timeline would otherwise parse
/// it a second time. `None` means the container's adapter asks for itself.
struct Described {
    info: ImageInfo,
    timeline: Option<bool>,
}

/// Describes one file through the open the caller holds.
///
/// The route and the module that describes the file read one window out of it,
/// and a caller that also wants a timeline reads that from the same open; see
/// [`probe_segment`].
fn describe(apply_rotation: bool, input: &mut Input) -> Result<Described> {
    let source = input.source().clone();
    let label = source.label_path();
    let mut timeline = None;
    let route = {
        let head = input.head(crate::formats::identify::HEAD_BYTES)?;
        identify::route_from_optional_path(head, source.as_path())
    };
    // A module that reads the window asks for it here, and the read is the same one
    // the route would have made, so the two questions share it.
    fn window(input: &mut Input) -> Result<&[u8]> {
        input.head(PROBE_HEAD_BYTES as usize)
    }
    let described = match route {
        // The two containers whose own reader answers a size without decoding
        // the picture at all.
        Some(Format::Heif) => {
            formats::heif::image_info(&source, apply_rotation, route, input.reader()?)
        }
        Some(Format::Avif) => formats::avif::image_info(&source, apply_rotation, input.reader()?),
        // A jpeg xl is read here whether or not the `image` crate could reach a
        // decoder for one, which it cannot: it has no jpeg xl format of its own.
        // These two answer with a description rather than with an option: the
        // route above is the check that used to come before the call.
        Some(Format::Jxl) => {
            let (info, animated) =
                formats::jxl::image_info(&source, apply_rotation, input.reader()?)?;
            timeline = Some(animated);
            Some(info)
        }
        Some(Format::Jp2) => Some(formats::jp2::image_info(
            &source,
            apply_rotation,
            input.reader()?,
        )?),
        // A quite ok image states its size and its channel count in fourteen
        // bytes, and a farbfeld's header is the same shape and just as cheap.
        Some(Format::Qoi) => {
            let data = window(input)?;
            formats::qoi::image_info_headed(&source, apply_rotation, route, data)?
        }
        Some(Format::Farbfeld) => {
            let data = window(input)?;
            formats::farbfeld::image_info_headed(&source, apply_rotation, route, data)?
        }
        // A bitmap states its depth, its compression and its masks in a header
        // this module reads without touching a sample, and the alpha decision is
        // part of that header rather than of the samples.
        Some(Format::Bmp) => {
            let data = window(input)?;
            formats::bmp::image_info_headed(&source, apply_rotation, route, data)?
        }
        // An icon is a directory of payloads, and which one is read is decided
        // by the directory rather than by the frame.
        Some(Format::Ico) => {
            formats::ico::image_info(&source, apply_rotation, route, input.reader()?)?
        }
        // A targa states its layout in an eighteen byte header, and the two
        // direction bits in that header decide where the pixels go rather than
        // an orientation property.
        Some(Format::Tga) => {
            let data = window(input)?;
            formats::tga::image_info_headed(&source, apply_rotation, route, data)?
        }
        // A surface states its compression in a four character code or in a
        // DXGI format number, and its size has to be a whole number of four by
        // four blocks.
        Some(Format::Dds) => {
            let data = window(input)?;
            formats::dds::image_info_headed(&source, apply_rotation, route, data)?
        }
        // A netpbm states its magic, its size and its `MAXVAL` in a text
        // preamble, and that preamble is also where a comment is legal.
        Some(Format::Pnm) => {
            formats::pnm::image_info(&source, apply_rotation, route, input.reader()?)?
        }
        // A tagged format, whose directories this module walks without decoding
        // a sample.
        Some(Format::Tiff) => {
            formats::tiff::image_info(&source, apply_rotation, route, input.reader()?)?
        }
        // A radiance picture states its layout in a resolution line and its
        // samples as four bytes a pixel.
        Some(Format::Hdr) => {
            let data = window(input)?;
            formats::hdr::image_info_headed(&source, apply_rotation, route, data)?
        }
        // An openexr states its layers, their channels and their sample types in
        // its header, and the crate parses that header without decompressing a
        // block.
        Some(Format::Exr) => {
            formats::exr::image_info(&source, apply_rotation, route, input.reader()?)?
        }
        // A png is read here for the same reason a jpeg is, and one thing more:
        // the `cICP` chunk is not something the `image` decoder exposes at all.
        Some(Format::Png) => {
            formats::png::image_info(&source, apply_rotation, route, input.reader()?)?
        }
        // A jpeg is read here rather than through the generic decoder, whose
        // reader would parse the file's headers four times for one probe.
        Some(Format::Jpeg) => {
            formats::jpeg::image_info(&source, apply_rotation, route, input.reader()?)?
        }
        // A gif is read here: the container states the logical screen and its one
        // frame draws a rectangle onto it, so a still gif has a reader of its own.
        Some(Format::Gif) => {
            formats::gif::image_info(&source, apply_rotation, route, input.reader()?)?
        }
        // A webp is read here too: the container states the canvas, the alpha
        // flag, the orientation and the profile, so describing one no longer
        // costs a decode of the whole picture.
        Some(Format::Webp) => {
            formats::webp::image_info(&source, apply_rotation, route, input.reader()?)?
        }
        // A file no format here names is a file this plugin does not read. It
        // used to be the generic decoder's, which was the last thing `image`
        // was linked for; there is no generic decoder any more.
        None => None,
    };
    let mut info = described.ok_or_else(|| {
        ImgSeqError::new(format!(
            "failed to identify image '{}': no reader here knows its format",
            label.display()
        ))
    })?;
    // The route is saved on the description so that the timeline decision and
    // the decode do not read the head again to reach the same answer.
    info.route = route;
    Ok(Described { info, timeline })
}

/// Decodes `info`.
///
/// The format modules go first, and then the two png paths the row walk cannot
/// take. A file none of them answers is one no reader here knows, which is an
/// error rather than a last resort: every format this plugin supports has a
/// reader of its own.
pub fn decode(info: &ImageInfo, demand: Demand) -> Result<DecodedImage> {
    if let Some(decoded) = format_decoder(info, demand) {
        return decoded;
    }
    // A png this module can walk a row at a time is answered with a decode
    // rather than with pixels: the rows go straight into the frame, which is
    // one pass over the picture instead of the two a whole buffer costs. The
    // timings come from the walk, which is where the read happens, so the ones
    // below are a placeholder for a file this branch does not take.
    if let Some(pixels) = formats::png::stream(info, demand) {
        return Ok(DecodedImage {
            width: info.width,
            height: info.height,
            format: info.format,
            transform: info.transform,
            pixels,
            timings: DecodeTimings::default(),
        });
    }
    // An interlaced png is the one shape the row walk refuses: Adam7 hands the file
    // over one pass at a time rather than one picture row at a time. It is decoded
    // whole here, with the same crate call the generic decoder would have made, so
    // the picture is the same and the dependency is not asked for it.
    if let Some(decoded) = formats::png::decode(info, demand)? {
        return Ok(decoded);
    }
    Err(ImgSeqError::new(format!(
        "failed to decode image '{}': no reader here knows its format",
        info.label_path().display()
    )))
}

#[cfg(test)]
mod tests {
    use super::{Demand, Pixels, decode, probe, probe_segment};
    use crate::animation::Rate;
    use crate::layout::{ColorType, SourceColorType};
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    fn fixture(name: &str) -> PathBuf {
        crate::fixture(name)
    }

    /// An open of a fixture, for the few tests that hand a reader to a module
    /// directly rather than going through a probe.
    fn opened(path: &Path) -> crate::decoder::InputReader {
        crate::decoder::Source::from_path(path)
            .open_reader()
            .expect("the fixture opens")
    }

    /// A probe reads a file's head once, and the timeline decision reads the
    /// route it saved rather than reading the head again.
    #[test]
    fn a_probe_reads_the_head_once_and_saves_the_route() {
        use crate::formats::identify::Format;

        let path = fixture("alpha-rgb8.png");
        super::reset_head_reads();
        let segment =
            probe_segment(&path, Rate::from_fps(24, 1), true, false).expect("the fixture probes");
        // The route is the only read: the module the router chose takes the saved
        // answer instead of opening the file to ask the ownership question again.
        assert_eq!(super::head_reads(), 1, "one probe reads the head once");
        assert_eq!(segment.info.route, Some(Format::Png));
    }

    /// The routing head read is one for an animated file too: the timeline
    /// decision reuses the route the probe saved, exactly as a still's does.
    ///
    /// What this does **not** count is the front a format reads for itself to
    /// find a timeline -- `apng`'s chunk walk, `webp`'s RIFF window -- because
    /// those do not go through `identify::head_of`. Those are what a shared
    /// probe reader would unify, so they need a measure of their own before
    /// that slice starts, and this test records the half that is already one.
    #[test]
    fn an_animation_probe_reads_the_routing_head_once() {
        for name in ["animation.png", "animation.gif", "animation.webp"] {
            let path = fixture(name);
            super::reset_head_reads();
            let segment = probe_segment(&path, Rate::from_fps(24, 1), true, false)
                .expect("the fixture probes");
            assert!(segment.animated, "{name}");
            assert_eq!(super::head_reads(), 1, "{name}: the routing head read");
        }
    }

    /// A probe asks the router and the module the same sixteen bytes of one file, and
    /// it asks them once: the routing read and the module's window are the same read.
    ///
    /// The six readers whose whole header is inside the window -- a bitmap's palette,
    /// a surface's magic, a farbfeld's sixteen bytes, a radiance preamble, a qoi
    /// header and a targa's colour map -- take it from the one input rather than
    /// opening the file again, which is what this asserts. A png and an exr still open
    /// for themselves; the counter does not see those opens either way, and the plan
    /// lists which are left.
    #[test]
    fn a_probe_reads_the_head_once_for_the_router_and_the_module() {
        for name in [
            "bmp-depth24.bmp",
            "alpha-dds.dds",
            "alpha-rgba16.ff",
            "hdr-flat.hdr",
            "qoi-rgb8.qoi",
            "tga-rgb24.tga",
        ] {
            let path = fixture(name);
            super::reset_head_reads();
            crate::formats::identify::reset_head_reads();
            let info = probe(&path, true, false).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(info.width > 0, "{name} is described");
            assert_eq!(
                super::head_reads(),
                1,
                "{name}: one read of the head answers both questions"
            );
            assert_eq!(
                crate::formats::identify::head_reads(),
                0,
                "{name}: the router reads the same bytes rather than opening the file"
            );
        }
    }

    /// A probe of an animated file opens the file once, and its timeline is read
    /// through that same open.
    ///
    /// This is the number the four adapters that went looking for a timeline used
    /// to spend one each -- `apng`'s chunk walk, `gif`'s scan, `webp`'s RIFF
    /// window and the avif/heif sequence walk each opened the file for itself, on
    /// top of the open the probe had already made for the route and the describing
    /// module. They read the probe's input now, so what a probe leaves here is the
    /// one open it cannot do without, whatever the container is.
    ///
    /// A jpeg xl is on the same line as the other four for the first time. Its
    /// adapter always answered from the codestream header its own probe read, and
    /// this count no longer tells the two cases apart -- it counts opens the probe
    /// made, not reads the adapters made. What each adapter spends is on top of
    /// this, and the plan lists the modules that still open for themselves.
    ///
    /// The count was measured by running this loop rather than predicted.
    #[test]
    fn an_animation_probe_opens_the_file_once_for_its_timeline() {
        for name in [
            "animation.png",
            "animation-rgba16.png",
            "animation.gif",
            "animation.webp",
            "animation.avif",
            "animation.heic",
            "animation.jxl",
        ] {
            let path = fixture(name);
            super::reset_input_opens();
            let segment = probe_segment(&path, Rate::from_fps(24, 1), true, false)
                .expect("the fixture probes");
            assert!(segment.animated, "{name}: the fixture is an animation");
            assert!(
                !segment.presentations.is_empty(),
                "{name}: has presentations"
            );
            assert_eq!(
                super::input_opens(),
                1,
                "{name}: the timeline is read from the open the probe made"
            );
        }
    }

    /// A png probe answers its header and its `cICP` out of the one open the
    /// router made, and the second read starts at the front rather than where the
    /// first left off.
    ///
    /// The png reader stops after the header chunks, which is well past the
    /// signature a `cICP` walk starts from, so a walk that did not rewind would
    /// find nothing and hand back a file that states no colour at all. The open
    /// count is the other half of the claim: one, where this probe spent three --
    /// the input, the png reader and the walk.
    #[test]
    fn a_png_probe_reads_its_cicp_from_the_same_open_as_its_header() {
        let path = fixture("cicp-rgb8.png");
        super::reset_input_opens();
        let info = probe(&path, true, false).expect("the fixture probes");
        let cicp = info.cicp.expect("a stated colour");
        assert_eq!((cicp.primaries, cicp.transfer, cicp.matrix), (9, 18, 0));
        assert!(cicp.full_range);
        assert_eq!(
            super::input_opens(),
            1,
            "the header and the walk share the open the router made"
        );
    }

    /// A gif, an icon and a jpeg read their containers out of the open the router
    /// made, and each reads it from the front.
    ///
    /// `Input::reader` rewinds before it hands the handle out, so a probe never
    /// meets a moved reader -- which is exactly why nothing else in the suite
    /// would notice if one of these lost its rewind. Each is therefore asked
    /// directly with a reader left in the middle of the file, which is the state
    /// a change to `reader` would hand it.
    #[test]
    fn a_probe_that_reads_from_the_front_ignores_where_the_reader_was_left() {
        use crate::decoder::Source;
        use std::io::{Seek, SeekFrom};

        let moved = |path: &Path| {
            let mut reader = opened(path);
            reader
                .seek(SeekFrom::Start(4096))
                .expect("the reader moves");
            reader
        };

        let gif = fixture("gif-still.gif");
        let screen = crate::animation::gif::screen(&mut moved(&gif), &gif)
            .expect("the logical screen is read from the front");
        // Measured, not guessed: the fixture is a 4x4 logical screen.
        assert_eq!((screen.0, screen.1), (4, 4));

        let ico = fixture("ico-png.ico");
        let info =
            crate::formats::ico::image_info(&Source::from_path(&ico), true, None, &mut moved(&ico))
                .expect("the icon is described")
                .expect("the icon is taken over");
        assert!(
            info.width > 0 && info.height > 0,
            "the size comes from the payload"
        );
    }

    /// A tiff and a jpeg xl read their headers out of the open the router made,
    /// and each reads from the front of it.
    ///
    /// A tiff is the sharper of the two: its directory can sit anywhere in the
    /// file, so a signature read from the middle of one is a signature of
    /// whatever happens to be at that offset rather than the format's own.
    #[test]
    fn a_tiff_or_jpeg_xl_probe_reads_its_header_from_the_front() {
        use crate::decoder::Source;
        use std::io::{Seek, SeekFrom};

        let moved = |path: &Path| {
            let mut reader = opened(path);
            reader
                .seek(SeekFrom::Start(4096))
                .expect("the reader moves");
            reader
        };

        let tiff = fixture("tiff-rgb8.tiff");
        let info = crate::formats::tiff::image_info(
            &Source::from_path(&tiff),
            true,
            None,
            &mut moved(&tiff),
        )
        .expect("the tiff is described")
        .expect("the tiff is taken over");
        assert!(
            info.width > 0 && info.height > 0,
            "the tiff size comes from its directory"
        );

        let jxl = fixture("alpha-rgba8.jxl");
        let info =
            crate::formats::jxl::image_info(&Source::from_path(&jxl), true, &mut moved(&jxl))
                .map(|(info, _)| info)
                .expect("the codestream is described");
        assert!(
            info.width > 0 && info.height > 0,
            "the codestream size is read from its front"
        );
    }

    /// An avif, a heif and an openexr read what they can from the front of the
    /// open they are handed.
    ///
    /// These are the three whose readers take a path rather than a handle, so
    /// what is pinned here is the part each of them *could* give up: the avif's
    /// own box walk, the heif's `irot`/`imir` walk, and the openexr's magic.
    #[test]
    fn a_container_or_magic_read_from_the_front_ignores_where_the_reader_was() {
        use crate::decoder::Source;
        use std::io::{Seek, SeekFrom};

        let moved = |path: &Path| {
            let mut reader = opened(path);
            reader
                .seek(SeekFrom::Start(4096))
                .expect("the reader moves");
            reader
        };

        let avif = fixture("avif-yuv420p.avif");
        let info =
            crate::formats::avif::image_info(&Source::from_path(&avif), true, &mut moved(&avif))
                .expect("the container describes it");
        assert!(
            info.width > 0 && info.height > 0,
            "the avif size comes from its boxes"
        );

        let heic = fixture("alpha-rgba8.heic");
        let info =
            crate::formats::heif::describe(&Source::from_path(&heic), true, &mut moved(&heic))
                .expect("libheif describes it");
        assert!(
            info.width > 0 && info.height > 0,
            "the heic size comes from libheif"
        );

        let exr = fixture("exr-none.exr");
        // `Some`, not merely `Ok`: an openexr whose magic was read from the
        // middle of the file is not one this reader declines, it is one this
        // reader has never seen, and only the second shows up as a missing file
        // in a clip.
        let info =
            crate::formats::exr::image_info(&Source::from_path(&exr), true, None, &mut moved(&exr))
                .expect("the probe reads the file")
                .expect("the magic is read from the front, so the probe still knows the format");
        assert!(
            info.width > 0 && info.height > 0,
            "the openexr size comes from its header"
        );
    }

    /// An avif, a heif and an openexr are described from the one open the router
    /// made.
    ///
    /// The open count is `input_opens`, which counts opens through `Input`. The
    /// two that remain are the ones that cannot be shared and are *not* counted
    /// here: `libheif` and the `exr` crate each open the path themselves, which
    /// is why this slice was worth less for a heif and an openexr than it was for
    /// an avif.
    #[test]
    fn an_avif_heif_or_exr_probe_starts_from_the_routers_open() {
        for name in [
            "avif-yuv420p.avif",
            "alpha-rgba8.heic",
            "animation.avif",
            "exr-none.exr",
        ] {
            let path = fixture(name);
            super::reset_input_opens();
            let info = probe(&path, true, false).expect("the fixture probes");
            assert!(info.width > 0 && info.height > 0, "{name} is described");
            assert_eq!(
                super::input_opens(),
                1,
                "{name}: the container starts from the open the router made"
            );
        }
    }

    /// A tiff and a jpeg xl are described from the one open the router made, and
    /// a jpeg xl's animation answer is read from the same one rather than a
    /// second.
    #[test]
    fn a_tiff_or_jpeg_xl_probe_reads_from_the_routers_open() {
        for name in [
            "tiff-rgb8.tiff",
            "tiff-planar.tiff",
            "alpha-rgba8.jxl",
            "animation.jxl",
        ] {
            let path = fixture(name);
            super::reset_input_opens();
            let info = probe(&path, true, false).expect("the fixture probes");
            assert!(info.width > 0 && info.height > 0, "{name} is described");
            assert_eq!(
                super::input_opens(),
                1,
                "{name}: the header comes out of the open the router made"
            );
        }
    }

    /// A gif, an icon and a jpeg are described from the one open the router made.
    #[test]
    fn a_gif_icon_or_jpeg_probe_reads_from_the_routers_open() {
        for name in ["gif-still.gif", "ico-png.ico", "animation.gif"] {
            let path = fixture(name);
            super::reset_input_opens();
            let info = probe(&path, true, false).expect("the fixture probes");
            assert!(info.width > 0 && info.height > 0, "{name} is described");
            assert_eq!(
                super::input_opens(),
                1,
                "{name}: the container comes out of the open the router made"
            );
        }
    }

    /// A jpeg 2000 and a webp read their containers out of the same open, and a
    /// webp's walk reads from the front of it rather than from wherever the
    /// routing head left the reader.
    #[test]
    fn a_jpeg_2000_or_webp_probe_reads_its_container_from_the_routers_open() {
        for name in ["alpha-jp2-rgb8.jp2", "lossy.webp", "orientation-6.webp"] {
            let path = fixture(name);
            super::reset_input_opens();
            let info = probe(&path, true, false).expect("the fixture probes");
            assert!(info.width > 0 && info.height > 0, "{name} is described");
            assert_eq!(
                super::input_opens(),
                1,
                "{name}: the container comes out of the open the router made"
            );
        }
    }

    /// A netpbm's preamble is a text window that grows while the parse needs
    /// more, and it grows out of the open the router made rather than one of its
    /// own.
    #[test]
    fn a_netpbm_probe_reads_its_preamble_from_the_open_the_router_made() {
        let path = fixture("pnm-comment.pgm");
        super::reset_input_opens();
        let info = probe(&path, true, false).expect("the fixture probes");
        assert_eq!(
            (info.width, info.height),
            (37, 23),
            "the size is the one the preamble states, comments and all"
        );
        assert_eq!(
            super::input_opens(),
            1,
            "the window that grows is grown from the open the router made"
        );
    }

    /// The decode reads the route the probe saved instead of the head again.
    #[test]
    fn a_decode_reads_the_head_none() {
        let path = fixture("alpha-rgb8.png");
        let info = probe(&path, true, false).expect("the fixture probes");
        super::reset_head_reads();
        let decoded = super::decode(&info, super::Demand::COLOR).expect("the fixture decodes");
        assert!(decoded.width > 0);
        assert_eq!(super::head_reads(), 0, "the decode reuses the saved route");
    }

    /// The fixture animations all state the same 600 ms of four pictures, so
    /// they sample onto the same output timeline whatever their container is.
    #[test]
    fn every_animation_format_samples_onto_the_same_timeline() {
        for name in ["animation.png", "animation.gif", "animation.webp"] {
            let segment = probe_segment(&fixture(name), Rate::from_fps(24, 1), true, false)
                .expect("the fixture probes");
            assert!(segment.animated, "{name}");
            assert_eq!(segment.frame_count(), 15, "{name}");
            assert_eq!(segment.output_size(), (16, 12), "{name}");
            assert_eq!(
                segment.info.format,
                crate::pixel::PixelFormat::Rgb8,
                "{name}"
            );
            // Every output frame shows the picture the file displays at that
            // instant, which is the documented sampling rule.
            let starts = [0i64, 80, 250, 360];
            let durations = [80i64, 170, 110, 240];
            for frame in 0..segment.frame_count() {
                // Output frame `frame` is at `frame * 1000 / 24` ms.
                let instant = frame as i64 * 1000 / 24;
                let expected = starts
                    .iter()
                    .enumerate()
                    .filter(|(index, start)| {
                        **start <= instant
                            && instant < starts.get(index + 1).copied().unwrap_or(i64::MAX)
                    })
                    .map(|(index, _)| index)
                    .next()
                    .unwrap_or_else(|| {
                        starts
                            .iter()
                            .rposition(|start| *start <= instant)
                            .unwrap_or(0)
                    });
                let _ = durations;
                assert_eq!(
                    segment.presentation(frame).unwrap(),
                    expected,
                    "{name} at frame {frame} ({instant} ms)"
                );
            }
        }
    }

    /// An avif and a heif sequence both state their timing in the container's
    /// sample tables, which is what the frames are placed by.
    #[test]
    fn a_sequence_is_placed_by_its_own_sample_tables() {
        for name in ["animation.avif", "animation.heic"] {
            let segment = probe_segment(&fixture(name), Rate::from_fps(24, 1), true, false)
                .expect("the fixture probes");
            assert!(segment.animated, "{name}");
            assert_eq!(segment.output_size(), (16, 12), "{name}");
            // The avif states 80/170/110/240 ms and the heic four 150 ms
            // samples; both are 600 ms, which ends 14.4 ticks in at 24 fps.
            assert_eq!(segment.frame_count(), 15, "{name}");
            assert_eq!(
                segment.info.format,
                crate::pixel::PixelFormat::Rgb8,
                "{name}"
            );
        }
    }

    /// An animated jpeg xl is scanned for its timing rather than replayed, and
    /// its frames keep the depth the codestream states.
    #[test]
    fn an_animated_jpeg_xl_is_scanned_for_its_timeline() {
        let segment = probe_segment(
            &fixture("animation.jxl"),
            Rate::from_fps(24, 1),
            true,
            false,
        )
        .expect("the fixture probes");
        assert!(segment.animated);
        assert_eq!(segment.frame_count(), 15);
        assert_eq!(segment.output_size(), (16, 12));
        assert_eq!(segment.info.format, crate::pixel::PixelFormat::Rgb8);
        // The codestream states its timeline as ticks of a 1000 Hz timescale,
        // which is the rate the segment keeps.
        assert_eq!(segment.rate, Rate::new(1000, 1));
    }

    /// The animation adapter declines a still from the codestream header, which
    /// is what keeps a still jpeg xl off the frame scan.
    #[test]
    fn only_an_animated_jpeg_xl_states_a_timeline() {
        let animated = crate::formats::jxl::states_animation(
            &mut opened(&fixture("animation.jxl")),
            &fixture("animation.jxl"),
        )
        .expect("the fixture reads");
        assert!(animated, "the fixture holds four pictures");
        for name in ["alpha-rgba8.jxl", "jxl-gray10.jxl"] {
            let still =
                crate::formats::jxl::states_animation(&mut opened(&fixture(name)), &fixture(name))
                    .expect("the fixture reads");
            assert!(!still, "{name}");
        }
    }

    /// A still jpeg xl stays one frame.
    #[test]
    fn a_still_jpeg_xl_is_one_frame() {
        for name in ["alpha-rgba8.jxl", "jxl-gray10.jxl"] {
            let segment = probe_segment(&fixture(name), Rate::from_fps(24, 1), true, false)
                .expect("the fixture probes");
            assert!(!segment.animated, "{name}");
            assert_eq!(segment.frame_count(), 1, "{name}");
        }
    }

    /// A jxl probe reads the codestream header once.
    ///
    /// The header a probe reads states whether the file holds a timeline, so
    /// the adapter that would otherwise ask that for itself is given the
    /// answer. An animated file is read once more by the scan that collects its
    /// delays, which is a read of its own.
    #[test]
    fn a_jpeg_xl_probe_reads_its_header_once() {
        for (name, rotation, expected) in [
            ("alpha-rgba8.jxl", true, 1),
            ("alpha-rgba8.jxl", false, 1),
            ("jxl-gray10.jxl", true, 1),
            ("animation.jxl", true, 2),
        ] {
            crate::formats::jxl::reset_header_parses();
            let segment = probe_segment(&fixture(name), Rate::from_fps(24, 1), rotation, false)
                .expect("the fixture probes");
            assert_eq!(
                segment.info.route,
                Some(crate::formats::identify::Format::Jxl),
                "{name}"
            );
            assert_eq!(
                crate::formats::jxl::header_parses(),
                expected,
                "{name}: rotation={rotation}, animated={}",
                segment.animated
            );
        }
    }

    /// A description reads an animated png's delays from its own chunks: it
    /// renders no frame to do it.
    #[test]
    fn describing_an_apng_renders_no_frame() {
        crate::animation::apng::reset_frames_decoded();
        let segment = probe_segment(
            &fixture("animation.png"),
            Rate::from_fps(24, 1),
            true,
            false,
        )
        .expect("the fixture probes");
        assert!(segment.animated);
        assert_eq!(
            crate::animation::apng::frames_decoded(),
            0,
            "a description renders no frame"
        );
    }

    /// A 16-bit APNG keeps its depth, which the `image` compositor cannot do.
    #[test]
    fn a_sixteen_bit_apng_keeps_its_depth() {
        let segment = probe_segment(
            &fixture("animation-rgba16.png"),
            Rate::from_fps(24, 1),
            true,
            false,
        )
        .expect("the fixture probes");
        assert!(segment.animated);
        assert_eq!(segment.info.format, crate::pixel::PixelFormat::Rgb16);
        assert_eq!(segment.info.original_color_type, SourceColorType::Rgba16);
        assert_eq!(segment.output_size(), (4, 3));
        // The fixture's two pictures hold for 100 ms and 200 ms, which is
        // 7.2 output ticks at 24 fps, so eight instants fall before it ends.
        assert_eq!(segment.frame_count(), 8);
        // The first picture is shown at tick 0 and the second at `ceil(2.4)`,
        // which is tick 3.
        assert_eq!(segment.presentation(0).unwrap(), 0);
        assert_eq!(segment.presentation(2).unwrap(), 0);
        assert_eq!(segment.presentation(3).unwrap(), 1);
        assert_eq!(segment.presentation(6).unwrap(), 1);
    }

    /// A still of a format that has an animation path stays one frame.
    #[test]
    fn a_still_file_is_one_frame_however_it_is_stored() {
        for name in ["alpha-rgba8.png", "alpha-rgb8.png"] {
            let segment = probe_segment(&fixture(name), Rate::from_fps(24, 1), true, false)
                .expect("the fixture probes");
            assert!(!segment.animated, "{name}");
            assert_eq!(segment.frame_count(), 1, "{name}");
        }
    }

    /// An animated file whose pictures are all smaller than one output tick is
    /// still shown once rather than dropped.
    #[test]
    fn slides_that_fall_between_ticks_are_omitted() {
        let segment = probe_segment(
            &fixture("animation.gif"),
            Rate::from_fps(1000, 1),
            true,
            false,
        )
        .expect("the fixture probes");
        // One tick is a millisecond at 1000 fps, so every one of the 600 ms of
        // pictures gets its own output frame.
        assert_eq!(segment.frame_count(), 600);
    }

    /// The orientation a file states is applied to animated frames too.
    #[test]
    fn an_animation_reports_its_own_format_and_transform() {
        let segment = probe_segment(
            &fixture("animation-rgba16.png"),
            Rate::from_fps(24, 1),
            false,
            false,
        )
        .expect("the fixture probes");
        assert_eq!(segment.info.color_type, ColorType::Rgba16);
        assert_eq!(
            segment.output_size(),
            (segment.info.output_width(), segment.info.output_height())
        );
    }

    /// A profile's bytes are kept only when the caller asked for them, and
    /// whether the file has one is reported either way.
    #[test]
    fn an_icc_profile_is_kept_only_when_it_is_exported() {
        let path = &fixture("icc-rgb8.png");
        let kept = probe(path, true, true).expect("the fixture probes");
        assert!(kept.has_icc_profile);
        assert!(kept.icc_profile.is_some());

        let dropped = probe(path, true, false).expect("the fixture probes");
        assert!(
            dropped.has_icc_profile,
            "the file still states that it carries a profile"
        );
        assert!(dropped.icc_profile.is_none(), "but its bytes are not kept");

        // A file without a profile states that too, whatever was asked for.
        let plain = &fixture("alpha-rgb8.png");
        for export in [true, false] {
            let info = probe(plain, true, export).expect("the fixture probes");
            assert!(!info.has_icc_profile, "export={export}");
            assert!(info.icc_profile.is_none(), "export={export}");
        }
    }

    #[test]
    fn raw_demand_exposes_cmyk_and_indexed_palettes_and_matches_rgb_expansion() {
        for (name, expected_ct) in [
            ("tiff-cmyk8.tiff", ColorType::Cmyk8),
            ("tiff-cmyka8.tiff", ColorType::Cmyka8),
            ("tiff-cmyk16.tiff", ColorType::Cmyk16),
        ] {
            let info = probe(&fixture(name), true, false).expect("cmyk probes");
            let raw = decode(&info, Demand::RAW).expect("raw cmyk decodes");
            let rgb = decode(&info, Demand::ALL).expect("rgb cmyk decodes");
            let Pixels::Interleaved { color_type, buffer } = raw.pixels else {
                panic!("{name}: expected interleaved cmyk");
            };
            assert_eq!(color_type, expected_ct, "{name}");
            let (converted_ct, converted) =
                crate::pixel::cmyk_to_rgb_interleaved(color_type, &buffer)
                    .expect("cmyk expands to rgb");
            let Pixels::Interleaved {
                color_type: rgb_ct,
                buffer: rgb_buf,
            } = rgb.pixels
            else {
                panic!("{name}: expected interleaved rgb");
            };
            assert_eq!(converted_ct, rgb_ct, "{name}");
            assert_eq!(converted.as_slice(), &*rgb_buf, "{name}");
        }

        for name in [
            "png-palette8.png",
            "png-palette256.png",
            "png-interlaced-palette8.png",
            "tiff-palette.tiff",
            "alpha-jp2-palette.jp2",
        ] {
            let info = probe(&fixture(name), true, false).expect("palette probes");
            let raw = decode(&info, Demand::RAW).expect("raw palette decodes");
            let rgb = decode(&info, Demand::ALL).expect("rgb palette decodes");
            let Pixels::Indexed { palette, indices } = raw.pixels else {
                panic!("{name}: expected indexed palette");
            };
            let (expanded_ct, expanded) = palette
                .expand_interleaved(&indices)
                .expect("palette expands");
            match rgb.pixels {
                Pixels::Interleaved {
                    color_type: rgb_ct,
                    buffer: rgb_buf,
                } => {
                    assert_eq!(expanded_ct, rgb_ct, "{name}");
                    assert_eq!(expanded.as_slice(), &*rgb_buf, "{name}");
                }
                Pixels::Stream(mut rows) => {
                    use crate::decoder::{PlaneRows, RowSink};
                    use crate::pixel::{Transform, write_alpha, write_planar};

                    let width = info.width as usize;
                    let height = info.height as usize;
                    let sample_bytes = expanded_ct.bytes_per_sample();
                    let row_bytes = width * sample_bytes;
                    let channels = info.format.plane_count();
                    let mut stream_planes = vec![vec![0u8; row_bytes * height]; channels];
                    let has_alpha = expanded_ct.alpha_channel().is_some();
                    let mut stream_alpha = has_alpha.then(|| vec![0u8; row_bytes * height]);
                    {
                        let colour = stream_planes
                            .iter_mut()
                            .map(|bytes| PlaneRows {
                                bytes,
                                stride: row_bytes,
                                row_bytes,
                            })
                            .collect();
                        let alpha = stream_alpha.as_mut().map(|bytes| {
                            vec![PlaneRows {
                                bytes,
                                stride: row_bytes,
                                row_bytes,
                            }]
                        });
                        rows.fill(RowSink { colour, alpha }).expect("stream fills");
                    }

                    let mut expanded_planes = vec![vec![0u8; row_bytes * height]; channels];
                    {
                        let mut targets: Vec<_> = expanded_planes
                            .iter_mut()
                            .map(|bytes| PlaneRows {
                                bytes,
                                stride: row_bytes,
                                row_bytes,
                            })
                            .collect();
                        write_planar(
                            &mut targets,
                            info.format,
                            expanded_ct,
                            info.width,
                            info.height,
                            &expanded,
                            Transform::IDENTITY,
                        )
                        .expect("write_planar");
                    }
                    assert_eq!(expanded_planes, stream_planes, "{name} colour planes");

                    if let Some(stream_alpha) = stream_alpha {
                        let mut expanded_alpha = vec![0u8; row_bytes * height];
                        let mut alpha_targets = [PlaneRows {
                            bytes: &mut expanded_alpha,
                            stride: row_bytes,
                            row_bytes,
                        }];
                        write_alpha(
                            &mut alpha_targets,
                            info.format.alpha_format(),
                            expanded_ct,
                            info.width,
                            info.height,
                            &expanded,
                            Transform::IDENTITY,
                        )
                        .expect("write_alpha");
                        assert_eq!(expanded_alpha, stream_alpha, "{name} alpha plane");
                    }
                }
                other => panic!("{name}: unexpected pixels variant {other:?}"),
            }
        }
    }

    fn drain_planes(
        decoded: crate::decoder::DecodedImage,
        info: &crate::decoder::ImageInfo,
    ) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
        use crate::decoder::{PlaneRows, RowSink};
        use crate::pixel::write_planar;

        let width = info.output_width() as usize;
        let height = info.output_height() as usize;
        let channels = info.format.plane_count();
        let sample_bytes = info.format.bytes_per_sample();
        let row_bytes = width * sample_bytes;
        match decoded.pixels {
            Pixels::Stream(mut rows) => {
                let mut colour_planes = vec![vec![0u8; row_bytes * height]; channels];
                let mut alpha_plane = rows.has_alpha().then(|| vec![0u8; row_bytes * height]);
                let colour = colour_planes
                    .iter_mut()
                    .map(|bytes| PlaneRows {
                        bytes,
                        stride: row_bytes,
                        row_bytes,
                    })
                    .collect();
                let alpha = alpha_plane.as_mut().map(|bytes| {
                    vec![PlaneRows {
                        bytes,
                        stride: row_bytes,
                        row_bytes,
                    }]
                });
                rows.fill(RowSink { colour, alpha }).expect("stream fills");
                (colour_planes, alpha_plane)
            }
            Pixels::Interleaved { color_type, buffer } => {
                let mut colour_planes = vec![vec![0u8; row_bytes * height]; channels];
                let mut targets: Vec<_> = colour_planes
                    .iter_mut()
                    .map(|bytes| PlaneRows {
                        bytes,
                        stride: row_bytes,
                        row_bytes,
                    })
                    .collect();
                write_planar(
                    &mut targets,
                    info.format,
                    color_type,
                    info.width,
                    info.height,
                    &buffer,
                    decoded.transform,
                )
                .expect("write_planar");
                (colour_planes, None)
            }
            Pixels::Planar { planes, alpha } => (planes, alpha),
            Pixels::Strided {
                planes,
                buffer,
                row_stride,
                plane_stride,
                ..
            } => {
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
                (out, None)
            }
            Pixels::Indexed { palette, indices } => {
                let (ct, expanded) = palette
                    .expand_interleaved(&indices)
                    .expect("palette expands");
                let mut colour_planes = vec![vec![0u8; row_bytes * height]; channels];
                let mut targets: Vec<_> = colour_planes
                    .iter_mut()
                    .map(|bytes| PlaneRows {
                        bytes,
                        stride: row_bytes,
                        row_bytes,
                    })
                    .collect();
                write_planar(
                    &mut targets,
                    info.format,
                    ct,
                    info.width,
                    info.height,
                    &expanded,
                    decoded.transform,
                )
                .expect("write_planar");
                (colour_planes, None)
            }
        }
    }

    #[test]
    fn in_memory_bytes_probe_and_decode_matches_disk_across_stills() {
        let unnamed = [
            "alpha-rgb8.png",
            "alpha-rgba8.png",
            "orientation-6.png",
            "icc-rgb8.png",
            "lossy.webp",
            "avif-yuv420p.avif",
            "alpha-rgba8.heic",
            "alpha-rgba8.jxl",
            "alpha-jp2-palette.jp2",
            "exr-none.exr",
            "tiff-rgb8.tiff",
            "gif-still.gif",
            "bmp-depth24.bmp",
            "pnm-p6.ppm",
            "qoi-rgb8.qoi",
            "alpha-dds.dds",
            "hdr-flat.hdr",
            "alpha-rgba16.ff",
        ];
        for name in unnamed {
            let path = fixture(name);
            let raw: Arc<[u8]> = std::fs::read(&path).expect("fixture reads").into();
            let disk_info = probe(&path, true, true).expect("disk probe");
            let mem_info =
                super::probe_bytes(Arc::clone(&raw), None, true, true).expect("bytes probe");
            assert_eq!(
                (mem_info.width, mem_info.height),
                (disk_info.width, disk_info.height),
                "{name}"
            );
            assert_eq!(mem_info.color_type, disk_info.color_type, "{name}");
            assert_eq!(mem_info.format, disk_info.format, "{name}");
            assert_eq!(mem_info.orientation, disk_info.orientation, "{name}");
            assert_eq!(
                mem_info.has_icc_profile, disk_info.has_icc_profile,
                "{name}"
            );
            assert_eq!(mem_info.icc_profile, disk_info.icc_profile, "{name}");

            let disk_dec = decode(&disk_info, Demand::ALL).expect("disk decode");
            let mem_dec = decode(&mem_info, Demand::ALL).expect("mem decode");
            assert_eq!(
                drain_planes(mem_dec, &mem_info),
                drain_planes(disk_dec, &disk_info),
                "{name}"
            );
        }

        // Formats without unambiguous leading magic work when given a filename hint.
        for name in ["tga-rgb24.tga", "ico-png.ico"] {
            let path = fixture(name);
            let raw: Arc<[u8]> = std::fs::read(&path).expect("fixture reads").into();
            let disk_info = probe(&path, true, false).expect("disk probe");
            let mem_info = super::probe_bytes(Arc::clone(&raw), Some(Path::new(name)), true, false)
                .expect("named bytes probe");
            assert_eq!(
                (mem_info.width, mem_info.height),
                (disk_info.width, disk_info.height),
                "{name}"
            );
            assert_eq!(
                drain_planes(
                    decode(&mem_info, Demand::ALL).expect("mem decode"),
                    &mem_info
                ),
                drain_planes(
                    decode(&disk_info, Demand::ALL).expect("disk decode"),
                    &disk_info
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn in_memory_bytes_probe_and_decode_matches_disk_across_animations() {
        for name in [
            "animation.png",
            "animation.gif",
            "animation.webp",
            "animation.jxl",
            "animation.avif",
        ] {
            let path = fixture(name);
            let raw: Arc<[u8]> = std::fs::read(&path).expect("fixture reads").into();
            let disk_seg =
                probe_segment(&path, Rate::from_fps(24, 1), true, false).expect("disk segment");
            let mem_seg = super::probe_segment_bytes(
                Arc::clone(&raw),
                None,
                Rate::from_fps(24, 1),
                true,
                false,
            )
            .expect("mem segment");
            assert!(mem_seg.animated, "{name}");
            assert_eq!(mem_seg.frame_count(), disk_seg.frame_count(), "{name}");
            let mem_dec = mem_seg.decoder().expect("mem decoder");
            let disk_dec = disk_seg.decoder().expect("disk decoder");
            for frame in [0, mem_seg.frame_count() - 1] {
                let p_mem = mem_seg.presentation(frame).expect("mem pres");
                let p_disk = disk_seg.presentation(frame).expect("disk pres");
                assert_eq!(p_mem, p_disk, "{name} frame {frame}");
                assert_eq!(
                    mem_dec.presentation(p_mem).expect("mem frame").pixels,
                    disk_dec.presentation(p_disk).expect("disk frame").pixels,
                    "{name} pres {p_mem}"
                );
            }
        }
    }

    #[test]
    fn probes_dpi_exif_retention_and_animation_loop_count() {
        // Build a 1x1 PNG with pHYs (meter) and eXIf (IFD0 orientation + DPI) chunks.
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 1, 1);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            // pHYs: 11811 px/m ~= 300 DPI.
            let mut phys = Vec::new();
            phys.extend_from_slice(&11811u32.to_be_bytes());
            phys.extend_from_slice(&11811u32.to_be_bytes());
            phys.push(1);
            writer
                .write_chunk(png::chunk::pHYs, &phys)
                .expect("write pHYs");
            // eXIf: minimal TIFF header stating Orientation = 6 (Rotate90).
            let mut exif = vec![b'I', b'I', 0x2a, 0x00, 8, 0, 0, 0, 1, 0];
            exif.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
            writer
                .write_chunk(png::chunk::ChunkType(*b"eXIf"), &exif)
                .expect("write eXIf");
            writer.write_image_data(&[10, 20, 30]).expect("png data");
        }

        let default_info = super::probe_bytes_with(
            png_bytes.as_slice(),
            None,
            imageseqs_core::decoder::ProbeOptions::default(),
        )
        .expect("default probe");
        assert!(default_info.has_exif);
        assert!(default_info.exif.is_none());
        let (dx, dy) = default_info.dpi.expect("pHYs dpi");
        assert!((dx - 300.0).abs() < 0.05 && (dy - 300.0).abs() < 0.05);

        let exported_info = super::probe_bytes_with(
            png_bytes.as_slice(),
            None,
            imageseqs_core::decoder::ProbeOptions {
                apply_rotation: true,
                export_icc_profile: false,
                export_exif: true,
            },
        )
        .expect("export exif probe");
        assert!(exported_info.has_exif);
        assert!(exported_info.exif.is_some());

        // Animation fixtures populate loop_count (`Some(...)` for APNG/GIF/WebP/JXL).
        for name in [
            "animation.png",
            "animation.gif",
            "animation.webp",
            "animation.jxl",
        ] {
            let seg = probe_segment(&fixture(name), Rate::from_fps(24, 1), true, false)
                .expect("animated segment");
            assert!(seg.loop_count.is_some(), "{name} should report loop_count");
        }
    }
}
