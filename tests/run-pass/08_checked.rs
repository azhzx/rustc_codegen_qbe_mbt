//! Checked arithmetic: compiled with -Coverflow-checks=on, so MIR uses the
//! WithOverflow operations. All values stay in range; any trap means the
//! overflow flag was computed incorrectly.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let a = 100i32;
    let b = 200i32;
    let c = a + b;
    let d = 1000i64 - 250i64;
    let e = 12i64 * 7i64;
    let f = (-100i32) + 30i32;
    let g = 200u8 + 55u8;
    let h = 7u64 * 9u64;
    let i = 5i16 - 9i16;
    let mut mask = 0i64;
    if c != 300 { mask |= 1; }
    if d != 750 { mask |= 2; }
    if e != 84 { mask |= 4; }
    if f != -70 { mask |= 8; }
    if g != 255 { mask |= 16; }
    if h != 63 { mask |= 32; }
    if i != -4 { mask |= 64; }
    mask
}
