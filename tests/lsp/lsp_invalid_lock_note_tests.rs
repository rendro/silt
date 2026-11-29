//! The note on an open file of a project whose `silt.lock` cannot be
//! read names `silt.lock`: no dependency's `silt.toml` is involved.
//! FAILS on the base: "the silt.toml of a dependency has errors (see
//! silt.lock)".

use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::support::LspClient;

fn path_to_uri(p: &Path) -> String {
    let s = p.to_str().expect("utf8 path");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{}", s.replace('\\', "/"))
    }
}

fn messages(published: &Value) -> Vec<String> {
    published
        .pointer("/params/diagnostics")
        .and_then(|d| d.as_array())
        .into_iter()
        .flatten()
        .filter_map(|d| d.get("message").and_then(|m| m.as_str()).map(String::from))
        .collect()
}

#[test]
fn a_file_of_a_project_whose_lock_cannot_be_read_names_the_lock() {
    let ws = std::env::temp_dir().join(format!("silt_lsp_invalid_lock_{}", std::process::id()));
    let _ = fs::remove_dir_all(&ws);
    fs::create_dir_all(&ws).unwrap();
    let ws = silt::testing::source::canonical_path(&ws);
    let geom = ws.join("geom");
    fs::create_dir_all(geom.join("src")).unwrap();
    fs::write(
        geom.join("silt.toml"),
        "[package]\nname = \"geom\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(geom.join("src/lib.silt"), "pub fn two() -> Int {\n  2\n}\n").unwrap();
    let app = ws.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("silt.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\
         geom = { path = \"../geom\" }\n",
    )
    .unwrap();
    // A lock left with a merge's conflict marker in it.
    fs::write(app.join("silt.lock"), "<<<<<<< HEAD\nversion = 1\n").unwrap();
    let main = "import geom\n\nfn main() {\n  println(geom.two())\n}\n";
    fs::write(app.join("src/main.silt"), main).unwrap();
    let main_uri = path_to_uri(&app.join("src/main.silt"));

    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &[]);
    let published = client.did_open_and_wait(&main_uri, main);
    assert_eq!(
        messages(&published),
        vec!["this file is not checked: silt.lock has errors (see silt.lock)".to_string()],
        "got {published}"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&ws);
}
