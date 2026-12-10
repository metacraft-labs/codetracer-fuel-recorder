// storage_block_test — Sway / FuelVM
// A script driving storage_block_contract's counter.
script;

use storage_block_contract::CONTRACT_ID;

abi Counter {
    #[storage(read, write)]
    fn increment(by: u64) -> u64;
    #[storage(read)]
    fn get() -> u64;
    #[storage(read)]
    fn owner() -> Address;
}

fn main() -> u64 {
    let counter = abi(Counter, CONTRACT_ID);
    let first = counter.increment(5);
    let second = counter.increment(7);
    let owner = counter.owner();
    let last = counter.get();
    first + second + last
}
