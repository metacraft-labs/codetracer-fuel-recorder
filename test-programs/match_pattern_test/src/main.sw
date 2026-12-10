// match_pattern_test — Sway / FuelVM
// A match over every variant of an enum, one call per variant. Each arm
// logs the payload it bound.
script;

use std::logging::log;

enum Outcome {
    Success: u64,
    Failure: u64,
    Skipped: (),
}

#[inline(never)]
fn classify(o: Outcome) -> u64 {
    log(o);
    match o {
        Outcome::Success(v) => {
            log(v);
            v + 1
        },
        Outcome::Failure(code) => {
            log(code);
            code * 2
        },
        Outcome::Skipped => {
            7
        },
    }
}

fn main() -> u64 {
    let a = classify(Outcome::Success(41));
    let b = classify(Outcome::Failure(5));
    let c = classify(Outcome::Skipped);
    a + b + c
}
