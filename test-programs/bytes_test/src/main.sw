// bytes_test — Sway / FuelVM
// A Bytes value built from byte literals and read back by index.
script;

use std::bytes::Bytes;
use std::logging::log;

fn main() -> u64 {
    let mut data = Bytes::new();
    data.push(0x68u8);
    data.push(0x65u8);
    data.push(0x6cu8);
    data.push(0x6cu8);
    data.push(0x6fu8);
    let second = data.get(1).unwrap();
    log(data);
    second.as_u64()
}
