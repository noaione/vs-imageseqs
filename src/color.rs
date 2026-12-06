/// The colour description a container states about its own samples.
///
/// The four fields are the H.273 code points as the file stores them. They are
/// kept as the codes the file has because not every code has a downstream
/// property and "the file states it or the property is not written" is the rule
/// this type exists for; see `docs/improvements/08-color-metadata.md`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cicp {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub full_range: bool,
}

/// The code every family of these enums uses for "unspecified".
///
/// It is a statement, but not a description, so it leaves a property unset
/// exactly like a file that states nothing at all.
pub const UNSPECIFIED: u8 = 2;

/// Where chroma samples sit relative to the luma grid.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChromaLocation {
    /// Horizontally co-sited with even luma columns, vertically centered.
    Left,
    /// Centered between luma samples on both axes.
    Center,
    /// Co-sited with even luma samples on both axes.
    TopLeft,
    /// Horizontally centered, vertically co-sited with even luma rows.
    Top,
    /// Horizontally co-sited, vertically aligned to the bottom row.
    BottomLeft,
    /// Horizontally centered, vertically aligned to the bottom row.
    Bottom,
}

/// The [`ChromaLocation`] a chroma sample position states, from the two bit
/// field of an AV1 coding record.
///
/// The field names three things: unknown, the chroma samples vertically between
/// the luma samples and co-sited with them horizontally, and the samples
/// co-sited both ways. The first is not a position, so it leaves the location
/// unset.
#[must_use]
pub const fn chroma_location(position: u8) -> Option<ChromaLocation> {
    match position {
        1 => Some(ChromaLocation::Left),
        2 => Some(ChromaLocation::TopLeft),
        _ => None,
    }
}

/// Which source picture a frame was built from.
///
/// `file` is the path's position in the `files` list the clip was created
/// from, and `animation` is the picture's position within that file, which is
/// only meaningful for an animated one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceIndices {
    pub file: usize,
    pub animation: Option<usize>,
}
