// contract_abi_dispatch_contract — Sway / FuelVM
// A contract with two ABI methods, dispatched by method name.
contract;

abi Calculator {
    fn add(a: u64, b: u64) -> u64;
    fn sub(a: u64, b: u64) -> u64;
}

impl Calculator for Contract {
    fn add(a: u64, b: u64) -> u64 {
        let sum = a + b;
        sum
    }

    fn sub(a: u64, b: u64) -> u64 {
        let difference = a - b;
        difference
    }
}
