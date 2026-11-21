//! ScalarPair values: tuple returns/arguments and &str slices.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

fn pair(x: i64) -> (i64, i64) {
    (x, x * 2)
}

fn first(p: (i64, i64)) -> i64 {
    p.0
}

fn second(p: (i64, i64)) -> i64 {
    p.1
}

fn str_len(s: &str) -> usize {
    s.len()
}

fn first_byte(s: &str) -> u8 {
    s.as_bytes()[0]
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let p = pair(21);
    let mut mask = 0i64;
    if first(p) != 21 { mask |= 1; }
    if second(p) != 42 { mask |= 2; }
    if str_len("hello") != 5 { mask |= 4; }
    if first_byte("world") != b'w' { mask |= 8; }
    mask
}
