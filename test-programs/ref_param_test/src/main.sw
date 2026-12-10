// ref_param_test — Sway / FuelVM
// A function reading through &u64 and one writing through &mut u64.
script;

use std::logging::log;

#[inline(never)]
fn read_it(x: &u64) -> u64 {
    *x + 1
}

#[inline(never)]
fn bump(x: &mut u64) {
    *x = *x + 89;
}

fn main() -> u64 {
    let mut value: u64 = 10;
    let seen = read_it(&value);
    bump(&mut value);
    let after: u64 = value;
    log(seen);
    log(after);
    after
}
