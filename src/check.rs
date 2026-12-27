//! Semantic worker protocol and implementation. A job is an immutable set of
//! editor overlays. Each root owns a fresh arena and import table. The worker
//! can be terminated during parsing or staged evaluation without taking down
//! the editor or committing part of an obsolete result.
use crate::uri::FileUri;
use crate::{
    analysis::{end, start, Token, K},
    diagnostics::{convert, issue},
    project,
    text::Text,
    workspace::Workspace,
};
use landmark_frontend::{
    ast::{AstArena, AstNode},
    config::{diagnostic::lowering_errors, CompilerPaths},
    emitter::{self, CheckFacts},
    lexer::Lexer,
    packages,
    parser::Parser,
};
use lsp_types::{Diagnostic, Location, Range, Uri as Url};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Serialize, Deserialize)]
pub struct Job {
    pub targets: Option<BTreeSet<PathBuf>>,
    roots: Vec<PathBuf>,
    sdk: PathBuf,
    lib: PathBuf,
    buffers: BTreeMap<PathBuf, (Url, String)>,
}

/// Cache one graph per independent entry. A file may occur in several
/// graphs, each with a different generic specialization or import context.
pub type Batch = BTreeMap<PathBuf, Report>;

#[derive(Default, Clone, Serialize, Deserialize, Debug)]
pub struct Report {
    pub inputs: BTreeSet<PathBuf>,
    pub diagnostics: BTreeMap<Url, Vec<Diagnostic>>,
    pub facts: BTreeMap<Url, Vec<Fact>>,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Fact {
    pub range: Range,
    pub types: Vec<String>,
    pub receiver: Option<String>,
    pub targets: Vec<Location>,
    pub members: Option<Vec<Member>>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Member {
    pub name: String,
    pub detail: String,
    pub kind: lsp_types::CompletionItemKind,
    pub location: Location,
}

impl Report {
    fn push(&mut self, uri: &Url, d: Diagnostic) {
        let issues = self.diagnostics.entry(uri.clone()).or_default();
        if !issues
            .iter()
            .any(|old| old.range == d.range && old.message == d.message)
        {
            issues.push(d);
        }
    }
    pub fn merge(&mut self, other: &Report) {
        for (uri, issues) in &other.diagnostics {
            for d in issues {
                self.push(uri, d.clone());
            }
        }
        for (uri, facts) in &other.facts {
            // A program visits only the SDK methods it calls. Its partial
            // results must not hide other methods checked in the SDK tab.
            let all = self.facts.entry(uri.clone()).or_default();
            let mut known: BTreeSet<_> = all.iter().map(|f| f.range.start).collect();
            all.extend(
                facts
                    .iter()
                    .filter(|f| known.insert(f.range.start))
                    .cloned(),
            );
        }
    }
}

/// Store the exact input for span recovery. Compiler lowering uses lexer
/// columns, which count tabs and Unicode differently from LSP clients.
struct Source {
    uri: Url,
    text: Text,
    tokens: OnceCell<Vec<Token>>,
    insertions: Vec<(usize, usize)>,
}
impl Source {
    fn tokens(&self) -> &[Token] {
        self.tokens
            .get_or_init(|| Lexer::new(&self.text.source, "").tokenize())
    }
    /// Project a byte offset from the parser's scratch text back to the
    /// original buffer. Tokens inserted at the cursor have a zero-width range.
    fn original(&self, offset: usize) -> usize {
        let i = self.insertions.partition_point(|&(at, _)| at <= offset);
        if i == 0 {
            return offset;
        }
        let (at, removed) = self.insertions[i - 1];
        let previous = if i > 1 { self.insertions[i - 2].1 } else { 0 };
        (at - previous).max(offset.saturating_sub(removed))
    }

    fn range(&self, line: u32, column: u32) -> Range {
        let tokens = self.tokens();
        let i = tokens.partition_point(|t| (t.span.line, t.span.column) < (line, column));
        let t = &tokens[i.min(tokens.len() - 1)];
        self.text
            .range(self.original(start(t)), self.original(end(t)))
    }

    /// Complete broken member expressions only in the semantic overlay.
    /// Lex first so dots in comments, strings or numeric literals never
    /// affect recovery. Preserve later statements and their source ranges.
    fn input(&mut self, open: bool) -> String {
        let text = &self.text.source;
        if !open {
            return text.clone();
        }
        let tokens = Lexer::new(text, "").tokenize();
        let mut edits = Vec::new();
        let mut braces = 0usize;
        for (i, pair) in tokens.windows(2).enumerate() {
            let (t, next) = (&pair[0], &pair[1]);
            match t.kind {
                K::LBrace => braces += 1,
                K::RBrace => braces = braces.saturating_sub(1),
                K::DotClass | K::StaticReference
                    if matches!(next.kind, K::Semicolon | K::RBrace | K::Eof) =>
                {
                    let value = if next.kind == K::Semicolon {
                        "__editor_member"
                    } else {
                        "__editor_member;"
                    };
                    edits.push((end(t), value));
                }
                K::Identifier
                    if i > 0
                        && matches!(tokens[i - 1].kind, K::DotClass | K::StaticReference)
                        && matches!(next.kind, K::RBrace | K::Eof) =>
                {
                    edits.push((end(t), ";"))
                }
                _ => {}
            }
        }
        if edits.is_empty() && braces == 0 {
            let _ = self.tokens.set(tokens);
            return text.clone();
        }
        let mut input = String::new();
        let mut from = 0;
        let mut added = 0;
        for (at, value) in edits {
            input.push_str(&text[from..at]);
            added += value.len();
            self.insertions.push((input.len(), added));
            input.push_str(value);
            from = at;
        }
        input.push_str(&text[from..]);
        if braces > 0 {
            self.insertions.push((input.len(), added + braces + 1));
            input.push('\n');
            input.extend(std::iter::repeat_n('}', braces));
        }
        let _ = self.tokens.set(Lexer::new(&input, "").tokenize());
        input
    }
}

impl Job {
    pub fn snapshot(ws: &Workspace) -> Option<Self> {
        let sdk = ws.sdk.clone()?;
        let lib = ws.lib.clone()?;
        let buffers = ws
            .open
            .iter()
            .enumerate()
            .map(|(i, (uri, b))| {
                let path = uri.to_file_path().unwrap_or_else(|_| {
                    std::env::temp_dir().join(format!("landmark-editor-{i}/buffer.lmk"))
                });
                (path, (uri.clone(), b.text.source.clone()))
            })
            .collect();
        Some(Self {
            targets: None,
            roots: ws.roots.clone(),
            sdk,
            lib,
            buffers,
        })
    }

    fn uri(&self, path: &Path) -> Url {
        self.buffers
            .get(path)
            .map(|(uri, _)| uri.clone())
            .unwrap_or_else(|| Url::from_file_path(path).unwrap())
    }

    /// Discover Landmark package sources, skipping generated outputs,
    /// hidden paths and symlinks. Do not mix sibling programs into a single
    /// namespace merely because the editor opened their parent directory.
    fn discover(&self) -> BTreeSet<PathBuf> {
        let mut files: BTreeSet<_> = self.buffers.keys().cloned().collect();
        let mut pending: Vec<_> = self
            .roots
            .iter()
            .map(|p| (p.clone(), p.ends_with("src"), true))
            .collect();
        while let Some((dir, in_source, top)) = pending.pop() {
            if dir.starts_with(&self.sdk) || dir.starts_with(&self.lib) {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let package = dir.join("config.json").is_file();
            for item in entries.flatten() {
                let name = item.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.')
                    || matches!(
                        &*name,
                        "node_modules" | "target" | "dist" | "build" | "vendor" | "out"
                    )
                {
                    continue;
                }
                let Ok(kind) = item.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    let source = in_source || (name == "src" && (top || package));
                    if source || !package {
                        pending.push((item.path(), source, false));
                    }
                } else if kind.is_file()
                    && (in_source || top)
                    && (name.ends_with(".lmk") || name.ends_with(".landmark"))
                {
                    files.insert(item.path());
                }
            }
        }
        files
    }

    pub fn run(mut self) -> Batch {
        let mut files = self.targets.take().unwrap_or_else(|| self.discover());
        let job = Arc::new(self);
        let mut graphs = Batch::new();
        // Check entry points first. The checker visits concrete functions in
        // imported namespaces too, so that graph need not be rebuilt for
        // each open tab. Also check orphan modules without requiring main.
        for entries in [true, false] {
            let roots: Vec<_> = files
                .iter()
                .filter(|p| !entries || p.ends_with("main.lmk") || p.ends_with("lib.lmk"))
                .collect();
            let results: Vec<_> = roots
                .par_iter()
                .map(|path| {
                    let mut result = Report::default();
                    let mut visited = vec![];
                    let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        job.check_root(path, &mut result, &mut visited)
                    }));
                    let error = match check {
                        Err(_) => Some("Compiler failed while checking this snapshot".to_owned()),
                        Ok(Err(e)) => Some(e),
                        _ => None,
                    };
                    if let Some(msg) = error {
                        result.push(&job.uri(path), issue(Range::default(), "LSP-PROJECT", msg));
                    }
                    result.inputs.insert((*path).clone());
                    ((*path).clone(), result, visited)
                })
                .collect();
            for (path, graph, visited) in results {
                graphs.insert(path, graph);
                for path in visited {
                    files.remove(&path);
                }
            }
        }
        graphs
    }

    fn check_root(
        self: &Arc<Self>,
        entry: &Path,
        report: &mut Report,
        visited: &mut Vec<PathBuf>,
    ) -> Result<(), String> {
        visited.push(entry.to_owned());
        // The SDK used by this graph follows the entry, never another open
        // document. Relative imports and std: imports must share an identity.
        let standard = project::standard_root(entry, Some(&self.sdk));
        let (src, package, manifest) = if let Some(root) = standard {
            let manifest = landmark_frontend::config::PackageManifest {
                name: "std".into(),
                ..Default::default()
            };
            (root, root, manifest)
        } else {
            let src = project::source_root(entry, &self.roots).ok_or("Missing source root")?;
            let package = src.parent().filter(|_| src.ends_with("src")).unwrap_or(src);
            let manifest = project::manifest(src)?;
            if package.join("lmk.lock").is_file() {
                packages::verify(package, &self.lib, &manifest)?;
            }
            (src, package, manifest)
        };
        let app = manifest.r#type == "app" && entry == src.join("main.lmk");
        let namespace =
            project::namespace(&manifest.name, entry.strip_prefix(src).unwrap_or(entry));
        let sdk = standard.unwrap_or(&self.sdk).to_owned();
        let paths = CompilerPaths {
            std: portable(&sdk),
            lib: portable(&self.lib),
            ..Default::default()
        };
        let mut parser = Parser::new_with_paths(portable(package), manifest, paths);
        parser.source_root = portable(src);
        let job = self.clone();
        let sources = Arc::new(Mutex::new(BTreeMap::new()));
        let loaded = sources.clone();
        let allowed = src.to_path_buf();
        let graph_sdk = sdk.clone();
        parser.use_sources(move |file| {
            let path = PathBuf::from(file);
            let open = job.buffers.get(&path);
            let raw = if let Some((_, text)) = open {
                text.clone()
            } else {
                if ![&allowed, &graph_sdk, &job.lib]
                    .iter()
                    .any(|root| project::inside(&path, root))
                {
                    return Err(format!("Cannot resolve source {file}"));
                }
                fs::read_to_string(&path).map_err(|e| format!("Cannot read {file}: {e}"))?
            };
            let mut source = Source {
                uri: job.uri(&path),
                text: Text::new(raw),
                tokens: OnceCell::new(),
                insertions: vec![],
            };
            let input = source.input(open.is_some());
            loaded.lock().unwrap().insert(path, source);
            Ok(input)
        });
        let mut arena = AstArena::new();
        let root = parser
            .parse_file(&mut arena, &portable(entry), true, &namespace)
            .map_err(|e| e.diagnostic.message)?;
        let sources = sources.lock().unwrap();
        report.inputs.extend(sources.keys().cloned());
        let mut invalid = false;
        for d in parser.diagnostics {
            if !d.is_error() {
                continue;
            }
            invalid = true;
            if let Some(source) = d
                .primary_span
                .as_ref()
                .and_then(|s| sources.get(&s.source_path))
            {
                if source.insertions.is_empty() {
                    report.push(&source.uri, convert(&source.text, source.tokens(), d));
                }
            } else {
                report.push(&self.uri(entry), issue(Range::default(), d.code, d.message));
            }
        }
        if invalid {
            return Ok(());
        }
        let mut facts = CheckFacts::default();
        let checked = emitter::check(&mut arena, &parser.namespaces, root, app, &mut facts);
        if let Err(message) = checked {
            let fallback = entry.to_path_buf();
            for d in lowering_errors(message) {
                let (path, range) = d
                    .primary_span
                    .as_ref()
                    .and_then(|s| {
                        sources
                            .get(&s.source_path)
                            .map(|source| (&s.source_path, source.range(s.line, s.column)))
                    })
                    .unwrap_or((&fallback, Range::default()));
                if let Some(source) = sources.get(path) {
                    if !d.message.contains("__editor_member") || source.insertions.is_empty() {
                        report.push(&source.uri, issue(range, "LMK-SEMANTIC", d.message));
                    }
                }
            }
        } else {
            // Imported standard modules are checked lazily. An open SDK
            // document still needs its own pass over uncalled methods.
            visited.extend(
                sources
                    .keys()
                    .filter(|path| !self.buffers.contains_key(*path) || !path.starts_with(&sdk))
                    .cloned(),
            );
        }
        let location = |node: &AstNode| -> Option<Location> {
            let source = sources.get(Path::new(&node.source))?;
            Some(Location::new(
                source.uri.clone(),
                source.range(node.line, node.column),
            ))
        };
        let sites: BTreeSet<_> = facts
            .types
            .keys()
            .chain(facts.calls.keys())
            .chain(facts.receivers.keys())
            .copied()
            .collect();
        for site in sites {
            let node = arena.get(site).unwrap();
            if !self.buffers.contains_key(Path::new(&node.source)) {
                continue;
            }
            let Some(loc) = location(node) else {
                continue;
            };
            let types = facts
                .types
                .get(&site)
                .into_iter()
                .flatten()
                .map(|ty| ty.label())
                .collect();
            let receiver = facts
                .receivers
                .get(&site)
                .filter(|s| s.len() == 1)
                .and_then(|s| s.first())
                .map(|ty| ty.0.clone());
            let members = facts.members.get(&site).map(|ids| {
                ids.iter()
                    .filter_map(|(&id, detail)| {
                        let n = arena.get(id)?;
                        use lsp_types::CompletionItemKind as Kind;
                        let kind = if n.as_function().is_some() {
                            Kind::METHOD
                        } else if n.as_variable().is_some() {
                            Kind::FIELD
                        } else {
                            Kind::ENUM_MEMBER
                        };
                        Some(Member {
                            name: n.id.clone(),
                            detail: detail.clone(),
                            kind,
                            location: location(n)?,
                        })
                    })
                    .collect()
            });
            let targets = facts
                .calls
                .get(&site)
                .into_iter()
                .flatten()
                .filter_map(|&id| location(arena.get(id)?))
                .collect();
            report.facts.entry(loc.uri).or_default().push(Fact {
                range: loc.range,
                types,
                receiver,
                targets,
                members,
            });
        }
        Ok(())
    }
}

fn portable(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}
/// One short-lived process per generation. A bounded pool avoids multiplying
/// large parser stacks by the full hardware thread count on a many-core host.
pub fn worker() -> crate::Result<()> {
    let job: Job = serde_json::from_reader(std::io::stdin().lock())?;
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(32 * 1024 * 1024)
        .build()?;
    let report = pool.install(|| job.run());
    serde_json::to_writer(std::io::stdout().lock(), &report)?;
    Ok(())
}
