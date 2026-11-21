//! 128-bit integer lowering: arithmetic, shifts, comparisons, casts and the
//! software divmod loop.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[inline(never)]
fn add128(a: u128, b: u128) -> u128 {
    a + b
}

#[inline(never)]
fn sub128(a: u128, b: u128) -> u128 {
    a - b
}

#[inline(never)]
fn mul128(a: u128, b: u128) -> u128 {
    a * b
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let mut mask = 0i64;
    let a: u128 = (1u128 << 100) + 5;
    if a != 1267650600228229401496703205381 { mask |= 1; }
    if (1u128 << 64) + 7 != 18446744073709551623u128 { mask |= 2; }
    if (1u128 << 65) * 3 != 110680464442257309696u128 { mask |= 4; }
    let max = u128::MAX;
    let one = 1u128;
    let zero = 0u128;
    if add128(max, one) != 0 { mask |= 8; }
    if sub128(zero, one) != max { mask |= 16; }
    if ((1u128 << 64) / 3) != 6148914691236517205 { mask |= 32; }
    if ((1u128 << 64) % 3) != 1 { mask |= 64; }
    if (-7i128 / 2) != -3 || (-7i128 % 2) != -1 { mask |= 128; }
    if (7i128 / -2) != -3 || (7i128 % -2) != 1 { mask |= 256; }
    if (-7i128 / -2) != 3 || (-7i128 % -2) != -1 { mask |= 512; }
    if ((1u128 << 64) >> 64) != 1 { mask |= 1024; }
    if ((1u128 << 64) >> 65) != 0 { mask |= 2048; }
    if (1u128 << 127) != (u128::MAX - (u128::MAX >> 1)) { mask |= 4096; }
    if (-8i128 >> 1) != -4 || (-8i128 >> 65) != -1 { mask |= 8192; }
    let base = (1u128 << 64) + 3;
    let other = (1u128 << 64) + 5;
    if mul128(base, other) != 147573952589676412943u128 { mask |= 16384; }
    if (5u128 < 7) as i64 != 1 || (7u128 < 5) as i64 != 0 { mask |= 32768; }
    if (-5i128 < 3) as i64 != 1 || (5i128 < -3) as i64 != 0 { mask |= 65536; }
    if ((u128::MAX as i64) != -1) { mask |= 131072; }
    if ((1u128 << 64) as u64) != 0 { mask |= 262144; }
    if ((0i128 as u128) != 0) { mask |= 524288; }
    mask
}
