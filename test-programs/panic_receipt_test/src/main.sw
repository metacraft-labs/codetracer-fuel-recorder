// panic_receipt_test — Sway / FuelVM
// Division by zero inside a called function: a FuelVM panic.
script;

use std::logging::log;

#[inline(never)]
fn divide(a: u64, b: u64) -> u64 {
    a / b
}

fn main() -> u64 {
    let zero: u64 = 0;
    let q = divide(10, zero);
    log(q);
    q
}
