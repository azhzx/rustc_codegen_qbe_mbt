#![no_std]
#[repr(C)] pub struct H { pub a: f32, pub b: f32, pub c: f32, pub d: f32 }
extern "C" { fn c_h4(p: H) -> H; }
#[no_mangle] pub extern "C" fn rust_eh_personality() {}
#[panic_handler] fn p(_: &core::panic::PanicInfo)->!{loop{}}
#[no_mangle] pub extern "C" fn test()->i64 {
    let r=unsafe{c_h4(H{a:1.0,b:2.0,c:3.0,d:4.0})};
    if r.a==10.0 && r.b==2.0 && r.c==3.0 && r.d==4.0 {0}else{1}
}
