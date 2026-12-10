// generic_function_test — Sway / FuelVM
// A generic add<T> instantiated for u32 and for u64.
script;

use std::logging::log;

#[inline(never)]
fn add<T>(a: T, b: T) -> T
where
    T: Add,
{
    a + b
}

fn main() -> u64 {
    let small: u32 = add::<u32>(3, 4);
    let big: u64 = add::<u64>(30, 40);
    log(small);
    log(big);
    big
}
