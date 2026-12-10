// storage_map_contract — Sway / FuelVM
// A StorageMap<Address, u64> written and read back by ABI methods.
contract;

use std::storage::storage_map::*;

storage {
    balances: StorageMap<Address, u64> = StorageMap {},
}

abi Ledger {
    #[storage(read, write)]
    fn deposit(who: Address, amount: u64) -> u64;
    #[storage(read)]
    fn balance_of(who: Address) -> u64;
}

impl Ledger for Contract {
    #[storage(read, write)]
    fn deposit(who: Address, amount: u64) -> u64 {
        let before: u64 = storage.balances.get(who).try_read().unwrap_or(0);
        let after: u64 = before + amount;
        storage.balances.insert(who, after);
        after
    }

    #[storage(read)]
    fn balance_of(who: Address) -> u64 {
        storage.balances.get(who).try_read().unwrap_or(0)
    }
}
