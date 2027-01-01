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
            // Check the documentation the editor actually receives. A comment
            // separated from a declaration or lost behind attributes also fails.
            let index = &ws.index[&uri];
            if index.standard_root.is_some() {
                use landmark_frontend::ast::{
                    SCOPE_CLASSIFIED, SCOPE_EXCLUSIVE, SCOPE_INTERNAL, SCOPE_LIBRARY,
                };
                for symbol in &index.symbols {
                    if symbol.local.is_none()
                        && symbol.scope
                            & (SCOPE_EXCLUSIVE | SCOPE_INTERNAL | SCOPE_CLASSIFIED | SCOPE_LIBRARY)
                            == 0
                        && symbol.docs.markdown.trim().is_empty()
                    {
                        issues.push(format!(
                            "{}:{} missing API documentation for {}",
                            path.display(),
                            symbol.selection.start.line + 1,
                            symbol.name
                        ));
                    }
                }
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
    // Before semantic resolution the static receiver is Thread, but
    // the binding holds the joining task.
    let join = labels("fn main(){ let join = Thread::start(__local, entry); join.");
    assert!(
        join.iter().any(|label| label == "cancel") && join.iter().any(|label| label == "outcome")
    );
    let reference = labels("fn main(p: Ref[int]) { if true { let p: Task[int]; } p.");
    assert!(reference.contains(&"deref".to_owned()) && !reference.contains(&"of".to_owned()));
    assert_eq!(labels("fn main() { Option[int]::"), ["None", "Some"]);
    let attributes = labels("#");
    for label in ["operator", "header", "symbol", "cSize", "cMutable"] {
        assert!(attributes.iter().any(|s| s == label));
    }
    assert!(!attributes.iter().any(|s| s == "native" || s == "intrinsic"));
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
    // The injected call needs the string module even when List itself
    // uses only arrays. Keep that dependency local to this test buffer.
    let source = format!("import \"std:lmk/string\";\n{source}");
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

#[test]
fn documentation_is_adjacent_and_survives_partial_declarations() {
    let source = r#"/// A **documented** type.
final class Holder {
    /** The current value. */
    public value: int;
    // private implementation comment
    public ignored: int;
    /// A method.
    ///
    /// ```lmk
    /// @param example unchanged
    /// ```
    /// @param transform Update the value.
    /// @returns The result.
    #operator("+")
    public fn update(this, transform: fn(int, int) => int): int { return 0; }
}
/// Detached.

fn missing() {}
fn before() {} /// trailing comment
fn after() {}
/* /** nested doc marker */ */
fn ordinary() {}
/**
 * A 🌊 across
 * multiple lines.
 */
fn partial(n: int"#;
    let index = Analysis::new(&Text::new(source.replace('\n', "\r\n")), "editor");
    let symbol = |name: &str| index.symbols.iter().find(|s| s.name == name).unwrap();
    assert_eq!(symbol("Holder").docs.markdown, "A **documented** type.");
    assert_eq!(symbol("value").docs.markdown, "The current value.");
    for name in ["ignored", "missing", "after", "ordinary"] {
        assert!(symbol(name).docs.markdown.is_empty(), "{name}");
    }
    let method = symbol("update");
    assert_eq!(
        method.docs.parameter("transform"),
        Some("Update the value.")
    );
    assert!(method.docs.parameter("example").is_none());
    assert!(method.docs.markdown.contains("@param example unchanged"));
    assert_eq!(method.signature.as_ref().unwrap().arguments.len(), 1);
    assert_eq!(
        symbol("partial").docs.markdown,
        "A 🌊 across\nmultiple lines."
    );
}

#[test]
fn signature_help_counts_only_arguments_of_the_current_call() {
    let mut ws = Workspace::default();
    let uri: Url = "untitled:docs".parse().unwrap();
    let source = r#"class Widget {
    /// Paint the widget.
    /// @param name The display name.
    public fn paint(this, points: Array[int], name: string) {}
}
fn main() { let w: Widget; w.paint([1, 2], "🌊,")"#;
    ws.open.insert(
        uri.clone(),
        Buffer {
            text: Text::new(source.into()),
            version: 1,
        },
    );
    ws.analyze(&uri).unwrap();
    let query = |at: usize| {
        ws.query(
            "textDocument/signatureHelp",
            &uri,
            ws.open[&uri].text.position(at),
        )
    };
    let help = query(source.len() - 1);
    assert_eq!(help["activeParameter"], 1, "{help}");
    assert_eq!(
        help["signatures"][0]["label"],
        "fn paint(points: Array[int], name: string)"
    );
    assert_eq!(
        help["signatures"][0]["parameters"][1]["documentation"]["value"],
        "The display name."
    );
    assert!(query(source.len()).is_null());
    assert_eq!(
        query(source.find("[1, 2]").unwrap() + 4)["activeParameter"],
        0
    );
}

/// Dependencies release their tokens. The receiver contract and the
/// explicit call parameters must still be available for editor queries.
#[test]
fn comptime_receiver_survives_dependency_indexing() {
    let source = "class Meter { public fn measure(comptime this, n: int): int {return n;}
        public fn make(comptime n: int): Self {return Self {};} }";
    let index = Analysis::dependency(&Text::new(source.into()), "meter");
    let find = |name: &str| index.symbols.iter().find(|s| s.name == name).unwrap();
    let method = find("measure");
    assert!(method.instance && method.comptime_receiver && !method.writable);
    assert_eq!(method.signature.as_ref().unwrap().arguments.len(), 1);
    assert!(!find("make").instance && !find("make").comptime_receiver);
    let invalid = Text::new("class Meter { fn edit(comptime mut this) {} }".into());
    assert!(Analysis::new(&invalid, "meter")
        .diagnostics
        .iter()
        .any(|d| d.message.contains("comptime receiver cannot be mutable")));
}

/// Check the declaration index while the body is still incomplete and
/// the compiler has no concrete specialization for this generic method.
#[test]
fn comptime_receiver_queries_in_partial_methods() {
    let mut ws = Workspace::new(vec![], None);
    let uri: Url = "untitled:receiver".parse().unwrap();
    let source = r#"class Meter[type T] {
    public value: T;
    public fn scale(comptime this, a: int, b: int): Self {return this;}
    public fn next(this): Self {return this;}
    public fn next(comptime this): Self {return this;}
    public fn make(comptime n: int): Self {return Self {};}
}
impl Meter { public fn inspect(comptime this) {
    Self::make(1);
    this.scale(1, 2).next()."#;
    let text = Text::new(source.into());
    ws.open.insert(uri.clone(), Buffer { text, version: 1 });
    ws.analyze(&uri).unwrap();
    let query = |method: &str, offset| ws.query(method, &uri, ws.open[&uri].text.position(offset));
    let end = query("textDocument/completion", source.len());
    let items = end.as_array().unwrap();
    assert!(items.iter().any(|i| i["label"] == "value"), "{end}");
    assert!(items
        .iter()
        .any(|i| i["label"] == "scale" && i["detail"].as_str().unwrap().contains("comptime this")));
    assert!(!items.iter().any(|i| i["label"] == "make"));
    let statics = query(
        "textDocument/completion",
        source.find("::make").unwrap() + 2,
    );
    let items = statics.as_array().unwrap();
    assert!(items.iter().any(|i| i["label"] == "make"), "{statics}");
    assert!(!items.iter().any(|i| i["label"] == "scale"));
    let receiver = source.rfind("this.scale").unwrap();
    let hover = query("textDocument/hover", receiver);
    assert!(
        hover.to_string().contains("comptime this: Meter[T]"),
        "{hover}"
    );
    let def = query("textDocument/definition", receiver + 5);
    assert_eq!(def["range"]["start"]["line"], 2, "{def}");
    let help = query(
        "textDocument/signatureHelp",
        source.find("2).next").unwrap(),
    );
    assert_eq!(help["activeParameter"], 1, "{help}");
    let sig = &help["signatures"][0];
    assert_eq!(sig["parameters"].as_array().unwrap().len(), 2);
    assert!(sig["documentation"]["value"]
        .as_str()
        .unwrap()
        .contains("comptime this"));
}

/// The compound completion belongs only at the first parameter of a method.
#[test]
fn receiver_completion_does_not_leak_into_calls() {
    let uri: Url = "untitled:slot".parse().unwrap();
    for (source, label, wanted) in [
        ("class A { fn f[type T](", "comptime this", true),
        ("class A { fn f(comptime ", "this", true),
        ("class A { fn f(n: int, ", "comptime this", false),
        ("fn f(", "comptime this", false),
        ("class A { fn f(this) { f(", "comptime this", false),
    ] {
        let mut ws = Workspace::new(vec![], None);
        let text = Text::new(source.to_owned());
        let pos = text.position(source.len());
        ws.open.insert(uri.clone(), Buffer { text, version: 1 });
        ws.analyze(&uri).unwrap();
        let items = ws.query("textDocument/completion", &uri, pos);
        assert_eq!(
            items
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["label"] == label
                    && item["detail"]
                        .as_str()
                        .is_some_and(|s| s.contains("known at compile time"))),
            wanted,
            "{source}"
        );
    }
}

/// Core and hosted packages can be open in the same workspace. A manifest
/// reload must update completion even if the document has no imports.
#[test]
fn core_completion_and_unsafe_signatures() {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("std");
    let root = std::env::temp_dir().join(format!("lmk core index {}", std::process::id()));
    fs::create_dir_all(root.join("src")).unwrap();
    let manifest = root.join("config.json");
    fs::write(&manifest, r#"{"name":"small","prelude":"core"}"#).unwrap();
    let uri = Url::from_file_path(root.join("src/main.lmk")).unwrap();
    let mut ws = Workspace::new(vec![root.clone()], Some(sdk));
    let text=Text::new("/// Check a C header.\n#header(\"my.h\") unsafe foreign fn probe(value:int):int;\nfn main(){ ".into());
    let pos = text.position(text.source.len());
    ws.open.insert(uri.clone(), Buffer { text, version: 1 });
    ws.analyze(&uri);
    let check = |ws: &Workspace, name: &str| {
        ws.query("textDocument/completion", &uri, pos)
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["label"] == name)
    };
    assert!(check(&ws, "Option") && !check(&ws, "Console"));
    let decl = ws.index[&uri]
        .symbols
        .iter()
        .find(|s| s.name == "probe")
        .unwrap();
    assert!(decl.detail.starts_with("unsafe foreign fn"));
    assert_eq!(decl.docs.markdown, "Check a C header.");
    assert!(decl
        .signature
        .as_ref()
        .unwrap()
        .label
        .starts_with("unsafe foreign fn"));
    fs::write(manifest, r#"{"name":"small"}"#).unwrap();
    ws.relink(&uri);
    assert!(check(&ws, "Console"));
    fs::remove_dir_all(root).unwrap();
}

/// Partial buffers still have enough information for primitive assignments,
/// including a result flowing through a method and property chain.
#[test]
fn local_conversion_checks_without_an_sdk() {
    let mut ws = Workspace::default();
    let uri: Url = "untitled:types".parse().unwrap();
    let src = r#"class Leaf { public n: int; }
class Tree { public fn leaf(this): Leaf { let v: Leaf; return v; } }
fn main() {
    let tree: Tree;
    let text: string = tree.leaf().n;
    let flag = true;
    let mut n: int = flag;
    n = "bad";
    let ok: float64 = 4;
    let converted: string = n as string;
    tree.
"#;
    ws.open.insert(
        uri.clone(),
        Buffer {
            text: Text::new(src.into()),
            version: 1,
        },
    );
    let issues = ws.analyze(&uri).unwrap().1;
    let lines: Vec<_> = issues.iter().filter(|d| matches!(&d.code, Some(lsp_types::NumberOrString::String(code)) if code == "LSP-TYPE"))
        .map(|d| d.range.start.line).collect();
    assert_eq!(lines, [4, 6, 7], "{issues:?}");
}

/// The fast index must distinguish an SDK sibling from a consumer even in a
/// single workspace, before the background compiler sees a complete body.
#[test]
fn library_scope_in_partial_buffers() {
    let root = std::env::temp_dir().join(format!("lmk_library_{}", std::process::id()));
    let sdk = root.join("std");
    fs::create_dir_all(&sdk).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        sdk.join("vault.lmk"),
        r#"
        class Vault {
            /// Only other SDK modules can read this.
            __library__ public fn read(this): int {return 1;}
            public fn visible(this): int {return 2;}
        }
        __library__ impl Vault { fn extra(this) {} }
        __library__ fn helper() {}
    "#,
    )
    .unwrap();
    let mut ws = Workspace::new(vec![root.clone()], Some(sdk.clone()));
    for (path, sibling) in [
        (sdk.join("api.lmk"), true),
        (root.join("src/main.lmk"), false),
    ] {
        let uri = Url::from_file_path(&path).unwrap();
        let text =
            Text::new(r#"import "std:vault"; fn useVault(v:Vault){ helper(); v.read(); v."#.into());
        let pos = text.position(text.source.len());
        ws.open.insert(uri.clone(), Buffer { text, version: 1 });
        let issues = ws.analyze(&uri).unwrap().1;
        assert_eq!(
            issues
                .iter()
                .filter(|d| d.message.contains("__library__"))
                .count(),
            if sibling { 0 } else { 2 },
            "{issues:?}"
        );
        let completion = ws.query("textDocument/completion", &uri, pos);
        let labels = completion.as_array().unwrap();
        for name in ["read", "extra", "visible"] {
            assert_eq!(
                labels.iter().any(|i| i["label"] == name),
                sibling || name == "visible",
                "{completion}"
            );
        }
        if sibling {
            assert!(completion.to_string().contains("Only other SDK modules"));
        }
    }
    fs::remove_dir_all(root).unwrap();
}

/// The fast editor path must work before a generic method is instantiated,
/// even while a trailing member is incomplete and the worker cannot lower it.
#[test]
fn self_resolves_through_partial_generic_chains() {
    let mut ws = Workspace::new(vec![], None);
    let uri = "untitled:self".parse::<Url>().unwrap();
    let prefix="class Pair[type T] { public value:T; public fn make(x:T):Self { return Self {value:x}; } public fn next(this):Self {return this;} } impl Pair { public fn test(this, other:Self):Self { ";
    for tail in [
        "Self::",
        "Pair[T]::make(this.value).next().",
        "Self::make(this.value).next().",
        "other.next().",
        "let x = Self {value:this.value}; x.",
        "let x:Self = other; x.",
    ] {
        let source = format!("{prefix}{tail}");
        let text = Text::new(source.clone());
        let pos = text.position(source.len());
        let keyword = text.position(source.find("Self").unwrap());
        ws.open.insert(uri.clone(), Buffer { text, version: 1 });
        ws.analyze(&uri);
        let result = ws.query("textDocument/completion", &uri, pos);
        assert!(
            result
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["label"] == if tail == "Self::" { "make" } else { "value" }),
            "{tail} {result}"
        );
        let hover = ws.query("textDocument/hover", &uri, keyword);
        assert!(hover.to_string().contains("Pair[T]"), "{hover}");
        let def = ws.query("textDocument/definition", &uri, keyword);
        assert_eq!(def["range"]["start"]["character"], 6);
    }
}

#[test]
fn contextual_callback_bindings_survive_a_partial_body() {
    let mut ws = Workspace::new(vec![], None);
    let uri = "untitled:callback".parse::<Url>().unwrap();
    let prefix="class Item { public value:int; } class Boxed[type T] { public fn visit(this, f:fn(T)) {} } fn visit[type T](f:fn(T), value:T) {} fn main(){let box:Boxed[Item]; ";
    for tail in [
        "box.visit(fn(item) => item.",
        "visit[Item](fn(item) => item.",
        "let read:fn(Item)=>int=fn(item)=>item.",
        "box.visit(fn(item) {item.",
    ] {
        let source = format!("{prefix}{tail}");
        let text = Text::new(source.clone());
        let decl = text.position(source.find("item)").unwrap());
        let use_site = text.position(source.rfind("item.").unwrap());
        let end = text.position(source.len());
        ws.open.insert(uri.clone(), Buffer { text, version: 1 });
        ws.analyze(&uri);
        let hover = ws.query("textDocument/hover", &uri, use_site);
        assert!(hover.to_string().contains("item: Item"), "{tail} {hover}");
        let definition = ws.query("textDocument/definition", &uri, use_site);
        assert_eq!(
            definition["range"]["start"],
            serde_json::json!(decl),
            "{tail}"
        );
        let completions = ws.query("textDocument/completion", &uri, end);
        assert!(
            completions
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["label"] == "value"),
            "{tail} {completions}"
        );
    }
}
