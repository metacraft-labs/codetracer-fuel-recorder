// storage_vec_contract — Sway / FuelVM
// A StorageVec<u64> pushed to, popped from and measured by ABI methods.
contract;

use std::storage::storage_vec::*;

storage {
    items: StorageVec<u64> = StorageVec {},
}

abi Stack {
    #[storage(read, write)]
    fn push(value: u64) -> u64;
    #[storage(read, write)]
    fn pop() -> Option<u64>;
    #[storage(read)]
    fn len() -> u64;
}

impl Stack for Contract {
    #[storage(read, write)]
    fn push(value: u64) -> u64 {
        storage.items.push(value);
        let length: u64 = storage.items.len();
        length
    }

    #[storage(read, write)]
    fn pop() -> Option<u64> {
        storage.items.pop()
    }

    #[storage(read)]
    fn len() -> u64 {
        storage.items.len()
    }
}
