// contract_abi_dispatch_test — Sway / FuelVM
// A script calling both ABI methods of contract_abi_dispatch_contract.
script;

use contract_abi_dispatch_contract::CONTRACT_ID;

abi Calculator {
    fn add(a: u64, b: u64) -> u64;
    fn sub(a: u64, b: u64) -> u64;
}

fn main() -> u64 {
    let calculator = abi(Calculator, CONTRACT_ID);
    let total = calculator.add(20, 22);
    let rest = calculator.sub(50, 8);
    total + rest
}
