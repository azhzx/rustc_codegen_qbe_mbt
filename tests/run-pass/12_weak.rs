//! Explicit weak/linkonce linkage: both the function and the static must be
//! emitted as weak definitions so multiple crates can instantiate them.

#![no_std]
#![feature(linkage)]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[linkage = "weak"]
#[no_mangle]
pub extern "C" fn weak_fn() -> i32 {
    7
}

#[linkage = "weak"]
#[no_mangle]
pub static WEAK_DATA: i32 = 9;

#[no_mangle]
pub extern "C" fn test() -> i64 {
    unsafe { weak_fn() as i64 + WEAK_DATA as i64 - 16 }
}
