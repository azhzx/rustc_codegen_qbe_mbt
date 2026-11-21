//! Atomic RMW lowering exercised directly through core intrinsics from several
//! pthreads. Each thread adds 1 to a shared u64 10_000 times.

#![no_std]
#![feature(core_intrinsics)]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

static mut COUNTER: u64 = 0;

unsafe extern "C" {
    fn pthread_create(
        thread: *mut *mut u8,
        attr: *const u8,
        start: extern "C" fn(*mut u8) -> *mut u8,
        arg: *mut u8,
    ) -> i32;
    fn pthread_join(thread: *mut u8, ret: *mut *mut u8) -> i32;
}

extern "C" fn worker(_arg: *mut u8) -> *mut u8 {
    unsafe {
        let mut i = 0;
        while i < 10_000 {
            core::intrinsics::atomic_xadd::<u64, u64, { core::intrinsics::AtomicOrdering::SeqCst }>(&raw mut COUNTER, 1u64);
            i += 1;
        }
    }
    core::ptr::null_mut()
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    unsafe {
        let mut h0: *mut u8 = core::ptr::null_mut();
        let mut h1: *mut u8 = core::ptr::null_mut();
        let mut h2: *mut u8 = core::ptr::null_mut();
        let mut h3: *mut u8 = core::ptr::null_mut();
        if pthread_create(&mut h0, core::ptr::null(), worker, core::ptr::null_mut()) != 0 { return 1; }
        if pthread_create(&mut h1, core::ptr::null(), worker, core::ptr::null_mut()) != 0 { return 2; }
        if pthread_create(&mut h2, core::ptr::null(), worker, core::ptr::null_mut()) != 0 { return 3; }
        if pthread_create(&mut h3, core::ptr::null(), worker, core::ptr::null_mut()) != 0 { return 4; }
        if pthread_join(h0, core::ptr::null_mut()) != 0 { return 5; }
        if pthread_join(h1, core::ptr::null_mut()) != 0 { return 6; }
        if pthread_join(h2, core::ptr::null_mut()) != 0 { return 7; }
        if pthread_join(h3, core::ptr::null_mut()) != 0 { return 8; }
        if COUNTER != 40_000 { return 9 + COUNTER as i64; }
    }
    0
}
