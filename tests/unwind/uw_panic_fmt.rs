//! Formatted panic payloads, hook management, and a drop that only runs from
//! the unwind cleanup.
//!
//! Run through tests/unwind/run.sh (needs dist/sysroot-unwind).

use std::sync::atomic::{AtomicUsize, Ordering};

static DROPS: AtomicUsize = AtomicUsize::new(0);

struct Bomb;

impl Drop for Bomb {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

// CHECK: fmt_caught=true
// CHECK: any_caught=true
// CHECK: hook_caught=true
// CHECK: drops=1

fn main() {
    // A formatted payload goes through FormatStringPayload.
    let r = std::panic::catch_unwind(|| panic!("value {}", 42));
    println!("fmt_caught={}", r.is_err());

    let r2 = std::panic::catch_unwind(|| std::panic::panic_any(String::from("payload")));
    println!("any_caught={}", r2.is_err());

    // A custom hook, plus a temporary that is only dropped while unwinding.
    std::panic::set_hook(Box::new(|_info| {}));
    let r3 = std::panic::catch_unwind(|| {
        let _bomb = Bomb;
        panic!("boom {}", 7);
    });
    println!("hook_caught={}", r3.is_err());
    println!("drops={}", DROPS.load(Ordering::SeqCst));

    // Leave before the runtime teardown (see uw_std_collections.rs).
    std::process::exit(0);
}
