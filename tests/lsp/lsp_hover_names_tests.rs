//! Hover names what it shows (round 14, F21): a function as signature
//! help writes it, a field with its record type, a variant where its
//! type declares it, a `type a` parameter, and the module of a
//! dependency with where the dependency comes from.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::support::LspClient;

fn uri(path: &Path) -> String {
    let s = path.to_str().expect("utf8 path").replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

const MAIN: &str = "import mdlib\n\ntype Todo { line: Int, text: String }\n\ntype AppError { Config(String), Io(Int) }\n\n-- Doubles.\nfn twice(n: Int) -> Int {\n  n * 2\n}\n\nfn parse(body: String, type a) -> Option(a) {\n  None\n}\n\nfn main() {\n  let t = Todo { line: 1, text: \"a\" }\n  println(t.line)\n  println(twice(mdlib.one()))\n  println(parse(\"x\", Int))\n  println(AppError.Io(2))\n}\n";

fn hover_text(client: &mut LspClient, uri: &str, line: u32, character: u32) -> String {
    let resp = client.hover(uri, line, character);
    resp.pointer("/result/contents/value")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("no hover at {line}:{character}: {resp}"))
        .to_string()
}

/// FAILS on the base: `Fn(Int) -> Int`, `Fn() -> Int`, `line: Int`
/// twice, no hover on `Config` and `a`, and `lib.silt` for the module.
#[test]
fn hover_names_functions_fields_variants_and_dependencies() {
    let n = crate::support::next_id();
    let base =
        std::env::temp_dir().join(format!("silt_lsp_hover_names_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    for dir in ["app/src", "mdlib/src"] {
        fs::create_dir_all(base.join(dir)).expect("mkdir");
    }
    fs::write(
        base.join("app/silt.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nmdlib = { path = \"../mdlib\" }\n",
    )
    .expect("write");
    fs::write(
        base.join("mdlib/silt.toml"),
        "[package]\nname = \"mdlib\"\nversion = \"0.1.0\"\n",
    )
    .expect("write");
    fs::write(
        base.join("mdlib/src/lib.silt"),
        "pub fn one() -> Int {\n  1\n}\n",
    )
    .expect("write");
    let base = silt::testing::source::canonical_path(&base);
    let main = base.join("app/src/main.silt");
    fs::write(&main, MAIN).expect("write");
    // (`silt check` writes silt.lock, which the hover of the module reads.)
    let out = Command::new(env!("CARGO_BIN_EXE_silt"))
        .arg("check")
        .current_dir(base.join("app"))
        .output()
        .expect("silt check");
    assert!(out.status.success(), "{out:?}");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open_and_wait(&main_uri, MAIN);

    let twice = hover_text(&mut client, &main_uri, 18, 11);
    assert!(
        twice.starts_with("```silt\nfn twice(n: Int) -> Int\n```"),
        "{twice}"
    );
    assert!(twice.ends_with("Doubles."), "{twice}");
    let declared = hover_text(&mut client, &main_uri, 7, 4);
    assert!(
        declared.starts_with("```silt\nfn twice(n: Int) -> Int\n```"),
        "{declared}"
    );
    let one = hover_text(&mut client, &main_uri, 18, 23);
    assert!(
        one.starts_with("```silt\nfn mdlib.one() -> Int\n```"),
        "{one}"
    );
    assert_eq!(
        hover_text(&mut client, &main_uri, 17, 13),
        "```silt\nTodo.line: Int\n```"
    );
    assert_eq!(
        hover_text(&mut client, &main_uri, 16, 18),
        "```silt\nTodo.line: Int\n```"
    );
    assert_eq!(
        hover_text(&mut client, &main_uri, 4, 18),
        "```silt\nFn(String) -> AppError\n```"
    );
    let param = hover_text(&mut client, &main_uri, 11, 28);
    assert!(param.starts_with("```silt\ntype a\n```"), "{param}");
    assert_eq!(
        hover_text(&mut client, &main_uri, 0, 9),
        "```silt\nmodule mdlib\n```\n\nof `mdlib`, a path dependency at ../mdlib"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

const IMPLS: &str = "type Todo { line: Int }\n\ntrait Shown { fn shown(self) -> String }\n\ntrait Display for Todo {\n  fn display(self) -> String { \"todo\" }\n}\n\ntrait Shown for Todo {\n  fn shown(self) -> String { \"t\" }\n}\n\nfn f(t: Todo) -> Int {\n  t.line\n}\n\nfn main() {\n  println(f(Todo { line: 1 }))\n}\n";

/// FAILS on the base: the hover of a type has no line of its impls
/// (round 14, M10).
#[test]
fn hover_of_a_type_names_its_impls() {
    let n = crate::support::next_id();
    let base =
        std::env::temp_dir().join(format!("silt_lsp_hover_impls_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("src")).expect("mkdir");
    fs::write(
        base.join("silt.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .expect("write");
    let base = silt::testing::source::canonical_path(&base);
    let main = base.join("src/main.silt");
    fs::write(&main, IMPLS).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base)));
    client.did_open_and_wait(&main_uri, IMPLS);
    assert_eq!(
        hover_text(&mut client, &main_uri, 12, 9),
        "```silt\ntype Todo { line: Int }\n```\n\nimpls: Display, Shown (src/main.silt:5, :9)"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

/// A package of `model.silt` (the type), `shapes.silt` (a trait and its
/// impl for the type) and `main.silt`, which imports both.
fn shapes_package(tag: &str) -> std::path::PathBuf {
    let n = crate::support::next_id();
    let base = std::env::temp_dir().join(format!("silt_lsp_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("src")).expect("mkdir");
    let write = |path: &str, text: &str| fs::write(base.join(path), text).expect("write");
    write(
        "silt.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    write("src/model.silt", MODEL);
    write(
        "src/shapes.silt",
        "import model\n\npub trait Shp {\n  fn area(self) -> Int\n}\n\ntrait Shp for model.Box {\n  fn area(self) -> Int { self.w }\n}\n",
    );
    write(
        "src/main.silt",
        "import model\nimport shapes\n\nfn main() {\n  println(shapes.Shp.area(model.Box { w: 2 }))\n}\n",
    );
    silt::testing::source::canonical_path(&base)
}

const MODEL: &str = "pub type Box { w: Int }\n";

/// The impls line of a type names an impl written in its trait's module
/// with no document of that module, nor one that imports it, open: it
/// does not depend on what else the editor has open. FAILS on the base:
/// no impls line until `main.silt` is opened (audit R16, RP-4).
#[test]
fn the_impls_line_names_an_impl_of_a_module_that_is_not_open() {
    let base = shapes_package("hover_impls_unopened");
    let model_uri = uri(&base.join("src/model.silt"));
    let mut client = LspClient::spawn_with_root(Some(&uri(&base)));
    client.did_open_and_wait(&model_uri, MODEL);
    assert_eq!(
        hover_text(&mut client, &model_uri, 0, 10),
        "```silt\npub type Box { w: Int }\n```\n\nimpls: Shp (src/shapes.silt:7)"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

const INT_IMPL: &str = "trait Sh {\n  fn sh(self) -> String\n}\n\ntrait Sh for Int {\n  fn sh(self) -> String { \"int\" }\n}\n\nfn f(n: Int) -> String {\n  Sh.sh(n)\n}\n";

/// The hover of a builtin type names the impls the program writes for
/// it, as of a declared type. FAILS on the base: `type Int` alone
/// (audit R16, RP-5).
#[test]
fn the_hover_of_a_builtin_type_names_its_impls() {
    let n = crate::support::next_id();
    let base = std::env::temp_dir().join(format!(
        "silt_lsp_hover_int_impls_{}_{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("src")).expect("mkdir");
    fs::write(
        base.join("silt.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .expect("write");
    let base = silt::testing::source::canonical_path(&base);
    let main = base.join("src/main.silt");
    fs::write(&main, INT_IMPL).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base)));
    client.did_open_and_wait(&main_uri, INT_IMPL);
    assert_eq!(
        hover_text(&mut client, &main_uri, 8, 9),
        "```silt\ntype Int\n```\n\nimpls: Sh (src/main.silt:5)"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}
