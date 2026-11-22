#![no_std]
extern crate std;
use std::sync::atomic::{AtomicU8, AtomicU16, Ordering};

static A8: AtomicU8 = AtomicU8::new(0);
static A16: AtomicU16 = AtomicU16::new(0);

#[no_mangle]
pub extern "C" fn test() -> i64 {
    A8.store(1, Ordering::SeqCst);
    if A8.fetch_add(2, Ordering::SeqCst) != 1 { return 1; }
    if A8.load(Ordering::SeqCst) != 3 { return 2; }
    A16.store(10, Ordering::SeqCst);
    if A16.fetch_or(5, Ordering::SeqCst) != 10 { return 5; }
    if A16.load(Ordering::SeqCst) != 15 { return 6; }
    0
}
