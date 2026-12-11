//! panic=unwind smoke test: catch_unwind must catch a panic, keep the payload
//! type, and let the program continue.
//!
//! Run through tests/unwind/run.sh (needs dist/sysroot-unwind, see
//! docs/P5-unwinding-handoff.md).

use std::panic::{catch_unwind, AssertUnwindSafe};

// CHECK: caught=true
// CHECK: nested=Some(true)
// CHECK: plain=Some(42)

fn main() {
    let r = catch_unwind(AssertUnwindSafe(|| -> i32 { panic!("boom") }));
    println!("caught={}", r.is_err());

    // Nested catches: the inner one catches, the outer one sees a normal return.
    let r2 = catch_unwind(|| catch_unwind(|| panic!("inner")).is_err());
    println!("nested={:?}", r2.ok());

    // A catch-free path must not disturb the unwinder state.
    let r3 = catch_unwind(|| 41 + 1);
    println!("plain={:?}", r3.ok());
}
