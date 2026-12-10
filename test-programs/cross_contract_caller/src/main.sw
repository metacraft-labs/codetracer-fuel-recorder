// cross_contract_caller — Sway / FuelVM
// A contract whose method calls another contract with abi(..).method().
contract;

use cross_contract_callee::CONTRACT_ID as CALLEE;

abi Adder {
    fn add(a: u64, b: u64) -> u64;
}

abi Forwarder {
    fn forward(a: u64, b: u64) -> u64;
}

impl Forwarder for Contract {
    fn forward(a: u64, b: u64) -> u64 {
        let adder = abi(Adder, CALLEE);
        let result = adder.add(a, b);
        result * 2
    }
}
