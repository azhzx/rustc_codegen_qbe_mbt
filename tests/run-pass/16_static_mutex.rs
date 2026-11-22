
#![no_std]

// Simulating a ReentrantMutex-like structure
#[repr(C)]
pub struct StaticMutex {
    inner: usize,
}

static MUTEX: StaticMutex = StaticMutex { inner: 0 };

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let mutex_ptr: *const StaticMutex = &MUTEX;
    mutex_ptr as i64
}
