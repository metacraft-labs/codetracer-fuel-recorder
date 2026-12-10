// configurable_test — Sway / FuelVM
// A configurable constant read from main().
script;

use std::logging::log;

configurable {
    FOO: u64 = 7,
}

fn main() -> u64 {
    let foo = FOO;
    log(foo);
    foo
}
