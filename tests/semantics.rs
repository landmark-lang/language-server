//! Exercise the same isolated worker used by the Tokio scheduler. Keeping
//! these tests at the process boundary also detects stdout protocol pollution.
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use url::Url;

fn sdk() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned()
}
fn uri(path: &Path) -> String {
    Url::from_file_path(path).unwrap().into()
}
fn check(roots: &[PathBuf], lib: &Path, files: &[(&Path, &str)]) -> Value {
    let mut buffers = json!({});
    for (path, source) in files {
        buffers[path.to_str().unwrap()] = json!([uri(path), source]);
    }
    let job = json!({"roots":roots,"sdk":sdk().join("std"),"lib":lib,"buffers":buffers});
    let mut child = Command::new(env!("CARGO_BIN_EXE_landmark-language-server"))
        .arg("--check-snapshot")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&job).unwrap())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    let graphs: Value = serde_json::from_slice(&result.stdout).unwrap();
    let mut result = json!({"diagnostics":{},"facts":{}});
    for graph in graphs.as_object().unwrap().values() {
        for key in ["diagnostics", "facts"] {
            result[key]
                .as_object_mut()
                .unwrap()
                .extend(graph[key].as_object().unwrap().clone());
        }
    }
    result
}

fn single(source: &str) -> Value {
    let path = std::env::temp_dir().join("landmark-virtual/src/example.landmark");
    let result = check(&[], &sdk().join("lib"), &[(&path, source)]);
    let key = uri(&path);
    json!({"diagnostics":result["diagnostics"][&key],"facts":result["facts"][&key]})
}

#[test]
fn real_packages_and_staged_fixtures_check_without_artifacts() {
    let result = check(
        &[
            sdk().join("compiler/test"),
            sdk().join("compiler/tests/fixtures"),
        ],
        &sdk().join("lib"),
        &[],
    );
    assert_eq!(result["diagnostics"], json!({}));
}

#[test]
fn overloads_generic_inference_lifetimes_and_staging() {
    let source = r#"fn pick(x:int):int{return x;}
fn pick(x:string):string{return x;}
fn same[type T](x:T,y:T):T{return x;}
fn main(){
    let a=pick("🌊");
    let b=same(1, true);
    let c=__object;
    let d:Context;
    let e=comptime(1/0);
    let f=pick(true);
    let g=ref 3;
}"#;
    let report = single(source);
    let diagnostics = report["diagnostics"].as_array().unwrap();
    for (line, msg) in [
        (5, "Conflicting types"),
        (6, "enclosing receiver"),
        (7, "explicit lifetime"),
        (8, "division by zero"),
        (9, "compatible function"),
        (10, "addressable"),
    ] {
        assert!(
            diagnostics
                .iter()
                .any(|d| d["range"]["start"]["line"] == line
                    && d["message"].as_str().unwrap().contains(msg)),
            "{msg}: {diagnostics:?}"
        );
    }
    let call = report["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["targets"][0].is_object())
        .unwrap();
    assert_eq!(call["targets"][0]["range"]["start"]["line"], 1);
    assert_eq!(call["types"], json!(["string"]));
    let good =
        single("fn main(){lifetime region; let p=copy(region,1);let x=comptime(6*7);p.set(x);}");
    assert!(good["diagnostics"].is_null(), "{good}");
}

/// Use the same receiver constraint as the compiler, including calls where
/// a runtime overload makes a dynamic receiver legal.
#[test]
fn staged_receiver_selection_and_diagnostics() {
    let declaration = "class Meter { public value:int;
        public fn scale(comptime this, n:int):int{return comptime(this.value)*n;}
    }";
    let good = single(&format!(
        "{declaration} fn main(){{comptime let m=Meter{{value:2}};let x=m.scale(3);}}"
    ));
    assert!(good["diagnostics"].is_null(), "{good}");
    let bad = single(&format!(
        "{declaration} fn main(){{let m:Meter;let x=m.scale(3);}}"
    ));
    assert!(
        bad["diagnostics"]
            .to_string()
            .contains("this must be known at compile time"),
        "{bad}"
    );
    let fallback = single(&format!(
        "{declaration} impl Meter {{public fn scale(this,n:int):int{{return this.value*n;}}}}
        fn main(){{let m:Meter;let x=m.scale(3);}}"
    ));
    assert!(fallback["diagnostics"].is_null(), "{fallback}");
}

#[test]
fn member_completion_uses_concrete_type_and_access() {
    let report = single("fn main(){let p=copy(__local,1); p.deref().");
    assert!(report["facts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["members"].as_array().is_some_and(|members| members
            .iter()
            .any(|m| m["name"] == "unwrap" && m["detail"] == "fn unwrap(): int"))));
    let report=single("class C{exclusive secret:int; public visible:int;} type Alias=C; fn main(){let a:Alias; a.secret;}");
    assert!(
        report["diagnostics"].to_string().contains("exclusive"),
        "{report}"
    );
    let members = report["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|f| f["members"].as_array())
        .unwrap();
    assert!(members.iter().any(|m| m["name"] == "visible"));
    assert!(!members.iter().any(|m| m["name"] == "secret"));
}

#[test]
fn installed_packages_transitive_overlays_lock_and_closed_files() {
    let root = std::env::temp_dir().join(format!("Landmark project {}", std::process::id()));
    let lib = root.join("packages");
    let project = root.join("app");
    let dependency = lib.join("math/7");
    let roots = vec![project.clone()];
    for dir in [&project, &dependency] {
        fs::create_dir_all(dir.join("src")).unwrap();
    }
    fs::write(project.join("config.json"),r#"{"name":"demo","type":"app","dependencies":[{"name":"math","versionCode":7,"version":"^1.0"}]}"#).unwrap();
    fs::write(
        dependency.join("config.json"),
        r#"{"name":"math","versionCode":7,"version":"1.2.3"}"#,
    )
    .unwrap();
    let api = dependency.join("src/api.lmk");
    let main = project.join("src/main.lmk");
    let extra = project.join("src/orphan.lmk");
    fs::write(
        &main,
        r#"import "self:helper"; fn main(){let answer:int=wrapper();}"#,
    )
    .unwrap();
    fs::write(
        project.join("src/helper.lmk"),
        r#"import "math:api" as m; fn wrapper():int{return m::get();}"#,
    )
    .unwrap();
    fs::write(&api, "fn get():int{return 42;}").unwrap();
    fs::write(&extra, "fn unused(){let invalid=__object;}").unwrap();
    let first = check(&roots, &lib, &[]);
    assert!(first["diagnostics"][uri(&extra)]
        .to_string()
        .contains("enclosing receiver"));
    fs::remove_file(extra).unwrap();
    assert_eq!(check(&roots, &lib, &[])["diagnostics"], json!({}));
    let edited = check(&roots, &lib, &[(&api, "fn get():string{return \"bad\";}")]);
    assert!(
        edited["diagnostics"].to_string().contains("Expected int"),
        "{edited}"
    );
    assert!(!project.join("build").exists() && !project.join("dist").exists());
    assert_eq!(
        fs::read_to_string(&api).unwrap(),
        "fn get():int{return 42;}"
    );
    fs::write(project.join("lmk.lock"), "{}").unwrap();
    assert!(check(&roots, &lib, &[])["diagnostics"]
        .to_string()
        .contains("lmk.lock"));
    fs::remove_file(project.join("lmk.lock")).unwrap();
    fs::write(
        dependency.join("config.json"),
        r#"{"name":"math","versionCode":7,"version":"2.0.0"}"#,
    )
    .unwrap();
    assert!(check(&roots, &lib, &[])["diagnostics"]
        .to_string()
        .contains("requires ^1.0"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn partial_member_keeps_later_ranges_and_large_documents_are_checked() {
    let source = "fn main(){let p=copy(__local,1); p.deref().; let bad=__object;}";
    let report = single(source);
    let issues = report["diagnostics"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(
        issues[0]["range"]["start"]["character"],
        source.find("__object").unwrap()
    );
    assert!(report["facts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["receiver"] == "Option"));
    let mut large = " ".repeat(2 * 1024 * 1024 + 8);
    large.push_str("\nfn main(){");
    for i in 0..45 {
        large.push_str(&format!("let ctx{i}:Context;\n"));
    }
    large.push('}');
    let report = single(&large);
    assert_eq!(report["diagnostics"].as_array().unwrap().len(), 45);
}

#[test]
fn check_a_separate_standard_library_with_unsaved_imports() {
    // Exercise every built-in declaration independently, including modules
    // outside the prelude. Keep the installed SDK unchanged for comparison.
    fn copy_modules(src: &Path, dst: &Path, paths: &mut Vec<PathBuf>) {
        fs::create_dir_all(dst).unwrap();
        for item in fs::read_dir(src).unwrap() {
            let item = item.unwrap();
            if item.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let target = dst.join(item.file_name());
            if item.file_type().unwrap().is_dir() {
                copy_modules(&item.path(), &target, paths);
            } else if target.extension().is_some_and(|ext| ext == "lmk") {
                fs::copy(item.path(), &target).unwrap();
                paths.push(target);
            }
        }
    }
    let root = std::env::temp_dir().join(format!("landmark std {}", std::process::id()));
    let mut paths = vec![];
    copy_modules(&sdk().join("std"), &root, &mut paths);
    let sources: Vec<_> = paths
        .iter()
        .map(|p| fs::read_to_string(p).unwrap())
        .collect();
    let mut files: Vec<_> = paths
        .iter()
        .zip(&sources)
        .map(|(p, s)| (p.as_path(), s.as_str()))
        .collect();
    let draft = root.join("lmk/draft.lmk");
    let consumer = root.join("consumer.lmk");
    files.push((&draft, "final class WorkingCopy;"));
    files.push((
        &consumer,
        "import \"std:lmk/draft\"; fn useDraft(x: WorkingCopy) {}",
    ));
    let result = check(&[], &sdk().join("lib"), &files);
    assert_eq!(result["diagnostics"], json!({}));
    let wrong = check(&[], &sdk().join("lib"), &[(&consumer, "final class int;")]);
    assert_eq!(
        wrong["diagnostics"][uri(&consumer)][0]["code"],
        "PARSE-CLASS-002"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn check_open_standard_methods_and_their_member_sites() {
    let file = sdk().join("std/lmk/core.lmk");
    let source = format!(
        "{}\n{}",
        fs::read_to_string(&file).unwrap(),
        r#"
class Inner {public number:int; exclusive key:int; public fn read(this):int{return this.number;}}
class Outer {
    public inner:Inner;
    public fn get(this):Inner{return this.inner;}
    public fn inspect(this){
        let n = this.get().number;
        n = this.inner.read();
        let bad = this.inner.key;
        let good = this.inner.read();
    }
}"#
    );
    let report = check(&[], &sdk().join("lib"), &[(&file, &source)]);
    let diagnostics = report["diagnostics"][uri(&file)].to_string();
    assert!(
        diagnostics.contains("mutable location") && diagnostics.contains("exclusive Inner.key"),
        "{diagnostics}"
    );
    let facts = report["facts"][uri(&file)].as_array().unwrap();
    for name in ["number;", "read();"] {
        let offset = source.rfind(name).unwrap();
        let line = source[..offset].matches('\n').count();
        let col = source[..offset].rsplit('\n').next().unwrap().len();
        assert!(
            facts.iter().any(
                |f| f["range"]["start"] == json!({"line":line,"character":col})
                    && f["types"] == json!(["int"])
                    && f["receiver"] == "Inner"
            ),
            "{name}"
        );
    }
}

/// The editor enforces lexical unsafe boundaries without running C tools,
/// even while the declared header is absent or still being written.
#[test]
fn foreign_imports_are_checked_without_native_execution() {
    let prefix = r#"#header("not-installed.h") unsafe foreign fn load(n:int):int;"#;
    let valid = single(&format!("{prefix} fn main(){{unsafe{{load(2);}}}}"));
    assert!(valid["diagnostics"].is_null(), "{valid}");
    let invalid = single(&format!("{prefix} fn main(){{load(2);}}"));
    assert!(
        invalid["diagnostics"]
            .to_string()
            .contains("requires an unsafe"),
        "{invalid}"
    );
}

/// Exercise distinct compiler conversion sites in a single edit, including
/// two globals. One invalid initializer must not suppress later function bodies.
#[test]
fn type_errors_survive_other_errors_and_valid_record_literals() {
    let source = r#"class Item { public n: int; }
let wrong: int = "bad";
let another: string = false;
fn text(): string { return 1; }
fn number(n: int) {}
fn main() {
    let mut item: Item;
    let other = Item { n: item.n };
    let flag = true;
    let n: int = flag;
    item.n = text();
    number(flag);
    let unknown: Missing;
}"#;
    let report = single(source);
    let issues = report["diagnostics"].as_array().unwrap();
    for (line, expected) in [
        (1, "Expected int, got string"),
        (2, "Expected string, got boolean"),
        (3, "Expected string, got int"),
        (9, "Expected int, got boolean"),
        (10, "Expected int, got string"),
        (11, "No compatible function"),
        (12, "Unknown type Missing"),
    ] {
        assert!(
            issues.iter().any(|d| d["range"]["start"]["line"] == line
                && d["message"].as_str().unwrap().contains(expected)),
            "{expected}: {issues:?}"
        );
    }
    assert_eq!(issues.len(), 7, "{issues:?}");
}

/// The compiler test harness runs in memory and shares the application's
/// package roots. A test file is independently checked even when unopened.
#[test]
fn package_suites_check_their_signatures_and_unsaved_dependencies() {
    let root = std::env::temp_dir().join(format!("Landmark tests {}", std::process::id()));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests/nested")).unwrap();
    fs::write(
        root.join("config.json"),
        r#"{"name":"demo","type":"library"}"#,
    )
    .unwrap();
    let lib = root.join("src/lib.lmk");
    let test = root.join("tests/nested/example.lmk");
    let bad = root.join("src/input_test.lmk");
    fs::write(&lib, "fn answer(): int {return 42;}").unwrap();
    fs::write(
        &test,
        "import \"self:lib\"; #test fn checkValue(){let x:int=answer();}",
    )
    .unwrap();
    fs::write(&bad, "#test fn invalid(n:int){}").unwrap();
    let run =
        |files: &[(&Path, &str)]| check(std::slice::from_ref(&root), &sdk().join("lib"), files);
    let first = run(&[]);
    assert!(
        first["diagnostics"][uri(&bad)]
            .to_string()
            .contains("#test requires"),
        "{first}"
    );
    assert!(first["diagnostics"][uri(&test)].is_null(), "{first}");
    let valid = "#test fn valid(){}";
    let draft = run(&[
        (&bad, valid),
        (&lib, "fn answer(): string {return \"text\";}"),
    ]);
    assert!(
        draft["diagnostics"][uri(&test)]
            .to_string()
            .contains("Expected int, got string"),
        "{draft}"
    );
    assert_eq!(run(&[(&bad, valid)])["diagnostics"], json!({}));
    assert!(!root.join("build").exists() && !root.join("dist").exists());
    fs::remove_dir_all(root).unwrap();
}

/// A standalone editor window has no workspace discovery pass for siblings.
/// Only the application supplies the concrete type argument for this helper.
#[test]
fn opening_a_single_nested_module_checks_its_concrete_callers() {
    let root = std::env::temp_dir().join(format!("Landmark single {}", std::process::id()));
    let nested = root.join("src/nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(root.join("config.json"), r#"{"name":"demo","type":"app"}"#).unwrap();
    fs::write(
        root.join("src/main.lmk"),
        r#"import "self:nested/helper"; fn main(){let value=convert(42);}"#,
    )
    .unwrap();
    let helper = nested.join("helper.lmk");
    let valid = "fn convert[type T](input:T):T{return input;}";
    fs::write(&helper, valid).unwrap();
    for roots in [vec![], vec![nested.clone()]] {
        let invalid = "fn convert[type T](input:T):string{return input;}";
        let draft = check(&roots, &sdk().join("lib"), &[(&helper, invalid)]);
        assert!(
            draft["diagnostics"][uri(&helper)]
                .to_string()
                .contains("Expected string, got int"),
            "{draft}"
        );
        assert_eq!(
            check(&roots, &sdk().join("lib"), &[(&helper, valid)])["diagnostics"],
            json!({})
        );
    }
    assert_eq!(fs::read_to_string(&helper).unwrap(), valid);
    fs::remove_dir_all(root).unwrap();
}

/// Check the compiler's real transfer rules together in one unsaved file.
/// Recovery after a failed launch must preserve the following statements.
#[test]
fn dedicated_threads_validate_entries_and_nested_transfer_types() {
    let errors = single(
        r#"import "std:async/channel";
class Request { public values: Array[int]; }
enum Response { Failed, Ready(AtomicInt) }
fn useRef(p: Ref[int]): int {return 1;}
fn useRequest(r: Request): int {return 1;}
fn useLocal(q: Channel[int]): int {return 1;}
fn useTask(t: Task[int]): int {return await t;}
fn badOutput(): Response {return Failed;}
fn count(): int {return 1;}
fn main(){
    let x = 42;
    let t = Thread::start(__local, count);
    let a = Thread::start(__local, useRef, copy(__local, 1));
    let b = Thread::start(__local, useRequest, Request { values: [2] });
    let c = Thread::start(__local, useLocal, Channel[int]::new(__local, 1));
    let d = Thread::start(__local, useTask, t);
    let e = Thread::start(__local, badOutput);
    let f = Thread::start(__local, fn(): int { return x; });
    let answer: int = await t;
}"#,
    );
    let issues = errors["diagnostics"].as_array().unwrap();
    let expected = [
        (12, "Ref[int] as input"),
        (13, "Array[int] as input"),
        (14, "across event loops"),
        (15, "Task[int] as input"),
        (16, "AtomicInt as output"),
        (17, "named function without captures"),
    ];
    assert_eq!(issues.len(), expected.len(), "{issues:?}");
    for (line, reason) in expected {
        assert!(
            issues.iter().any(|d| d["range"]["start"]["line"] == line
                && d["severity"] == 1
                && d["message"].as_str().unwrap().contains(reason)),
            "{line} {reason}: {issues:?}"
        );
    }
}

/// A direct module launch always fails at runtime. An unrelated start
/// method and an entry stored in a closure do not launch during initialization.
#[test]
fn thread_initialization_diagnostics_use_resolved_calls() {
    let report = single(
        r#"class Service { public fn start(): int {return 1;} }
fn value():int {return 2;}
let other = Service::start();
let later = fn():int {return await Thread::start(__local, value);};
let early = Thread::start(__static, value);
fn main(){let result = await Thread::start(__local, value);}"#,
    );
    let issues = report["diagnostics"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0]["code"], "LSP-THREAD-INIT");
    assert_eq!(
        issues[0]["range"]["start"],
        json!({"line":4,"character":20})
    );
}

/// A pool job is also lowered as an ordinary function. Completion must
/// respect its stricter specialization regardless of traversal order.
#[test]
fn channel_completion_and_isolation_follow_the_entry_point() {
    let source = r#"fn take(q:IntChannel):int{
    q.;
    return q.receive().unwrap();
}
fn send(q:IntChannel):boolean{return q.send(42);}
fn delay(n:int):int {await sleep(__local, 1);return n;}
fn main(){
    let queue = IntChannel::new(__local, 3);
    let a = parallel(__local, take, queue);
    let b = parallel(__local, send, queue);
    let c = parallel(__local, delay, 42);
    let result: int = await a;
}"#;
    let suggestions = |report: &Value| -> Vec<String> {
        report["facts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["range"]["start"] == json!({"line":1,"character":6}))
            .and_then(|f| f["members"].as_array())
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let pool = single(source);
    let issues = pool["diagnostics"].as_array().unwrap();
    for line in [2, 4, 5] {
        assert!(
            issues.iter().any(|d| d["range"]["start"]["line"] == line
                && d["message"].as_str().unwrap().contains("Worker isolation")),
            "{issues:?}"
        );
    }
    let allowed = suggestions(&pool);
    for name in ["trySend", "receiveOr", "size", "isClosed", "close"] {
        assert!(allowed.iter().any(|item| item == name), "{allowed:?}");
    }
    for name in ["send", "receive", "tryReceive"] {
        assert!(!allowed.iter().any(|item| item == name), "{allowed:?}");
    }
    let dedicated = single(&source.replace("parallel(", "Thread::start("));
    assert!(
        dedicated["diagnostics"].is_null(),
        "{}",
        dedicated["diagnostics"]
    );
    let all = suggestions(&dedicated);
    assert!(all.iter().any(|name| name == "receive") && all.iter().any(|name| name == "send"));
    assert!(dedicated["facts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["range"]["start"]["line"] == 8 && f["types"] == json!(["Task[int]"])));
}

/// Assembly checks are semantic only. The editor must never execute the assembler.
#[test]
fn target_queries_and_asm_permissions() {
    let report = single(
        r#"fn main(){
        let host = comptime(Target::arch());
        if comptime(Target::os()=="linux") {unsafe {asm("nop");}}
        asm("nop");
        unsafe {let value = 1; asm("" : "=r"(value));}
    }"#,
    );
    let errors = report["diagnostics"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{errors:?}");
    for msg in ["requires an unsafe", "writable runtime storage"] {
        assert!(
            errors
                .iter()
                .any(|d| d["message"].as_str().unwrap().contains(msg)),
            "{errors:?}"
        );
    }
}

/// Missing cases use declaration order. A named catch-all is the original
/// enum, so its methods are available without reinterpreting a payload.
#[test]
fn self_and_exhaustive_match_diagnostics() {
    let report = single(
        r#"enum State {
        Active(int), Waiting, Complete,
        fn initial():Self {return Self::Waiting;}
        fn ready(this):boolean {return match this {Active(_)=>true,_=>false,};}
    }
    fn main(){
        let current=State::initial();
        let ok=match current {Active(n)=>true, other=>other.ready(),};
        let n=match current {Active(i)=>i,};
    }"#,
    );
    let errors = report["diagnostics"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0]["message"]
            .as_str()
            .unwrap()
            .contains("Missing variants: Waiting, Complete"),
        "{errors:?}"
    );
    assert_eq!(errors[0]["range"]["start"]["line"], 8);
}

/// Preserve all specializations instead of displaying whichever call was last.
#[test]
fn self_static_owner_keeps_concrete_type_arguments() {
    let source = r#"class Boxed[type T] {
    public value:T;
    public fn make(x:T):Self {return Self {value:x};}
    public fn copyOf(this):Self {return Self::make(this.value);}
}
fn main(){
    let a=Boxed[int]::make(1).copyOf();
    let b=Boxed[string]::make("text").copyOf();
}"#;
    let report = single(source);
    assert!(report["diagnostics"].is_null(), "{report}");
    let column = source.lines().nth(3).unwrap().find("Self::").unwrap();
    let keyword = report["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["range"]["start"]["line"] == 3 && f["range"]["start"]["character"] == column)
        .unwrap();
    assert_eq!(keyword["types"], json!(["Boxed[int]", "Boxed[string]"]));
    assert_eq!(keyword["targets"][0]["range"]["start"]["line"], 0);
}

/// A local development checkout can be outside the workspace and the SDK.
/// Only a verified dependency should extend the reader's allowed roots.
#[test]
fn locked_path_dependency_outside_the_workspace() {
    let tmp = std::env::temp_dir().join(format!("lmk_external_{}", std::process::id()));
    let app = tmp.join("app");
    let lib = tmp.join("cache");
    let dep = tmp.join("meter");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(
        app.join("config.json"),
        r#"{"name":"demo","type":"app","dependencies":[{"name":"meter","path":"../meter"}]}"#,
    )
    .unwrap();
    fs::write(
        app.join("src/main.lmk"),
        r#"import "meter:lib"; fn main(){let answer:int=measure();}"#,
    )
    .unwrap();
    fs::write(
        dep.join("config.json"),
        r#"{"name":"meter","version":"1.0.0"}"#,
    )
    .unwrap();
    let file = dep.join("src/lib.lmk");
    fs::write(&file, "fn measure():int{return 17;}").unwrap();
    landmark_frontend::packages::run(
        "get",
        &[format!("--path={}", app.display()), "--offline".into()],
        &lib,
    )
    .unwrap();
    let roots = [app.clone()];
    let first = check(&roots, &lib, &[]);
    assert_eq!(first["diagnostics"], json!({}), "{first}");
    let lock = fs::read(app.join("lmk.lock")).unwrap();
    fs::write(&file, "fn measure():int{return 18;}").unwrap();
    assert!(check(&roots, &lib, &[])["diagnostics"]
        .to_string()
        .contains("lmk.lock"));
    assert_eq!(fs::read(app.join("lmk.lock")).unwrap(), lock);
    fs::remove_dir_all(tmp).unwrap();
}

#[test]
fn concrete_callback_facts_and_mismatches() {
    let source="fn map[type T,type U](work:fn(T)=>U,v:T):U{return work(v);}\nfn main(){let value=map(fn(item)=>item as string, 42);}";
    let report = single(source);
    assert!(report["diagnostics"].is_null(), "{report}");
    let line = source.lines().nth(1).unwrap();
    for (offset, ty) in [
        (line.find("item").unwrap(), "int"),
        (line.rfind("item").unwrap(), "int"),
        (line.find("value").unwrap(), "string"),
    ] {
        assert!(
            report["facts"]
                .as_array()
                .unwrap()
                .iter()
                .any(
                    |fact| fact["range"]["start"] == json!({"line":1,"character":offset})
                        && fact["types"] == json!([ty])
                ),
            "{report}"
        );
    }
    let invalid = single("fn main(){let f:fn(int)=>string=fn(x)=>x;}");
    assert!(
        invalid["diagnostics"]
            .to_string()
            .contains("Expected string"),
        "{invalid}"
    );
}

/// Analyze safe and unsafe publications through the same checked emitter as lmc.
#[test]
fn shared_reference_payloads() {
    let report = single(
        r#"class State { public link: Ref[int]; }
fn read(handle: SharedRef[int]): int {return handle.deref();}
fn main(){
    let number = SharedRef[int]::new(__local, 42);
    let task = Thread::start(__local, read, number);
    let answer: int = await task;
    let bad = SharedRef[State]::new(__local, State { link: copy(__local, 1) });
}"#,
    );
    let issues = report["diagnostics"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(
        issues[0]["message"]
            .as_str()
            .unwrap()
            .contains("pointer-free"),
        "{issues:?}"
    );
}

/// Read and write callbacks infer different capabilities for the same payload.
#[test]
fn scoped_lock_access() {
    let report = single(
        r#"import "std:async/sync";
fn main(){
    let m = Mutex[int]::new(__local, 0);
    m.withLock(fn(g) { g.set(g.get() + 1); });
    let lock = RwLock[int]::new(__local, 1);
    lock.withWrite(fn(g) { g.set(2); });
    let n: int = lock.withRead(fn(g) => g.get());
    lock.read().set(3);
}"#,
    );
    let issues = report["diagnostics"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(
        issues[0]["message"]
            .as_str()
            .unwrap()
            .contains("RwLockReadGuard[int]::set"),
        "{issues:?}"
    );
}
