//! Landmark spans use inclusive byte offsets. LSP uses half-open UTF-16
//! ranges. Keep the conversion at this boundary, including CRLF handling.
use lsp_types::{Position, Range, TextDocumentContentChangeEvent};

pub struct Text {
    pub source: String,
    lines: Vec<usize>,
    /// Byte offset and cumulative UTF-8 minus UTF-16 length after each
    /// non-ASCII scalar. Ordinary source files need no extra allocation.
    wide: Vec<(usize, usize)>,
}

impl Text {
    pub fn new(source: String) -> Self {
        let mut lines = vec![0];
        lines.extend(source.match_indices('\n').map(|(i, _)| i + 1));
        let mut wide = vec![];
        let mut delta = 0;
        if !source.is_ascii() {
            for (i, ch) in source.char_indices().filter(|(_, ch)| !ch.is_ascii()) {
                delta += ch.len_utf8() - ch.len_utf16();
                wide.push((i + ch.len_utf8(), delta));
            }
        }
        Self {
            source,
            lines,
            wide,
        }
    }

    fn line(&self, n: usize) -> Option<&str> {
        let start = *self.lines.get(n)?;
        let end = self.lines.get(n + 1).copied().unwrap_or(self.source.len());
        Some(self.source[start..end].trim_end_matches(['\r', '\n']))
    }

    pub fn offset(&self, pos: Position) -> Option<usize> {
        let n = pos.line as usize;
        let line = self.line(n)?;
        let mut left = pos.character as usize;
        for (i, ch) in line.char_indices() {
            if left == 0 {
                return Some(self.lines[n] + i);
            }
            // Never turn half of a surrogate pair into an invalid UTF-8 edit.
            left = left.checked_sub(ch.len_utf16())?;
        }
        (left == 0).then_some(self.lines[n] + line.len())
    }

    pub fn position(&self, offset: usize) -> Position {
        let offset = self
            .source
            .floor_char_boundary(offset.min(self.source.len()));
        let n = self.lines.partition_point(|&s| s <= offset) - 1;
        let line = self.line(n).unwrap();
        let bytes = (offset - self.lines[n]).min(line.len());
        // Do not repeatedly encode the prefix of long lines when building
        // ranges for thousands of declarations in generated code.
        let units = |at: usize| {
            let count = self.wide.partition_point(|&(end, _)| end <= at);
            at - if count == 0 {
                0
            } else {
                self.wide[count - 1].1
            }
        };
        let columns = units(self.lines[n] + bytes) - units(self.lines[n]);
        Position::new(n as u32, columns as u32)
    }

    pub fn range(&self, start: usize, end: usize) -> Range {
        Range::new(self.position(start), self.position(end))
    }

    /// Edits in a single notification are sequential. Construct a candidate
    /// snapshot so a bad range cannot commit a partial version to the cache.
    pub fn edited(&self, changes: Vec<TextDocumentContentChangeEvent>) -> Option<Self> {
        let mut next = None;
        for change in changes {
            next = Some(if let Some(range) = change.range {
                let old = next.as_ref().unwrap_or(self);
                let start = old.offset(range.start)?;
                let end = old.offset(range.end)?;
                let mut source = String::with_capacity(
                    old.source.len().checked_sub(end.checked_sub(start)?)? + change.text.len(),
                );
                source.push_str(&old.source[..start]);
                source.push_str(&change.text);
                source.push_str(&old.source[end..]);
                Self::new(source)
            } else {
                Self::new(change.text)
            });
        }
        next
    }
}
