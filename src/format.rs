//! Format whitespace around the compiler's tokens. Literal values are decoded
//! by the lexer, so always emit the original source slices, including escapes.
//! Comments live in the gaps between tokens. A final lexical comparison keeps
//! a whitespace change from turning two operators into one or a comment.
use crate::{
    analysis::{end, start, K},
    diagnostics,
    text::Text,
};
use landmark_frontend::lexer::Lexer;
use lsp_types::{FormattingOptions, TextEdit};

pub fn edits(text: &Text, options: &FormattingOptions) -> Vec<TextEdit> {
    let unit = if options.insert_spaces {
        " ".repeat(options.tab_size.clamp(1, 16) as usize)
    } else {
        "\t".into()
    };
    let Some(result) = render(text, &unit) else {
        return vec![];
    };
    if result == text.source {
        return vec![];
    }
    vec![TextEdit::new(text.range(0, text.source.len()), result)]
}

struct Writer<'a> {
    out: String,
    unit: &'a str,
    newline: &'a str,
    depth: usize,
    pending: usize,
}

impl Writer<'_> {
    fn write(&mut self, raw: &str, space: bool) {
        if self.pending > 0 && !self.out.is_empty() {
            for _ in 0..self.pending {
                self.out.push_str(self.newline);
            }
            for _ in 0..self.depth {
                self.out.push_str(self.unit);
            }
        } else if space && !self.out.is_empty() {
            self.out.push(' ');
        }
        self.pending = 0;
        self.out.push_str(raw);
    }

    /// Keep trailing comments attached to their statement. A line comment
    /// always forces a break, even when an enclosing list would fit inline.
    fn trivia(&mut self, mut gap: &str) -> Option<bool> {
        let mut comment = false;
        loop {
            let rest = gap.trim_start();
            let lines = gap[..gap.len() - rest.len()].matches('\n').count();
            if lines >= 2 && self.pending > 0 {
                self.pending = 2;
            }
            if rest.is_empty() {
                if comment && lines > 0 {
                    self.pending = self.pending.max(1);
                }
                return Some(comment);
            }
            let line = rest.starts_with("//");
            let len = if line {
                rest.find(['\r', '\n']).unwrap_or(rest.len())
            } else if rest.starts_with("/*") {
                let mut depth = 1;
                let mut n = 2;
                let bytes = rest.as_bytes();
                while depth > 0 {
                    match bytes.get(n..n + 2)? {
                        b"/*" => {
                            depth += 1;
                            n += 2;
                        }
                        b"*/" => {
                            depth -= 1;
                            n += 2;
                        }
                        _ => n += 1,
                    }
                }
                n
            } else {
                return None;
            };
            let after = self.pending;
            self.pending = if lines == 0 { 0 } else { lines.min(2) };
            self.write(&rest[..len], true);
            self.pending = if line || lines > 0 { 1 } else { after };
            comment = true;
            gap = &rest[len..];
        }
    }
}

fn tight_left(k: K) -> bool {
    matches!(
        k,
        K::DotClass
            | K::StaticReference
            | K::Colon
            | K::Comma
            | K::Semicolon
            | K::RParen
            | K::RBracket
    )
}

fn operand(k: K) -> bool {
    matches!(
        k,
        K::Identifier
            | K::This
            | K::Self_
            | K::RBracket
            | K::RParen
            | K::RBrace
            | K::TupleItem
            | K::LiteralBoolean
            | K::LiteralInt
            | K::LiteralFloat
            | K::LiteralString
            | K::LiteralCharacter
            | K::LiteralContext
    )
}

fn space(prev: K, k: K, unary: bool) -> bool {
    if tight_left(k)
        || unary
        || matches!(
            prev,
            K::DotClass | K::StaticReference | K::Annotation | K::LParen | K::LBracket | K::Not
        )
    {
        return false;
    }
    if matches!(k, K::LParen | K::LBracket) {
        return !operand(prev)
            && !matches!(
                prev,
                K::Function | K::Tuple | K::TypeOf | K::Typename | K::SizeOf | K::Comptime
            );
    }
    true
}

fn render(text: &Text, unit: &str) -> Option<String> {
    let src = &text.source;
    let mut lexer = Lexer::new(src, "");
    let tokens = lexer.tokenize();
    let mut errors = vec![];
    let (pairs, depth) = diagnostics::delimiters(text, &tokens, &mut errors);
    if !lexer.diagnostics.is_empty() || !errors.is_empty() || depth > 96 {
        return None;
    }
    let newline = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let mut w = Writer {
        out: String::new(),
        unit,
        newline,
        depth: 0,
        pending: 0,
    };
    let kind = |i: usize| tokens.get(i).map_or(K::Eof, |t| t.kind);
    let mut prev = K::Eof;
    let mut unary = false;
    let mut last = 0;
    let mut groups = vec![];
    let mut attribute_end = None;
    let mut block_end = false;
    for (i, t) in tokens.iter().enumerate() {
        let k = t.kind;
        let next = kind(i + 1);
        let gap = src.get(last..start(t))?;
        let comment = w.trivia(gap)?;
        if k == K::Eof {
            break;
        }
        let raw = src.get(start(t)..end(t))?;
        if prev == K::RBrace && block_end && !tight_left(k) && k != K::Else {
            w.pending = w
                .pending
                .max(if w.depth == 0 || gap.matches('\n').count() > 1 {
                    2
                } else {
                    1
                });
        }
        block_end = false;
        let closing = matches!(k, K::RBrace | K::RParen | K::RBracket);
        if closing {
            let expanded = groups.pop()?;
            if expanded {
                w.depth -= 1;
                w.pending = 1;
            }
            block_end = k == K::RBrace && (expanded || prev == K::LBrace);
        }
        if k == K::Annotation {
            attribute_end = if kind(i + 2) == K::LParen {
                pairs[i + 2]
            } else {
                Some(i + 1)
            };
        }
        let empty = prev == K::LBrace && k == K::RBrace && !comment;
        w.write(
            raw,
            !empty && (space(prev, k, unary) || (comment && !tight_left(k))),
        );
        if matches!(k, K::LBrace | K::LParen | K::LBracket) {
            let close = pairs[i]?;
            let group = src.get(start(t)..end(&tokens[close]))?;
            let record = k == K::LBrace && next == K::Identifier && kind(i + 2) == K::Colon;
            // Blocks and match arms use a line per statement. Keep short
            // records inline and break long argument lists at their commas.
            // Measure normalized tokens so a compact list does not change
            // layout a second time after spaces have been added. Ignore
            // commas and line breaks inside nested calls or closures.
            let mut child = i + 1;
            let mut has_comma = false;
            while child < close {
                has_comma |= kind(child) == K::Comma;
                child = pairs[child].filter(|&p| p > child).unwrap_or(child) + 1;
            }
            let width: usize = tokens[i..=close]
                .iter()
                .map(|t| end(t) - start(t) + 1)
                .sum();
            let multiline = src.get(end(t)..start(&tokens[i + 1]))?.contains('\n');
            let expanded = if k == K::LBrace {
                (close != i + 1 || !group[1..group.len() - 1].trim().is_empty())
                    && (!record || multiline || width > 80)
            } else {
                has_comma && (multiline || width + w.depth * unit.len() > 100)
            };
            groups.push(expanded);
            if expanded {
                w.depth += 1;
                w.pending = 1;
            }
        } else if k == K::Semicolon
            || (k == K::Comma && groups.last() == Some(&true))
            || attribute_end == Some(i)
        {
            w.pending = 1;
            if attribute_end == Some(i) {
                attribute_end = None;
            }
        }
        unary = k == K::Minus && !operand(prev);
        prev = k;
        last = end(t);
    }
    if !w.out.is_empty() {
        w.out.push_str(newline);
    }
    let mut check = Lexer::new(&w.out, "");
    let after = check.tokenize();
    if !check.diagnostics.is_empty()
        || tokens.len() != after.len()
        || tokens.iter().zip(&after).any(|(a, b)| {
            a.kind != b.kind || src.get(start(a)..end(a)) != w.out.get(start(b)..end(b))
        })
    {
        return None;
    }
    Some(w.out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn formatted(source: &str) -> String {
        let output = render(&Text::new(source.into()), "    ").unwrap();
        assert_eq!(render(&Text::new(output.clone()), "    ").unwrap(), output);
        output
    }

    #[test]
    fn rust_style_blocks_types_calls_and_attributes() {
        let code = r#"#operator("+") public fn add(mut this,n:int):int{if n<0{return -n;}else{this.a.b(n,2);return n+1;}}"#;
        assert_eq!(
            formatted(code),
            r#"#operator("+")
public fn add(mut this, n: int): int {
    if n < 0 {
        return -n;
    } else {
        this.a.b(n, 2);
        return n + 1;
    }
}
"#
        );
    }

    #[test]
    fn preserve_literals_comments_and_broken_edits() {
        let code = "fn f(){// hello\r\nlet x=\"🌊//{}\"; /* a /* b */ c */\r\nlet y=`a\r\nb`;}\r\n";
        let value = formatted(code);
        for raw in [
            "// hello\r\n",
            "\"🌊//{}\"",
            "/* a /* b */ c */",
            "`a\r\nb`",
        ] {
            assert!(value.contains(raw), "{value}");
        }
        assert!(render(&Text::new("fn unfinished({".into()), "    ").is_none());
    }

    #[test]
    fn format_sdk_and_fixtures_twice() {
        use std::{fs, path::Path};
        fn visit(dir: &Path) {
            for file in fs::read_dir(dir).unwrap().flatten() {
                let path = file.path();
                if file.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                if file.file_type().unwrap().is_dir() {
                    visit(&path);
                }
                if path.extension().is_none_or(|ext| ext != "lmk") {
                    continue;
                }
                let src = Text::new(fs::read_to_string(&path).unwrap());
                let first = render(&src, "    ")
                    .unwrap_or_else(|| panic!("failed to format {}", path.display()));
                let second = render(&Text::new(first.clone()), "    ").unwrap();
                if first != second {
                    let diff = first
                        .lines()
                        .zip(second.lines())
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    panic!(
                        "{} line {} {:?} {:?}",
                        path.display(),
                        diff + 1,
                        first.lines().nth(diff),
                        second.lines().nth(diff)
                    );
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        for dir in ["std", "compiler/test/src", "compiler/tests/fixtures"] {
            visit(&root.join(dir));
        }
    }
}
