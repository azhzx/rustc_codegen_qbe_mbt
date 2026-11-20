//! Structs by value (Rust ABI sret + indirect arguments), arrays, and blits.
//!
//! The exported test() takes no arguments so the C harness only exercises the
//! scalar C ABI; the aggregate calls happen between functions compiled by this
//! backend.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[repr(C)]
#[derive(Copy, Clone)]
struct Big {
    a: i64,
    b: i64,
    c: i64,
}

fn big_add(x: Big, y: Big) -> Big {
    Big { a: x.a + y.a, b: x.b + y.b, c: x.c + y.c }
}

fn big_dot(x: &Big, y: &Big) -> i64 {
    x.a * y.a + x.b * y.b + x.c * y.c
}

fn make_big(a: i64) -> Big {
    Big { a, b: a * 2, c: a * 3 }
}

fn arr_sum(a: &[i64; 4]) -> i64 {
    let mut s = 0i64;
    let mut i = 0usize;
    while i < 4 {
        s += a[i];
        i += 1;
    }
    s
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let x = Big { a: 1, b: 2, c: 3 };
    let y = Big { a: 10, b: 20, c: 30 };
    let z = big_add(x, y);
    let d = big_dot(&x, &y);
    let m = make_big(4);
    let a = [5i64, 6, 7, 8];
    let s = arr_sum(&a);
    let mut mask = 0i64;
    if !(z.a == 11) { mask |= 1; }
    if !(z.b == 22) { mask |= 2; }
    if !(z.c == 33) { mask |= 4; }
    if !(d == 140) { mask |= 8; }
    if !(m.a == 4 && m.b == 8 && m.c == 12) { mask |= 16; }
    if !(s == 26) { mask |= 32; }
    if !(x.b == 2) { mask |= 64; }
    mask
}
