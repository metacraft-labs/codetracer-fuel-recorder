// cross_contract_callee — Sway / FuelVM
// The contract cross_contract_caller calls.
contract;

abi Adder {
    fn add(a: u64, b: u64) -> u64;
}

impl Adder for Contract {
    fn add(a: u64, b: u64) -> u64 {
        let sum = a + b;
        sum
    }
}
