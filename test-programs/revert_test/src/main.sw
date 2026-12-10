// revert_test — Sway / FuelVM
// revert() with an explicit code (companion of require_revert_test).
script;

fn main() {
    let code: u64 = 42;
    revert(code);
}
