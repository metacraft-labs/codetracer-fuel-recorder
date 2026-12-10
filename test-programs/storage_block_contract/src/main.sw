// storage_block_contract — Sway / FuelVM
// A `storage { ... }` block read and written by ABI methods.
contract;

storage {
    counter: u64 = 0,
    owner: Address = Address::from(0x0505050505050505050505050505050505050505050505050505050505050505),
}

abi Counter {
    #[storage(read, write)]
    fn increment(by: u64) -> u64;
    #[storage(read)]
    fn get() -> u64;
    #[storage(read)]
    fn owner() -> Address;
}

impl Counter for Contract {
    #[storage(read, write)]
    fn increment(by: u64) -> u64 {
        let current: u64 = storage.counter.read();
        let next: u64 = current + by;
        storage.counter.write(next);
        next
    }

    #[storage(read)]
    fn get() -> u64 {
        storage.counter.read()
    }

    #[storage(read)]
    fn owner() -> Address {
        storage.owner.read()
    }
}
