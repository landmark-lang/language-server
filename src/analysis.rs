//! A loss-tolerant declaration index over the shared lexer. The outline and
//! local scopes do not depend on a successful parse. In particular a missing
//! ')' or an unfinished expression cannot hide a later named declaration.
use crate::{
    diagnostics::{self, issue},
    documentation::{Documentation, Signature},
    text::Text,
};
pub use landmark_frontend::model::token::{end, start, Token, TokenKind as K};
use landmark_frontend::{lexer::Lexer, semantic::Ty};
use lsp_types::{Diagnostic, DiagnosticSeverity, Range, SymbolKind as Kind};
use std::ops::RangeInclusive;

#[derive(Debug)]
pub struct Symbol {
    pub name: String,
    pub kind: Kind,
    pub selection: Range,
    pub range: Range,
    pub detail: String,
    pub docs: Documentation,
    pub signature: Option<Signature>,
    /// Receiver type for a field or method. A local binding has a visibility
    /// interval instead. Global declarations are visible before their text.
    pub owner: Option<String>,
    /// Fields and methods taking any form of 'this' use dot access. Static methods
    /// and enum variants are accessed through the type.
    pub instance: bool,
    /// Preserve the receiver constraint even after indexing a closed import
    /// and releasing its tokens. A comptime argument alone does not set it.
    pub comptime_receiver: bool,
    pub scope: u32,
    pub local: Option<RangeInclusive<usize>>,
    pub ty: Option<String>,
    pub writable: bool,
    /// Generic names in declaration order, used before specialization.
    pub parameters: Vec<String>,
    /// Structural input types survive token eviction for closed imports.
    pub inputs: Vec<Ty>,
}

#[derive(Debug)]
pub struct Import {
    pub path: String,
    pub alias: Option<String>,
    pub range: Range,
}

#[derive(Default)]
pub struct Analysis {
    /// Package identity for visibility checks on incomplete source.
    pub library_root: Option<std::path::PathBuf>,
    /// A standard module imports from its own tree and has no implicit prelude.
    pub standard_root: Option<std::path::PathBuf>,
    /// Selection from the owning package, independent of other open projects.
    pub prelude: landmark_frontend::config::Prelude,
    pub tokens: Vec<Token>,
    pub pairs: Vec<Option<usize>>,
    pub inferred: std::collections::BTreeMap<lsp_types::Position, crate::check::Fact>,
    pub symbols: Vec<Symbol>,
    pub imports: Vec<Import>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Analysis {
    pub fn new(text: &Text, namespace: &str) -> Self {
        Self::snapshot(text, namespace, true)
    }

    /// Closed imports supply declarations only. Loading an SDK or a new
    /// import should never invoke the recursive parser on every dependency.
    pub fn dependency(text: &Text, namespace: &str) -> Self {
        let mut result = Self::snapshot(text, namespace, false);
        result.pairs.clear();
        result.tokens.clear();
        result.tokens.shrink_to_fit();
        result.diagnostics.clear();
        result
    }

    fn snapshot(text: &Text, namespace: &str, check: bool) -> Self {
        // The isolated worker owns recursive checks for large inputs.
        // Keep the declaration index available regardless of file size.
        let check = check && text.source.len() <= 2 * 1024 * 1024;
        // A syntax bug in a shared frontend must not kill the LSP session
        // or leave the prior document version's symbols visible.
        std::panic::catch_unwind(|| Self::build(text, namespace, check)).unwrap_or_else(|_| Self {
            diagnostics: vec![issue(
                Range::default(),
                "LSP-ANALYSIS",
                "Could not analyze this edit",
            )],
            ..Self::default()
        })
    }

    fn build(text: &Text, namespace: &str, check: bool) -> Self {
        let mut lexer = Lexer::new(&text.source, namespace);
        let mut tokens = lexer.tokenize();
        let mut diagnostics: Vec<_> = lexer
            .diagnostics
            .into_iter()
            .take(40)
            .map(|d| diagnostics::convert(text, &tokens, d))
            .collect();
        let (pairs, depth) = diagnostics::delimiters(text, &tokens, &mut diagnostics);
        // The batch parser is recursive. Restrict it to structurally safe
        // snapshots, retaining the iterative index for deep or broken edits.
        let longest = tokens
            .split(|t| matches!(t.kind, K::LBrace | K::RBrace | K::Semicolon))
            .map(<[_]>::len)
            .max()
            .unwrap_or(0);
        // Each else-if recurses in the frontend without increasing the
        // number of simultaneously open braces.
        let complete = check
            && depth < 48
            && tokens.iter().filter(|t| t.kind == K::Else).take(96).count() < 96
            && longest < 192
            && !diagnostics
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR));
        if complete {
            tokens = diagnostics::syntax(text, tokens, namespace, &mut diagnostics);
        }
        let mut index = Self {
            tokens,
            diagnostics,
            ..Self::default()
        };
        index.scan(text, &pairs, complete);
        index.pairs = pairs;

        index
    }

    fn kind(&self, i: usize) -> K {
        self.tokens.get(i).map_or(K::Eof, |t| t.kind)
    }
    fn name(&self, i: usize) -> Option<String> {
        self.tokens
            .get(i)
            .filter(|t| matches!(t.kind, K::Identifier | K::Self_ | K::Tuple | K::Function))
            .map(|t| t.value.clone())
    }

    /// Keep nested type arguments so a chain can carry a receiver's type
    /// parameters through fields and method results on an incomplete edit.
    pub(crate) fn nominal(&self, i: usize) -> Option<String> {
        self.type_at(i, 0)
            .map(|(t, _)| t.label())
            .or_else(|| self.name(i))
    }

    /// Read a bounded type prefix without requiring a complete declaration.
    /// Use the frontend's convention of appending the result to fn arguments.
    pub(crate) fn type_at(&self, mut i: usize, depth: usize) -> Option<(Ty, usize)> {
        if depth > 16 {
            return None;
        }
        if self.kind(i) == K::Mutable {
            i += 1;
        }
        let by_ref = self.kind(i) == K::Reference;
        i += usize::from(by_ref);
        if self.kind(i + 1) == K::StaticReference && self.name(i)?.starts_with(char::is_lowercase) {
            i += 2;
        }
        let mut ty = Ty::simple(&self.name(i)?);
        i += 1;
        let function = ty.is("fn") && self.kind(i) == K::LParen;
        if function || self.kind(i) == K::LBracket {
            let close = if function { K::RParen } else { K::RBracket };
            i += 1;
            while self.kind(i) != close {
                let (arg, next) = self.type_at(i, depth + 1)?;
                ty.1.push(arg);
                i = next;
                if self.kind(i) == K::Comma {
                    i += 1;
                } else if self.kind(i) != close {
                    return None;
                }
            }
            i += 1;
            if function {
                if self.kind(i) == K::Arrow {
                    let (result, next) = self.type_at(i + 1, depth + 1)?;
                    ty.1.push(result);
                    i = next;
                } else {
                    ty.1.push(Ty::simple("void"));
                }
            }
        }
        if by_ref {
            ty = Ty::of("Ref", ty);
        }
        Some((ty, i))
    }

    /// Split the outer list without treating commas in nested types,
    /// expressions or callback bodies as argument boundaries.
    pub(crate) fn slots(&self, open: usize, close: usize, pairs: &[Option<usize>]) -> Vec<usize> {
        let mut slots = Vec::new();
        let mut at = open + 1;
        while at < close {
            slots.push(at);
            while at < close && self.kind(at) != K::Comma {
                at = pairs
                    .get(at)
                    .copied()
                    .flatten()
                    .filter(|&end| end > at && end <= close)
                    .unwrap_or(at)
                    + 1;
            }
            at += 1;
        }
        slots
    }

    fn detail(&self, text: &Text, a: usize, b: usize) -> String {
        let raw = &text.source[start(&self.tokens[a])..start(&self.tokens[b])];
        raw.trim()
            .chars()
            .take(240)
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn scan(&mut self, text: &Text, pairs: &[Option<usize>], complete: bool) {
        let n = self.tokens.len() - 1;
        let size = text.source.len();
        let mut owners = std::collections::HashMap::new();
        let mut scopes = std::collections::HashMap::new();
        let mut enums = std::collections::HashSet::new();
        let mut blocks: Vec<usize> = vec![];
        let mut parens = 0usize;
        let mut brackets = 0usize;
        for i in 0..n {
            let t = &self.tokens[i];
            let next = self.kind(i + 1);
            let parent = blocks.last().copied();
            let owner: Option<String> = parent.and_then(|b| owners.get(&b).cloned());
            let local = parent.map(|b| end(t)..=pairs[b].map_or(size, |j| start(&self.tokens[j])));
            let mut problem = |message: &str| {
                if self.diagnostics.len() < 40 {
                    self.diagnostics.push(issue(
                        text.range(start(t), end(t)),
                        "LSP-INCOMPLETE",
                        message,
                    ));
                }
            };
            match t.kind {
                K::LBrace => {
                    blocks.push(i);
                    continue;
                }
                K::RBrace => {
                    blocks.pop();
                    continue;
                }
                K::LParen => {
                    parens += 1;
                    continue;
                }
                K::RParen => {
                    parens = parens.saturating_sub(1);
                    continue;
                }
                K::LBracket => {
                    brackets += 1;
                    continue;
                }
                K::RBracket => {
                    brackets = brackets.saturating_sub(1);
                    continue;
                }
                K::AssignEqual
                    if !complete && matches!(next, K::Semicolon | K::RBrace | K::Eof) =>
                {
                    problem("Expected an expression after '='");
                    continue;
                }
                K::Include if next == K::LiteralString => {
                    let path = &self.tokens[i + 1];
                    self.imports.push(Import {
                        path: path.value.clone(),
                        alias: (self.kind(i + 2) == K::As)
                            .then(|| self.name(i + 3))
                            .flatten(),
                        range: text.range(start(path), end(path)),
                    });
                    continue;
                }
                _ => {}
            }
            let mut name_at = i + 1;
            let mut ty = None;
            let mut member = None;
            let mut instance = false;
            let mut comptime_receiver = false;
            let mut writable = false;
            let mut parameters = vec![];
            let mut inputs = vec![];
            let mut visibility = local;
            let mut signature_end = None;
            let mut signature = None;
            let mut docs = None;
            let mut body = None;
            let kind = match t.kind {
                K::Class | K::Base | K::Enum | K::Implement => {
                    let stop = self.boundary(i + 1);
                    if t.kind == K::Implement {
                        if let Some(at) = (i + 1..stop).find(|&k| self.kind(k) == K::For) {
                            name_at = at + 1;
                        }
                    }
                    let Some(name) = self.name(name_at) else {
                        continue;
                    };
                    if self.kind(name_at + 1) == K::LBracket {
                        let last = pairs[name_at + 1].unwrap_or(stop);
                        parameters = (name_at + 2..last)
                            .filter(|&k| self.kind(k) == K::TypeDeclaration)
                            .filter_map(|k| self.name(k + 1))
                            .collect();
                    }
                    if self.kind(stop) == K::LBrace {
                        owners.insert(stop, name);
                        // Namespace restrictions on a declaration also govern its members.
                        scopes.insert(
                            stop,
                            self.modifiers(i)
                                & (landmark_frontend::ast::SCOPE_LIBRARY
                                    | landmark_frontend::ast::SCOPE_INTERNAL),
                        );
                        if t.kind == K::Enum {
                            enums.insert(stop);
                        }
                        body = Some(stop);
                    }
                    if t.kind == K::Implement {
                        continue;
                    }
                    signature_end = Some(stop);
                    match t.kind {
                        K::Class => Kind::CLASS,
                        K::Enum => Kind::ENUM,
                        _ => Kind::INTERFACE,
                    }
                }
                K::TypeDeclaration if brackets == 0 && next == K::Identifier => {
                    let stop = self.boundary(i + 1);
                    signature_end = Some(stop);
                    ty = (i + 2..stop)
                        .find(|&k| self.kind(k) == K::AssignEqual)
                        .and_then(|a| self.nominal(a + 1));
                    Kind::TYPE_PARAMETER
                }
                K::Function if next == K::Identifier || next == K::LParen => {
                    let stop = self.boundary(i + 1);
                    signature_end = Some(stop);
                    if self.kind(stop) == K::LBrace {
                        body = Some(stop);
                    }
                    if let Some(open) = (i + 1..stop).find(|&k| self.kind(k) == K::LParen) {
                        if next == K::Identifier {
                            parameters = (i + 2..open)
                                .filter(|&k| self.kind(k) == K::TypeDeclaration)
                                .filter_map(|k| self.name(k + 1))
                                .collect();
                        }
                        let close = pairs[open].filter(|&k| k <= stop).unwrap_or(stop);
                        // Mirror the parameter grammar without depending on
                        // a complete parameter list or a successful parse.
                        let staged = self.kind(open + 1) == K::Comptime;
                        let modifier = open + 1 + usize::from(staged);
                        let mutable = self.kind(modifier) == K::Mutable;
                        let receiver = modifier + usize::from(mutable);
                        instance = receiver < close && self.kind(receiver) == K::This;
                        comptime_receiver = instance && staged;
                        writable = instance && mutable && !staged;
                        if comptime_receiver && mutable {
                            let token = &self.tokens[modifier];
                            self.diagnostics.push(issue(
                                text.range(start(token), end(token)),
                                "LSP-MUTABILITY",
                                "A comptime receiver cannot be mutable",
                            ));
                        }
                        if next == K::Identifier {
                            docs =
                                Some(Documentation::before(&text.source, &self.tokens, pairs, i));
                            signature = Some(Signature::new(
                                &text.source,
                                &self.tokens,
                                i,
                                open,
                                close,
                                stop,
                            ));
                        }
                        if self.kind(close + 1) == K::Colon {
                            ty = self.nominal(close + 2);
                        }
                        // Exclude function *types* from lexical bindings. A bare
                        // parameter is valid only in a value expression.
                        let literal = next == K::LParen
                            && i > 0
                            && matches!(
                                self.kind(i - 1),
                                K::AssignEqual
                                    | K::LParen
                                    | K::Comma
                                    | K::Return
                                    | K::Arrow
                                    | K::LBracket
                            );
                        let mut last = body.and_then(|b| pairs[b]).map_or_else(
                            || {
                                if body.is_some() {
                                    size
                                } else {
                                    start(&self.tokens[stop])
                                }
                            },
                            |k| start(&self.tokens[k]),
                        );
                        if literal && self.kind(close + 1) == K::Arrow {
                            let mut end = close + 2;
                            while end < stop
                                && !matches!(self.kind(end), K::Comma | K::RParen | K::RBracket)
                            {
                                end = pairs[end].filter(|&k| k > end).unwrap_or(end) + 1;
                            }
                            last = start(&self.tokens[end.min(n)]);
                        }
                        for mut p in self.slots(open, close, pairs) {
                            if self.kind(p) == K::Comptime {
                                p += 1;
                            }
                            if self.kind(p) == K::Mutable {
                                p += 1;
                            }
                            let annotated = self.kind(p + 1) == K::Colon;
                            if self.kind(p) != K::Identifier || (!annotated && !literal) {
                                continue;
                            }
                            if next == K::Identifier {
                                inputs.push(
                                    self.type_at(p + 2, 0).map(|(t, _)| t).unwrap_or_default(),
                                );
                            }
                            let param = &self.tokens[p];
                            let selection = text.range(start(param), end(param));
                            let nominal = annotated.then(|| self.nominal(p + 2)).flatten();
                            self.symbols.push(Symbol {
                                name: param.value.clone(),
                                docs: docs
                                    .as_ref()
                                    .map(|doc| doc.for_parameter(&param.value))
                                    .unwrap_or_default(),
                                signature: None,
                                kind: Kind::VARIABLE,
                                selection,
                                range: selection,
                                owner: None,
                                instance: false,
                                comptime_receiver: false,
                                scope: 0,
                                local: Some(start(param)..=last),
                                detail: format!(
                                    "{}: {}",
                                    param.value,
                                    nominal.as_deref().unwrap_or("?")
                                ),
                                ty: nominal,
                                parameters: vec![],
                                inputs: vec![],
                                writable: annotated && self.kind(p + 2) == K::Mutable
                                    || self.kind(p - 1) == K::Mutable,
                            });
                        }
                    }
                    if next == K::LParen {
                        continue;
                    }
                    member = owner;
                    // Landmark has no nested named functions. A new top-level
                    // fn after a missing brace is an independent recovery point.
                    visibility = None;
                    if member.is_some() {
                        Kind::METHOD
                    } else {
                        Kind::FUNCTION
                    }
                }
                K::Let => {
                    if next == K::Mutable {
                        name_at += 1;
                        writable = true;
                    }
                    if self.kind(name_at) != K::Identifier {
                        continue;
                    }
                    let separator = self.kind(name_at + 1);
                    if separator == K::Colon {
                        ty = self.nominal(name_at + 2);
                        let stop = (name_at + 2..n.min(name_at + 48)).find(|&k| {
                            matches!(self.kind(k), K::AssignEqual | K::Semicolon | K::RBrace)
                        });
                        signature_end = stop;
                        if let Some(eq) =
                            stop.filter(|&eq| self.kind(eq) == K::AssignEqual && eq == name_at + 3)
                        {
                            if let Some(d) = self.check_literal(text, eq + 1, ty.as_deref()) {
                                self.diagnostics.push(d);
                            }
                        }
                    } else if separator == K::AssignEqual {
                        let rhs = name_at + 2;
                        ty = match self.kind(rhs) {
                            K::LiteralString => Some("string".into()),
                            K::LiteralBoolean => Some("boolean".into()),
                            K::LiteralContext => Some("Context".into()),
                            K::Self_ => Some("Self".into()),
                            K::Reference => Some("Ref".into()),
                            K::LBracket => Some("Array".into()),
                            K::Identifier => match self.tokens[rhs].value.as_str() {
                                "new" | "copy" | "move" => Some("Ref".into()),
                                "spawn" | "sleep" | "parallel" => Some("Task".into()),
                                // Keep join methods available before overload
                                // resolution or while the entry is incomplete.
                                "Thread"
                                    if self.kind(rhs + 1) == K::StaticReference
                                        && self.name(rhs + 2).as_deref() == Some("start")
                                        && self.kind(rhs + 3) == K::LParen =>
                                {
                                    Some("Task".into())
                                }
                                name if name.starts_with(char::is_uppercase) => Some(name.into()),
                                _ => None,
                            },
                            _ => None,
                        };
                    }
                    Kind::VARIABLE
                }
                K::Identifier if t.value == "lifetime" && next == K::Identifier => {
                    ty = Some("Context".into());
                    Kind::VARIABLE
                }
                K::Identifier
                    if parent.is_some_and(|b| enums.contains(&b))
                        && parens == 0
                        && brackets == 0
                        && matches!(
                            self.kind(i.saturating_sub(1)),
                            K::LBrace | K::Comma | K::ScopeNamespace | K::ScopeClass
                        )
                        && matches!(next, K::LParen | K::Comma | K::RBrace | K::Eof) =>
                {
                    name_at = i;
                    member = owner;
                    if next == K::LParen {
                        signature_end = pairs[i + 1].map(|close| close + 1);
                    }
                    Kind::ENUM_MEMBER
                }
                K::Identifier
                    if owner.is_some() && parens == 0 && brackets == 0 && next == K::Colon =>
                {
                    name_at = i;
                    member = owner;
                    instance = true;
                    writable = !self.tokens[..i]
                        .iter()
                        .rev()
                        .take_while(|t| !matches!(t.kind, K::Semicolon | K::LBrace | K::RBrace))
                        .take(8)
                        .any(|t| t.kind == K::Final);
                    ty = self.nominal(i + 2);
                    signature_end = Some(self.boundary(i + 1));
                    Kind::FIELD
                }
                _ => continue,
            };
            let Some(name) = self.name(name_at) else {
                continue;
            };
            if member.is_some() {
                visibility = None;
            }
            let ident = &self.tokens[name_at];
            let stop = signature_end.unwrap_or(name_at + 1).min(n);
            let scope =
                self.modifiers(i) | parent.and_then(|b| scopes.get(&b)).copied().unwrap_or(0);
            let mut detail = self.detail(text, i, stop);
            if let Some(sig) = &mut signature {
                // Keep the call site's responsibility visible in completion,
                // hover and signature help, even before the compiler runs.
                let mut prefix = "";
                for modifier in self.tokens[..i].iter().rev() {
                    match modifier.kind {
                        K::External => {
                            prefix = "unsafe foreign ";
                            break;
                        }
                        K::Unsafe => prefix = "unsafe ",
                        K::ScopeNamespace | K::ScopeClass | K::Final | K::Export | K::Comptime => {}
                        _ => break,
                    }
                }
                sig.label.insert_str(0, prefix);
                detail.insert_str(0, prefix);
            }
            if scope & landmark_frontend::ast::SCOPE_LIBRARY != 0 {
                detail.insert_str(0, "__library__ ");
                if let Some(sig) = &mut signature {
                    sig.label.insert_str(0, "__library__ ");
                }
            }
            if kind == Kind::VARIABLE && signature_end.is_none() && t.kind == K::Let {
                if let Some(inferred) = &ty {
                    detail += &format!(": {inferred}");
                }
            }
            let last = body.map_or(start(&self.tokens[stop]), |b| {
                pairs[b].map_or(size, |j| end(&self.tokens[j]))
            });
            self.symbols.push(Symbol {
                name,
                kind,
                detail,
                docs: docs
                    .unwrap_or_else(|| Documentation::before(&text.source, &self.tokens, pairs, i)),
                signature,
                ty,
                owner: member,
                instance,
                comptime_receiver,
                writable,
                parameters,
                inputs,
                scope,
                local: visibility,
                selection: text.range(start(ident), end(ident)),
                range: text.range(start(t), last.max(end(ident))),
            });
        }
    }

    /// Keep completion visibility correct even when a broken declaration
    /// prevents the compiler from constructing the enclosing namespace.
    fn modifiers(&self, i: usize) -> u32 {
        use landmark_frontend::ast::{
            SCOPE_CLASSIFIED, SCOPE_EXCLUSIVE, SCOPE_INTERNAL, SCOPE_LIBRARY,
        };
        let mut scope = 0;
        for token in self.tokens[..i].iter().rev().take(8) {
            match token.value.as_str() {
                "internal" => scope |= SCOPE_INTERNAL,
                "__library__" => scope |= SCOPE_LIBRARY,
                "classified" => scope |= SCOPE_CLASSIFIED,
                "exclusive" => scope |= SCOPE_EXCLUSIVE,
                "export" | "public" | "comptime" | "foreign" | "final" | "unsafe"
                | "__declared" => {}
                _ => break,
            }
        }
        scope
    }

    /// Bound all lookahead on incomplete input. Do not scan to EOF once per
    /// malformed keyword in a paste.
    fn boundary(&self, i: usize) -> usize {
        (i..self.tokens.len().min(i + 256))
            .find(|&j| matches!(self.kind(j), K::LBrace | K::RBrace | K::Semicolon | K::Eof))
            .unwrap_or((i + 256).min(self.tokens.len() - 1))
    }

    /// Only flag direct, unambiguous primitive literal mismatches. Expressions
    /// with casts, operators or generic inference belong to the full checker.
    fn check_literal(&self, text: &Text, i: usize, expected: Option<&str>) -> Option<Diagnostic> {
        use landmark_frontend::semantic::Ty;
        if self.kind(i + 1) != K::Semicolon {
            return None;
        }
        let expected = expected?;
        let actual = match self.kind(i) {
            K::LiteralString => "string",
            K::LiteralBoolean => "boolean",
            K::LiteralContext => "Context",
            K::LiteralInt => "int",
            K::LiteralFloat => "float64",
            _ => return None,
        };
        let target = Ty::simple(expected);
        let primitive = target.integer()
            || target.float()
            || matches!(expected, "string" | "Context" | "boolean");
        if primitive && !Ty::simple(actual).converts_to(&target, false) {
            let t = &self.tokens[i];
            return Some(issue(
                text.range(start(t), end(t)),
                "LSP-TYPE",
                format!("Expected {expected}, found {actual}"),
            ));
        }
        None
    }
}
