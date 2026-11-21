//! Destructors: drop glue for values, fields and nested structs.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

static mut SUM: i64 = 0;

struct D(i64);

impl Drop for D {
    fn drop(&mut self) {
        unsafe { SUM += self.0; }
    }
}

struct Pair(D, D);

#[no_mangle]
pub extern "C" fn test() -> i64 {
    {
        let _a = D(3);
    }
    {
        let _p = Pair(D(5), D(7));
    }
    let sum = unsafe { SUM };
    if sum == 15 { 0 } else { 1 }
}
