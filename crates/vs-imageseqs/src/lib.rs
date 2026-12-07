mod clip;
mod convert;
mod error;
mod prefetch;
mod source;
mod vs_color;
mod writer;

#[cfg(test)]
pub(crate) use gambaran_dasar::layout;
pub(crate) use gambaran_dasar::{animation, color, pixel};
pub(crate) use gambaran_kerangka::decoder;

use source::{Read, ReadAlpha};
use writer::PNGWrite;

vapoursynth4_rs::declare_plugin!(
    c"xyz.n4o.imgseqs",
    c"imgseqs",
    c"Rust-based image sequence reader",
    (0, 4), // Version
    vapoursynth4_rs::VAPOURSYNTH_API_VERSION,
    0,
    (Read, None),
    (ReadAlpha, None),
    (PNGWrite, None)
);
