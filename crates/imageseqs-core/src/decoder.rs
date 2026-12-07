use std::{
    fs::File,
    io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::{
    color::{ChromaLocation, Cicp},
    error::{ImgSeqError, Result},
    identify::Format,
    layout::{ColorType, Orientation, SourceColorType},
    pixel::{Palette, PixelFormat, Transform},
};

/// What one decode has to produce.
///
/// A call that hands out only the colour clip never asks for the alpha plane,
/// and an avif alpha item is a coded item of its own: skipping it is a whole
/// decoder that is not created. The demand belongs to the call rather than to
/// whichever clip asks for a frame first, because one decode serves every clip
/// of it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Demand {
    /// Whether the alpha plane is needed.
    pub alpha: bool,
    /// Whether CMYK/CMYKA sources should be returned raw rather than converted to RGB.
    pub preserve_cmyk: bool,
    /// Whether indexed palette sources should be returned as [`Pixels::Indexed`]
    /// rather than expanded to RGB/RGBA.
    pub preserve_palette: bool,
}

impl Demand {
    /// Everything a decode can produce in VapourSynth-compatible formats (with alpha).
    pub const ALL: Self = Self {
        alpha: true,
        preserve_cmyk: false,
        preserve_palette: false,
    };
    /// The colour planes alone, for a call that hands out no alpha clip.
    pub const COLOR: Self = Self {
        alpha: false,
        preserve_cmyk: false,
        preserve_palette: false,
    };
    /// Raw decoded representation including alpha, CMYK, and indexed palettes.
    pub const RAW: Self = Self {
        alpha: true,
        preserve_cmyk: true,
        preserve_palette: true,
    };
}

/// Where an image or animation is read from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// A file on disk.
    Path(PathBuf),
    /// An in-memory byte buffer, optionally carrying a path/filename hint for
    /// extension routing and diagnostics.
    Bytes {
        name: Option<PathBuf>,
        data: Arc<[u8]>,
    },
}

impl Source {
    /// Constructs a path source.
    #[must_use]
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self::Path(path.into())
    }

    /// Constructs an unnamed in-memory byte source.
    #[must_use]
    pub fn from_bytes(data: impl Into<Arc<[u8]>>) -> Self {
        Self::Bytes {
            name: None,
            data: data.into(),
        }
    }

    /// Constructs an in-memory byte source carrying a filename hint.
    #[must_use]
    pub fn from_bytes_named(name: impl Into<PathBuf>, data: impl Into<Arc<[u8]>>) -> Self {
        Self::Bytes {
            name: Some(name.into()),
            data: data.into(),
        }
    }

    /// Underlying path or filename hint, if any.
    #[must_use]
    pub fn as_path(&self) -> Option<&Path> {
        match self {
            Self::Path(path) => Some(path),
            Self::Bytes { name, .. } => name.as_deref(),
        }
    }

    /// Label used in diagnostics (`<memory>` for unnamed byte sources).
    #[must_use]
    pub fn label_path(&self) -> &Path {
        self.as_path().unwrap_or_else(|| Path::new("<memory>"))
    }

    /// Returns the borrowed byte slice when this is an in-memory source.
    #[must_use]
    pub fn bytes(&self) -> Option<&Arc<[u8]>> {
        match self {
            Self::Path(_) => None,
            Self::Bytes { data, .. } => Some(data),
        }
    }

    /// Reads the entire source into a shared byte slice without copying when
    /// already in memory.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when a file source cannot be read.
    pub fn read_all(&self) -> Result<Arc<[u8]>> {
        match self {
            Self::Path(path) => std::fs::read(path)
                .map(Arc::from)
                .map_err(|error| image_error("open", path, error)),
            Self::Bytes { data, .. } => Ok(Arc::clone(data)),
        }
    }

    /// Opens a buffered, seekable reader positioned at the start of the source.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when a file source cannot be opened.
    pub fn open_reader(&self) -> Result<InputReader> {
        match self {
            Self::Path(path) => {
                let file = File::open(path).map_err(|error| image_error("open", path, error))?;
                Ok(InputReader::File(BufReader::new(file)))
            }
            Self::Bytes { data, .. } => Ok(InputReader::Bytes(Cursor::new(Arc::clone(data)))),
        }
    }
}

impl From<PathBuf> for Source {
    fn from(path: PathBuf) -> Self {
        Self::Path(path)
    }
}

impl From<&Path> for Source {
    fn from(path: &Path) -> Self {
        Self::Path(path.to_path_buf())
    }
}

/// Options controlling what metadata probing computes and retains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeOptions {
    /// Whether orientation tags adjust [`ImageInfo::transform`].
    pub apply_rotation: bool,
    /// Whether embedded ICC profile bytes are retained on [`ImageInfo::icc_profile`].
    pub export_icc_profile: bool,
    /// Whether raw EXIF bytes are retained on [`ImageInfo::exif`].
    pub export_exif: bool,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            apply_rotation: true,
            export_icc_profile: false,
            export_exif: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImageInfo {
    pub source: Source,
    pub width: u32,
    pub height: u32,
    pub color_type: ColorType,
    pub original_color_type: SourceColorType,
    pub has_icc_profile: bool,
    /// The source's embedded ICC profile, when it has one.
    pub icc_profile: Option<Arc<[u8]>>,
    /// Horizontal and vertical resolution in dots per inch, when the container states one.
    pub dpi: Option<(f64, f64)>,
    /// Whether the container carries raw EXIF bytes.
    pub has_exif: bool,
    /// Raw EXIF bytes (typically TIFF IFD payload) when `export_exif` was requested.
    pub exif: Option<Arc<[u8]>>,
    /// The colour description the container states about its own samples, which
    /// is `None` for a file that states none and for one whose codes name no
    /// property; see [`Cicp`].
    pub cicp: Option<Cicp>,
    /// The position of the chroma samples the file states, which is written as
    /// `_ChromaLocation` for a subsampled frame and is `None` for a file that
    /// names no position; see [`crate::color::chroma_location`].
    pub chroma_location: Option<ChromaLocation>,
    /// The exif orientation the file states, which is reported as a property
    /// whatever the caller asked for.
    pub orientation: Orientation,
    /// The rearrangement the pixels are written with, which is the identity
    /// when the file states no orientation or the caller turned rotation off.
    pub transform: Transform,
    pub format: PixelFormat,
    /// The container [`crate::identify::route`] named for this file, kept so
    /// that the timeline decision and the decode reuse it instead of reading the
    /// head again. It is `None` for an `ImageInfo` that no probe built.
    pub route: Option<Format>,
    /// The subimage the probe selected, in whatever namespace the format uses
    /// for one -- an icon's directory index, say. Kept for the same reason as
    /// [`Self::route`]: a decode of this `ImageInfo` reads the subimage the
    /// probe described rather than scoring the container again. It is `None`
    /// for an `ImageInfo` that no probe built, which selects one itself.
    pub subimage: Option<usize>,
}

impl ImageInfo {
    /// Underlying path or optional filename hint of the source.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.source.as_path()
    }

    /// Path label used in error messages (`<memory>` for unnamed byte sources).
    #[must_use]
    pub fn label_path(&self) -> &Path {
        self.source.label_path()
    }

    /// Width this image is handed out as, which is its height for an
    /// orientation that transposes the picture.
    #[must_use]
    pub const fn output_width(&self) -> u32 {
        orientation_size(self.transform, self.width, self.height).0
    }

    /// Height this image is handed out as.
    #[must_use]
    pub const fn output_height(&self) -> u32 {
        orientation_size(self.transform, self.width, self.height).1
    }
}

#[derive(Clone, Debug, Default)]
pub struct DecodeTimings {
    pub open: Duration,
    pub metadata: Duration,
    pub buffer: Duration,
    pub read: Duration,
}

/// One plane of a frame a streaming decode writes into.
///
/// The rows are written at `stride` rather than into a buffer of their own,
/// which is what makes a streaming decode one pass over the picture: the bytes
/// the decoder produces are the bytes the frame holds.
#[derive(Debug)]
pub struct PlaneRows<'a> {
    /// The whole plane, any row padding included.
    pub bytes: &'a mut [u8],
    /// Bytes between the starts of two rows.
    pub stride: usize,
    /// Bytes of each row that are written.
    pub row_bytes: usize,
}

impl PlaneRows<'_> {
    /// The rows this plane holds.
    ///
    /// A plane with no columns is handed over as no bytes at all, and the
    /// stride reported for it is zero, so the two cannot be divided: the chroma
    /// plane of a frame narrower than the chroma step is exactly that, and it
    /// has nothing to write rather than a length to derive.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.bytes.len().checked_div(self.stride).unwrap_or(0)
    }

    /// The writable bytes of one active row.
    ///
    /// # Panics
    ///
    /// Panics when `row` is outside the plane, which a decoder that walked its
    /// own height cannot ask for.
    #[must_use]
    pub fn row(&mut self, row: usize) -> &mut [u8] {
        let start = row * self.stride;
        &mut self.bytes[start..start + self.row_bytes]
    }
}

/// The frames one streaming decode fills.
///
/// A colour frame is one plane for a gray format and three for an rgb one, in
/// planar order, and `alpha` is the gray frame of the alpha clip when the call
/// hands one out.
pub struct RowSink<'a> {
    /// Planes of the colour clip's frame, in the order the frame indexes them.
    pub colour: Vec<PlaneRows<'a>>,
    /// Planes of the alpha clip's frame, for a call that hands one out.
    pub alpha: Option<Vec<PlaneRows<'a>>>,
}

impl RowSink<'_> {
    /// Writes one interleaved eight bit three channel row into three planes.
    ///
    /// Answers `None` when the sink does not hold three colour planes, which a
    /// caller reports its own way.
    pub fn place_rgb8(&mut self, source: &[u8], row: usize) -> Option<()> {
        let (red, rest) = self.colour.split_first_mut()?;
        let (green, rest) = rest.split_first_mut()?;
        let (blue, _) = rest.split_first_mut()?;
        let planes = red
            .row(row)
            .iter_mut()
            .zip(green.row(row).iter_mut())
            .zip(blue.row(row).iter_mut());
        for (pixel, ((red_byte, green_byte), blue_byte)) in
            source.as_chunks::<3>().0.iter().zip(planes)
        {
            *red_byte = pixel[0];
            *green_byte = pixel[1];
            *blue_byte = pixel[2];
        }
        Some(())
    }

    /// As [`Self::place_rgb8`], for a source whose fourth sample is alpha.
    ///
    /// Answers `None` when the sink does not hold three colour planes, which a
    /// caller reports its own way.
    pub fn place_rgba8(&mut self, source: &[u8], row: usize) -> Option<()> {
        let (red, rest) = self.colour.split_first_mut()?;
        let (green, rest) = rest.split_first_mut()?;
        let (blue, _) = rest.split_first_mut()?;
        let alpha = self.alpha.as_mut().and_then(|planes| planes.first_mut());
        let red_row = red.row(row);
        let green_row = green.row(row);
        let blue_row = blue.row(row);
        let alpha_row = alpha.map(|plane| plane.row(row));
        let pixels = source.as_chunks::<4>().0.iter();
        match alpha_row {
            Some(alpha_row) => {
                for ((((red_byte, green_byte), blue_byte), alpha_byte), pixel) in red_row
                    .iter_mut()
                    .zip(green_row)
                    .zip(blue_row)
                    .zip(alpha_row)
                    .zip(pixels)
                {
                    *red_byte = pixel[0];
                    *green_byte = pixel[1];
                    *blue_byte = pixel[2];
                    *alpha_byte = pixel[3];
                }
            }
            None => {
                for (((red_byte, green_byte), blue_byte), pixel) in
                    red_row.iter_mut().zip(green_row).zip(blue_row).zip(pixels)
                {
                    *red_byte = pixel[0];
                    *green_byte = pixel[1];
                    *blue_byte = pixel[2];
                }
            }
        }
        Some(())
    }

    /// As [`Self::place_rgb8`], for a source that stores blue first.
    pub fn place_bgr8(&mut self, source: &[u8], row: usize) -> Option<()> {
        let (red, rest) = self.colour.split_first_mut()?;
        let (green, rest) = rest.split_first_mut()?;
        let (blue, _) = rest.split_first_mut()?;
        let planes = red
            .row(row)
            .iter_mut()
            .zip(green.row(row).iter_mut())
            .zip(blue.row(row).iter_mut());
        for (pixel, ((red_byte, green_byte), blue_byte)) in
            source.as_chunks::<3>().0.iter().zip(planes)
        {
            *red_byte = pixel[2];
            *green_byte = pixel[1];
            *blue_byte = pixel[0];
        }
        Some(())
    }

    /// Writes one interleaved sixteen bit four channel row into the three
    /// colour planes and, when the call hands one out, the alpha plane.
    pub fn place_rgba16(&mut self, source: &[u8], row: usize) -> Option<()> {
        self.place_interleaved(source, row, 4, 2)
    }

    /// Writes one interleaved row into the planes a call hands out, reading
    /// the row once.
    ///
    /// `channels` is samples a pixel and `sample_bytes` is one or two; a two
    /// byte sample is read big endian. Channels go to the colour planes first
    /// and then to the alpha planes; a channel the call hands out no plane for
    /// is read and dropped.
    pub fn place_interleaved(
        &mut self,
        source: &[u8],
        row: usize,
        channels: usize,
        sample_bytes: usize,
    ) -> Option<()> {
        if self.colour.is_empty() || !(1..=4).contains(&channels) {
            return None;
        }
        match sample_bytes {
            1 | 2 => {}
            _ => return None,
        }
        let mut targets: [Option<&mut [u8]>; 4] = [None, None, None, None];
        let mut count = 0usize;
        for plane in self.colour.iter_mut() {
            if count == channels {
                break;
            }
            targets[count] = Some(plane.row(row));
            count += 1;
        }
        for plane in self.alpha.iter_mut().flatten() {
            if count == channels {
                break;
            }
            targets[count] = Some(plane.row(row));
            count += 1;
        }
        let mut planes: [&mut [u8]; 4] = [&mut [], &mut [], &mut [], &mut []];
        for (slot, target) in targets.into_iter().enumerate() {
            if let Some(target) = target {
                planes[slot] = target;
            }
        }
        let planes = &mut planes[..count];
        match (channels, sample_bytes) {
            (1, 1) => crate::planar::place8::<1>(source, planes),
            (2, 1) => crate::planar::place8::<2>(source, planes),
            (3, 1) => crate::planar::place8::<3>(source, planes),
            (4, 1) => crate::planar::place8::<4>(source, planes),
            (1, 2) => crate::planar::place16be::<1>(source, planes),
            (2, 2) => crate::planar::place16be::<2>(source, planes),
            (3, 2) => crate::planar::place16be::<3>(source, planes),
            (4, 2) => crate::planar::place16be::<4>(source, planes),
            _ => return None,
        }
        Some(())
    }
}

/// A decode that has not read its picture yet.
///
/// A format answers with one of these when it can hand every decoded row to
/// the frame it belongs in. That is one pass over the picture where a buffered
/// decode is two, because the pixels never exist anywhere but the frame.
pub trait RowStream: Send + Sync + std::fmt::Debug {
    /// Whether the rows this stream writes include an alpha channel.
    fn has_alpha(&self) -> bool;

    /// Reads the picture into `sink`, and answers what the read cost.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when the file cannot be read or decoded.
    fn fill(&mut self, sink: RowSink<'_>) -> Result<DecodeTimings>;

    /// A second reader over the same file.
    fn duplicate(&self) -> Box<dyn RowStream>;
}

/// Pixels of one decoded image, in whichever layout its format decodes to.
#[derive(Debug)]
pub enum Pixels {
    /// One buffer holding every channel of `color_type`, interleaved.
    Interleaved {
        color_type: ColorType,
        buffer: Arc<[u8]>,
    },
    /// One tightly packed buffer per plane of the frame format.
    Planar {
        planes: Vec<Vec<u8>>,
        alpha: Option<Vec<u8>>,
    },
    /// One buffer holding every plane, laid out with `plane_stride` and
    /// `row_stride`.
    Strided {
        planes: usize,
        alpha: bool,
        buffer: Vec<u8>,
        row_stride: usize,
        plane_stride: usize,
    },
    /// A decode that hands each row to the frame it belongs in.
    Stream(Box<dyn RowStream>),
    /// An indexed palette image: one `u8` index per pixel and a [`Palette`]
    /// color lookup table.
    Indexed {
        palette: Palette,
        indices: Arc<[u8]>,
    },
}

impl Clone for Pixels {
    fn clone(&self) -> Self {
        match self {
            Self::Interleaved { color_type, buffer } => Self::Interleaved {
                color_type: *color_type,
                buffer: buffer.clone(),
            },
            Self::Planar { planes, alpha } => Self::Planar {
                planes: planes.clone(),
                alpha: alpha.clone(),
            },
            Self::Strided {
                planes,
                alpha,
                buffer,
                row_stride,
                plane_stride,
            } => Self::Strided {
                planes: *planes,
                alpha: *alpha,
                buffer: buffer.clone(),
                row_stride: *row_stride,
                plane_stride: *plane_stride,
            },
            Self::Stream(stream) => Self::Stream(stream.duplicate()),
            Self::Indexed { palette, indices } => Self::Indexed {
                palette: palette.clone(),
                indices: indices.clone(),
            },
        }
    }
}

impl PartialEq for Pixels {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Interleaved {
                    color_type: left_type,
                    buffer: left_buffer,
                },
                Self::Interleaved {
                    color_type: right_type,
                    buffer: right_buffer,
                },
            ) => left_type == right_type && left_buffer == right_buffer,
            (
                Self::Planar {
                    planes: left_planes,
                    alpha: left_alpha,
                },
                Self::Planar {
                    planes: right_planes,
                    alpha: right_alpha,
                },
            ) => left_planes == right_planes && left_alpha == right_alpha,
            (
                Self::Strided {
                    planes: left_planes,
                    alpha: left_alpha,
                    buffer: left_buffer,
                    row_stride: left_row_stride,
                    plane_stride: left_plane_stride,
                },
                Self::Strided {
                    planes: right_planes,
                    alpha: right_alpha,
                    buffer: right_buffer,
                    row_stride: right_row_stride,
                    plane_stride: right_plane_stride,
                },
            ) => {
                left_planes == right_planes
                    && left_alpha == right_alpha
                    && left_buffer == right_buffer
                    && left_row_stride == right_row_stride
                    && left_plane_stride == right_plane_stride
            }
            (
                Self::Indexed {
                    palette: left_palette,
                    indices: left_indices,
                },
                Self::Indexed {
                    palette: right_palette,
                    indices: right_indices,
                },
            ) => left_palette == right_palette && left_indices == right_indices,
            _ => false,
        }
    }
}

impl Eq for Pixels {}

#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// The format the probe recorded for this image, which is the format of the
    /// frame it is written into.
    pub format: PixelFormat,
    /// How the samples are rearranged as they are written, from the probe.
    pub transform: Transform,
    pub pixels: Pixels,
    pub timings: DecodeTimings,
}

impl DecodedImage {
    /// Width of the frame these pixels are written into, which is the stored
    /// height for an orientation that transposes the picture.
    #[must_use]
    pub const fn output_width(&self) -> u32 {
        orientation_size(self.transform, self.width, self.height).0
    }

    /// Height of the frame these pixels are written into.
    #[must_use]
    pub const fn output_height(&self) -> u32 {
        orientation_size(self.transform, self.width, self.height).1
    }
}

/// Size `width`x`height` is handed out as under `transform`.
#[must_use]
pub const fn orientation_size(transform: Transform, width: u32, height: u32) -> (u32, u32) {
    if transform.transposes() {
        (height, width)
    } else {
        (width, height)
    }
}

/// Builds the error every decoder path reports, so format modules word theirs
/// the same way.
pub fn image_error(action: &str, path: &Path, error: impl std::fmt::Display) -> ImgSeqError {
    ImgSeqError::image(action, path, error)
}

/// How much of a file a probe may read.
pub const PROBE_HEAD_BYTES: u64 = 64 * 1024;

/// Reads the beginning of a file, which is all a probe needs.
///
/// # Errors
///
/// Returns [`ImgSeqError`] when the file cannot be opened or read.
#[cfg(any(test, feature = "test-counters"))]
pub fn image_head(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|error| image_error("open", path, error))?;
    let mut data = Vec::new();
    file.take(PROBE_HEAD_BYTES)
        .read_to_end(&mut data)
        .map_err(|error| image_error("open", path, error))?;
    Ok(data)
}

/// Buffered, seekable reader backed by either a disk file or shared bytes.
#[derive(Debug)]
pub enum InputReader {
    File(BufReader<File>),
    Bytes(Cursor<Arc<[u8]>>),
}

impl InputReader {
    /// Total byte length of the backing file or in-memory slice.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if querying file metadata fails.
    pub fn stream_len(&mut self) -> std::io::Result<u64> {
        match self {
            Self::File(reader) => reader.get_ref().metadata().map(|meta| meta.len()),
            Self::Bytes(cursor) => Ok(cursor.get_ref().len() as u64),
        }
    }
}

impl Read for InputReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::File(reader) => reader.read(buf),
            Self::Bytes(cursor) => cursor.read(buf),
        }
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        match self {
            Self::File(reader) => reader.read_exact(buf),
            Self::Bytes(cursor) => cursor.read_exact(buf),
        }
    }
}

impl Seek for InputReader {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match self {
            Self::File(reader) => reader.seek(pos),
            Self::Bytes(cursor) => cursor.seek(pos),
        }
    }
}

impl BufRead for InputReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self {
            Self::File(reader) => reader.fill_buf(),
            Self::Bytes(cursor) => cursor.fill_buf(),
        }
    }

    fn consume(&mut self, amt: usize) {
        match self {
            Self::File(reader) => reader.consume(amt),
            Self::Bytes(cursor) => cursor.consume(amt),
        }
    }
}

/// One source, opened once, and the leading bytes read from it at most once.
#[derive(Debug)]
pub struct Input {
    source: Source,
    reader: InputReader,
    head: Vec<u8>,
    #[cfg(any(test, feature = "test-counters"))]
    bytes_head_counted: bool,
}

impl Input {
    /// Opens `path` without reading anything.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when the file cannot be opened.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_source(Source::from_path(path))
    }

    /// Opens `source` without reading anything.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when a file source cannot be opened.
    pub fn open_source(source: Source) -> Result<Self> {
        let reader = source.open_reader()?;
        #[cfg(any(test, feature = "test-counters"))]
        if matches!(source, Source::Path(_)) {
            INPUT_OPENS.with(|count| count.set(count.get() + 1));
        }
        Ok(Self {
            source,
            reader,
            head: Vec::new(),
            #[cfg(any(test, feature = "test-counters"))]
            bytes_head_counted: false,
        })
    }

    /// Wraps an in-memory byte slice without any disk I/O.
    #[must_use]
    pub fn from_bytes(name: Option<PathBuf>, data: Arc<[u8]>) -> Self {
        let reader = InputReader::Bytes(Cursor::new(Arc::clone(&data)));
        Self {
            source: Source::Bytes { name, data },
            reader,
            head: Vec::new(),
            #[cfg(any(test, feature = "test-counters"))]
            bytes_head_counted: false,
        }
    }

    /// Underlying source descriptor.
    #[must_use]
    pub const fn source(&self) -> &Source {
        &self.source
    }

    /// The first `want` bytes of the source, read once through the one open this
    /// holds.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when the file cannot be read.
    pub fn head(&mut self, want: usize) -> Result<&[u8]> {
        if let Source::Bytes { data, .. } = &self.source {
            let len = want.min(data.len());
            #[cfg(any(test, feature = "test-counters"))]
            if !self.bytes_head_counted {
                HEAD_READS.with(|count| count.set(count.get() + 1));
                self.bytes_head_counted = true;
            }
            return Ok(&data[..len]);
        }
        if (self.head.len() as u64) < want as u64 {
            #[cfg(any(test, feature = "test-counters"))]
            let first = self.head.is_empty();
            let held = self.head.len();
            let label = self.source.label_path();
            self.reader
                .seek(SeekFrom::Start(held as u64))
                .map_err(|error| image_error("open", label, error))?;
            let mut more = Vec::new();
            self.reader
                .by_ref()
                .take((want - held) as u64)
                .read_to_end(&mut more)
                .map_err(|error| image_error("open", label, error))?;
            self.head.extend_from_slice(&more);
            #[cfg(any(test, feature = "test-counters"))]
            if first {
                HEAD_READS.with(|count| count.set(count.get() + 1));
            }
        }
        Ok(&self.head)
    }

    /// The open this holds, rewound to the front of the source.
    ///
    /// # Errors
    ///
    /// Returns [`ImgSeqError`] when the source cannot be rewound.
    pub fn reader(&mut self) -> Result<&mut InputReader> {
        let label = self.source.label_path();
        self.reader
            .seek(SeekFrom::Start(0))
            .map_err(|error| image_error("open", label, error))?;
        Ok(&mut self.reader)
    }
}

/// How many reads of a file's leading bytes a probe has made on this thread.
#[cfg(any(test, feature = "test-counters"))]
#[must_use]
pub fn head_reads() -> usize {
    HEAD_READS.with(std::cell::Cell::get)
}

#[cfg(any(test, feature = "test-counters"))]
thread_local! {
    static HEAD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Starts [`head_reads`] from zero.
#[cfg(any(test, feature = "test-counters"))]
pub fn reset_head_reads() {
    HEAD_READS.with(|count| count.set(0));
}

/// How many times this thread has opened a file through [`Input`].
#[cfg(any(test, feature = "test-counters"))]
#[must_use]
pub fn input_opens() -> usize {
    INPUT_OPENS.with(std::cell::Cell::get)
}

#[cfg(any(test, feature = "test-counters"))]
thread_local! {
    static INPUT_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Starts [`input_opens`] from zero.
#[cfg(any(test, feature = "test-counters"))]
pub fn reset_input_opens() {
    INPUT_OPENS.with(|count| count.set(0));
}

#[cfg(test)]
mod tests {
    /// A plane narrower than the chroma step holds no rows and reports no
    /// stride, so a writer that divided the two would abort the process.
    #[test]
    fn a_plane_with_no_columns_has_no_rows() {
        let mut empty: [u8; 0] = [];
        let plane = super::PlaneRows {
            bytes: &mut empty,
            stride: 0,
            row_bytes: 0,
        };
        assert_eq!(plane.rows(), 0);

        let mut bytes = [0u8; 8];
        let plane = super::PlaneRows {
            bytes: &mut bytes,
            stride: 4,
            row_bytes: 2,
        };
        assert_eq!(plane.rows(), 2);
    }
}
