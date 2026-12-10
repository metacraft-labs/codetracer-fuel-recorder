// asset_transfer_test — Sway / FuelVM
// A script minting 100 coins in asset_transfer_contract, sending 30 to
// an address and 20 to asset_vault_contract, and burning 50.
script;

use asset_transfer_contract::CONTRACT_ID;

abi Treasury {
    fn mint_coins(amount: u64);
    fn send_coins(to: Address, amount: u64);
    fn store_coins(amount: u64);
    fn burn_coins(amount: u64);
}

fn main() {
    let treasury = abi(Treasury, CONTRACT_ID);
    treasury.mint_coins(100);
    let recipient = Address::from(0x0303030303030303030303030303030303030303030303030303030303030303);
    treasury.send_coins(recipient, 30);
    treasury.store_coins(20);
    treasury.burn_coins(50);
}
