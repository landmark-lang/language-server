//! LSP URIs retain their original wire spelling. File operations use the URL
//! crate to handle percent escapes, Unicode paths and native drive letters.
use lsp_types::Uri;
use std::path::{Path, PathBuf};

pub trait FileUri: Sized {
    fn from_file_path(path: impl AsRef<Path>) -> Result<Self, ()>;
    fn to_file_path(&self) -> Result<PathBuf, ()>;
}
impl FileUri for Uri {
    fn from_file_path(path: impl AsRef<Path>) -> Result<Self, ()> {
        url::Url::from_file_path(path)?
            .as_str()
            .parse()
            .map_err(|_| ())
    }
    fn to_file_path(&self) -> Result<PathBuf, ()> {
        url::Url::parse(self.as_str())
            .map_err(|_| ())?
            .to_file_path()
    }
}
