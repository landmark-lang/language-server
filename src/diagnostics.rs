//! The editor owns recovery. Balanced declarations can additionally use
//! the real parser, without loading a package, following imports or running
//! comptime. One failed declaration must never consume the next declaration.
use crate::{
    analysis::{end, start, Token, K},
    text::Text,
};
use landmark_frontend::{
    ast::{AstArena, AstKind},
    config::{Diagnostic as FrontendDiagnostic, PackageManifest},
    parser::Parser,
};
use lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Range};

pub fn issue(range: Range, code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        code: Some(NumberOrString::String(code.into())),
        source: Some("landmark".into()),
        message: message.into(),
        ..Default::default()
    }
}

pub fn convert(text: &Text, tokens: &[Token], d: FrontendDiagnostic) -> Diagnostic {
    let mut range = Range::default();
    if let Some(span) = &d.primary_span {
        let a = span.start as usize;
        let b = span.end as usize;
        range = text.range(a, b.saturating_add(1));
        if d.code.starts_with("LEX") {
            // The lexer reports some errors at the cursor *after* scanning
            // a token. Match by its original line/column when available.
            let i = tokens.partition_point(|t| start(t) < a);
            if let Some(t) = tokens[i.saturating_sub(1)..]
                .first()
                .filter(|t| t.span.line == span.line && t.span.column == span.column && end(t) == a)
            {
                range = text.range(start(t), end(t));
            } else if a >= text.source.len()
                || d.message.contains("escape")
                || d.message.contains("codepoint")
            {
                let before =
                    &text.source[..text.source.floor_char_boundary(a.min(text.source.len()))];
                let at = if d.message.contains("escape") || d.message.contains("codepoint") {
                    before.rfind('\\').unwrap_or(a)
                } else {
                    before.char_indices().next_back().map_or(0, |p| p.0)
                };
                range = text.range(at, a);
            }
        }
    }
    let error = d.is_error();
    let mut diagnostic = issue(range, d.code, d.message);
    if !error {
        diagnostic.severity = Some(DiagnosticSeverity::WARNING);
    }
    diagnostic
}

/// Keep a matching table even for an unfinished function. When a different
/// closer arrives, recover at the closest compatible opener and diagnose the
/// skipped opener rather than marking the rest of the file as mismatched.
pub fn delimiters(
    text: &Text,
    tokens: &[Token],
    errors: &mut Vec<Diagnostic>,
) -> (Vec<Option<usize>>, usize) {
    let mut pairs = vec![None; tokens.len()];
    let mut stack: Vec<(usize, K)> = Vec::new();
    // Track counts so a long sequence of unmatched closers cannot rescan
    // the entire opener stack once per character.
    let mut counts = std::collections::HashMap::<K, usize>::new();
    let mut deepest = 0;
    let report = |errors: &mut Vec<Diagnostic>, i: usize, msg: String| {
        if errors.len() < 40 {
            errors.push(issue(
                text.range(start(&tokens[i]), end(&tokens[i])),
                "LSP-DELIMITER",
                msg,
            ));
        }
    };
    for (i, t) in tokens.iter().enumerate() {
        let close = match t.kind {
            K::LBrace => K::RBrace,
            K::LBracket => K::RBracket,
            K::LParen => K::RParen,
            K::RBrace | K::RBracket | K::RParen => {
                if counts.get(&t.kind).copied().unwrap_or(0) != 0 {
                    while stack.last().is_some_and(|(_, k)| *k != t.kind) {
                        let (j, k) = stack.pop().unwrap();
                        *counts.get_mut(&k).unwrap() -= 1;
                        report(
                            errors,
                            j,
                            format!("Unclosed '{}' before '{}'", tokens[j].value, t.value),
                        );
                    }
                    let (j, _) = stack.pop().unwrap();
                    *counts.get_mut(&t.kind).unwrap() -= 1;
                    pairs[i] = Some(j);
                    pairs[j] = Some(i);
                } else {
                    report(errors, i, format!("Unexpected '{}'", t.value));
                }
                continue;
            }
            _ => continue,
        };
        stack.push((i, close));
        *counts.entry(close).or_default() += 1;
        deepest = deepest.max(stack.len());
    }
    for (i, _) in stack.into_iter().rev().take(8) {
        report(errors, i, format!("Unclosed '{}'", tokens[i].value));
    }
    (pairs, deepest)
}

/// Use the compiler's declaration entry point. parse_namespace would read
/// files, auto-import std and see stale contents for unsaved dependencies.
pub fn syntax(
    text: &Text,
    tokens: Vec<Token>,
    namespace: &str,
    errors: &mut Vec<Diagnostic>,
) -> Vec<Token> {
    let mut parser = Parser::new(String::new(), PackageManifest::default());
    parser.file = namespace.into();
    parser.tokens = tokens;
    let mut arena = AstArena::new();
    let root = arena.init_ast(AstKind::Namespace, namespace, None, None, 1, 1);
    let node = arena.get_mut(root).unwrap();
    node.alias = namespace.into();
    node.id = namespace.into();
    while parser.next().kind != K::Eof && errors.len() < 40 {
        let i = parser.cursor;
        let result = match parser.next().kind {
            K::Include => parser.parse_import_syntax(),
            K::Semicolon => {
                parser.cursor += 1;
                continue;
            }
            _ => parser
                .parse_statement_in_namespace(&mut arena, root)
                .and_then(|child| {
                    child.map(|_| ()).ok_or_else(|| {
                        parser.error("PARSE-NS-001", "Expected a declaration or import")
                    })
                }),
        };
        if let Err(e) = result {
            errors.push(convert(text, &parser.tokens, e.diagnostic));
            // Recover from the start of the broken item, including any block
            // that the parser partially consumed. Always advance one token.
            parser.cursor = i;
            let mut braces = 0usize;
            while parser.next().kind != K::Eof {
                let k = parser.next().kind;
                if parser.cursor > i
                    && braces == 0
                    && matches!(
                        k,
                        K::Function | K::Class | K::Base | K::Enum | K::Implement | K::Include
                    )
                {
                    break;
                }
                parser.cursor += 1;
                match k {
                    K::LBrace => braces += 1,
                    K::RBrace => {
                        braces = braces.saturating_sub(1);
                        if braces == 0 {
                            break;
                        }
                    }
                    K::Semicolon if braces == 0 => break,
                    _ => {}
                }
            }
        }
        if parser.cursor <= i {
            parser.cursor += 1;
        }
    }
    for diagnostic in parser.diagnostics.into_iter().take(40) {
        errors.push(convert(text, &parser.tokens, diagnostic));
    }
    parser.tokens
}
