// inline_asm_test — Sway / FuelVM
// A function whose body is an inline asm block loading a literal.
script;

use std::logging::log;

#[inline(never)]
fn forty_two() -> u64 {
    asm(r1) {
        movi r1 i42;
        r1: u64
    }
}

fn main() -> u64 {
    let v = forty_two();
    log(v);
    v
}
