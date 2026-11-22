#![no_std]
use core::arch::asm;
#[no_mangle] pub extern "C" fn rust_eh_personality() {}
#[panic_handler] fn p(_: &core::panic::PanicInfo)->!{loop{}}
#[no_mangle] pub extern "C" fn test()->i64 {
    let mut x = 0;
    unsafe { asm!("b {l}", l = label { x = 1; }); }
    if x == 1 { 0 } else { 1 }
}
