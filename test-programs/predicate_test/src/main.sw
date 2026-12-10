// predicate_test — Sway / FuelVM
// A predicate that holds when it guards the transaction's first coin: it
// compares that coin's owner with its own address, which exists only
// while the VM verifies the predicate.
predicate;

use std::auth::predicate_address;
use std::inputs::input_coin_owner;

#[inline(never)]
fn guards(owner: Address) -> bool {
    let me: Address = predicate_address().unwrap();
    owner == me
}

fn main() -> bool {
    let owner: Address = input_coin_owner(0).unwrap();
    guards(owner)
}
