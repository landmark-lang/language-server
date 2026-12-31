//! Resolve from the smallest live lexical scope, then this module, its
//! direct imports and finally the standard prelude. Completion and navigation
//! share this ordering. Do not fall back to a different class's members.
use crate::uri::FileUri;
use crate::{
    analysis::{end, start, Analysis, Symbol, K},
    documentation::{hover, markup},
    workspace::Workspace,
};
use lsp_types::{CompletionItemKind as Item, Position, Range, SymbolKind as Kind, Uri as Url};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const KEYWORDS:&str="as asm await base break class classified comptime continue defer else enum exclusive export final fn for foreign forever if impl import internal is let lifetime match mut public ref return sizeof this tuple type typename typeof union unsafe when while Self Base __library__ __declared __local __object __static true false None Some try catch panic";
const COMPTIME_RECEIVER: &str = "The receiver must be known at compile time. The method can use this in comptime expressions and cannot mutate it. Other arguments may arrive at runtime.";

fn help(word: &str) -> Option<&'static str> {
    Some(match word {
        "__library__" => "Limit access to this package, including its sibling modules. The standard library is a separate package.",
        "__local" => "The local arena of the function evaluating this argument.",
        "__static" => "The current event loop's static arena, released after its global cleanup.",
        "__object" => "The lifetime of the enclosing receiver.",
        "lifetime" => "Declare a named arena owned by the current block.",
        "asm" => "Emit volatile GNU inline assembly inside unsafe code. Use asm(template : outputs : inputs : clobbers). The target C compiler checks instruction and register names.",
        "Self" => "The enclosing type, including its type arguments. Use this for the current instance.",
        "match" => "Cover every enum variant or finish with _ => expression or name => expression to bind the remaining value.",
        "unsafe" => "Assume responsibility for foreign memory, resource cleanup and call preconditions inside this block or function.",
        "foreign" => "Declare a C function with #header and unsafe foreign fn. Calls require an unsafe scope.",
        "await" => "Wait for a Task[T] and obtain T. Only the current task suspends.",
        "ref" => "Borrow addressable storage as a Ref[T].",
        "defer" => "Run the expression when the enclosing scope exits.",
        "comptime" => "Evaluate an expression or block during compilation, or require a known argument. Use comptime this for a known method receiver.",
        "this" => "The current instance. Declare mut this to change it or comptime this to use its value at compile time.",
        "None" => "The empty variant of Option[T].",
        "Some" => "The populated variant of Option[T].",
        _ => return None,
    })
}

/// Offer receiver syntax only at the start of a named method's parameters.
/// Skip the optional generic list using paired tokens, including on an
/// unfinished declaration. An ordinary call or a callback has no such slot.
fn receiver_slot(
    index: &Analysis,
    text: &crate::text::Text,
    before: usize,
) -> Option<&'static str> {
    let ts = &index.tokens;
    let mut open = before.checked_sub(1)?;
    let staged = ts[open].kind == K::Comptime;
    if staged {
        open = open.checked_sub(1)?;
    }
    if ts[open].kind != K::LParen {
        return None;
    }
    let mut name = open.checked_sub(1)?;
    if ts[name].kind == K::RBracket {
        name = index.pairs[name]?.checked_sub(1)?;
    }
    if ts[name].kind != K::Identifier || ts[name.checked_sub(1)?].kind != K::Function {
        return None;
    }
    let pos = text.position(start(&ts[name]));
    index
        .symbols
        .iter()
        .any(|s| s.kind == Kind::METHOD && s.selection.start == pos)
        .then_some(if staged { "this" } else { "comptime this" })
}

/// Comments can nest. A line comment marker in a block is ordinary text.
fn in_comment(trivia: &str) -> bool {
    let mut bytes = trivia.as_bytes();
    let mut depth = 0usize;
    while !bytes.is_empty() {
        if depth == 0 && bytes.starts_with(b"//") {
            let Some(end) = bytes.iter().position(|b| *b == b'\n') else {
                return true;
            };
            bytes = &bytes[end + 1..];
        } else if bytes.starts_with(b"/*") {
            depth += 1;
            bytes = &bytes[2..];
        } else if depth > 0 && bytes.starts_with(b"*/") {
            depth -= 1;
            bytes = &bytes[2..];
        } else {
            bytes = &bytes[1..];
        }
    }
    depth > 0
}

fn item_kind(kind: Kind) -> Item {
    match kind {
        Kind::FUNCTION => Item::FUNCTION,
        Kind::METHOD => Item::METHOD,
        Kind::FIELD => Item::FIELD,
        Kind::CLASS => Item::CLASS,
        Kind::INTERFACE => Item::INTERFACE,
        Kind::ENUM => Item::ENUM,
        Kind::ENUM_MEMBER => Item::ENUM_MEMBER,
        Kind::TYPE_PARAMETER => Item::TYPE_PARAMETER,
        _ => Item::VARIABLE,
    }
}

struct Candidate<'a> {
    uri: &'a Url,
    symbol: &'a Symbol,
}

/// Find the innermost unfinished argument list. Paired nested expressions
/// count as one argument even when they contain commas or closures.
fn call_site(index: &Analysis, mut cursor: usize) -> Option<(usize, usize)> {
    let tokens = &index.tokens;
    let mut active = 0;
    while cursor > 0 {
        cursor -= 1;
        match tokens[cursor].kind {
            K::RParen | K::RBracket | K::RBrace => cursor = index.pairs[cursor]?,
            K::Comma => active += 1,
            K::LBrace | K::Semicolon => return None,
            K::LBracket => active = 0,
            K::LParen => {
                let mut name = cursor.checked_sub(1)?;
                if tokens[name].kind == K::RBracket {
                    name = index.pairs[name]?.checked_sub(1)?;
                }
                if tokens[name].kind == K::Identifier {
                    if name > 0 && tokens[name - 1].kind == K::Function {
                        return None;
                    }
                    return Some((name, active));
                }
                active = 0;
            }
            _ => {}
        }
    }
    None
}

/// A query can arrive before the compiler has selected a call (or in the
/// middle of an edit). Prefer an unambiguous arity and exact literal types
/// in that case. Do not infer conversions or inspect nested expressions.
fn likely_overload<'a>(
    index: &Analysis,
    at: usize,
    candidates: &[Candidate<'a>],
) -> Option<&'a Symbol> {
    let ts = &index.tokens;
    let matching = || {
        candidates
            .iter()
            .map(|c| c.symbol)
            .filter(|s| s.name == ts[at].value)
    };
    if matching().take(2).count() < 2 || matching().any(|s| s.local.is_some()) {
        return None;
    }
    let mut open = at + 1;
    if ts.get(open)?.kind == K::LBracket {
        open = index.pairs[open]? + 1;
    }
    if ts.get(open)?.kind != K::LParen {
        return None;
    }
    let end = index.pairs[open].unwrap_or(ts.len() - 1);
    let mut pos = open + 1;
    let mut start = pos;
    let mut args = Vec::new();
    while pos <= end {
        if pos == end || ts[pos].kind == K::Comma {
            if pos != start || pos != end {
                let ty = if pos == start + 1 {
                    match ts[start].kind {
                        K::LiteralString => Some("string"),
                        K::LiteralBoolean => Some("boolean"),
                        K::LiteralInt => Some("int"),
                        K::LiteralFloat => Some("float64"),
                        K::LiteralContext => Some("Context"),
                        _ => None,
                    }
                } else {
                    None
                };
                args.push(ty);
            }
            start = pos + 1;
        } else if matches!(ts[pos].kind, K::LBracket | K::LParen | K::LBrace) {
            pos = index.pairs[pos]?;
        } else if ts[pos].kind == K::Semicolon {
            break;
        }
        pos += 1;
    }
    // A literal can select the compile-time version of an otherwise
    // identical method. Leave variables and expressions to the compiler.
    let literal_receiver = at >= 2 && ts[at - 1].kind == K::DotClass && ts[at - 2].is_literal();
    let mut best = None;
    let mut score = None;
    for symbol in matching() {
        let params = &symbol.signature.as_ref()?.arguments;
        if params.len() < args.len() || (index.pairs[open].is_some() && params.len() != args.len())
        {
            continue;
        }
        let exact = params
            .iter()
            .zip(&args)
            .filter(|((_, label), actual)| {
                actual.is_some_and(|t| label.split_once(':').is_some_and(|(_, v)| v.trim() == t))
            })
            .count();
        if score.is_none_or(|previous| exact > previous) {
            best = Some(symbol);
            score = Some(exact);
        } else if score == Some(exact) && !best.is_some_and(|s| std::ptr::eq(s, symbol)) {
            if let Some(previous) = best {
                if literal_receiver
                    && symbol.comptime_receiver != previous.comptime_receiver
                    && symbol.signature.as_ref()?.label == previous.signature.as_ref()?.label
                {
                    if symbol.comptime_receiver {
                        best = Some(symbol);
                    }
                    continue;
                }
            }
            best = None;
        }
    }
    best
}

fn completion_item(name: &str, kind: Item, detail: &str, sym: Option<&Symbol>) -> Value {
    let mut item = json!({"label":name,"kind":kind,"detail":detail});
    if let Some(symbol) = sym.filter(|s| !s.docs.markdown.is_empty()) {
        item["documentation"] = markup(&symbol.docs.markdown);
    }
    item
}

/// Prefer the compiler's actual target. While typing, retain all visible
/// overloads and select the first that accepts the current argument.
fn signatures(
    candidates: Vec<Candidate<'_>>,
    name: &str,
    active: usize,
    bound: Option<&Symbol>,
) -> Value {
    let mut signatures = Vec::new();
    let mut selected = None;
    let mut fallback = None;
    let mut seen = std::collections::HashSet::new();
    for candidate in candidates {
        let s = candidate.symbol;
        if s.name != name || !seen.insert(std::ptr::from_ref(s)) {
            continue;
        }
        let Some(signature) = &s.signature else {
            if s.local.is_some() {
                return Value::Null;
            }
            continue;
        };
        let mut parameters = Vec::new();
        for (name, label) in &signature.arguments {
            let mut param = json!({"label":label});
            if let Some(doc) = s.docs.parameter(name) {
                param["documentation"] = markup(doc);
            }
            parameters.push(param);
        }
        if bound.is_some_and(|b| std::ptr::eq(b, s)) {
            selected = Some(signatures.len());
        }
        if active < parameters.len() && fallback.is_none() {
            fallback = Some(signatures.len());
        }
        let mut info = json!({"label":signature.label,"parameters":parameters});
        if s.comptime_receiver {
            // The receiver is implicit. Describe the constraint without
            // shifting a single parameter label or the active argument.
            info["documentation"] = markup(&format!(
                "**`comptime this`** {COMPTIME_RECEIVER}\n\n{}",
                s.docs.markdown
            ));
        } else if !s.docs.markdown.is_empty() {
            info["documentation"] = markup(&s.docs.markdown);
        }
        signatures.push(info);
    }
    if signatures.is_empty() {
        return Value::Null;
    }
    let selected = selected.or(fallback).unwrap_or(0);
    let count = signatures[selected]["parameters"].as_array().unwrap().len();
    json!({"signatures":signatures,"activeSignature":selected,"activeParameter":active.min(count.saturating_sub(1))})
}

impl Workspace {
    fn declaration(&self, location: &lsp_types::Location) -> Option<&Symbol> {
        self.index
            .get(&location.uri)?
            .symbols
            .iter()
            .find(|s| s.selection == location.range)
    }

    /// The compiler specializes member types but omits implicit receivers.
    /// Recover the compile-time contract in both completion and hover.
    fn member_detail<'a>(
        &'a self,
        member: &'a crate::check::Member,
    ) -> (&'a str, Option<&'a Symbol>) {
        let declaration = self.declaration(&member.location);
        let detail = declaration
            .filter(|s| s.comptime_receiver)
            .map_or(member.detail.as_str(), |s| s.detail.as_str());
        (detail, declaration)
    }

    fn visible<'a>(
        &'a self,
        uri: &'a Url,
        offset: usize,
        owner: Option<&str>,
        alias: Option<&str>,
    ) -> Vec<Candidate<'a>> {
        use landmark_frontend::resolver::access::Access;
        let caller = self
            .open
            .get(uri)
            .zip(self.index.get(uri))
            .and_then(|(b, index)| {
                let pos = b.text.position(offset);
                index
                    .symbols
                    .iter()
                    .find(|s| s.kind == Kind::METHOD && s.range.start <= pos && pos <= s.range.end)
                    .and_then(|s| s.owner.as_deref())
            });
        let mut found = vec![];
        let mut files = vec![];
        if alias.is_none() {
            files.push(uri);
        }
        if let Some(links) = self.links.get(uri) {
            files.extend(
                links
                    .iter()
                    .filter(|(name, _)| name.as_deref() == alias)
                    .map(|(_, url)| url),
            );
        }
        if alias.is_none()
            && self
                .index
                .get(uri)
                .is_none_or(|i| i.standard_root.is_none())
        {
            files.extend(self.prelude_for(uri).iter().filter(|u| *u != uri));
        }
        for file in files {
            let Some(index) = self.index.get(file) else {
                continue;
            };
            for symbol in &index.symbols {
                if symbol.owner.as_deref() != owner {
                    continue;
                }
                if Access::denied(
                    symbol.scope,
                    file == uri,
                    self.same_library(uri, file),
                    owner.is_some() && caller == owner,
                )
                .is_some()
                {
                    continue;
                }
                if let Some(local) = &symbol.local {
                    if file != uri || !local.contains(&offset) {
                        continue;
                    }
                }
                found.push(Candidate { uri: file, symbol });
            }
        }
        found.sort_by_key(|c| std::cmp::Reverse(c.symbol.local.as_ref().map(|r| *r.start())));
        found
    }

    pub fn symbols(&self, uri: &Url) -> Value {
        let Some(index) = self.index.get(uri) else {
            return json!([]);
        };
        // Flat SymbolInformation also represents methods defined in a
        // separate impl block without inventing a containing source range.
        Value::Array(
            index
                .symbols
                .iter()
                .filter(|s| s.local.is_none())
                .map(|s| {
                    json!({
                        "name":s.name,"kind":s.kind,"containerName":s.owner,
                        "location":{"uri":uri,"range":s.range}
                    })
                })
                .collect(),
        )
    }

    pub fn query(&self, method: &str, uri: &Url, pos: Position) -> Value {
        let Some(buffer) = self.open.get(uri) else {
            return Value::Null;
        };
        let Some(offset) = buffer.text.offset(pos) else {
            return Value::Null;
        };
        let Some(index) = self.index.get(uri) else {
            return Value::Null;
        };
        let ts = &index.tokens;
        let completion = method == "textDocument/completion";
        let definition = method == "textDocument/definition";
        let after = ts.partition_point(|t| start(t) < offset);
        let mut at = after;
        if after > 0
            && end(&ts[after - 1]) >= offset
            && (completion
                || ts.get(after).is_none_or(|t| {
                    start(t) != offset
                        || !matches!(
                            t.kind,
                            K::Identifier | K::Self_ | K::This | K::Match | K::Comptime
                        )
                }))
        {
            at -= 1;
        }
        let argument = if method == "textDocument/signatureHelp" {
            let from = after.checked_sub(1).map_or(0, |i| end(&ts[i]));
            if buffer.text.source.get(from..offset).is_some_and(in_comment) {
                return Value::Null;
            }
            let Some((name, active)) = call_site(index, after) else {
                return Value::Null;
            };
            at = name;
            Some(active)
        } else {
            None
        };
        let token = ts
            .get(at)
            .filter(|t| start(t) <= offset && t.kind != K::Eof);
        if definition {
            if let Some(imp) = index
                .imports
                .iter()
                .find(|i| i.range.start <= pos && pos <= i.range.end)
            {
                if let Some(path) = uri
                    .to_file_path()
                    .ok()
                    .and_then(|file| self.resolve(&file, imp, index.standard_root.as_deref()))
                {
                    return json!({"uri":path,"range":Range::default()});
                }
            }
        }
        let word = token.filter(|t| {
            matches!(
                t.kind,
                K::Identifier
                    | K::LiteralContext
                    | K::This
                    | K::Self_
                    | K::Match
                    | K::Function
                    | K::Tuple
                    | K::Reference
                    | K::Await
                    | K::Comptime
                    | K::Defer
            )
        });
        if completion {
            if token.is_some_and(|t| {
                matches!(t.kind, K::LiteralCharacter | K::LiteralString) && offset <= end(t)
            }) {
                return json!([]);
            }
            // Only trivia between the previous token and the cursor can
            // contain a comment. String contents are never scanned here.
            let from = after.checked_sub(1).map_or(0, |i| end(&ts[i]));
            if buffer.text.source.get(from..offset).is_some_and(in_comment) {
                return json!([]);
            }
        } else if word.is_none() {
            return Value::Null;
        }
        let before = if word.is_some() { at } else { after };
        if !completion
            && !definition
            && argument.is_none()
            && word.is_some_and(|t| t.kind == K::Comptime)
            && ts.get(at + 1).is_some_and(|t| t.kind == K::This)
        {
            return json!({"contents":{"kind":"plaintext","value":COMPTIME_RECEIVER},
                "range":buffer.text.range(start(&ts[at]),end(&ts[at+1]))});
        }
        if completion && before > 0 && ts[before - 1].kind == K::Annotation {
            let mut items = vec![
                json!({"label":"header","detail":"C header declaring an unsafe foreign function","kind":Item::KEYWORD}),
                json!({"label":"symbol","detail":"C symbol bound to this Landmark name","kind":Item::KEYWORD}),
                json!({"label":"cSize","detail":"Map named uint parameters or return to C size_t","kind":Item::KEYWORD}),
                json!({"label":"cMutable","detail":"Lend named Array[byte] buffers to a C function for writing","kind":Item::KEYWORD}),
                json!({"label":"stringify","detail":"Convert a final array literal element by element using as string","kind":Item::KEYWORD}),
                json!({"label":"operator","detail":"Associate a base method with an operator","kind":Item::KEYWORD}),
            ];
            // The SDK alone can declare the compiler/runtime ABI directly.
            if index.standard_root.is_some() {
                items.push(json!({"label":"native","detail":"Bind a runtime function","kind":Item::KEYWORD}));
                items.push(json!({"label":"intrinsic","detail":"Bind a compiler intrinsic","kind":Item::KEYWORD}));
            }
            return Value::Array(items);
        }
        let separator = before
            .checked_sub(1)
            .and_then(|i| ts.get(i))
            .filter(|t| matches!(t.kind, K::StaticReference | K::DotClass));
        // Typed locations are authoritative for overloads and chained calls.
        // A trailing dot's synthetic member is positioned at the cursor.
        let site = if let Some(t) = word {
            buffer.text.position(start(t))
        } else {
            pos
        };
        let fact = self
            .semantic
            .facts
            .get(uri)
            .and_then(|facts| facts.iter().find(|f| f.range.start == site))
            .or_else(|| index.inferred.get(&site));
        // A resolved record literal supplies its concrete type but may
        // have no call target. Self still navigates to the lexical owner.
        let lexical_self = word
            .filter(|w| matches!(w.kind, K::Self_ | K::This))
            .and_then(|_| index.inferred.get(&site));
        if definition {
            if let Some(fact) = fact
                .filter(|f| !f.targets.is_empty())
                .or(lexical_self.filter(|f| !f.targets.is_empty()))
            {
                return if fact.targets.len() == 1 {
                    json!(fact.targets[0])
                } else {
                    json!(fact.targets)
                };
            }
        }
        let target = fact
            .and_then(|f| f.targets.first())
            .or_else(|| lexical_self.and_then(|f| f.targets.first()));
        if let Some(members) = fact
            .and_then(|f| f.members.as_ref())
            .filter(|_| separator.is_some())
        {
            // An empty worker allowlist is authoritative. Falling back to
            // the lexical index here would reintroduce suspending methods.
            if completion && (!members.is_empty() || fact.is_some_and(|f| f.pool_worker)) {
                return Value::Array(
                    members
                        .iter()
                        .map(|m| {
                            let (detail, declaration) = self.member_detail(m);
                            completion_item(&m.name, m.kind, detail, declaration)
                        })
                        .collect(),
                );
            }
            if let Some(m) = members
                .iter()
                .filter(|m| word.is_some_and(|w| w.value == m.name))
                .min_by_key(|m| Some(&m.location) != target)
                .filter(|_| argument.is_none())
            {
                if definition {
                    return json!(m.location);
                }
                if !completion {
                    let (detail, declaration) = self.member_detail(m);
                    let docs = declaration.map(|s| &s.docs);
                    return json!({"contents":hover(detail,docs),"range":buffer.text.range(start(&ts[at]),end(&ts[at]))});
                }
            }
        }
        let mut owner = None;
        let mut alias = None;
        if let Some(sep) = separator {
            let Some(mut target) = before.checked_sub(2) else {
                return if completion { json!([]) } else { Value::Null };
            };
            if ts[target].kind == K::RBracket {
                let mut depth = 1;
                while target > 0 && depth > 0 {
                    target -= 1;
                    match ts[target].kind {
                        K::RBracket => depth += 1,
                        K::LBracket => depth -= 1,
                        _ => {}
                    }
                }
                target = target.saturating_sub(1);
            }
            let name = &ts[target].value;
            if let Some(receiver) = fact
                .and_then(|f| f.receiver.as_deref())
                .filter(|v| !v.is_empty())
            {
                owner = Some(receiver);
            } else if sep.kind == K::StaticReference {
                if self
                    .links
                    .get(uri)
                    .is_some_and(|l| l.iter().any(|(a, _)| a.as_ref() == Some(name)))
                {
                    alias = Some(name.as_str());
                } else {
                    owner = Some(name.as_str());
                }
            } else if name == "this" {
                owner = index
                    .symbols
                    .iter()
                    .find(|s| s.kind == Kind::METHOD && s.range.start <= pos && pos <= s.range.end)
                    .and_then(|s| s.owner.as_deref());
            } else {
                owner = self
                    .visible(uri, offset, None, None)
                    .into_iter()
                    .find(|c| c.symbol.name == *name)
                    .and_then(|c| c.symbol.ty.as_deref())
                    .map(|ty| ty.split('[').next().unwrap());
            }
            if owner.is_none() && alias.is_none() {
                return if completion { json!([]) } else { Value::Null };
            }
        }

        let mut visible = self.visible(uri, offset, owner, alias);
        if owner.is_some() {
            let instance = separator.is_some_and(|sep| sep.kind == K::DotClass);
            visible.retain(|c| c.symbol.instance == instance);
        }
        let likely = if !completion && target.is_none() {
            likely_overload(index, at, &visible)
        } else {
            None
        };
        if let Some(active) = argument {
            let bound = target.and_then(|t| self.declaration(t)).or(likely);
            if let Some(location) = target {
                if let Some(symbol) = bound {
                    visible.push(Candidate {
                        uri: &location.uri,
                        symbol,
                    });
                }
            }
            return signatures(visible, &ts[at].value, active, bound);
        }
        if completion {
            let mut items = BTreeMap::new();
            for candidate in visible {
                let s = candidate.symbol;
                items.entry(s.name.as_str()).or_insert_with(|| {
                    completion_item(&s.name, item_kind(s.kind), &s.detail, Some(s))
                });
            }
            if separator.is_none() {
                if let Some(label) = receiver_slot(index, &buffer.text, before) {
                    items.insert(
                        label,
                        completion_item(label, Item::KEYWORD, COMPTIME_RECEIVER, None),
                    );
                }
                for name in KEYWORDS.split_whitespace() {
                    items.entry(name).or_insert_with(
                        || json!({"label":name,"kind":Item::KEYWORD,"detail":help(name)}),
                    );
                }
                for (name, _) in self.links.get(uri).into_iter().flatten() {
                    if let Some(name) = name {
                        items
                            .entry(name)
                            .or_insert_with(|| json!({"label":name,"kind":Item::MODULE}));
                    }
                }
            }
            return Value::Array(items.into_values().collect());
        }
        let word = word.unwrap();
        let range = buffer.text.range(start(word), end(word));
        let bound = target.and_then(|location| {
            self.declaration(location).map(|symbol| Candidate {
                uri: &location.uri,
                symbol,
            })
        });
        let own = index
            .symbols
            .iter()
            .find(|s| s.selection == range)
            .map(|symbol| Candidate { uri, symbol });
        let candidate = own.or(bound).or_else(|| {
            visible.into_iter().find(|c| {
                c.symbol.name == word.value && likely.is_none_or(|s| std::ptr::eq(c.symbol, s))
            })
        });
        let ty = fact
            .filter(|f| !f.types.is_empty())
            .or_else(|| lexical_self.filter(|f| !f.types.is_empty()))
            .map(|f| f.types.join(" | "));
        if !definition && word.kind == K::This {
            if let Some(ty) = &ty {
                let staged = index
                    .symbols
                    .iter()
                    .any(|s| s.comptime_receiver && s.range.start <= pos && pos <= s.range.end);
                let prefix = if staged { "comptime " } else { "" };
                return json!({"contents":{"language":"lmk","value":format!("{prefix}this: {ty}")},"range":range});
            }
        }
        if let Some(c) = candidate {
            if definition {
                return json!({"uri":c.uri,"range":c.symbol.selection});
            }
            let detail = match ty {
                Some(t) if word.kind == K::Self_ => format!("Self = {t}"),
                Some(t) if c.symbol.kind == Kind::VARIABLE || c.symbol.kind == Kind::FIELD => {
                    format!("{}: {t}", word.value)
                }
                Some(t) if !c.symbol.detail.ends_with(&format!(": {t}")) => {
                    format!("{}\n// Result: {t}", c.symbol.detail)
                }
                _ => c.symbol.detail.clone(),
            };
            return json!({"contents":hover(&detail,Some(&c.symbol.docs)),"range":range});
        }
        if !definition {
            if let Some(t) = ty {
                return json!({"contents":{"language":"lmk","value":format!("{}: {t}",word.value)},"range":range});
            }
        }
        if !definition && separator.is_none() {
            if let Some(value) = help(&word.value) {
                return json!({"contents":{"kind":"plaintext","value":value},"range":range});
            }
        }
        Value::Null
    }
}
