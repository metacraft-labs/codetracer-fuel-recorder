// predicate_revert_test — Sway / FuelVM
// A predicate that reverts instead of returning: it accepts a coin only
// above a limit, and the coin it guards is below it.
predicate;

#[inline(never)]
fn check(amount: u64) -> bool {
    if amount < 10 {
        revert(7);
    }
    true
}

fn main() -> bool {
    check(3)
}
