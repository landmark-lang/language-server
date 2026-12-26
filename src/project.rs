//! Shared project layout for the fast index and the semantic worker. Package
//! names and version constraints are always checked by the compiler library.
use landmark_frontend::config::PackageManifest;
use std::path::{Path, PathBuf};

pub fn source_root<'a>(path: &'a Path, roots: &'a [PathBuf]) -> Option<&'a Path> {
    let workspace = roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|p| p.components().count());
    path.ancestors()
        .find(|p| {
            p.file_name().is_some_and(|s| s == "src") && workspace.is_none_or(|r| p.starts_with(r))
        })
        .or_else(|| workspace.map(PathBuf::as_path))
        .or_else(|| path.parent())
}

pub fn manifest(src: &Path) -> Result<PackageManifest, String> {
    let root = src.parent().filter(|_| src.ends_with("src")).unwrap_or(src);
    if root.join("config.json").is_file() {
        let m = PackageManifest::read_from(&root.to_string_lossy())?;
        m.validate()?;
        return Ok(m);
    }
    Ok(PackageManifest {
        name: "editor".into(),
        ..Default::default()
    })
}

/// Only resolve regular files underneath their authorized source tree.
/// Validate lexical traversal before considering an unsaved overlay too.
pub fn inside(path: &Path, root: &Path) -> bool {
    path.canonicalize().is_ok_and(|file| {
        file.is_file() && root.canonicalize().is_ok_and(|dir| file.starts_with(dir))
    })
}
