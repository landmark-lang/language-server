//! Attach Markdown to declarations in the tolerant index. The compiler
//! already skips comments, so inspect only gaps between its tokens. This
//! also keeps comment markers inside literals out of the documentation.
use crate::analysis::{end, start, Token, K};
use serde_json::{json, Value};

#[derive(Debug, Default)]
pub struct Documentation {
    pub markdown: String,
    params: Vec<(String, String)>,
}

impl Documentation {
    /// Attributes and declaration modifiers can intervene between the
    /// comment and the declaration. Use balanced attribute arguments so
    /// a closing parenthesis from an unrelated call cannot be consumed.
    pub fn before(source: &str, tokens: &[Token], pairs: &[Option<usize>], mut i: usize) -> Self {
        let mut docs = Self::default();
        while i > 0 {
            let last = &tokens[i - 1];
            if matches!(
                last.value.as_str(),
                "internal"
                    | "__library__"
                    | "classified"
                    | "exclusive"
                    | "export"
                    | "public"
                    | "comptime"
                    | "foreign"
                    | "final"
                    | "unsafe"
                    | "__declared"
            ) {
                i -= 1;
                continue;
            }
            let next = if last.kind == K::RParen {
                pairs[i - 1].unwrap_or(i)
            } else {
                i
            };
            if next >= 2 && tokens[next - 2].kind == K::Annotation {
                i = next - 2;
            } else {
                break;
            }
        }
        let from = i.checked_sub(1).map_or(0, |p| end(&tokens[p]));
        let mut gap = &source[from..start(&tokens[i])];
        if !gap.contains('/') {
            return docs;
        }
        let mut lines = Vec::new();
        let mut leading = i == 0 || tokens[i - 1].kind == K::LBrace;
        while !gap.is_empty() {
            let rest = gap.trim_start();
            let breaks = gap[..gap.len() - rest.len()].matches('\n').count();
            if breaks > 1 {
                lines.clear();
            }
            leading |= breaks > 0;
            if rest.is_empty() {
                break;
            }
            if rest.starts_with("//") {
                let len = rest.find(['\n', '\r']).unwrap_or(rest.len());
                if leading && rest.starts_with("///") && !rest.starts_with("////") {
                    lines.push(strip_space(&rest[3..len]));
                } else {
                    lines.clear();
                }
                gap = &rest[len..];
            } else if rest.starts_with("/*") {
                let Some(len) = block_len(rest) else {
                    return docs;
                };
                if leading && len > 4 && rest.starts_with("/**") && !rest.starts_with("/***") {
                    let body = &rest[3..len - 2];
                    let mut parts = body.lines();
                    if let Some(first) = parts.next() {
                        lines.push(strip_space(first));
                    }
                    // Strip the shared margin, preserving indentation in
                    // fenced code and Markdown emphasis in unstarred blocks.
                    let margin = parts
                        .clone()
                        .filter(|line| !line.trim().is_empty())
                        .map(|line| line.len() - line.trim_start().len())
                        .min()
                        .unwrap_or(0);
                    for line in parts {
                        let content = line.get(margin..).unwrap_or("");
                        lines.push(if content == "*" {
                            ""
                        } else {
                            content.strip_prefix("* ").unwrap_or(content)
                        });
                    }
                } else {
                    lines.clear();
                }
                gap = &rest[len..];
            } else {
                return docs;
            }
            leading = false;
        }
        docs.render(lines);
        docs
    }

    // Render tags outside code fences. Preserve Markdown line breaks and
    // indentation inside examples, including empty documentation lines.
    fn render(&mut self, lines: Vec<&str>) {
        let mut fence = None;
        let mut output = vec![];
        for line in lines {
            let trimmed = line.trim_start();
            if let Some(marker) = fence {
                if trimmed.starts_with(marker) {
                    fence = None;
                }
            } else if let Some(marker) = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m))
            {
                fence = Some(marker);
            } else if let Some(param) = line.strip_prefix("@param ") {
                let (name, description) = param
                    .trim()
                    .split_once(char::is_whitespace)
                    .unwrap_or((param.trim(), ""));
                let name = name.trim_end_matches(':');
                let description = description.trim().trim_start_matches("- ");
                self.params.push((name.to_owned(), description.to_owned()));
                output.push(format!("\n**`{name}`** — {description}"));
                continue;
            } else if let Some(value) = line
                .strip_prefix("@returns ")
                .or_else(|| line.strip_prefix("@return "))
            {
                output.push(format!("\n**Returns** {value}"));
                continue;
            }
            output.push(line.to_owned());
        }
        self.markdown = output.join("\n").trim().to_owned();
    }

    /// The argument is also a lexical variable inside the function.
    pub fn for_parameter(&self, name: &str) -> Self {
        Self {
            markdown: self.parameter(name).unwrap_or_default().to_owned(),
            ..Self::default()
        }
    }

    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, doc)| doc.as_str())
    }
}

fn strip_space(line: &str) -> &str {
    line.strip_prefix(' ').unwrap_or(line)
}

fn block_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 1;
    let mut i = 2;
    while depth > 0 {
        match bytes.get(i..i + 2)? {
            b"/*" => {
                depth += 1;
                i += 2;
            }
            b"*/" => {
                depth -= 1;
                i += 2;
            }
            _ => i += 1,
        }
    }
    Some(i)
}

pub fn markup(text: &str) -> Value {
    json!({"kind":"markdown", "value":text})
}

/// Preserve the original short hover when a declaration has no docs.
pub fn hover(detail: &str, docs: Option<&Documentation>) -> Value {
    match docs.filter(|d| !d.markdown.is_empty()) {
        Some(doc) => markup(&format!("```lmk\n{detail}\n```\n\n{}", doc.markdown)),
        None => json!({"language":"lmk","value":detail}),
    }
}

/// Keep the actual parameter names and labels even after a closed
/// dependency releases its token list. The receiver is implicit at calls.
#[derive(Debug)]
pub struct Signature {
    pub label: String,
    pub arguments: Vec<(String, String)>,
}

impl Signature {
    pub fn new(
        source: &str,
        tokens: &[Token],
        begin: usize,
        open: usize,
        close: usize,
        stop: usize,
    ) -> Self {
        let text = |a: usize, b: usize| {
            source[start(&tokens[a])..start(&tokens[b])]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut arguments = vec![];
        let mut at = open + 1;
        let mut depth = 0usize;
        for i in open + 1..=close {
            if i == close || (tokens[i].kind == K::Comma && depth == 0) {
                if at < i && !tokens[at..i].iter().any(|t| t.kind == K::This) {
                    let name = tokens[at..i]
                        .windows(2)
                        .find(|p| p[1].kind == K::Colon)
                        .map_or("", |p| &p[0].value);
                    arguments.push((name.to_owned(), text(at, i)));
                }
                at = i + 1;
            } else {
                match tokens[i].kind {
                    K::LBracket | K::LParen => depth += 1,
                    K::RBracket | K::RParen => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
        let args = arguments
            .iter()
            .map(|(_, label)| label.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if close < stop {
            text(close + 1, stop)
        } else {
            String::new()
        };
        Self {
            label: format!("{}({args}){suffix}", text(begin, open)),
            arguments,
        }
    }
}
