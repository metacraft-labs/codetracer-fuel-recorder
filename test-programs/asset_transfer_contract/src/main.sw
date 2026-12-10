// asset_transfer_contract — Sway / FuelVM
// Mint one of the contract's assets, send some to an address and some to
// another contract, and burn some.
contract;

use std::asset::{burn, mint, transfer};
use asset_vault_contract::CONTRACT_ID as VAULT;

abi Treasury {
    fn mint_coins(amount: u64);
    fn send_coins(to: Address, amount: u64);
    fn store_coins(amount: u64);
    fn burn_coins(amount: u64);
}

impl Treasury for Contract {
    fn mint_coins(amount: u64) {
        mint(b256::zero(), amount);
    }

    fn send_coins(to: Address, amount: u64) {
        let asset = AssetId::new(ContractId::this(), b256::zero());
        transfer(Identity::Address(to), asset, amount);
    }

    fn store_coins(amount: u64) {
        let asset = AssetId::new(ContractId::this(), b256::zero());
        transfer(Identity::ContractId(ContractId::from(VAULT)), asset, amount);
    }

    fn burn_coins(amount: u64) {
        burn(b256::zero(), amount);
    }
}
