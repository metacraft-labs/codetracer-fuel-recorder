// library_test_lib — Sway / FuelVM
// The library package library_test calls into.
library;

#[inline(never)]
pub fn add(a: u64, b: u64) -> u64 {
    let sum = a + b;
    sum
}
