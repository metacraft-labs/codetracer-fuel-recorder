// hashing_test — Sway / FuelVM
// sha256, keccak256 and Hash::hash over the same three-byte input.
script;

use std::bytes::Bytes;
use std::hash::{Hash, Hasher, keccak256, sha256};
use std::logging::log;

fn main() {
    let mut input = Bytes::new();
    input.push(1u8);
    input.push(2u8);
    input.push(3u8);
    let digest_sha = sha256(input);
    let digest_keccak = keccak256(input);
    let mut hasher = Hasher::new();
    input.hash(hasher);
    let digest_hash = hasher.sha256();
    log(digest_sha);
    log(digest_keccak);
    log(digest_hash);
}
