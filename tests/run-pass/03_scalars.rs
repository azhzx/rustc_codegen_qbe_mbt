//! Integer widths, casts, comparisons, shifts, float math and match/loops.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

fn f_cmp(a: i64, b: i64) -> i64 {
    let mut r = 0i64;
    if a < b { r |= 1; }
    if a <= b { r |= 2; }
    if a > b { r |= 4; }
    if a >= b { r |= 8; }
    if a == b { r |= 16; }
    if a != b { r |= 32; }
    r
}

fn f_casts(a: i8, b: u16, c: i64) -> i64 {
    (a as i64) + (b as i64) + c + ((a as u8) as i64) + ((c as i32) as i64)
}

fn f_float(a: f32, b: f32) -> f32 {
    (a * b) + (a / b) - (a - b)
}

fn f_switch(n: i64) -> i64 {
    match n {
        0 => 100,
        1 => 101,
        2 => 102,
        7 => 107,
        _ => -1,
    }
}

fn f_loop(n: i64) -> i64 {
    let mut s = 0i64;
    let mut i = 0i64;
    'outer: while i < n {
        i += 1;
        if i == 5 { continue; }
        if i > 20 { break 'outer; }
        s += i;
    }
    s
}

fn f_bool(a: bool, b: bool) -> i64 {
    let mut r = 0i64;
    if a && b { r |= 1; }
    if a || b { r |= 2; }
    if !a { r |= 4; }
    if a ^ b { r |= 8; }
    r
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let mut mask = 0i64;
    if !(-7i32 / 2 == -3) { mask |= 1; }
    if !(-7i32 % 2 == -1) { mask |= 2; }
    if !(7u32 / 2 == 3 && 7u32 % 2 == 1) { mask |= 4; }
    if !(3i32 << 4 == 48 && -16i32 >> 2 == -4) { mask |= 8; }
    if !(-16i8 >> 1 == -8 && 3u16 << 4 == 48) { mask |= 16; }
    if !(f_cmp(3, 5) == 1 | 2 | 32) { mask |= 32; }
    if !(f_cmp(5, 5) == 2 | 8 | 16) { mask |= 64; }
    if !(f_cmp(7, 5) == 4 | 8 | 32) { mask |= 128; }
    if !(f_casts(-2, 400, -1000) == -2 + 400 - 1000 + 254 - 1000) { mask |= 256; }
    if !((f_float(2.0, 4.0) * 100.0) as i32 == 1050) { mask |= 512; }
    if !(f_switch(0) == 100 && f_switch(7) == 107 && f_switch(3) == -1) { mask |= 1024; }
    if !(f_loop(10) == 1 + 2 + 3 + 4 + 6 + 7 + 8 + 9 + 10) { mask |= 2048; }
    if !(f_bool(true, true) == 1 | 2) { mask |= 4096; }
    if !(f_bool(false, false) == 4) { mask |= 8192; }
    if !(f_bool(true, false) == 2 | 8) { mask |= 16384; }
    mask
}
