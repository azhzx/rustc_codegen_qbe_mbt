#![no_std]
#[repr(C)] pub struct H { pub x: f32, pub y: f32 }
extern "C" { fn c_h(p: H) -> H; }
#[no_mangle] pub extern "C" fn rust_eh_personality() {}
#[panic_handler] fn p(_: &core::panic::PanicInfo)->!{loop{}}
#[no_mangle] pub extern "C" fn test()->i64 {
    let r = unsafe { c_h(H { x: 1.5, y: 2.5 }) };
    if r.x == 4.0 && r.y == 5.0 { 0 } else { 1 }
}
