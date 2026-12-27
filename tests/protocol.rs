//! Exercise the actual child process over Content-Length framed stdio.
//! Send a complete transcript so debounce timing cannot make tests flaky.
use lsp_server::Message;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::BufReader,
    path::Path,
    process::{Command, Stdio},
};
use url::Url;

fn transcript(home: Option<&Path>, messages: Vec<Value>) -> Vec<Value> {
    // Change only the child's environment so tests can run concurrently.
    let mut command = Command::new(env!("CARGO_BIN_EXE_landmark-language-server"));
    command.env_remove("LMK_HOME").env(
        "LMK_ROOT",
        Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap(),
    );
    if let Some(path) = home {
        command.env("LMK_HOME", path);
    }
    let mut child = command
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for mut message in messages {
        message["jsonrpc"] = json!("2.0");
        serde_json::from_value::<Message>(message)
            .unwrap()
            .write(&mut input)
            .unwrap();
    }
    drop(input);
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut values = vec![];
    while let Some(msg) = Message::read(&mut output).unwrap() {
        values.push(serde_json::to_value(msg).unwrap());
    }
    assert!(child.wait().unwrap().success());
    values
}

#[test]
fn navigation_and_versioned_diagnostics_across_unsaved_buffers() {
    let root = env::temp_dir().join(format!("landmark lsp {}", std::process::id()));
    fs::create_dir_all(root.join("src")).unwrap();
    let file = root.join("src/util.lmk");
    fs::write(&file, "fn disk(): int {return 1;}").unwrap();
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("std");
    let main = Url::from_file_path(root.join("src/main.lmk")).unwrap();
    let dep = Url::from_file_path(file).unwrap();
    let open = |uri: &Url, text: &str| {
        json!({"method":"textDocument/didOpen","params":{
        "textDocument":{"uri":uri,"languageId":"lmk","version":1,"text":text}}})
    };
    let change = |uri: &Url, version: i32, text: &str| {
        json!({"method":"textDocument/didChange","params":{
        "textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":text}]}})
    };
    let query = |id: i32, method: &str, line: u32, character: u32| {
        json!({"id":id,
        "method":format!("textDocument/{method}"),"params":{"textDocument":{"uri":main},"position":{"line":line,"character":character}}})
    };
    let close =
        |uri: &Url| json!({"method":"textDocument/didClose","params":{"textDocument":{"uri":uri}}});
    let source="import \"self:util\" as m;\r\nfn main() {\r\n let p: Ref[int];\r\n p.deref();\r\n m::live();\r\n}";
    let out = transcript(
        sdk.parent(),
        vec![
            json!({"id":1,"method":"initialize","params":{"rootUri":Url::from_directory_path(&root).unwrap(),
            "capabilities":{}}}),
            json!({"method":"initialized","params":{}}),
            open(&main, source),
            query(2, "completion", 4, 4),
            open(&dep, "fn draft() {}"),
            change(&dep, 3, "\nfn live(): int {return 2;}"),
            change(&dep, 2, "fn stale() {}"),
            query(3, "definition", 4, 5),
            query(4, "hover", 4, 6),
            query(5, "completion", 3, 3),
            query(6, "definition", 3, 4),
            close(&dep),
            query(7, "completion", 4, 4),
            change(&main, 2, "fn main() { let a = \"🌊\"; let b = null; }"),
            query(8, "documentSymbol", 0, 0),
            json!({"method":"textDocument/didChange","params":{"textDocument":{"uri":main,"version":3},
            "contentChanges":[{"range":{"start":{"line":0,"character":34},"end":{"line":0,"character":38}},"text":"42"}]}}),
            query(9, "documentSymbol", 0, 0),
            change(&main, 4, "fn partial() { let p: Ref[int]; p."),
            query(10, "completion", 0, 34),
            json!({"id":11,"method":"textDocument/hover","params":{}}),
            json!({"id":12,"method":"textDocument/unknown","params":{}}),
            close(&main),
            json!({"id":13,"method":"shutdown","params":null}),
            json!({"method":"exit"}),
        ],
    );
    fs::remove_dir_all(root).unwrap();
    let response = |id: i32| out.iter().find(|r| r["id"] == id).unwrap();
    let result = |id: i32| &response(id)["result"];
    let labels = |id: i32| {
        result(id)
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["label"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(result(1)["capabilities"]["positionEncoding"], "utf-16");
    assert_eq!(labels(2), ["disk"]);
    assert_eq!(result(3)["uri"], dep.as_str());
    assert_eq!(result(3)["range"]["start"], json!({"line":1,"character":3}));
    assert_eq!(result(4)["contents"]["value"], "fn live(): int");
    assert!(labels(5).contains(&"deref"));
    assert_eq!(
        result(6)["uri"],
        Url::from_file_path(sdk.join("lmk/memory.lmk"))
            .unwrap()
            .as_str()
    );
    assert_eq!(labels(7), ["disk"]);
    let diagnostics = |version: i32| {
        &out.iter()
            .find(|m| m["params"]["uri"] == main.as_str() && m["params"]["version"] == version)
            .unwrap()["params"]["diagnostics"]
    };
    assert_eq!(
        diagnostics(2)[0]["range"],
        json!({"start":{"line":0,"character":34},"end":{"line":0,"character":38}})
    );
    assert_eq!(diagnostics(3), &json!([]));
    assert!(labels(10).contains(&"deref"));
    assert_eq!(response(11)["error"]["code"], -32602);
    assert_eq!(response(12)["error"]["code"], -32601);
    assert!(out.iter().any(|m| m["params"]["uri"] == main.as_str()
        && m["params"]["version"].is_null()
        && m["params"]["diagnostics"] == json!([])));
    assert!(result(13).is_null());
}

#[test]
fn missing_installation_warns_once_and_keeps_local_features() {
    let uri = "untitled:example";
    for home in [
        None,
        Some(Path::new("relative")),
        Some(env::temp_dir().join("missing-landmark-home").as_path()),
    ] {
        let out = transcript(
            home,
            vec![
                json!({"id":1,"method":"initialize","params":{"capabilities":{}}}),
                json!({"method":"initialized","params":{}}),
                json!({"method":"textDocument/didOpen","params":{"textDocument":{
                "uri":uri,"languageId":"lmk","version":1,"text":"fn local() {} fn main() { Console::printLine(1); }"}}}),
                json!({"id":2,"method":"textDocument/documentSymbol","params":{"textDocument":{"uri":uri}}}),
                json!({"id":3,"method":"textDocument/definition","params":{"textDocument":{"uri":uri},"position":{"line":0,"character":37}}}),
                json!({"id":4,"method":"shutdown","params":null}),
                json!({"method":"exit"}),
            ],
        );
        let warnings: Vec<_> = out
            .iter()
            .filter(|m| m["method"] == "window/showMessage")
            .collect();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("LMK_HOME"));
        assert!(out
            .iter()
            .any(|r| r["id"] == 2 && r["result"][0]["name"] == "local"));
        assert!(out.iter().any(|r| r["id"] == 3 && r["result"].is_null()));
    }
}

#[test]
fn checkout_namespaces_are_local_to_the_library() {
    let home = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let dir = env::temp_dir().join(format!("landmark namespace {}", std::process::id()));
    let checkout = dir.join("development copy");
    fs::create_dir_all(checkout.join("lmk")).unwrap();
    for file in ["std.lmk", "lmk/core.lmk", "lmk/base.lmk"] {
        fs::copy(home.join("std").join(file), checkout.join(file)).unwrap();
    }
    let core = Url::from_file_path(checkout.join("lmk/core.lmk")).unwrap();
    let base = Url::from_file_path(checkout.join("lmk/base.lmk")).unwrap();
    let wrong = Url::from_file_path(checkout.join("lmk/wrong.lmk")).unwrap();
    let user = Url::from_file_path(dir.join("std/lmk/core.lmk")).unwrap();
    let open = |uri: &Url, text: &str| {
        json!({"method":"textDocument/didOpen","params":{"textDocument":{
            "uri":uri,"languageId":"lmk","version":1,"text":text}}})
    };
    let definition = |id: i32, uri: &Url| {
        json!({"id":id,"method":"textDocument/definition","params":{
            "textDocument":{"uri":uri},"position":{"line":0,"character":12}}})
    };
    for installed in [None, Some(home)] {
        let out = transcript(
            installed,
            vec![
                json!({"id":1,"method":"initialize","params":{"capabilities":{},
                "rootUri":Url::from_directory_path(&dir).unwrap()}}),
                json!({"method":"initialized","params":{}}),
                open(
                    &core,
                    &fs::read_to_string(checkout.join("lmk/core.lmk")).unwrap(),
                ),
                open(
                    &base,
                    &fs::read_to_string(checkout.join("lmk/base.lmk")).unwrap(),
                ),
                open(&wrong, "base From[type T] {}"),
                open(&user, "import \"std:lmk/core\";\nfinal class int;"),
                definition(2, &base),
                definition(3, &user),
                json!({"id":4,"method":"shutdown","params":null}),
                json!({"method":"exit"}),
            ],
        );
        let diagnostics = |uri: &Url| {
            &out.iter()
                .find(|m| m["params"]["uri"] == uri.as_str())
                .unwrap()["params"]["diagnostics"]
        };
        assert_eq!(diagnostics(&core), &json!([]));
        assert_eq!(diagnostics(&base), &json!([]));
        assert_eq!(diagnostics(&wrong)[0]["code"], "PARSE-BASE-002");
        assert_eq!(diagnostics(&user)[0]["code"], "PARSE-CLASS-002");
        let result = |id: i32| &out.iter().find(|m| m["id"] == id).unwrap()["result"];
        assert_eq!(result(2)["uri"], core.as_str());
        if let Some(root) = installed {
            assert_eq!(
                result(3)["uri"],
                Url::from_file_path(root.join("std/lmk/core.lmk"))
                    .unwrap()
                    .as_str()
            );
        } else {
            assert!(result(3).is_null());
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn formatting_uses_client_indentation_and_utf16_ranges_without_sdk() {
    let uri = "untitled:format";
    let code = "fn f(){let s=\"🌊\";}";
    let out = transcript(
        None,
        vec![
            json!({"id":1,"method":"initialize","params":{"capabilities":{}}}),
            json!({"method":"initialized","params":{}}),
            json!({"method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":"lmk","version":1,"text":code}}}),
            json!({"id":2,"method":"textDocument/formatting","params":{"textDocument":{"uri":uri},"options":{"tabSize":2,"insertSpaces":true}}}),
            json!({"id":3,"method":"textDocument/formatting","params":{"textDocument":{"uri":uri},"options":{"tabSize":4,"insertSpaces":false}}}),
            json!({"id":4,"method":"shutdown","params":null}),
            json!({"method":"exit"}),
        ],
    );
    let result = |id: i32| &out.iter().find(|m| m["id"] == id).unwrap()["result"];
    assert_eq!(
        result(1)["capabilities"]["documentFormattingProvider"],
        true
    );
    assert_eq!(
        result(2)[0]["range"]["end"]["character"],
        code.encode_utf16().count()
    );
    assert_eq!(result(2)[0]["newText"], "fn f() {\n  let s = \"🌊\";\n}\n");
    assert_eq!(result(3)[0]["newText"], "fn f() {\n\tlet s = \"🌊\";\n}\n");
}

#[test]
fn documentation_across_imports_sdk_and_unsaved_overloads() {
    let root = env::temp_dir().join(format!("landmark docs {}", std::process::id()));
    fs::create_dir_all(root.join("src")).unwrap();
    let path = root.join("src/helper.lmk");
    fs::write(
        &path,
        "/// Original documentation.\nfn read(n:int):int{return n;}",
    )
    .unwrap();
    let dep = Url::from_file_path(&path).unwrap();
    let main = Url::from_file_path(root.join("src/main.lmk")).unwrap();
    let source = "import \"self:helper\" as h;\nfn main(){\n h::read(2);\n Environment::setVariable(\"A\", \"B\");\n let template = \"{0}\";\n template.format(__local, [123]);\n}";
    let edit = "/** String overload. */\nfn read(n:string):string{return n;}\n/// Updated integer overload.\nfn read(n:int):int{return n;}";
    let open = |uri: &Url, text: &str| {
        json!({"method":"textDocument/didOpen","params":{
        "textDocument":{"uri":uri,"languageId":"lmk","version":1,"text":text}}})
    };
    let query = |id: i32, method: &str, line: u32, character: u32| {
        json!({"id":id,
        "method":format!("textDocument/{method}"),"params":{"textDocument":{"uri":main},"position":{"line":line,"character":character}}})
    };
    let out = transcript(
        Path::new(env!("CARGO_MANIFEST_DIR")).parent(),
        vec![
            json!({"id":1,"method":"initialize","params":{"rootUri":Url::from_directory_path(&root).unwrap(),"capabilities":{}}}),
            json!({"method":"initialized","params":{}}),
            open(&main, source),
            query(2, "hover", 2, 5),
            query(3, "completion", 2, 4),
            query(4, "signatureHelp", 3, 31),
            query(5, "hover", 3, 16),
            query(6, "completion", 3, 14),
            query(11, "hover", 5, 12),
            query(12, "signatureHelp", 5, 26),
            open(&dep, edit),
            query(7, "hover", 2, 5),
            query(8, "signatureHelp", 2, 9),
            json!({"method":"textDocument/didClose","params":{"textDocument":{"uri":dep}}}),
            query(9, "hover", 2, 5),
            json!({"id":10,"method":"shutdown","params":null}),
            json!({"method":"exit"}),
        ],
    );
    fs::remove_dir_all(root).unwrap();
    let result = |id: i32| &out.iter().find(|r| r["id"] == id).unwrap()["result"];
    assert_eq!(
        result(1)["capabilities"]["signatureHelpProvider"]["triggerCharacters"],
        json!(["(", ","])
    );
    for id in [2, 9] {
        assert_eq!(result(id)["contents"]["kind"], "markdown", "{}", result(id));
        assert!(result(id)["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Original documentation."));
    }
    assert_eq!(
        result(3)[0]["documentation"]["value"],
        "Original documentation."
    );
    assert_eq!(result(4)["activeParameter"], 1, "{}", result(4));
    assert!(
        result(4)["signatures"][0]["parameters"][1]["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("New value")
    );
    assert!(
        result(5)["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("All tasks share"),
        "{}",
        result(5)
    );
    let item = result(6)
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["label"] == "setVariable")
        .unwrap();
    assert!(item["documentation"]["value"]
        .as_str()
        .unwrap()
        .contains("All tasks share"));
    assert!(
        result(7)["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Updated integer"),
        "{}",
        result(7)
    );
    // A generic SDK method with an attribute must retain both the fenced
    // example and the parameter help when indexed as a closed dependency.
    assert!(result(11)["contents"]["value"]
        .as_str()
        .unwrap()
        .contains("{1} scored {0}"));
    assert_eq!(result(12)["activeParameter"], 1);
    assert!(
        result(12)["signatures"][0]["parameters"][1]["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("mix types")
    );
    let sig = result(8);
    assert_eq!(sig["signatures"].as_array().unwrap().len(), 2, "{sig}");
    assert_eq!(
        sig["signatures"][sig["activeSignature"].as_u64().unwrap() as usize]["documentation"]
            ["value"],
        "Updated integer overload."
    );
}
