// identity_address_contractid_test — Sway / FuelVM
// The std native identity types, each wrapping a 32-byte payload.
script;

use std::logging::log;

fn main() {
    let address = Address::from(0xaa00000000000000000000000000000000000000000000000000000000000000);
    let contract_id = ContractId::from(0xbb00000000000000000000000000000000000000000000000000000000000000);
    let asset_id = AssetId::from(0xcc00000000000000000000000000000000000000000000000000000000000000);
    let by_address = Identity::Address(address);
    let by_contract = Identity::ContractId(contract_id);
    log(address);
    log(contract_id);
    log(asset_id);
    log(by_address);
    log(by_contract);
}
