//! Open buffers override disk snapshots until didClose. Only explicit local
//! imports and the SDK prelude are loaded here. Never scan the workspace or
//! execute a project's build hooks while servicing an editor request.
use crate::uri::FileUri;
use crate::{
    analysis::{Analysis, Import},
    diagnostics::issue,
    project,
    text::Text,
};
use lsp_types::{Diagnostic, TextDocumentContentChangeEvent, Uri as Url};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

pub struct Buffer {
    pub text: Text,
    pub version: i32,
}

#[derive(Default)]
pub struct Workspace {
    pub open: HashMap<Url, Buffer>,
    pub index: HashMap<Url, Analysis>,
    pub prelude: Vec<Url>,
    pub links: HashMap<Url, Vec<(Option<String>, Url)>>,
    pub roots: Vec<PathBuf>,
    pub sdk: Option<PathBuf>,
    pub lib: Option<PathBuf>,
    pub semantic: crate::check::Report,
}

fn read_file(path: &Path) -> Option<Text> {
    let meta = path.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(Text::new(fs::read_to_string(path).ok()?))
}

impl Workspace {
    pub fn new(roots: Vec<PathBuf>, sdk: Option<PathBuf>) -> Self {
        let lib = sdk.as_ref().and_then(|s| s.parent()).map(|p| p.join("lib"));
        let mut ws = Self {
            lib,
            roots,
            sdk,
            ..Self::default()
        };
        if let Some(path) = ws.sdk.as_ref().map(|s| s.join("std.lmk")) {
            if let Some(text) = read_file(&path) {
                let entry = Analysis::dependency(&text, "std::std");
                for import in &entry.imports {
                    if let Some(file) = ws.resolve(&path, import, path.parent()) {
                        if ws.load(&file) {
                            ws.prelude.push(file);
                        }
                    }
                }
            }
        }
        ws
    }

    /// Resolve the namespace once per snapshot. The parser, import links and
    /// completion candidates must agree even if a different SDK is installed.
    fn index_file(&self, path: &Path, text: &Text, open: bool) -> Analysis {
        let standard = project::standard_root(path, self.sdk.as_deref());
        let namespace = standard
            .and_then(|root| path.strip_prefix(root).ok())
            .map(|relative| project::namespace("std", relative))
            .unwrap_or_else(|| "editor".into());
        let mut index = if open {
            Analysis::new(text, &namespace)
        } else {
            Analysis::dependency(text, &namespace)
        };
        index.standard_root = standard.map(Path::to_owned);
        index
    }

    pub(crate) fn resolve(
        &self,
        doc: &Path,
        import: &Import,
        standard: Option<&Path>,
    ) -> Option<Url> {
        let name = &import.path;
        if name == "self:main"
            || name
                .split_once(':')
                .is_some_and(|(_, p)| p.split('/').any(|s| matches!(s, "" | "." | "..")))
        {
            return None;
        }
        let package;
        let (base, relative, root) = if let Some(module) = name.strip_prefix("std:") {
            let sdk = standard.or(self.sdk.as_deref())?;
            (sdk, module, sdk)
        } else {
            let src = standard.or_else(|| project::source_root(doc, &self.roots))?;
            if let Some(module) = name.strip_prefix("self:") {
                (src, module, src)
            } else if let Some((dependency, module)) = name.split_once(':') {
                let m = crate::project::manifest(src).ok()?;
                let resolved = m
                    .resolve(&self.lib.as_ref()?.to_string_lossy(), dependency)
                    .ok()?;
                package = PathBuf::from(resolved.root).join("src");
                (&package as &Path, module, &package as &Path)
            } else {
                (doc.parent()?, name.as_str(), src)
            }
        };
        if relative.is_empty()
            || relative.contains(['\0', '\\', ':'])
            || Path::new(relative).is_absolute()
        {
            return None;
        }
        let path = base.join(format!("{relative}.lmk"));
        let uri = Url::from_file_path(&path).ok()?;
        let normalized = uri.to_file_path().ok()?;
        if !normalized.starts_with(root) {
            return None;
        }
        if !self.open.contains_key(&uri) && !crate::project::inside(&normalized, root) {
            return None;
        }
        Some(uri)
    }

    fn load(&mut self, uri: &Url) -> bool {
        if self.index.contains_key(uri) || self.open.contains_key(uri) {
            return true;
        }
        let Ok(path) = uri.to_file_path() else {
            return false;
        };
        let Some(text) = read_file(&path) else {
            return false;
        };
        let analysis = self.index_file(&path, &text, false);
        self.index.insert(uri.clone(), analysis);
        true
    }

    pub fn change(
        &mut self,
        uri: &Url,
        version: i32,
        changes: Vec<TextDocumentContentChangeEvent>,
    ) -> bool {
        let Some(buffer) = self.open.get_mut(uri) else {
            return false;
        };
        if version <= buffer.version {
            return false;
        }
        let Some(next) = buffer.text.edited(changes) else {
            return false;
        };
        buffer.text = next;
        buffer.version = version;
        true
    }

    pub fn analyze(&mut self, uri: &Url) -> Option<(i32, Vec<Diagnostic>)> {
        let buffer = self.open.get(uri)?;
        let version = buffer.version;
        let path = uri.to_file_path().unwrap_or_default();
        let index = self.index_file(&path, &buffer.text, true);
        self.index.insert(uri.clone(), index);
        let diagnostics = self.relink(uri);
        Some((version, diagnostics))
    }

    pub fn relink(&mut self, uri: &Url) -> Vec<Diagnostic> {
        let path = uri.to_file_path().unwrap_or_default();
        let Some(index) = self.index.get(uri) else {
            return vec![];
        };
        let mut diagnostics = index.diagnostics.clone();
        let mut links = vec![];
        for import in &index.imports {
            if let Some(file) = self.resolve(&path, import, index.standard_root.as_deref()) {
                links.push((import.alias.clone(), file));
            } else if (import.path.starts_with("std:")
                && (index.standard_root.is_some() || self.sdk.is_some()))
                || ((import.path.starts_with("self:") || !import.path.contains(':'))
                    && self.roots.iter().any(|r| path.starts_with(r)))
            {
                diagnostics.push(issue(
                    import.range,
                    "LSP-IMPORT",
                    format!("Cannot resolve module '{}'", import.path),
                ));
            }
        }
        for (_, target) in &links {
            self.load(target);
        }
        self.links.insert(uri.clone(), links);
        self.prune();

        let inferred = self.infer(uri, &mut diagnostics);
        self.index.get_mut(uri).unwrap().inferred = inferred;
        diagnostics
    }

    fn prune(&mut self) {
        let used: HashSet<_> = self
            .prelude
            .iter()
            .chain(self.links.values().flatten().map(|(_, u)| u))
            .collect();
        self.index
            .retain(|uri, _| self.open.contains_key(uri) || used.contains(uri));
    }

    pub fn close(&mut self, uri: &Url) {
        self.open.remove(uri);
        self.index.remove(uri);
        self.links.remove(uri);
        self.prune();
        if self.prelude.contains(uri) || self.links.values().flatten().any(|(_, u)| u == uri) {
            self.load(uri);
        }
    }

    pub fn invalidate(&mut self, uri: &Url) {
        if !self.open.contains_key(uri) && self.index.remove(uri).is_some() {
            self.load(uri);
        }
    }
}
