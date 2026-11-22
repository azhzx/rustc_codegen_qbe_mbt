#![no_std]
use core::arch::asm;
#[no_mangle] pub extern "C" fn rust_eh_personality() {}
#[panic_handler] fn p(_: &core::panic::PanicInfo)->!{loop{}}
#[no_mangle] pub extern "C" fn test()->i64 {
    unsafe { asm!("nop", clobber_abi("C")); }
    0
}
