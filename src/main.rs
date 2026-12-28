//! Landmark's stdio LSP endpoint. A single event loop owns editor state.
//! Notifications may be coalesced, but a request always observes every edit
//! received before it, including unsaved changes to a different document.
// lsp-types caches URI parsing internally. Its Eq, Hash and Ord all use
// the immutable wire spelling, never the cache.
#![allow(clippy::mutable_key_type)]
mod analysis;
mod check;
mod diagnostics;
mod documentation;
mod features;
mod format;
mod inference;
mod project;
mod scheduler;
#[cfg(test)]
mod tests;
mod text;
mod uri;
mod workspace;

use crate::uri::FileUri;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, Response};
use lsp_types::{
    DidChangeTextDocumentParams, DidChangeWatchedFilesParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, DocumentFormattingParams,
    DocumentSymbolParams, PublishDiagnosticsParams, TextDocumentPositionParams, Uri as Url,
};
use scheduler::Scheduler;
use serde_json::{from_value, json, Value};
use std::{
    collections::HashMap,
    env,
    path::PathBuf,
    time::{Duration, Instant},
};
use text::Text;
use workspace::{Buffer, Workspace};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn workspace(params: &Value) -> Workspace {
    let roots = params["workspaceFolders"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|folder| &folder["uri"])
        .chain([&params["rootUri"]])
        .filter_map(|v| v.as_str()?.parse::<Url>().ok()?.to_file_path().ok())
        .collect();
    // The client and standalone server share the installation layout.
    // Never silently pick up a stale SDK next to the executable or from
    // a workspace supplied by an LSP client.
    let home = env::var_os("LMK_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let sdk = home
        .as_ref()
        .map(|p| p.join("std"))
        .filter(|p| p.join("std.lmk").is_file() || p.join("core.lmk").is_file());
    let mut ws = Workspace::new(roots, sdk);
    ws.lib = params["initializationOptions"]["packageLibrary"]
        .as_str()
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("LMK_LIB")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| home.map(|p| p.join("lib")));
    ws
}

struct Server<'a> {
    connection: &'a Connection,
    ws: Workspace,
    dirty: HashMap<Url, Instant>,
    scheduler: Scheduler,
    fast: HashMap<Url, Vec<lsp_types::Diagnostic>>,
    published: std::collections::HashSet<Url>,
    queries: Vec<(Instant, Request)>,
}

impl Server<'_> {
    fn publish(
        &self,
        uri: Url,
        version: Option<i32>,
        diagnostics: Vec<lsp_types::Diagnostic>,
    ) -> Result<()> {
        let params = PublishDiagnosticsParams::new(uri, diagnostics, version);
        self.connection
            .sender
            .send(Message::Notification(Notification::new(
                "textDocument/publishDiagnostics".into(),
                params,
            )))?;
        Ok(())
    }

    /// Only rebuild dirty documents. Dependencies look up their target's
    /// current index by URI, so an edit doesn't force a whole-project reparse.
    fn flush(&mut self, all: bool) -> Result<()> {
        let now = Instant::now();
        let ready: Vec<_> = self
            .dirty
            .iter()
            .filter(|(_, at)| all || **at <= now)
            .map(|(u, _)| u.clone())
            .collect();
        if ready.is_empty() {
            return Ok(());
        }
        // The lexical facts include types from direct imports. Refresh
        // subscribers after all dirty declarations have been indexed, even
        // when only an unsaved imported method's return type changed.
        let dependents: Vec<_> = self
            .ws
            .links
            .iter()
            .filter_map(|(uri, links)| {
                let index = self.ws.index.get(uri)?;
                let changed = links.iter().any(|(_, target)| ready.contains(target))
                    || (index.standard_root.is_none()
                        && self
                            .ws
                            .prelude_for(uri)
                            .iter()
                            .any(|target| target != uri && ready.contains(target)));
                changed.then(|| uri.clone())
            })
            .collect();
        for uri in ready {
            self.dirty.remove(&uri);
            let imports = |ws: &Workspace| {
                ws.index
                    .get(&uri)
                    .map(|a| a.imports.iter().map(|i| i.path.clone()).collect::<Vec<_>>())
            };
            let old = imports(&self.ws);
            if let Some((version, diagnostics)) = self.ws.analyze(&uri) {
                // Adding or removing an import can make a previous module an
                // orphan or reattach it to an entirely different graph.
                if old != imports(&self.ws) {
                    self.scheduler.invalidate(None);
                }
                self.fast.insert(uri.clone(), diagnostics.clone());
                self.publish(uri, Some(version), diagnostics)?;
            }
        }
        for uri in dependents {
            if self.dirty.contains_key(&uri) {
                continue;
            }
            let Some(version) = self.ws.open.get(&uri).map(|b| b.version) else {
                continue;
            };
            let diagnostics = self.ws.relink(&uri);
            self.fast.insert(uri.clone(), diagnostics.clone());
            self.publish(uri, Some(version), diagnostics)?;
        }
        Ok(())
    }

    /// Opening an unsaved new module, discarding it or changing a file on
    /// disk can change which imports resolve even in an untouched document.
    fn refresh_links(&mut self) -> Result<()> {
        let files: Vec<_> = self
            .ws
            .open
            .iter()
            .filter(|(u, _)| {
                !self.dirty.contains_key(*u)
                    && self.ws.index.get(*u).is_some_and(|a| !a.imports.is_empty())
            })
            .map(|(u, b)| (u.clone(), b.version))
            .collect();
        for (uri, version) in files {
            let diagnostics = self.ws.relink(&uri);
            self.fast.insert(uri.clone(), diagnostics.clone());
            self.publish(uri, Some(version), diagnostics)?;
        }
        Ok(())
    }

    fn notify(&mut self, n: Notification) -> Result<()> {
        let mut changed = None;
        match n.method.as_str() {
            "textDocument/didOpen" => {
                let d = from_value::<DidOpenTextDocumentParams>(n.params)?.text_document;
                self.dirty.insert(d.uri.clone(), Instant::now());
                self.ws.open.insert(
                    d.uri,
                    Buffer {
                        text: Text::new(d.text),
                        version: d.version,
                    },
                );
                self.refresh_links()?;
            }
            "textDocument/didChange" => {
                let change = from_value::<DidChangeTextDocumentParams>(n.params)?;
                let d = change.text_document;
                if self.ws.change(&d.uri, d.version, change.content_changes) {
                    changed = d.uri.to_file_path().ok();
                    self.dirty
                        .insert(d.uri, Instant::now() + Duration::from_millis(75));
                } else {
                    return Ok(());
                }
            }
            "textDocument/didSave" => {
                let d = from_value::<DidSaveTextDocumentParams>(n.params)?.text_document;
                self.dirty.insert(d.uri, Instant::now());
                self.refresh_links()?;
            }
            "textDocument/didClose" => {
                let uri = from_value::<DidCloseTextDocumentParams>(n.params)?
                    .text_document
                    .uri;
                self.dirty.remove(&uri);
                self.ws.close(&uri);
                self.fast.remove(&uri);
                self.publish(uri, None, vec![])?;
                self.refresh_links()?;
            }
            "workspace/didChangeWatchedFiles" => {
                for change in from_value::<DidChangeWatchedFilesParams>(n.params)?.changes {
                    self.ws.invalidate(&change.uri);
                    if change
                        .uri
                        .to_file_path()
                        .is_ok_and(|path| path.ends_with("config.json"))
                    {
                        // A prelude switch also affects files without imports.
                        for key in self.ws.open.keys() {
                            self.dirty.insert(key.clone(), Instant::now());
                        }
                    }
                }
                self.refresh_links()?;
            }
            _ => return Ok(()),
        }
        self.ws.semantic = check::Report::default();
        self.scheduler.invalidate(changed);
        Ok(())
    }

    fn request(&self, r: Request) -> Response {
        let result = match r.method.as_str() {
            "textDocument/formatting" => {
                from_value::<DocumentFormattingParams>(r.params).map(|p| {
                    json!(self
                        .ws
                        .open
                        .get(&p.text_document.uri)
                        .map(|b| format::edits(&b.text, &p.options))
                        .unwrap_or_default())
                })
            }
            "textDocument/documentSymbol" => from_value::<DocumentSymbolParams>(r.params)
                .map(|p| self.ws.symbols(&p.text_document.uri)),
            "textDocument/definition"
            | "textDocument/hover"
            | "textDocument/completion"
            | "textDocument/signatureHelp" => from_value::<TextDocumentPositionParams>(r.params)
                .map(|p| self.ws.query(&r.method, &p.text_document.uri, p.position)),
            _ => return Response::new_err(r.id, ErrorCode::MethodNotFound as i32, r.method),
        };
        match result {
            Ok(value) => Response::new_ok(r.id, value),
            Err(e) => Response::new_err(r.id, ErrorCode::InvalidParams as i32, e.to_string()),
        }
    }

    /// Merge both tiers atomically for a version. A clean new graph must
    /// clear prior errors in every previously affected file, even closed ones.
    fn finish(&mut self, completion: scheduler::Completion) -> Result<()> {
        let Some(result) = self.scheduler.accept(completion) else {
            return Ok(());
        };
        let report = match result {
            Ok(report) => report,
            Err(message) => {
                self.connection
                    .sender
                    .send(Message::Notification(Notification::new(
                        "window/logMessage".into(),
                        json!({"type":1,"message":message}),
                    )))?;
                let mut report = check::Report::default();
                for uri in self.ws.open.keys() {
                    report.diagnostics.insert(
                        uri.clone(),
                        vec![diagnostics::issue(
                            Default::default(),
                            "LSP-CHECK",
                            message.clone(),
                        )],
                    );
                }
                report
            }
        };
        let mut affected = std::mem::take(&mut self.published);
        self.published = report.diagnostics.keys().cloned().collect();
        affected.extend(self.published.iter().cloned());
        self.ws.semantic = report;
        for uri in affected {
            let mut issues = self.fast.get(&uri).cloned().unwrap_or_default();
            let syntax = issues.iter().any(|d| {
                d.severity == Some(lsp_types::DiagnosticSeverity::ERROR)
                    && d.code != Some(lsp_types::NumberOrString::String("LSP-TYPE".into()))
            });
            for d in self.ws.semantic.diagnostics.get(&uri).into_iter().flatten() {
                // The compiler locates a property error at the dot. Keep
                // the indexed identifier range and the declaration note.
                if let Some(prior) = issues.iter_mut().find(|prior| {
                    matches!(&prior.code, Some(lsp_types::NumberOrString::String(code))
                        if code == "LSP-ACCESS" || code == "LSP-MUTABILITY")
                        && (prior.range.start == d.range.end || prior.range == d.range)
                        && d.message.split(" (declared at ").next() == Some(prior.message.as_str())
                }) {
                    prior.message.clone_from(&d.message);
                    prior.code.clone_from(&d.code);
                    prior.related_information.clone_from(&d.related_information);
                    continue;
                }
                // Coalesce only the same assignment. Two unrelated errors
                // can have identical text on one line, or a single initializer
                // can span several lines. Preserve the precise RHS highlight.
                if d.message.starts_with("Expected ") {
                    if let Some(prior) = issues.iter_mut().find(|prior| {
                        matches!(&prior.code, Some(lsp_types::NumberOrString::String(code)) if code == "LSP-TYPE")
                            && prior.message.replace(", found ", ", got ") == d.message
                            && self.ws.open.get(&uri).is_some_and(|buffer| {
                                let text = &buffer.text;
                                let Some(from) = text.offset(d.range.start) else { return false };
                                let Some(to) = text.offset(prior.range.start) else { return false };
                                text.source.get(from..to).is_some_and(|s| !s.contains(';'))
                            })
                    }) {
                        prior.message.clone_from(&d.message);
                        prior.related_information.clone_from(&d.related_information);
                        continue;
                    }
                }
                let duplicate_syntax = matches!(&d.code,Some(lsp_types::NumberOrString::String(code))
                    if code.starts_with("PARSE") || code.starts_with("LEX"));
                if syntax && duplicate_syntax && issues.iter().any(|prior| prior.range == d.range) {
                    continue;
                }
                if !issues
                    .iter()
                    .any(|prior| prior.range == d.range && prior.message == d.message)
                {
                    issues.push(d.clone());
                }
            }
            let version = self.ws.open.get(&uri).map(|b| b.version);
            self.publish(uri, version, issues)?;
        }
        Ok(())
    }

    /// Keep processing messages while an interactive query waits briefly
    /// for inferred types. A new edit forces an answer from the preceding
    /// snapshot before its tokens are replaced.
    fn answer(&mut self, all: bool) -> Result<()> {
        let now = Instant::now();
        while self
            .queries
            .first()
            .is_some_and(|(at, _)| all || *at <= now)
        {
            let (_, r) = self.queries.remove(0);
            self.connection
                .sender
                .send(Message::Response(self.request(r)))?;
        }
        Ok(())
    }

    fn serve(&mut self) -> Result<()> {
        let mut shutdown = false;
        loop {
            self.flush(false)?;
            if !shutdown && self.dirty.is_empty() {
                self.scheduler.launch(&self.ws);
            }
            self.answer(!self.scheduler.pending())?;
            let deadline = self
                .dirty
                .values()
                .chain(self.queries.iter().map(|(d, _)| d))
                .min()
                .copied();
            let timer = deadline.map_or_else(crossbeam_channel::never, crossbeam_channel::at);
            let message = crossbeam_channel::select! {
                recv(self.connection.receiver)->msg=>match msg{Ok(m)=>m,Err(_)=>break},
                recv(self.scheduler.results)->result=>{self.finish(result?)?;continue;},
                recv(timer)->_=>continue,
            };
            match message {
                Message::Request(r) => {
                    let response = if shutdown {
                        Response::new_err(
                            r.id,
                            ErrorCode::InvalidRequest as i32,
                            "Shutting down".into(),
                        )
                    } else if r.method == "shutdown" {
                        self.answer(true)?;
                        self.scheduler.invalidate(None);
                        self.dirty.clear();
                        shutdown = true;
                        Response::new_ok(r.id, Value::Null)
                    } else {
                        self.flush(true)?;
                        self.scheduler.launch(&self.ws);
                        if self.scheduler.pending()
                            && matches!(
                                r.method.as_str(),
                                "textDocument/hover"
                                    | "textDocument/definition"
                                    | "textDocument/completion"
                                    | "textDocument/signatureHelp"
                            )
                        {
                            self.queries
                                .push((Instant::now() + Duration::from_millis(220), r));
                            continue;
                        }
                        self.request(r)
                    };
                    self.connection.sender.send(Message::Response(response))?;
                }
                Message::Notification(n) if n.method == "exit" => break,
                Message::Notification(n) if !shutdown => {
                    if n.method == "$/cancelRequest" {
                        if let Some(i) = self
                            .queries
                            .iter()
                            .position(|(_, r)| json!(r.id) == n.params["id"])
                        {
                            let (_, r) = self.queries.remove(i);
                            self.connection
                                .sender
                                .send(Message::Response(Response::new_err(
                                    r.id,
                                    -32800,
                                    "Request cancelled".into(),
                                )))?;
                        }
                        continue;
                    }
                    self.answer(true)?;
                    if let Err(e) = self.notify(n) {
                        eprintln!("Landmark notification failed: {e}");
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn run() -> Result<()> {
    let (connection, io) = Connection::stdio();
    let (id, params) = connection.initialize_start()?;
    connection.initialize_finish(
        id,
        json!({
            "serverInfo":{"name":"Landmark","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{
                "positionEncoding":"utf-16",
                "textDocumentSync":{"openClose":true,"change":2,"save":{"includeText":false}},
                "completionProvider":{"triggerCharacters":[".",":","#"]},
                "signatureHelpProvider":{"triggerCharacters":["(",","]},
                "hoverProvider":true,"definitionProvider":true,"documentSymbolProvider":true,"documentFormattingProvider":true
            }
        }),
    )?;
    let ws = workspace(&params);
    if ws.sdk.is_none() {
        connection.sender.send(Message::Notification(Notification::new(
            "window/showMessage".into(), json!({
                "type":2,
                "message":"Landmark could not locate the standard library. Set landmark.home in VS Code or export LMK_HOME pointing to the installation directory, then run Landmark: Restart Language Server. Compiler checks need the SDK. Local syntax and navigation remain available."
            }),
        )))?;
    }
    Server {
        connection: &connection,
        ws,
        dirty: HashMap::new(),
        scheduler: Scheduler::new()?,
        fast: HashMap::new(),
        published: Default::default(),
        queries: vec![],
    }
    .serve()?;
    drop(connection);
    io.join()?;
    Ok(())
}

fn main() -> Result<()> {
    if env::args().nth(1).as_deref() == Some("--check-snapshot") {
        return check::worker();
    }
    if env::args().any(|arg| arg == "--version") {
        println!("landmark-language-server {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // Leave headroom for the compiler's recursive descent on nested input.
    std::thread::Builder::new()
        .name("landmark-editor".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run)?
        .join()
        .map_err(|_| "Landmark server thread panicked")?
}
