#![no_std]
use core::arch::asm;
#[no_mangle] pub extern "C" fn rust_eh_personality() {}
#[panic_handler] fn p(_: &core::panic::PanicInfo)->!{loop{}}
#[no_mangle] pub extern "C" fn test()->i64 {
    let vals: [u64; 2] = [11, 22];
    let a: u64;
    let b: u64;
    unsafe { asm!("ldp {0}, {1}, [{2}]", out(reg) a, out(reg) b, in(reg) vals.as_ptr()); }
    if a == 11 && b == 22 { 0 } else { (a as i64) | ((b as i64) << 32) }
}
