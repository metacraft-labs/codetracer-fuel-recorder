// asset_vault_contract — Sway / FuelVM
// A contract that receives coins from asset_transfer_contract.
contract;

abi Vault {
    fn ping() -> u64;
}

impl Vault for Contract {
    fn ping() -> u64 {
        1
    }
}
