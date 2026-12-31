//! Conservative, declaration-based checks for unfinished code and generic
//! bodies that have no concrete instantiation yet. Walk a chain once, skipping
//! paired argument lists. Compiler facts take precedence for resolved calls.
use crate::{
    analysis::{end, start, Symbol, K},
    check::Fact,
    diagnostics::issue,
    workspace::Workspace,
};
use landmark_frontend::{resolver::access::Access, semantic::Ty};
use lsp_types::{Diagnostic, Location, Position, SymbolKind as Kind, Uri};
use std::collections::{BTreeMap, HashMap};

type Declarations<'a> = HashMap<(&'a str, &'a str), Vec<(&'a Uri, &'a Symbol)>>;

/// Substitute Self and owner parameters simultaneously. Leave unbound
/// names symbolic rather than testing a generic against a made-up type.
fn substitute(ty: &Ty, owner: &Ty, names: &[String]) -> Ty {
    if ty.is("Self") {
        return owner.clone();
    }
    if let Some(value) = names
        .iter()
        .position(|n| ty.is(n))
        .and_then(|i| owner.1.get(i))
    {
        return value.clone();
    }
    Ty(
        ty.0.clone(),
        ty.1.iter().map(|v| substitute(v, owner, names)).collect(),
    )
}

impl Workspace {
    pub fn infer(&self, uri: &Uri, errors: &mut Vec<Diagnostic>) -> BTreeMap<Position, Fact> {
        let mut facts = BTreeMap::new();
        let Some(buffer) = self.open.get(uri) else {
            return facts;
        };
        let index = &self.index[uri];
        let ts = &index.tokens;
        let text = &buffer.text;
        let range = |i: usize| text.range(start(&ts[i]), end(&ts[i]));
        let kind = |i: usize| ts.get(i).map_or(K::Eof, |t| t.kind);
        let mut declarations = Declarations::new();
        let mut classes = HashMap::new();
        let mut methods = BTreeMap::new();
        let mut owners = BTreeMap::new();
        let mut inferred = HashMap::new();
        // Even without the SDK or a complete syntax tree, primitive
        // conversions on a single, unambiguous expression are decidable.
        // Leave overloads, casts and contextual expressions to lowering.
        let mut assignments = HashMap::<usize, Ty>::new();
        let primitive = |ty: &Ty| {
            ty.integer() || ty.float() || matches!(ty.0.as_str(), "boolean" | "string" | "Context")
        };
        let mut files = vec![uri];
        files.extend(
            self.links
                .get(uri)
                .into_iter()
                .flatten()
                .filter(|(name, _)| name.is_none())
                .map(|(_, u)| u),
        );
        if index.standard_root.is_none() {
            files.extend(self.prelude_for(uri));
        }
        let mut seen = std::collections::HashSet::new();
        for file in files {
            if !seen.insert(file) {
                continue;
            }
            let Some(module) = self.index.get(file) else {
                continue;
            };
            for symbol in &module.symbols {
                if symbol.local.is_some() && file != uri {
                    continue;
                }
                if symbol.kind == Kind::METHOD && file == uri {
                    methods.insert(symbol.range.start, symbol);
                }
                if matches!(symbol.kind, Kind::CLASS | Kind::ENUM | Kind::INTERFACE) {
                    if file == uri {
                        owners.insert(symbol.range.start, symbol);
                    }
                    classes.entry(symbol.name.as_str()).or_insert(symbol);
                }
                declarations
                    .entry((symbol.owner.as_deref().unwrap_or(""), &symbol.name))
                    .or_default()
                    .push((file, symbol));
            }
        }

        for (i, t) in ts.iter().enumerate() {
            let prev = i.checked_sub(1).map_or(K::Eof, kind);
            if matches!(
                prev,
                K::DotClass | K::StaticReference | K::Let | K::Function
            ) || (prev == K::Mutable && t.kind != K::Self_)
                || !matches!(
                    t.kind,
                    K::This
                        | K::Self_
                        | K::Identifier
                        | K::LiteralString
                        | K::LiteralInt
                        | K::LiteralBoolean
                        | K::LiteralFloat
                )
            {
                continue;
            }
            let pos = range(i).start;
            let method = methods
                .range(..=pos)
                .next_back()
                .map(|(_, s)| *s)
                .filter(|s| pos <= s.range.end);
            // Method ownership also covers impl blocks. A field can mention Self
            // outside any method, including inside a nested generic argument.
            let caller = method.and_then(|s| s.owner.as_deref()).or_else(|| {
                owners
                    .range(..=pos)
                    .next_back()
                    .map(|(_, s)| *s)
                    .filter(|s| pos <= s.range.end)
                    .map(|s| s.name.as_str())
            });
            let owner_type = |name: &str| {
                Ty(
                    name.into(),
                    classes
                        .get(name)
                        .map(|s| s.parameters.iter().map(|p| Ty::simple(p)).collect())
                        .unwrap_or_default(),
                )
            };
            let resolve = |label: &str| {
                let ty = Ty::from_label(label);
                if let Some(owner) = caller.filter(|_| label.contains("Self")) {
                    substitute(&ty, &owner_type(owner), &[])
                } else {
                    ty
                }
            };
            let mut writable = !t.is_literal();
            let mut j = i + 1;
            let mut ty = match t.kind {
                K::This | K::Self_ => {
                    let Some(owner) = caller else { continue };
                    writable = t.kind == K::This && method.is_some_and(|m| m.writable);
                    let ty = owner_type(owner);
                    let targets = declarations
                        .get(&("", owner))
                        .into_iter()
                        .flatten()
                        .filter(|(_, sym)| {
                            matches!(sym.kind, Kind::CLASS | Kind::ENUM | Kind::INTERFACE)
                        })
                        .map(|(u, sym)| Location::new((*u).clone(), sym.selection))
                        .collect();
                    facts.insert(
                        pos,
                        Fact {
                            range: range(i),
                            types: vec![ty.label()],
                            targets,
                            ..Default::default()
                        },
                    );
                    ty
                }
                K::LiteralString => Ty::simple("string"),
                K::LiteralBoolean => Ty::simple("boolean"),
                K::LiteralFloat => Ty::simple("float64"),
                K::LiteralInt => Ty::simple("int"),
                _ => {
                    let Some(entries) = declarations.get(&("", t.value.as_str())) else {
                        continue;
                    };
                    let Some(&(file, sym)) = entries
                        .iter()
                        .filter(|(_, s)| {
                            s.local
                                .as_ref()
                                .is_none_or(|scope| scope.contains(&start(t)))
                        })
                        .max_by_key(|(_, s)| s.local.as_ref().map(|r| *r.start()))
                    else {
                        continue;
                    };
                    if file == uri && sym.selection.start == pos {
                        if let Some(label) = sym
                            .ty
                            .as_deref()
                            .filter(|s| s.contains("Self") && caller.is_some())
                        {
                            facts.insert(
                                pos,
                                Fact {
                                    range: range(i),
                                    types: vec![resolve(label).label()],
                                    ..Default::default()
                                },
                            );
                        }
                        continue;
                    }
                    // Leave ambiguous overloads to the compiler. For an unambiguous
                    // imported declaration enforce the boundary before following its type.
                    if entries.len() == 1 && file != uri {
                        if let Some(denied) =
                            Access::denied(sym.scope, false, self.same_library(uri, file), false)
                        {
                            errors.push(issue(
                                range(i),
                                "LSP-ACCESS",
                                format!("Cannot access {denied} {}", sym.name),
                            ));
                            continue;
                        }
                    }
                    if sym.kind == Kind::VARIABLE {
                        writable = sym.writable;
                        let ty = inferred
                            .get(&sym.selection.start)
                            .cloned()
                            .or_else(|| sym.ty.as_deref().map(resolve))
                            .unwrap_or_default();
                        facts.insert(
                            pos,
                            Fact {
                                range: range(i),
                                types: (!ty.0.is_empty()).then(|| ty.label()).into_iter().collect(),
                                targets: vec![Location::new(file.clone(), sym.selection)],
                                ..Default::default()
                            },
                        );
                        ty
                    } else if matches!(sym.kind, Kind::CLASS | Kind::ENUM) {
                        if kind(j) == K::LBracket {
                            let Some(close) = index.pairs[j] else {
                                continue;
                            };
                            let Some(label) = index.nominal(i) else {
                                continue;
                            };
                            j = close + 1;
                            resolve(&label)
                        } else {
                            Ty::simple(&sym.name)
                        }
                    } else if sym.kind == Kind::FUNCTION
                        && kind(j) == K::LParen
                        && entries.len() == 1
                    {
                        let Some(close) = index.pairs[j] else {
                            continue;
                        };
                        j = close + 1;
                        let Some(result) = &sym.ty else { continue };
                        Ty::from_label(result)
                    } else {
                        continue;
                    }
                }
            };

            // A record literal is a value of its declared type. Skip only the
            // literal itself so subsequent members are still walked.
            if kind(j) == K::LBrace
                && (kind(j + 2) == K::Colon || kind(j + 1) == K::RBrace)
                && matches!(t.kind, K::Self_ | K::Identifier)
                && ty.0.starts_with(char::is_uppercase)
            {
                let Some(close) = index.pairs[j] else {
                    continue;
                };
                j = close + 1;
                writable = false;
            }
            // A missing member after the dot still records its receiver for
            // completion. Never fabricate a target for an ambiguous overload.
            while !ty.0.is_empty() && matches!(kind(j), K::DotClass | K::StaticReference) {
                let instance = kind(j) == K::DotClass;
                let sep = j;
                j += 1;
                let member = &ts[j];
                let at = if member.kind == K::Identifier {
                    range(j).start
                } else {
                    range(sep).end
                };
                let fact = facts.entry(at).or_insert_with(|| Fact {
                    range: range(j),
                    receiver: Some(ty.0.clone()),
                    ..Default::default()
                });
                if member.kind != K::Identifier {
                    break;
                }
                let Some(entries) = declarations.get(&(ty.0.as_str(), member.value.as_str()))
                else {
                    break;
                };
                let mut candidates = entries
                    .iter()
                    .filter(|(_, s)| s.instance == instance)
                    .peekable();
                let Some(&(file, sym)) = candidates.next() else {
                    break;
                };
                // A staged method and its runtime fallback often have the
                // same result (for example, string.format). Carry that type
                // across a partial chain without selecting a declaration.
                let overloaded = candidates.peek().is_some();
                if overloaded
                    && (sym.kind != Kind::METHOD
                        || sym.ty.is_none()
                        || !entries.iter().any(|(_, s)| s.comptime_receiver)
                        || candidates.any(|(other_file, other)| {
                            *other_file != file
                                || other.kind != sym.kind
                                || other.ty != sym.ty
                                || other.scope != sym.scope
                                || other.writable != sym.writable
                        }))
                {
                    break;
                }
                if let Some(denied) = Access::denied(
                    sym.scope,
                    file == uri,
                    self.same_library(uri, file),
                    caller == Some(&ty.0),
                ) {
                    errors.push(issue(
                        range(j),
                        "LSP-ACCESS",
                        format!("Cannot access {denied} {}.{}", ty.0, member.value),
                    ));
                    break;
                }
                if instance
                    && sym.kind == Kind::METHOD
                    && sym.writable
                    && !writable
                    && kind(j + 1) == K::LParen
                {
                    errors.push(issue(
                        range(j),
                        "LSP-MUTABILITY",
                        format!("{} needs a mutable receiver", member.value),
                    ));
                }
                if !overloaded {
                    fact.targets
                        .push(Location::new(file.clone(), sym.selection));
                }
                let names = classes
                    .get(ty.0.as_str())
                    .map_or(&[][..], |s| s.parameters.as_slice());
                if sym.kind == Kind::ENUM_MEMBER {
                    fact.types = vec![ty.label()];
                    j += 1;
                    if kind(j) == K::LParen {
                        let Some(close) = index.pairs[j] else { break };
                        j = close + 1;
                    }
                    writable = false;
                    continue;
                }
                let Some(result) = sym.ty.as_deref() else {
                    break;
                };
                // Repeated Self nesting can grow without bound in a partial
                // expression. Defer unusually large types to the worker.
                if ty.label().len() > 512 || j - i > 256 {
                    break;
                }
                ty = substitute(&Ty::from_label(result), &ty, names);
                fact.types = vec![ty.label()];
                j += 1;
                if sym.kind == Kind::METHOD {
                    if kind(j) != K::LParen {
                        break;
                    }
                    let Some(close) = index.pairs[j] else { break };
                    j = close + 1;
                    writable = false;
                } else {
                    writable &= sym.writable;
                }
            }
            // Type annotations are not writes to their type names.
            if prev == K::Colon {
                continue;
            }
            if kind(j) == K::AssignEqual && writable && primitive(&ty) {
                assignments.insert(j, ty.clone());
            }
            if kind(j) == K::Semicolon && prev == K::AssignEqual && primitive(&ty) {
                // Let declarations with a direct literal already have a
                // precise diagnostic in the syntax index. For a variable or
                // a call, use its resolved result rather than its spelling.
                let annotated = i >= 5
                    && kind(i - 3) == K::Colon
                    && (kind(i - 5) == K::Let
                        || (i >= 6 && kind(i - 5) == K::Mutable && kind(i - 6) == K::Let));
                let expected = if annotated && (!t.is_literal() || j > i + 1) {
                    Some(Ty::simple(&ts[i - 2].value))
                } else {
                    assignments.remove(&(i - 1))
                };
                if let Some(target) =
                    expected.filter(|target| primitive(target) && !ty.converts_to(target, false))
                {
                    errors.push(issue(
                        text.range(start(t), end(&ts[j - 1])),
                        "LSP-TYPE",
                        format!("Expected {}, found {}", target.label(), ty.label()),
                    ));
                }
            }
            if !writable && ts.get(j).is_some_and(|op| op.is_assignment()) {
                errors.push(issue(
                    range(j),
                    "LSP-MUTABILITY",
                    "Assignment requires a mutable location",
                ));
            }
            if kind(j) == K::Semicolon
                && prev == K::AssignEqual
                && i >= 3
                && (kind(i - 3) == K::Let
                    || (i >= 4 && kind(i - 4) == K::Let && kind(i - 3) == K::Mutable))
                && !ty.0.is_empty()
                && ty.label().len() <= 512
            {
                let declaration = range(i - 2);
                inferred.insert(declaration.start, ty.clone());
                facts.insert(
                    declaration.start,
                    Fact {
                        range: declaration,
                        types: vec![ty.label()],
                        ..Default::default()
                    },
                );
            }
        }
        facts
    }
}
