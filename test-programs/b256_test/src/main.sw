// b256_test — Sway / FuelVM
// A b256 literal, built and read back.
script;

use std::logging::log;

fn main() -> b256 {
    let word: b256 = 0x0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20;
    log(word);
    word
}
