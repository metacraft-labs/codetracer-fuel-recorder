// require_revert_test — Sway / FuelVM
// A require() whose condition is false, with a str message.
script;

fn main() {
    let limit: u64 = 3;
    require(limit > 5, "boom");
}
