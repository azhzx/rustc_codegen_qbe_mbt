//! panic=unwind: destructors of the frames between the panic and the catch
//! must run while unwinding (cleanup landing pads / LSDA call-site tables).
//!
//! Run through tests/unwind/run.sh.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};

// Destructors run innermost-first while unwinding, then the panic is caught.
// CHECK: drop level2
// CHECK: drop level1
// CHECK: drop level0
// CHECK: caught=true drops=3

static DROPS: AtomicUsize = AtomicUsize::new(0);

struct Guard(&'static str);

impl Drop for Guard {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::Relaxed);
        println!("drop {}", self.0);
    }
}

#[inline(never)]
fn level2() {
    let _g = Guard("level2");
    panic!("boom");
}

#[inline(never)]
fn level1() {
    let _g = Guard("level1");
    level2();
}

#[inline(never)]
fn level0() {
    let _g = Guard("level0");
    level1();
}

fn main() {
    let r = catch_unwind(AssertUnwindSafe(level0));
    println!("caught={} drops={}", r.is_err(), DROPS.load(Ordering::Relaxed));
}
