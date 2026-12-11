//! SIMD comparisons must be lane-wise.
//!
//! A mask vector's lanes are as wide as the compared elements, so the result
//! of `simd_lt`/`simd_ge`/`simd_eq` has to be stored per element. Writing the
//! 32-bit mask value instead made every comparison broadcast lane 0 and
//! overflowed the destination (hashbrown's mixed control bytes exposed it).

#![no_std]

use core::arch::aarch64::*;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    unsafe {
        // Mixed lanes: negative, zero, positive, and high-bit bytes.
        let data: [u8; 8] = [0x80, 0xFF, 0x00, 0x01, 0x80, 0xFE, 0x7F, 0xFF];
        let v = vld1_u8(data.as_ptr());
        let s = vreinterpret_s8_u8(v);

        let mut ltz = [0u8; 8];
        vst1_u8(ltz.as_mut_ptr(), vcltz_s8(s));
        let want_ltz = [0xFFu8, 0xFF, 0x00, 0x00, 0xFF, 0xFF, 0x00, 0xFF];
        let mut i = 0;
        while i < 8 {
            if ltz[i] != want_ltz[i] {
                return 10 + i as i64;
            }
            i += 1;
        }

        let mut gez = [0u8; 8];
        vst1_u8(gez.as_mut_ptr(), vcgez_s8(s));
        let want_gez = [0x00u8, 0x00, 0xFF, 0xFF, 0x00, 0x00, 0xFF, 0x00];
        let mut j = 0;
        while j < 8 {
            if gez[j] != want_gez[j] {
                return 20 + j as i64;
            }
            j += 1;
        }

        let mut eq = [0u8; 8];
        vst1_u8(eq.as_mut_ptr(), vceq_u8(v, vdup_n_u8(0xFF)));
        let want_eq = [0x00u8, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF];
        let mut k = 0;
        while k < 8 {
            if eq[k] != want_eq[k] {
                return 30 + k as i64;
            }
            k += 1;
        }

        // The mask must not clobber the bytes after the vector.
        let mut padded = [0x5Au8; 16];
        vst1_u8(padded.as_mut_ptr(), vcltz_s8(s));
        let mut m = 8;
        while m < 16 {
            if padded[m] != 0x5A {
                return 40 + m as i64;
            }
            m += 1;
        }
    }
    0
}
