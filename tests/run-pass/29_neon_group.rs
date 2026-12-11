//! The NEON helpers hashbrown's control-byte groups are built on. They are
//! plain Rust on aarch64 (portable-SIMD style), so they must lower through the
//! generic SIMD path rather than the old "anything under core_arch traps" stub.
//!
//! Returns 0 on success, a nonzero code identifying the failing step.

#![no_std]

use core::arch::aarch64::*;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    unsafe {
        let data: [u8; 8] = *b"abcdefgh";

        // vld1_u8 / vst1_u8 round-trip.
        let v = vld1_u8(data.as_ptr());
        let mut round = [0u8; 8];
        vst1_u8(round.as_mut_ptr(), v);
        let mut k = 0;
        while k < 8 {
            if round[k] != data[k] {
                return 10 + k as i64;
            }
            k += 1;
        }

        // vdup_n_u8 + vorr_u8.
        let d = vdup_n_u8(0x07);
        let or = vorr_u8(v, d);
        let mut or_out = [0u8; 8];
        vst1_u8(or_out.as_mut_ptr(), or);
        let mut i = 0;
        while i < 8 {
            if or_out[i] != (data[i] | 0x07) {
                return 2;
            }
            i += 1;
        }

        // vceq_u8 against a mask that matches no byte.
        let eq = vceq_u8(v, d);
        let mut eq_out = [0u8; 8];
        vst1_u8(eq_out.as_mut_ptr(), eq);
        let mut m = 0;
        while m < 8 {
            if eq_out[m] != 0 {
                return 20 + m as i64;
            }
            m += 1;
        }

        // vceq_u8 against the vector itself: every lane true.
        let eq_self = vceq_u8(v, v);
        let mut eq_self_out = [0u8; 8];
        vst1_u8(eq_self_out.as_mut_ptr(), eq_self);
        let mut n = 0;
        while n < 8 {
            if eq_self_out[n] != 0xFF {
                return 30 + n as i64;
            }
            n += 1;
        }

        // vreinterpret_s8_u8 + vcgez_s8: ASCII bytes are all positive.
        let s = vreinterpret_s8_u8(v);
        let ge = vcgez_s8(s);
        let mut ge_out = [0u8; 8];
        vst1_u8(ge_out.as_mut_ptr(), ge);
        let mut p = 0;
        while p < 8 {
            if ge_out[p] != 0xFF {
                return 40 + p as i64;
            }
            p += 1;
        }

        // vcltz_s8 on the same input: no lane is negative.
        let lt = vcltz_s8(s);
        let mut lt_out = [0u8; 8];
        vst1_u8(lt_out.as_mut_ptr(), lt);
        let mut q = 0;
        while q < 8 {
            if lt_out[q] != 0 {
                return 50 + q as i64;
            }
            q += 1;
        }

        // vreinterpret_u64_u8 + vget_lane_u64.
        let u = vreinterpret_u64_u8(or);
        let lane = vget_lane_u64(u, 0);
        let mut expect: u64 = 0;
        let mut j = 0;
        while j < 8 {
            expect |= (or_out[j] as u64) << (8 * j);
            j += 1;
        }
        if lane != expect {
            return 7;
        }
    }
    0
}
