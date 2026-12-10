// integer_widths_test — Sway / FuelVM
// Each integer width holding a value past the next-narrower maximum.
script;

use std::logging::log;

fn main() -> u64 {
    let narrow: u8 = 255;
    let short: u16 = narrow.as_u16() + 1;
    let medium: u32 = 65535u32 + 1;
    let wide: u64 = 4294967295u64 + 1;
    let top: u64 = wide * 4294967295 + 4294967295;
    log(narrow);
    log(short);
    log(medium);
    log(wide);
    log(top);
    wide
}
