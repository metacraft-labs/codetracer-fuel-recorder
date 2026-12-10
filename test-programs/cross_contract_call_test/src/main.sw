// cross_contract_call_test — Sway / FuelVM
// A script calling cross_contract_caller, which calls cross_contract_callee.
script;

use cross_contract_caller::CONTRACT_ID;

abi Forwarder {
    fn forward(a: u64, b: u64) -> u64;
}

fn main() -> u64 {
    let forwarder = abi(Forwarder, CONTRACT_ID);
    let doubled = forwarder.forward(19, 2);
    doubled
}
