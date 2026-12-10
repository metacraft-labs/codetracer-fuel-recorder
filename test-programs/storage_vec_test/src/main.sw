// storage_vec_test — Sway / FuelVM
// A script pushing three values onto storage_vec_contract, popping one.
script;

use storage_vec_contract::CONTRACT_ID;

abi Stack {
    #[storage(read, write)]
    fn push(value: u64) -> u64;
    #[storage(read, write)]
    fn pop() -> Option<u64>;
    #[storage(read)]
    fn len() -> u64;
}

fn main() -> u64 {
    let stack = abi(Stack, CONTRACT_ID);
    let l1 = stack.push(11);
    let l2 = stack.push(22);
    let l3 = stack.push(33);
    let top = stack.pop();
    let remaining = stack.len();
    l1 + l2 + l3 + top.unwrap() + remaining
}
