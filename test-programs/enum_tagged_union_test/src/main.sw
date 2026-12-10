// enum_tagged_union_test — Sway / FuelVM
// One value of each variant of a tagged union, each passed to a function
// that logs it.
script;

use std::logging::log;

enum Outcome {
    Success: u64,
    Failure: str[8],
    Skipped: (),
}

#[inline(never)]
fn report(outcome: Outcome) {
    log(outcome);
}

fn main() {
    report(Outcome::Success(42));
    report(Outcome::Failure(__to_str_array("FAILED!!")));
    report(Outcome::Skipped);
}
