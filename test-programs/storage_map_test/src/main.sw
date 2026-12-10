// storage_map_test — Sway / FuelVM
// A script round-tripping balances through storage_map_contract.
script;

use storage_map_contract::CONTRACT_ID;

abi Ledger {
    #[storage(read, write)]
    fn deposit(who: Address, amount: u64) -> u64;
    #[storage(read)]
    fn balance_of(who: Address) -> u64;
}

fn main() -> u64 {
    let ledger = abi(Ledger, CONTRACT_ID);
    let alice = Address::from(0x0101010101010101010101010101010101010101010101010101010101010101);
    let bob = Address::from(0x0202020202020202020202020202020202020202020202020202020202020202);
    let a1 = ledger.deposit(alice, 30);
    let a2 = ledger.deposit(alice, 12);
    let b1 = ledger.deposit(bob, 5);
    let read_back = ledger.balance_of(alice);
    a1 + a2 + b1 + read_back
}
