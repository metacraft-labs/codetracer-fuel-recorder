// array_fixed_test — Sway / FuelVM
// A fixed-size array, initialised and iterated.
script;

use std::logging::log;

fn main() -> u64 {
    let xs: [u64; 4] = [1, 2, 3, 4];
    let mut total: u64 = 0;
    let mut i: u64 = 0;
    while i < 4 {
        total = total + xs[i];
        i = i + 1;
    }
    log(xs);
    total
}
