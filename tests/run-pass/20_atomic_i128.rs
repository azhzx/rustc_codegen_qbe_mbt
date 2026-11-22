#![no_std]
#![feature(integer_atomics)]
use core::sync::atomic::{AtomicU128, Ordering};
static A: AtomicU128 = AtomicU128::new(0);
#[no_mangle] pub extern "C" fn rust_eh_personality() {}
#[panic_handler] fn p(_: &core::panic::PanicInfo)->!{loop{}}
#[no_mangle] pub extern "C" fn test()->i64 {
    A.store(5, Ordering::SeqCst);
    if A.load(Ordering::SeqCst) != 5 { return 1; }
    if A.fetch_add(7, Ordering::SeqCst) != 5 { return 2; }
    if A.load(Ordering::SeqCst) != 12 { return 3; }
    if !A.compare_exchange(12, 20, Ordering::SeqCst, Ordering::SeqCst).is_ok() { return 4; }
    if A.load(Ordering::SeqCst) != 20 { return 5; }
    0
}
