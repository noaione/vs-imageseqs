pub mod animation;
pub mod decoder;
pub mod formats;

pub use decoder::{decode, probe, probe_segment, probe_segments};
pub use gambaran_dasar as core;

pub(crate) use gambaran_dasar::{color, error, exif, layout, pixel};

#[cfg(test)]
pub(crate) fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crate sits under crates/")
        .parent()
        .expect("crates sits under workspace root")
        .join("tests")
        .join("fixtures")
        .join(name)
}
