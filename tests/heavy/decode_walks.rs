//! The look for an opaque type of another module that a decoder would
//! build passes over the parts of the decoded type that are past a
//! decoder's limits, up to `PAST_LIMIT` of them (1,024), and goes on
//! with the fields beside them. A type with a written `json.Decode`
//! impl is the impl's to decode: the run time neither looks into it nor
//! refuses it for its arguments, so it is no such part. Counted as one,
//! 1,024 fields of such a type at arguments past the size limit ended the
//! look, and an opaque type in the next field was decoded outside its
//! module. (Heavy: 1,024 fields at arguments of 8,191 types take seconds
//! in a debug build.)

use std::process::Command;

const MAIL: &str = "pub opaque type Email { addr: String }\n";

/// A module whose `Top` has `n` fields of `Ph(t)`, `Ph` decoded by its
/// own impl, then a field of `mail.Email`; `main` decodes it at
/// arguments past the size limit, at the call or through `go`.
fn module(n: usize, route: bool) -> String {
    let fields: String = (0..n).map(|i| format!("  f{i}: Ph(t),\n")).collect();
    let arg = format!("{}Int{}", "D2(".repeat(12), ")".repeat(12));
    let call = match route {
        true => "go",
        false => "json.parse",
    };
    format!(
        "import json\nimport mail\n\ntype D2(a) = (a, a)\ntype Ph(a) {{ x: Int }}\n\n\
         trait json.Decode for Ph(a) {{\n  fn decode(value: json.Value) -> Result(Ph(a), json.JsonError) {{\n    \
         Ok(Ph {{ x: 1 }})\n  }}\n}}\n\ntype Top(t) {{\n{fields}  e: mail.Email,\n}}\n\n\
         fn go(text, t) {{ json.parse(text, t) }}\n\nfn main() {{\n  \
         match {call}(\"\"\"{{\"e\": {{\"addr\": \"a@b\"}}}}\"\"\", Top({arg})) {{\n    \
         Ok(_) -> println(\"decoded\")\n    Err(e) -> println(\"{{e}}\")\n  }}\n}}\n"
    )
}

#[test]
fn an_opaque_type_beside_many_parts_an_impl_decodes_is_refused() {
    let dir = std::env::temp_dir().join(format!("silt_decode_walks_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temporary directory");
    std::fs::write(dir.join("mail.silt"), MAIL).expect("the module is written");
    for (n, route) in [(1024, false), (1024, true), (1023, false)] {
        std::fs::write(dir.join("main.silt"), module(n, route)).expect("the module is written");
        let output = Command::new(env!("CARGO_BIN_EXE_silt"))
            .arg("check")
            .arg("main.silt")
            .current_dir(&dir)
            .output()
            .expect("silt runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{n} {route}: {stderr}");
        assert!(
            stderr.contains("type 'mail.Email' cannot be decoded outside module 'mail'"),
            "{n} {route}: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
