use super::*;
use crate::analysis::Analysis;
use lsp_types::{Position, Range, TextDocumentContentChangeEvent};
use std::{fs, path::Path};

#[test]
fn edits_are_utf16_sequential_and_atomic() {
    let text = Text::new("🌊a\r\nx".into());
    assert_eq!(text.offset(Position::new(0, 1)), None);
    assert_eq!(text.position(4), Position::new(0, 2));
    assert_eq!(text.position(6), Position::new(0, 3));
    let replace = |a, b, s: &str| TextDocumentContentChangeEvent {
        range: Some(Range::new(Position::new(0, a), Position::new(0, b))),
        range_length: None,
        text: s.into(),
    };
    assert!(text
        .edited(vec![replace(2, 3, "b"), replace(1, 2, "c")])
        .is_none());
    let next = text
        .edited(vec![replace(2, 3, "bb"), replace(3, 4, "c")])
        .unwrap();
    assert_eq!(next.source, "🌊bc\r\nx");
    assert_eq!(next.offset(Position::new(1, 0)), Some(8));
}

#[test]
fn editing_through_unfinished_constructs_preserves_the_outline() {
    let code = r#"fn first(n: int): Task[int] {
    lifetime request;
    return spawn(request, fn(): int { return n + 1; });
}
class Box[type T] { public value: T; }
fn last() { let item = "🌊"; /* nested /* ! */ */ }"#;
    for (i, _) in code.char_indices() {
        let text = Text::new(code[..i].into());
        let index = Analysis::new(&text, "editor");
        if i >= 8 {
            assert!(index.symbols.iter().any(|s| s.name == "first"), "{i}");
        }
        for d in index.diagnostics {
            assert!(text.offset(d.range.start).is_some() && text.offset(d.range.end).is_some());
        }
    }
    for prefix in [
        "fn broken( { let x = ; ",
        "fn broken() { let x = ; } ",
        "class { } ",
    ] {
        let index = Analysis::new(&Text::new(format!("{prefix}fn after() {{}}")), "editor");
        assert!(!index.diagnostics.is_empty(), "{prefix}");
        assert!(index.symbols.iter().any(|s| s.name == "after"));
    }
}

#[test]
fn valid_sdk_examples_and_fixtures_have_clean_diagnostics() {
    fn visit(path: &Path, ws: &mut Workspace, issues: &mut Vec<String>) {
        for item in fs::read_dir(path).unwrap() {
            let entry = item.unwrap();
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                visit(&path, ws, issues);
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "lmk") {
                continue;
            }
            let uri = Url::from_file_path(&path).unwrap();
            ws.open.insert(
                uri.clone(),
                Buffer {
                    text: Text::new(fs::read_to_string(&path).unwrap()),
                    version: 1,
                },
            );
            for d in ws.analyze(&uri).unwrap().1.into_iter().take(3) {
                issues.push(format!(
                    "{}:{} {}",
                    path.display(),
                    d.range.start.line + 1,
                    d.message
                ));
            }
            ws.close(&uri);
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut ws = Workspace::new(vec![root.into()], Some(root.join("std")));
    assert!(!ws.prelude.is_empty());
    let mut issues = vec![];
    for folder in ["std", "compiler/test/src", "compiler/tests/fixtures"] {
        visit(&root.join(folder), &mut ws, &mut issues);
    }
    assert!(issues.is_empty(), "{}", issues.join("\n"));
}

#[test]
fn completion_respects_receivers_lexical_scope_and_trivia() {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("std");
    let mut ws = Workspace::new(vec![], Some(sdk));
    let uri = "untitled:example".parse::<Url>().unwrap();
    let mut labels = |source: &str| {
        let text = Text::new(source.into());
        let pos = text.position(source.len());
        ws.open.insert(uri.clone(), Buffer { text, version: 1 });
        ws.analyze(&uri);
        ws.query("textDocument/completion", &uri, pos)
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["label"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let static_ref = labels("fn main() { Ref[int]::");
    assert!(static_ref.contains(&"of".to_owned()) && !static_ref.contains(&"deref".to_owned()));
    let task = labels("fn main(p: Ref[int]) { if true { let p: Task[int]; p.");
    assert!(task.contains(&"cancel".to_owned()) && !task.contains(&"deref".to_owned()));
    let reference = labels("fn main(p: Ref[int]) { if true { let p: Task[int]; } p.");
    assert!(reference.contains(&"deref".to_owned()) && !reference.contains(&"of".to_owned()));
    assert_eq!(labels("fn main() { Option[int]::"), ["None", "Some"]);
    assert!(labels("#").contains(&"operator".to_owned()));
    assert!(labels("fn main(){ /* outer /* nested */ ").is_empty());
    assert!(labels("fn main(){ // comment").is_empty());
    assert!(labels("fn main(){ let s = \"some text").is_empty());
    let global = labels("fn main(){ /* // */ ");
    assert!(global.contains(&"__local".to_owned()) && !global.contains(&"null".to_owned()));
}

#[test]
fn recovery_is_bounded_and_keeps_compiler_import_checks() {
    let text = Text::new(format!(
        "{}{}fn tail() {{}}",
        "(".repeat(5000),
        "]".repeat(5000)
    ));
    let index = Analysis::new(&text, "editor");
    assert_eq!(index.diagnostics.len(), 40);
    assert!(index.symbols.iter().any(|s| s.name == "tail"));
    for code in [
        "import \"self:main\";",
        "import \"std:../unsafe\";",
        "import \"self:demo\" as ;",
    ] {
        let index = Analysis::new(&Text::new(code.into()), "editor");
        assert!(!index.diagnostics.is_empty(), "{code}");
    }
}

#[test]
fn chains_and_permissions_survive_unspecialized_and_partial_bodies() {
    let mut ws = Workspace::default();
    let uri: Url = "untitled:chains".parse().unwrap();
    let source = r#"class Child {
    public value: int;
    exclusive hidden: int;
    exclusive fn secret(this): int {return this.hidden;}
    public fn read(this): int {return this.value;}
}
class Cell[type T] {
    public value: T;
    public fn get(this): T { return this.value; }
}
class Parent[type T] {
    public child: Child;
    public link: Cell[Child];
    public fn fetch(this): Child { return this.child; }
    public fn inspect(this) {
        let n = this.child.value;
        n += 1;
        this.child.value = 2;
        let privateField = this.fetch().hidden;
        let privateCall = this.child.secret();
        let nested = this.link.get().read();
        let viaCall = this.fetch().value;
        let mut count = this.child.read();
        count = 1;
        let local = this.fetch();
        local."#;
    let pos = |s: &str| {
        Text::new(source.into()).position(source.find(s).unwrap() + s.rfind('.').unwrap() + 1)
    };
    ws.open.insert(
        uri.clone(),
        Buffer {
            text: Text::new(source.into()),
            version: 1,
        },
    );
    let issues = ws.analyze(&uri).unwrap().1;
    let messages: Vec<_> = issues.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        messages
            .iter()
            .filter(|m| m.contains("mutable location"))
            .count(),
        2,
        "{messages:?}"
    );
    assert!(
        messages.contains(&"Cannot access exclusive Child.hidden"),
        "{messages:?}"
    );
    assert!(
        messages.contains(&"Cannot access exclusive Child.secret"),
        "{messages:?}"
    );
    for chain in [
        "this.child.value",
        "this.fetch().value",
        "this.child.read",
        "this.link.get().read",
    ] {
        let hover = ws.query("textDocument/hover", &uri, pos(chain));
        assert!(
            hover["contents"]["value"]
                .as_str()
                .is_some_and(|v| v.contains("int")),
            "{chain} {hover}"
        );
        let target = ws.query("textDocument/definition", &uri, pos(chain));
        assert_eq!(target["uri"], uri.as_str(), "{chain} {target}");
    }
    let point = ws.open[&uri].text.position(source.len());
    let completion = ws.query("textDocument/completion", &uri, point);
    let labels: Vec<_> = completion
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["read", "value"]);
}

#[test]
fn generic_library_method_cannot_reach_exclusive_string_helper() {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("std");
    let path = sdk.join("collection/linear.lmk");
    let uri = Url::from_file_path(&path).unwrap();
    let mut ws = Workspace::new(vec![sdk], None);
    let source = fs::read_to_string(path).unwrap().replace(
        "public fn pop(mut this): Option[T] {",
        r#"public fn pop(mut this): Option[T] {
        let s = "hello";
        s.equalRange(0, 1, s);
        s = "changed";"#,
    );
    ws.open.insert(
        uri.clone(),
        Buffer {
            text: Text::new(source),
            version: 1,
        },
    );
    let issues = ws.analyze(&uri).unwrap().1;
    assert!(
        issues
            .iter()
            .any(|d| d.message == "Cannot access exclusive string.equalRange"),
        "{issues:?}"
    );
    assert!(issues
        .iter()
        .any(|d| d.message.contains("mutable location")));
}
