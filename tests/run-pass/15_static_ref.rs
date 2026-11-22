#![no_std]

static GREETING: [u8; 5] = *b"hello";

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let ptr = &GREETING;
    let bytes = ptr as *const [u8; 5] as *const u8;
    unsafe {
        if bytes.is_null() || *bytes != b'h' || *bytes.add(4) != b'o' {
            return 1;
        }
    }
    0
}
