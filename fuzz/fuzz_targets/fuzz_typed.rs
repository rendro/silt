#![no_main]
use libfuzzer_sys::fuzz_target;

// The differential oracle of `fuzz_run` (tests/oracle/oracle.rs) on
// programs that check: the input's bytes are the choices of a generator
// (tests/oracle/typed.rs) that writes a silt program from its types
// down, with generic records and enums, aliases, traits and impls
// (`Show`, `Display`, `json.Decode`, `json.Encode`, generic ones with
// bounds), generic functions that annotate with their type variables,
// and a `main` that builds, compares, hashes, shows, encodes and
// decodes values of those types at types written at the call or handed
// on by a function, a bound or an impl. Nearly every program checks
// clean, where a raw text of `fuzz_run` almost never does; each is put
// through the oracle, which runs it in slices of 2000 steps and of one
// step: the runs agree, and none ends in a type confusion, an internal
// error or a panic. A decoder's `Err` (a limit's too) is output, no
// finding.
#[allow(dead_code)]
#[path = "../../tests/oracle/oracle.rs"]
mod oracle;
#[path = "../../tests/oracle/typed.rs"]
mod typed;

use oracle::{Expect, Input, Source, Steps, Verdict, examine};

/// The step budgets of `fuzz_run`.
const STEPS: Steps = Steps {
    each: 1_000_000,
    again: 2_000_000,
};

fuzz_target!(|data: &[u8]| {
    let files = typed::program(data);
    let text: String = (files.iter())
        .map(|(name, text)| format!("-- {name}\n{text}"))
        .collect();
    let input = Input {
        name: "the input".to_string(),
        source: Source::Memory(files),
        real_time: false,
        expect: Expect::default(),
    };
    if let Verdict::Finding(finding) = examine(&input, STEPS) {
        panic!(
            "{}: {}\nthe program:\n{text}",
            finding.kind.name(),
            finding.detail
        );
    }
});
