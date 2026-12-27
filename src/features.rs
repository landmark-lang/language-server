//! Resolve from the smallest live lexical scope, then this module, its
//! direct imports and finally the standard prelude. Completion and navigation
//! share this ordering. Do not fall back to a different class's members.
use crate::uri::FileUri;
use crate::{
    analysis::{end, start, Symbol, K},
    workspace::Workspace,
};
use lsp_types::{CompletionItemKind as Item, Position, Range, SymbolKind as Kind, Uri as Url};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const KEYWORDS:&str="as await base break class classified comptime continue defer else enum exclusive export final fn for foreign forever if impl import internal is let lifetime match mut public ref return sizeof this tuple type typename typeof union unsafe when while Self Base __declared __local __object __static true false None Some try catch panic";
fn help(word: &str) -> Option<&'static str> {
    Some(match word {
        "__local" => "The local arena of the function evaluating this argument.",
        "__static" => "The process lifetime, released after global cleanup.",
        "__object" => "The lifetime of the enclosing receiver.",
        "lifetime" => "Declare a named arena owned by the current block.",
        "await" => "Wait for a Task[T] and obtain T. Only the current task suspends.",
        "ref" => "Borrow addressable storage as a Ref[T].",
        "defer" => "Run the expression when the enclosing scope exits.",
        "comptime" => "Evaluate a Landmark expression or block during compilation.",
        "None" => "The empty variant of Option[T].",
        "Some" => "The populated variant of Option[T].",
        _ => return None,
    })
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

impl Workspace {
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
            files.extend(self.prelude.iter().filter(|u| *u != uri));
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
                || ts
                    .get(after)
                    .is_none_or(|t| start(t) != offset || t.kind != K::Identifier))
        {
            at -= 1;
        }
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
        if completion && before > 0 && ts[before - 1].kind == K::Annotation {
            return json!([
                {"label":"stringify","detail":"Convert a final array literal element by element using as string","kind":Item::KEYWORD},
                {"label":"operator","detail":"Associate a base method with an operator","kind":Item::KEYWORD},
                {"label":"native","detail":"Bind a runtime function","kind":Item::KEYWORD},
                {"label":"intrinsic","detail":"Bind a compiler intrinsic","kind":Item::KEYWORD}
            ]);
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
        if definition {
            if let Some(fact) = fact.filter(|f| !f.targets.is_empty()) {
                return if fact.targets.len() == 1 {
                    json!(fact.targets[0])
                } else {
                    json!(fact.targets)
                };
            }
        }
        if let Some(members) = fact
            .and_then(|f| f.members.as_ref())
            .filter(|_| separator.is_some())
        {
            if completion && !members.is_empty() {
                return Value::Array(
                    members
                        .iter()
                        .map(|m| json!({"label":m.name,"kind":m.kind,"detail":m.detail}))
                        .collect(),
                );
            }
            if let Some(m) = members
                .iter()
                .find(|m| word.is_some_and(|w| w.value == m.name))
            {
                if definition {
                    return json!(m.location);
                }
                if !completion {
                    return json!({"contents":{"language":"lmk","value":m.detail},"range":buffer.text.range(start(&ts[at]),end(&ts[at]))});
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
        if completion {
            let mut items = BTreeMap::new();
            for candidate in visible {
                let s = candidate.symbol;
                items.entry(s.name.as_str()).or_insert_with(
                    || json!({"label":s.name,"detail":s.detail,"kind":item_kind(s.kind)}),
                );
            }
            if separator.is_none() {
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
        let bound = fact.and_then(|f| f.targets.first()).and_then(|target| {
            let index = self.index.get(&target.uri)?;
            index
                .symbols
                .iter()
                .find(|s| s.selection == target.range)
                .map(|symbol| Candidate {
                    uri: &target.uri,
                    symbol,
                })
        });
        let candidate = bound.or_else(|| visible.into_iter().find(|c| c.symbol.name == word.value));
        let ty = fact
            .filter(|f| !f.types.is_empty())
            .map(|f| f.types.join(" | "));
        if let Some(c) = candidate {
            if definition {
                return json!({"uri":c.uri,"range":c.symbol.selection});
            }
            let detail = match ty {
                Some(t) if c.symbol.kind == Kind::VARIABLE || c.symbol.kind == Kind::FIELD => {
                    format!("{}: {t}", word.value)
                }
                Some(t) if !c.symbol.detail.ends_with(&format!(": {t}")) => {
                    format!("{}\n// Result: {t}", c.symbol.detail)
                }
                _ => c.symbol.detail.clone(),
            };
            return json!({"contents":{"language":"lmk","value":detail},"range":range});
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
