//! Thread-local statics across a real pthread: the worker starts from the
//! initializer value, changes its own copy, and the main thread keeps its own.

#![no_std]
#![feature(thread_local)]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[thread_local]
static mut TLS: u32 = 100;

unsafe extern "C" {
    fn pthread_create(
        thread: *mut *mut u8,
        attr: *const u8,
        start: extern "C" fn(*mut u8) -> *mut u8,
        arg: *mut u8,
    ) -> i32;
    fn pthread_join(thread: *mut u8, ret: *mut *mut u8) -> i32;
}

extern "C" fn worker(arg: *mut u8) -> *mut u8 {
    unsafe {
        if TLS != 100 {
            return 1 as *mut u8;
        }
        TLS = arg as usize as u32;
        if TLS != 9 {
            return 2 as *mut u8;
        }
        core::ptr::null_mut()
    }
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    unsafe {
        TLS = 7;
        let mut handle: *mut u8 = core::ptr::null_mut();
        let rc = pthread_create(&mut handle, core::ptr::null(), worker, 9 as *mut u8);
        if rc != 0 {
            return 1;
        }
        let mut ret: *mut u8 = core::ptr::null_mut();
        if pthread_join(handle, &mut ret) != 0 {
            return 2;
        }
        if !ret.is_null() {
            return 3 + ret as usize as i64;
        }
        if TLS != 7 {
            return 4;
        }
    }
    0
}
