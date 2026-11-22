
#![no_std]

static GREETING: [u8; 5] = *b"hello";

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let ptr = &GREETING;
    ptr.as_ptr() as i64
}
