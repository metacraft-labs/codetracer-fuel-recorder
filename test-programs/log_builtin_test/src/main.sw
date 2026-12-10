// log_builtin_test — Sway / FuelVM
// log() of a u64, a str and a struct: three LogData receipts.
script;

use std::logging::log;

struct Point {
    x: u64,
    y: u64,
}

fn main() {
    log(42u64);
    log("hello");
    log(Point { x: 1, y: 2 });
}
