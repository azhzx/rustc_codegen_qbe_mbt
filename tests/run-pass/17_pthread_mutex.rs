
#![no_std]

extern "C" {
    fn pthread_mutex_init(mutex: *mut u8, attr: *const u8) -> i32;
    fn pthread_mutex_lock(mutex: *mut u8) -> i32;
    fn pthread_mutex_unlock(mutex: *mut u8) -> i32;
}

#[repr(C, align(8))]
struct PthreadMutex {
    _opaque: [u8; 64], // macOS pthread_mutex_t size
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let mut mutex = PthreadMutex { _opaque: [0; 64] };
    
    unsafe {
        // Initialize the mutex at runtime
        let ret = pthread_mutex_init(&mut mutex._opaque[0], core::ptr::null());
        if ret != 0 {
            return -1;
        }
        
        // Lock it
        let ret = pthread_mutex_lock(&mut mutex._opaque[0]);
        if ret != 0 {
            return -2;
        }
        
        // Unlock it
        let ret = pthread_mutex_unlock(&mut mutex._opaque[0]);
        if ret != 0 {
            return -3;
        }
    }
    
    42
}
