//! Formatting a *large* f64 with `{}` must not trap in grisu's digit buffer.
//! It used to die in `format_shortest_opt` at `buf[i]` with `i == 17` because
//! `Fp::mul` (which leans on `carrying_mul`) produced a mantissa that was off by
//! one, so the fractional loop never converged.
//!
//! Returns 0 on success, a nonzero code identifying the failing step.

#![no_std]

use core::fmt::Write;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

struct Buf {
    bytes: [u8; 512],
    len: usize,
}

impl Write for Buf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let b = s.as_bytes();
        if self.len + b.len() > self.bytes.len() {
            return Err(core::fmt::Error);
        }
        self.bytes[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
        Ok(())
    }
}

fn check(v: f64, want_len: usize, want_head: &[u8], code: i64) -> i64 {
    let mut buf = Buf { bytes: [0u8; 512], len: 0 };
    if write!(&mut buf, "{}", v).is_err() {
        return code;
    }
    if buf.len != want_len {
        return code + 1;
    }
    let mut i = 0;
    while i < want_head.len() {
        if buf.bytes[i] != want_head[i] {
            return code + 2;
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    // 1e300 is `1` followed by 300 zeros.
    let r = check(1e300, 301, b"100", 10);
    if r != 0 {
        return r;
    }
    // The largest f64, 309 digits.
    let r = check(f64::MAX, 309, b"17976931348623157", 20);
    if r != 0 {
        return r;
    }
    // Small magnitudes take the same path.
    let r = check(1e-300, 302, b"0.000", 30);
    if r != 0 {
        return r;
    }
    // Ordinary values keep working.
    let r = check(1.5, 3, b"1.5", 40);
    if r != 0 {
        return r;
    }
    let r = check(0.1 + 0.2, 19, b"0.30000000000000004", 50);
    if r != 0 {
        return r;
    }
    0
}
