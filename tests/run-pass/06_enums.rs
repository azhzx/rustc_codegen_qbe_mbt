//! Enum construction, direct tags, niche-encoded Option<&T> and matching.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

enum E {
    A,
    B(i64),
    C { x: i64, y: i64 },
}

fn make(n: i64) -> E {
    if n == 0 {
        E::A
    } else if n == 1 {
        E::B(7)
    } else {
        E::C { x: 8, y: 9 }
    }
}

fn tag(e: &E) -> i64 {
    match e {
        E::A => 0,
        E::B(v) => *v,
        E::C { x, .. } => *x,
    }
}

fn opt_get(p: Option<&i64>) -> i64 {
    match p {
        Some(v) => *v,
        None => -1,
    }
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let mut mask = 0i64;
    if tag(&make(0)) != 0 { mask |= 1; }
    if tag(&make(1)) != 7 { mask |= 2; }
    if tag(&make(2)) != 8 { mask |= 4; }
    let x = 42i64;
    if opt_get(Some(&x)) != 42 { mask |= 8; }
    if opt_get(None) != -1 { mask |= 16; }
    mask
}
