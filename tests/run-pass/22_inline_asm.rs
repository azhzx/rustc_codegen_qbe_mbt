#![no_std]
use core::arch::asm;
#[panic_handler] fn p(_: &core::panic::PanicInfo) -> ! { loop {} }
#[no_mangle] pub extern "C" fn test() -> i64 {
    let mut x: u64;
    unsafe { asm!("add {0}, {1}, {2}", out(reg) x, in(reg) 2u64, in(reg) 3u64); }
    if x == 5 { 0 } else { x as i64 }
}
