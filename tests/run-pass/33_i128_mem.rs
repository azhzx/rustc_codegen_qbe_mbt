//! 128-bit scalars in memory: loads, stores, and the operations that read
//! them back (`unicode-ident` indexes a static `[u128; N]` bitmap, which used
//! to be a hard "i128 loads are not implemented" error).
//!
//! Returns 0 on success, a nonzero code identifying the failing step.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

static TABLE: [u128; 4] = [
    1,
    u128::MAX,
    0x1234_5678_9abc_def0_1122_3344_5566_7788,
    3,
];

struct S {
    a: u128,
    b: u32,
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    // Loads from a static array (the unicode-ident pattern).
    let mut sum: u128 = 0;
    let mut i = 0;
    while i < 4 {
        sum = sum.wrapping_add(TABLE[i]);
        i += 1;
    }
    let want_sum: u128 = 0x1234_5678_9abc_def0_1122_3344_5566_778b;
    if sum != want_sum {
        return 10;
    }

    // Stores into and loads out of a struct field.
    let s = S { a: sum, b: 7 };
    let t = S { a: s.a ^ 0xff, b: s.b + 1 };
    if t.a != 0x1234_5678_9abc_def0_1122_3344_5566_7774 || t.b != 8 {
        return 20;
    }

    // Arithmetic round-trips through memory.
    let x: u128 = 0xffff_ffff_ffff_ffff_0000_0000_0000_0001;
    let y: u128 = 3;
    if x / y != 113427455640312821148309287786019553280 {
        return 30;
    }
    if x % y != 1 {
        return 31;
    }
    if (x << 17) >> 33 != 39614081257131887321795264512 {
        return 32;
    }

    // Signed 128-bit values.
    let neg: i128 = -12345678901234567890;
    if neg / 7 != -1763668414462081127 || neg % 7 != -1 {
        return 40;
    }

    // A 128-bit shift amount (only its low word can matter).
    let amt: u128 = 5;
    if 1u64 << amt != 32 {
        return 50;
    }
    if 0x8000_0000u32 >> amt != 67108864 {
        return 51;
    }

    // integer_max/min compare the value, not the address of its temporary.
    let a: u128 = 7;
    let b: u128 = 5;
    if a.max(b) != 7 || a.min(b) != 5 {
        return 60;
    }
    let c: i128 = -1;
    let d: i128 = 1;
    if c.max(d) != 1 || c.min(d) != -1 {
        return 61;
    }

    // Casts in and out, and a comparison of the truncated half.
    let big: u128 = 0x1_0000_0000_0000_0001;
    if big as u64 != 1 || big as i64 != 1 || 42u64 as u128 != 42 {
        return 70;
    }
    if !(5u128 < 7) || (1i128 < -1) {
        return 71;
    }

    0
}
