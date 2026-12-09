pub mod clean;
mod entries;
pub mod scan;
pub fn display_path<S: serde::Serializer>(
    path: &std::path::Path,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}
#[cfg(windows)]
pub mod volume;
