//! Translate editor indentation preferences and UTF-16 edit ranges at the
//! LSP boundary. An unfinished document may not yet be safe to reformat.
use crate::text::Text;
use landmark_frontend::formatter::format_source;
use lsp_types::{FormattingOptions, TextEdit};

pub fn edits(text: &Text, options: &FormattingOptions) -> Vec<TextEdit> {
    let unit = if options.insert_spaces {
        " ".repeat(options.tab_size.clamp(1, 16) as usize)
    } else {
        "\t".into()
    };
    let Ok(result) = format_source(&text.source, &unit) else {
        return vec![];
    };
    if result == text.source {
        return vec![];
    }
    vec![TextEdit::new(text.range(0, text.source.len()), result)]
}

#[cfg(test)]
mod tests {
    use super::*;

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
                let src = fs::read_to_string(&path).unwrap();
                let first = format_source(&src, "    ")
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                let second = format_source(&first, "    ").unwrap();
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
