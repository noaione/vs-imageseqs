mod animation;
mod clip;
mod convert;
mod decoder;
mod error;
mod formats;
mod prefetch;
mod source;
mod vs_color;
mod writer;

pub(crate) use imageseqs_core::{color, exif, layout, pixel};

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
