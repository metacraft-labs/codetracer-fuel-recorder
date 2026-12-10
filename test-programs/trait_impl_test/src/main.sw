// trait_impl_test — Sway / FuelVM
// One trait, two implementing structs; main calls greet() on each.
script;

use std::logging::log;

trait Greet {
    fn greet(self) -> u64;
}

struct English {
    id: u64,
}

struct French {
    id: u64,
}

impl Greet for English {
    #[inline(never)]
    fn greet(self) -> u64 {
        self.id + 100
    }
}

impl Greet for French {
    #[inline(never)]
    fn greet(self) -> u64 {
        self.id + 200
    }
}

fn main() -> u64 {
    let en = English { id: 1 };
    let fr = French { id: 2 };
    let a = en.greet();
    let b = fr.greet();
    log(a);
    log(b);
    a + b
}
