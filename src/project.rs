//! Shared project layout for the fast index and the semantic worker. Package
//! names and version constraints are always checked by the compiler library.
use landmark_frontend::{config::PackageManifest, resolver::uri_to_namespace_id};
use std::path::{Path, PathBuf};

/// Identify the library that owns this file, independently of the SDK used
/// by applications. A checkout can have any directory name and may be opened
/// through a symlink. Keep the editor's spelling for unsaved import overlays.
pub fn standard_root<'a>(file: &'a Path, installed: Option<&Path>) -> Option<&'a Path> {
    for dir in file.parent()?.ancestors() {
        // A regular package may itself contain modules called std and core.
        if Some(dir) != installed && dir.join("config.json").is_file() {
            break;
        }
        if Some(dir) == installed
            || (dir.join("std.lmk").is_file() && dir.join("lmk/core.lmk").is_file())
        {
            // A new document may exist only in the editor. Check its parent
            // in that case, but never grant a symlink out of the tree a
            // reserved namespace.
            let target = match file.canonicalize() {
                Ok(path) => path,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    file.parent()?.canonicalize().ok()?
                }
                _ => return None,
            };
            return target.starts_with(dir.canonicalize().ok()?).then_some(dir);
        }
    }
    None
}

/// Use the same module spelling as a compiler import, including case folding.
pub fn namespace(package: &str, relative: &Path) -> String {
    let module = relative
        .with_extension("")
        .to_string_lossy()
        .replace('\\', "/");
    format!("{package}::{}", uri_to_namespace_id(&module).to_lowercase())
}

/// A test suite shares its package's src tree, dependency graph and
/// prelude. Opening only a subfolder must preserve those same settings.
pub fn source_root(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    for root in path.parent()?.ancestors() {
        if root.join("config.json").is_file() {
            let src = root.join("src");
            if path.starts_with(&src) || path.starts_with(root.join("tests")) {
                return Some(src);
            }
            break;
        }
    }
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
        .map(Path::to_owned)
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
