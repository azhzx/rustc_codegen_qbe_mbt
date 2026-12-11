//! `!` on a bool is a logical not: a bool is a single 0/1 byte, so lowering
//! it as a bitwise complement produced 0xFE/0xFF and poisoned every cast,
//! predicate and count downstream.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[inline(never)]
fn is_small(x: u8) -> bool {
    x < 10
}

#[inline(never)]
fn not_as_u8(b: bool) -> u8 {
    (!b) as u8
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    if is_small(5) as u8 != 1 {
        return 1;
    }
    if is_small(50) as u8 != 0 {
        return 2;
    }
    if not_as_u8(true) != 0 {
        return 3;
    }
    if not_as_u8(false) != 1 {
        return 4;
    }
    // The same through a negation of a call result.
    if (!is_small(5)) as usize != 0 {
        return 5;
    }
    if (!is_small(50)) as usize != 1 {
        return 6;
    }
    // Integers keep the bitwise complement.
    let x: u32 = 0x0F0F_0F0F;
    if !x != 0xF0F0_F0F0 {
        return 7;
    }
    let y: u8 = 0x00;
    if !y != 0xFF {
        return 8;
    }
    0
}
