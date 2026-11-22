#![no_std]
use core::arch::global_asm;
global_asm!(".globl _g\n_g: mov x0, #7\nret");
extern "C" { fn g() -> i64; }
#[no_mangle] pub extern "C" fn rust_eh_personality() {}
#[panic_handler] fn p(_: &core::panic::PanicInfo)->!{loop{}}
#[no_mangle] pub extern "C" fn test()->i64 { let x=unsafe{g()}; if x==7 {0}else{x} }
