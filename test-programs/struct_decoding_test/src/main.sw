// struct_decoding_test — Sway / FuelVM
// Nested structs, read field by field; each value is logged so its typed
// encoding reaches the trace through a LogData receipt.
script;

use std::logging::log;

struct Point {
    x: u64,
    y: u64,
}

struct Rectangle {
    origin: Point,
    width: u64,
    height: u64,
}

fn main() -> u64 {
    let origin = Point { x: 3, y: 4 };
    let rect = Rectangle {
        origin: origin,
        width: 10,
        height: 20,
    };
    let area = rect.width * rect.height;
    log(origin);
    log(rect);
    area + rect.origin.x + rect.origin.y
}
