//! Referencing a thread-local static must address this thread's copy.
//!
//! A Mach-O thread symbol names the TLV descriptor in __thread_vars, and the
//! per-thread address comes from calling the bootstrap routine stored in it.
//! Everything built on "&TLS" (Cell-based TLS slots, thread_local!, std's
//! local_pointer!) depends on that indirection being a real call, so this test
//! exercises get/set through a shared reference.

#![no_std]
#![feature(thread_local)]

use core::cell::Cell;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[thread_local]
static SLOT: Cell<u32> = const { Cell::new(11) };

#[inline(never)]
fn bump(cell: &Cell<u32>) {
    cell.set(cell.get() + 1);
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    if SLOT.get() != 11 {
        return 1;
    }
    SLOT.set(33);
    if SLOT.get() != 33 {
        return 2;
    }
    // Through a shared reference (the shape thread_local! uses).
    bump(&SLOT);
    if SLOT.get() != 34 {
        return 3;
    }
    bump(&SLOT);
    if SLOT.get() != 35 {
        return 4;
    }
    0
}
