// vec_dynamic_test — Sway / FuelVM
// A heap vector grown by four pushes, logged after each push.
script;

use std::logging::log;

fn main() -> u64 {
    let mut v: Vec<u64> = Vec::new();
    v.push(7);
    log(v);
    v.push(11);
    log(v);
    v.push(13);
    log(v);
    v.push(17);
    log(v);
    v.len()
}
