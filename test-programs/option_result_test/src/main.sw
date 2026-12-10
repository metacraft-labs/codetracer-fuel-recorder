// option_result_test — Sway / FuelVM
// Some / None / Ok / Err, each passed to a function that logs it.
script;

use std::logging::log;

#[inline(never)]
fn report_option(option: Option<u64>) {
    log(option);
}

#[inline(never)]
fn report_result(result: Result<u64, str>) {
    log(result);
}

fn main() {
    report_option(Some(42));
    report_option(None);
    report_result(Ok(42));
    report_result(Err("boom"));
}
