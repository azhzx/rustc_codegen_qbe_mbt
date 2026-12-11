//! `u64::carrying_mul` (and the other integer widths) must return the exact
//! doubled-width product. grisu's `Fp::mul` is built on it, so getting `hi`
//! wrong by one made large floats format with the wrong number of digits (and
//! eventually trap in the digit buffer).
//!
//! Returns 0 on success, a nonzero code identifying the failing step.

#![no_std]


#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    // (2^64 - 1)^2 = 2^128 - 2^65 + 1: lo = 1, hi = 2^64 - 2.
    let (lo, hi) = u64::MAX.carrying_mul(u64::MAX, 0);
    if lo != 1 || hi != 0xFFFF_FFFF_FFFF_FFFE {
        return 10;
    }
    // With a carry in.
    let (lo, hi) = u64::MAX.carrying_mul(u64::MAX, 12345);
    if lo != 12346 || hi != 0xFFFF_FFFF_FFFF_FFFE {
        return 11;
    }
    // Small values must not disturb the halves.
    let (lo, hi) = 3u64.carrying_mul(5, 7);
    if lo != 22 || hi != 0 {
        return 12;
    }
    // Same contract at other widths, including u128.
    let (lo, hi) = 0xFFFF_FFFFu32.carrying_mul(0xFFFF_FFFF, 0);
    if lo != 1 || hi != 0xFFFF_FFFE {
        return 20;
    }
    let (lo, hi) = 0xFFu8.carrying_mul(0xFF, 0);
    if lo != 1 || hi != 0xFE {
        return 21;
    }
    let (lo, hi) = u128::MAX.carrying_mul(u128::MAX, 0);
    if lo != 1 || hi != u128::MAX - 1 {
        return 22;
    }
    0
}
