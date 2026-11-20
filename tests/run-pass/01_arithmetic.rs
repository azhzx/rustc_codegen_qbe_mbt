//! Scalar arithmetic, recursion, loops, floats and integer/float ABI.
//!
//! Compiled as a staticlib by tests/run.sh; the C harness calls test(), which
//! returns 0 on success or a bitmask of failed checks.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

fn add(a: i32, b: i32) -> i32 {
    a + b
}

fn fib(n: i64) -> i64 {
    if n <= 1 { n } else { fib(n - 1) + fib(n - 2) }
}

fn sum_to(n: i64) -> i64 {
    let mut s = 0i64;
    let mut i = 1i64;
    while i <= n {
        s += i;
        i += 1;
    }
    s
}

fn fact(n: u32) -> u32 {
    let mut r = 1u32;
    let mut i = 2u32;
    while i <= n {
        r *= i;
        i += 1;
    }
    r
}

fn mixed(a: i8, b: u16, c: f64) -> f64 {
    (a as f64) + (b as f64) + c
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let mut mask = 0i64;
    if !(add(20, 22) == 42) { mask |= 1; }
    if !(fib(10) == 55) { mask |= 2; }
    if !(sum_to(100) == 5050) { mask |= 4; }
    if !(fact(10) == 3_628_800) { mask |= 8; }
    if !(mixed(-2, 3, 1.5) == 2.5) { mask |= 16; }
    if !(mixed(0, 0, 0.0) == 0.0) { mask |= 32; }
    mask
}
