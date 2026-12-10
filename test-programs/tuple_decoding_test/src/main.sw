// tuple_decoding_test — Sway / FuelVM
// A heterogeneous tuple, built and read back.
script;

use std::logging::log;

fn main() -> u64 {
    let triple: (u64, b256, bool) = (
        0x12345,
        0xab00000000000000000000000000000000000000000000000000000000000000,
        true,
    );
    let first = triple.0;
    log(triple);
    first
}
