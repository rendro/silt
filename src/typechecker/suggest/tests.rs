use super::*;

#[test]
fn test_suggest_similar_close_match() {
    let cands = ["println", "print", "panic"];
    assert_eq!(
        suggest_similar("pintln", cands.iter()),
        Some("println".to_string())
    );
    // `lenght` → `length` (d=2, max=6, accepts under scaled rule)
    assert_eq!(
        suggest_similar("lenght", ["length", "filter", "map"].iter()),
        Some("length".to_string())
    );
}

#[test]
fn test_suggest_similar_too_far() {
    let cands = ["println", "print", "panic"];
    // `xyzzy_completely_unrelated` is too far from anything in the
    // candidate set — don't offer a misleading hint.
    assert_eq!(
        suggest_similar("xyzzy_completely_unrelated", cands.iter()),
        None
    );
    // `xyz` → `abc` is distance 3, max 3 — over the absolute-1 cap.
    assert_eq!(suggest_similar("xyz", ["abc"].iter()), None);
    // `foo` → `Bool` is distance 2, max 4. Under the tightened
    // short-pair cap (d <= 1) this must NOT produce a hint — it
    // was the canonical low-signal suggestion the old d<=2 cap
    // surfaced. Lock: tests/golden/lang/errors/suggest_threshold__*.
    assert_eq!(suggest_similar("foo", ["Bool"].iter()), None);
}

#[test]
fn test_suggest_similar_exact_match_filtered() {
    // If the candidate set contains the typo itself (e.g. because
    // the caller dumped its own scope), don't suggest it back.
    assert_eq!(
        suggest_similar("foo", ["foo", "fool"].iter()),
        Some("fool".to_string())
    );
}

#[test]
fn test_suggest_similar_empty_candidates() {
    let empty: [&str; 0] = [];
    assert_eq!(suggest_similar("anything", empty.iter()), None);
}

#[test]
fn test_suggest_similar_picks_closest() {
    // Among two equally-plausible candidates, prefer the one with
    // the smaller edit distance.
    assert_eq!(
        suggest_similar("lenght", ["length", "lengthen"].iter()),
        Some("length".to_string())
    );
}

#[test]
fn test_suggest_similar_long_names_scale_threshold() {
    // A 20-char typo with 4 edits should still get a suggestion
    // under the scaled rule (d*3 <= max).
    assert_eq!(
        suggest_similar(
            "compute_totl_ammount",
            ["compute_total_amount", "render", "sort"].iter()
        ),
        Some("compute_total_amount".to_string())
    );
}

#[test]
fn test_suggest_similar_prefers_the_name_in_other_case() {
    // `Y` is the field `y` with a capital: it wins over `x`, which is
    // as near by distance and sorts first.
    assert_eq!(
        suggest_similar("Y", ["x", "y"].iter()),
        Some("y".to_string())
    );
    // Case and underscores only: `MaxSize` is `max_size`.
    assert_eq!(
        suggest_similar("MaxSize", ["max_side", "max_size"].iter()),
        Some("max_size".to_string())
    );
}

// ── The guesser: one rule, one cap, helps that apply ─────────────

use crate::diagnostic::Severity;
use crate::typechecker::test_helpers::{assert_no_errors, check_errors};

#[test]
fn a_swap_of_neighbours_is_one_slip_for_every_kind() {
    assert_eq!(
        suggest_similar("Shpae", ["Shape", "Sharp"].iter()),
        Some("Shape".to_string())
    );
    assert_eq!(
        suggest_similar("widht", ["width", "height"].iter()),
        Some("width".to_string())
    );
}

#[test]
fn a_name_of_one_letter_is_offered_only_itself_in_another_case() {
    assert_eq!(suggest_similar("y", ["x", "z"].iter()), None);
    assert_eq!(suggest_similar("H", ["P"].iter()), None);
    assert_eq!(
        suggest_similar("q", ["Q", "R"].iter()),
        Some("Q".to_string())
    );
}

#[test]
fn the_guesser_keeps_a_guess_and_stops_at_the_cap() {
    let mut guesser = Guesser::default();
    let mut asked = 0;
    let offer = |asked: &mut usize| -> HashMap<String, String> {
        *asked += 1;
        [("Shape".to_string(), "`Shape`".to_string())]
            .into_iter()
            .collect()
    };
    for i in 0..GUESSES {
        let name = format!("Shap{i}");
        guesser.guess(Kind::Type, &name, 0, || offer(&mut asked));
    }
    // (The candidates are read once while their number is the same.)
    assert_eq!(asked, 1);
    // Past the cap a new name gets no guess; a name guessed keeps its.
    assert_eq!(
        guesser.guess(Kind::Trait { bound: true }, "Shap", 0, || offer(&mut asked)),
        None
    );
    assert_eq!(
        guesser.guess(Kind::Type, "Shap0", 0, || offer(&mut asked)),
        Some((false, "`Shape`".to_string()))
    );
    assert_eq!(asked, 1);
}

/// The guesses of the errors of `source` whose message has `what`: of
/// each, whether its help says "did you mean".
fn guesses(source: &str, what: &str) -> Vec<bool> {
    (check_errors(source).iter())
        .filter(|d| d.message.contains(what))
        .map(|d| d.help.iter().any(|h| h.contains("did you mean")))
        .collect()
}

#[test]
fn a_module_gets_guesses_for_fifty_misspelt_traits() {
    let mut source = String::new();
    for i in 0..60 {
        source.push_str(&format!("trait Trait{i} {{ fn m{i}(self) -> Int }}\n"));
    }
    for i in 0..60 {
        source.push_str(&format!("fn f{i}(x: a) -> Int where a: Trat{i} {{ 1 }}\n"));
    }
    source.push_str("fn main() { }\n");
    let found = guesses(&source, "unknown trait");
    assert_eq!(found.len(), 60, "{found:?}");
    assert_eq!(found.iter().filter(|g| **g).count(), GUESSES, "{found:?}");
}

#[test]
fn the_cap_is_one_for_every_kind_of_name() {
    // 50 misspelt values, then a misspelt type: the type is past the cap.
    let mut source = String::from("type Point { x: Int }\nfn shape(x: Int) -> Int { x }\n");
    source.push_str("fn main() {\n");
    for i in 0..GUESSES {
        source.push_str(&format!("  let _ = shpae{i}(1)\n"));
    }
    source.push_str("  let _ = 1\n}\nfn f(p: Ponit) -> Int { 1 }\n");
    let types = guesses(&source, "unknown type 'Ponit'");
    assert_eq!(types, vec![false]);
}

/// Each program of `template` with one of `slots` (`@0`, `@1`, ...)
/// written wrong and the others right, with the slot's help applied
/// (`applies`): each slot is (wrong, right, help).
fn each_applies(template: &str, slots: &[(&str, &str, &str)]) {
    for (i, (wrong, right, help)) in slots.iter().enumerate() {
        let mut source = template.to_string();
        for (k, (w, r, _)) in slots.iter().enumerate() {
            source = source.replace(&format!("@{k}"), if k == i { w } else { r });
        }
        applies(&source, wrong, help, right, "");
    }
}

/// The test of a help: the error of `source` at the first `wrong` (its
/// place and that text overlap) has the help `help`; the program with
/// that `wrong` written `right`, and `imports` before it, has no
/// errors.
fn applies(source: &str, wrong: &str, help: &str, right: &str, imports: &str) {
    let errors = check_errors(source);
    let at = source.find(wrong).expect("the text is in the program");
    let error = (errors.iter())
        .filter(|e| e.severity == Severity::Error)
        .find(|e| (e.span.start as usize) < at + wrong.len() && at < e.span.end as usize)
        .unwrap_or_else(|| {
            panic!(
                "no error at {wrong:?}: {:?}",
                errors.iter().map(|e| &e.message).collect::<Vec<_>>()
            )
        });
    assert!(
        error.help.iter().any(|h| h == help),
        "{}: {:?}",
        error.message,
        error.help
    );
    let fixed = format!(
        "{imports}{}{right}{}",
        &source[..at],
        &source[at + wrong.len()..]
    );
    assert_no_errors(&fixed);
}

#[test]
fn an_unknown_trait_of_a_bound_is_told_the_trait_it_is_closest_to() {
    let source = "trait Shape { fn s(self) -> Int }
fn f(p: a) -> Int where a: Shpae { 1 }
fn main() { }
";
    applies(source, "Shpae", "did you mean `Shape`?", "Shape", "");
}

#[test]
fn an_unknown_supertrait_sees_the_traits_declared_after_it() {
    let source = "trait B: Shap { fn b(self) -> Int }
trait Shape { fn a(self) -> Int }
trait C: Shape { fn c(self) -> Int }
fn main() { }
";
    applies(source, "Shap {", "did you mean `Shape`?", "Shape {", "");
    let method = "trait T { fn t(self, y: b) -> Int where b: Shap }
trait Shape { fn s(self) -> Int }
fn main() { }
";
    applies(method, "Shap }", "did you mean `Shape`?", "Shape }", "");
}

#[test]
fn a_function_hidden_by_a_local_is_called_through_its_module() {
    let source = "import list.{ length }
fn f(length: Int, xs: List(Int)) -> Int { xs.length() + length }
fn main() { let _ = f(1, [1]) }
";
    applies(
        source,
        "xs.length()",
        "`length` is a function of module `list`: call it as `list.length(xs)` after \
         `import list`",
        "list.length(xs)",
        "import list\n",
    );
}

#[test]
fn a_builtin_function_of_several_modules_is_offered_of_the_literal_argument() {
    let source = "fn main() { let _ = length([1]) }\n";
    applies(
        source,
        "length",
        "`length` is in modules `list`, `string`, `map`, `set`, `bytes` and `stream`: write \
         `list.length` after `import list`, or add `import list.{ length }`",
        "list.length",
        "import list\n",
    );
    let text = "fn main() { let _ = contains(\"ab\", \"a\") }\n";
    applies(
        text,
        "contains",
        "`contains` is in modules `string`, `list`, `map`, `set` and `bytes`: write \
         `string.contains` after `import string`, or add `import string.{ contains }`",
        "string.contains",
        "import string\n",
    );
}

#[test]
fn a_misspelt_type_given_as_a_value_is_told_the_type() {
    let template = "import json
type Point { x: Int }
fn main() {
  let _ = json.parse(\"1\", @0)
  let _ = json.parse(\"1\", Map(String, @1(Int)))
  let _ = json.parse(\"1\", @2)
}
";
    each_applies(
        template,
        &[
            ("Strng", "String", "did you mean `String`?"),
            ("Lst", "List", "did you mean `List`?"),
            ("Pont", "Point", "did you mean `Point`?"),
        ],
    );
}

#[test]
fn never_given_as_a_value_has_no_value_as_a_type() {
    let errors = check_errors("import json\nfn main() { let _ = json.parse(\"1\", Never) }\n");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0]
            .message
            .starts_with("`Never` has no value as a type"),
        "{}",
        errors[0].message
    );
}

#[test]
fn a_misspelt_variant_or_qualifier_in_a_pattern_is_told_the_name() {
    let template = "type Color { Red, Green, Blue }
fn main() {
  let _ = match Blue {
    @0 -> 1
    Color.@1 -> 2
    @2.Blue -> 3
  }
}
fn g(o: Option(Int)) -> Int {
  match o {
    @3(x) -> x
    None -> 0
  }
}
";
    each_applies(
        template,
        &[
            ("Gren", "Green", "did you mean `Green`?"),
            ("Rde", "Red", "did you mean `Red`?"),
            ("Colr", "Color", "did you mean `Color`?"),
            ("Som", "Some", "did you mean `Some`?"),
        ],
    );
    let expression = "type Color { Red, Green }\nfn main() { let _ = Colr.Green }\n";
    applies(expression, "Colr", "did you mean `Color`?", "Color", "");
}

#[test]
fn a_misspelt_member_of_a_module_in_a_pattern_is_told_the_member() {
    let template = "import time
fn main() {
  let _ = match time.weekday(time.today()) {
    time.@0.Monday -> 1
    time.Weekday.@1 -> 2
    _ -> 3
  }
}
";
    each_applies(
        template,
        &[
            ("Weekdy", "Weekday", "did you mean `Weekday`?"),
            ("Tuesdy", "Tuesday", "did you mean `Tuesday`?"),
        ],
    );
}

#[test]
fn a_misspelt_module_qualifier_is_told_the_module_not_an_import_that_cannot_load() {
    let bound = "import json\nfn f(x: jsn.Value) -> Int { 1 }\nfn main() { let _ = f }\n";
    applies(bound, "jsn", "did you mean `json`?", "json", "");
    let builtin = "fn f(x: a) -> Int where a: Json.Decode { 1 }\nfn main() { let _ = f }\n";
    applies(
        builtin,
        "Json",
        "did you mean `json` (a module, after `import json`)?",
        "json",
        "import json\n",
    );
    // (A capitalised qualifier is no module: no guess, and no import.)
    let errors = check_errors(
        "type Color { Red }\nfn f(x: a) -> Int where a: Colr.Red { 1 }\nfn main() { }\n",
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        !errors[0].message.contains("import"),
        "{}",
        errors[0].message
    );
    assert!(errors[0].help.is_empty(), "{:?}", errors[0].help);
}

#[test]
fn a_misspelt_impl_target_is_told_the_type_as_an_annotation_is() {
    let source = "trait Fo { fn fo(self) -> Int }
trait Fo for STRING { fn fo(self) -> Int { 1 } }
fn main() { let _ = Fo.fo(\"a\") }
";
    applies(
        source,
        "STRING",
        "did you mean `String`? (type names are case-sensitive and start with a capital \
         letter; a lowercase name in a type is a type variable)",
        "String",
        "",
    );
    let annotation = "type Point { x: Int }\nfn f(p: Ponit) -> Int { p.x }\nfn main() { }\n";
    applies(annotation, "Ponit", "did you mean `Point`?", "Point", "");
}

#[test]
fn a_swapped_method_field_or_value_is_told_the_name() {
    let template = "trait Shape { fn area(self) -> Int }
trait Shape for Int { fn area(self) -> Int { 1 } }
type P { width: Int }
fn shape(x: Int) -> Int { x }
fn main() {
  let p = P { width: 1 }
  let _ = Shape.@0(1)
  let _ = p.@1
  let _ = @2(1)
}
";
    each_applies(
        template,
        &[
            ("aera", "area", "did you mean `area`?"),
            ("widht", "width", "did you mean `width`?"),
            ("shpae", "shape", "did you mean `shape`?"),
        ],
    );
}

#[test]
fn a_guess_among_the_locals_is_under_the_one_cap() {
    let mut source = String::from("fn main() {\n");
    for i in 0..GUESSES + 10 {
        source.push_str(&format!("  let value_{i} = {i}\n"));
    }
    for i in 0..GUESSES + 10 {
        source.push_str(&format!("  println(valeu_{i})\n"));
    }
    source.push_str("}\n");
    let found = guesses(&source, "undefined variable");
    assert_eq!(found.len(), GUESSES + 10, "{found:?}");
    assert_eq!(found.iter().filter(|g| **g).count(), GUESSES, "{found:?}");
}

#[test]
fn a_misspelt_name_before_a_member_is_told_what_has_the_member() {
    // A module has `length`; the type `String` has no method `length`.
    let module = "import string\nfn main() { let _ = Strng.length(\"a\") }\n";
    applies(module, "Strng", "did you mean `string`?", "string", "");
    assert_eq!(
        guesses(
            "fn main() { let _ = Lst.length([1]) }\n",
            "undefined variable"
        ),
        vec![false]
    );
    // A type that has the method or the variant is offered.
    let template = "type Pt { x: Int }
type Color { Red, Green }
trait Mk { fn mk() -> Self }
trait Mk for Pt { fn mk() -> Self { Pt { x: 1 } } }
fn main() {
  let _ = @0.mk()
  let _ = @1.Red
}
";
    each_applies(
        template,
        &[
            ("Pr", "Pt", "did you mean `Pt`?"),
            ("Colr", "Color", "did you mean `Color`?"),
        ],
    );
    let other = "type Pt { x: Int }\ntype Color { Red }\nfn main() { let _ = Colr.mk() }\n";
    assert_eq!(guesses(other, "undefined variable"), vec![false]);
}

#[test]
fn a_misspelt_constructor_is_offered_a_variant_of_as_many_fields() {
    let pattern = "fn f(t: Option(Int)) -> Int {
  match t {
    Node(l, v, r) -> v + l + r
    _ -> 0
  }
}
fn main() { let _ = f(None) }
";
    assert_eq!(guesses(pattern, "undefined constructor"), vec![false]);
    let call = "fn main() { let _ = Nne(1, 2, 3) }\n";
    assert_eq!(guesses(call, "undefined variable"), vec![false]);
    let template = "type Tree { Leaf, Node(Tree, Int, Tree) }
fn f(t: Tree) -> Int {
  match t {
    @0(_, v, _) -> v
    Leaf -> 0
  }
}
fn main() { let _ = f(@1(Leaf, 1, Leaf)) }
";
    each_applies(
        template,
        &[
            ("Ndoe", "Node", "did you mean `Node`?"),
            ("Nde", "Node", "did you mean `Node`?"),
        ],
    );
}

#[test]
fn a_top_level_let_is_not_offered_in_its_own_value() {
    let source = "type User { name: String, age: Int }
let alice2 = alice.{ age: 31 }
fn main() { }
";
    assert_eq!(guesses(source, "undefined variable 'alice'"), vec![false]);
    // (Another top-level `let` is.)
    let other = "let alice = 1\nlet bob = alcie + 1\nfn main() { let _ = bob }\n";
    applies(other, "alcie", "did you mean `alice`?", "alice", "");
}

#[test]
fn a_lower_case_name_is_offered_a_capitalised_one_only_but_for_case() {
    assert_eq!(
        guesses("fn main() { let _ = mk() }\n", "undefined variable"),
        vec![false]
    );
    assert_eq!(suggest_similar("mk", ["Ok", "Err"].iter()), None);
    applies(
        "fn main() { let _ = ok(1) }\n",
        "ok",
        "did you mean `Ok`?",
        "Ok",
        "",
    );
}

#[test]
fn a_help_that_writes_more_than_26_type_variables_names_each_its_own() {
    let ints = vec!["Int"; 27].join(", ");
    let params: Vec<String> = (0..27).map(|i| format!("p{i}")).collect();
    let letters: Vec<String> = crate::types::var_names('a'..='z').take(27).collect();
    assert_eq!(letters[26], "a1");
    let header = format!("Big({})", letters.join(", "));
    let source = format!(
        "type Big({}) {{ v: p0 }}\ntrait Display for Big({ints}) {{\n  fn display(self) -> String {{ \"x\" }}\n}}\nfn main() {{ }}\n",
        params.join(", ")
    );
    applies(
        &source,
        &format!("Big({ints})"),
        &format!("write it for every instantiation: `trait Display for {header}`"),
        &header,
        "",
    );
    let pattern = format!(
        "type Big {{ V({ints}), Other }}\nfn f(b: Big) -> Int {{\n  match b {{\n    V {{ x }} -> 1\n    Other -> 0\n  }}\n}}\nfn main() {{ let _ = f(Other) }}\n"
    );
    let fields = format!("V({})", letters.join(", "));
    applies(
        &pattern,
        "V { x }",
        &format!("`V` takes 27 fields: write `{fields}`"),
        &fields,
        "",
    );
}

#[test]
fn a_lower_case_annotation_that_is_a_type_but_for_case_and_underscores_is_that_type() {
    let source = "type MyBox { v: Int }
fn f(x: my_box) -> Int { x.v }
fn main() { let _ = f(MyBox { v: 1 }) }
";
    applies(
        source,
        "my_box",
        "did you mean `MyBox`? (type names are case-sensitive and start with a capital letter; \
         a lowercase name in a type is a type variable)",
        "MyBox",
        "",
    );
}
