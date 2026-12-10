// library_test — Sway / FuelVM
// A script calling a function of a separate library package.
script;

use std::logging::log;
use library_test_lib::add;

fn main() -> u64 {
    let x: u64 = 20;
    let y: u64 = 22;
    let total = add(x, y);
    log(total);
    total
}
