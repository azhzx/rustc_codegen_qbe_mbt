//! Statics, relocations between statics, and function pointer constants.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

static GREETING: [u8; 5] = *b"hello";
static mut COUNTER: i32 = 7;
static TABLE: [i64; 3] = [10, 20, 30];
static PTR: &i64 = &TABLE[1];

fn double(x: i32) -> i32 {
    x * 2
}

fn apply(f: fn(i32) -> i32, x: i32) -> i32 {
    f(x)
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let mut mask = 0i64;
    if GREETING[0] != b'h' { mask |= 1; }
    if GREETING[4] != b'o' { mask |= 2; }
    unsafe {
        COUNTER += 1;
        if COUNTER != 8 { mask |= 4; }
    }
    if TABLE[2] != 30 { mask |= 8; }
    if *PTR != 20 { mask |= 16; }
    if apply(double, 21) != 42 { mask |= 32; }
    mask
}
