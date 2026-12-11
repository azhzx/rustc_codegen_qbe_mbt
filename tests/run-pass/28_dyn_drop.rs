//! Virtual drop of a `dyn Trait` place (`core::ptr::drop_in_place` on a
//! trait object).
//!
//! Dropping through a trait object must load `drop_in_place::<Concrete>` from
//! vtable slot 0 and call it indirectly. Emitting the direct call to
//! `drop_glue::<dyn Trait>` instead resolves to that shim's own symbol and
//! recurses until the stack dies (the shim body *is* the unsized drop).
//! rustc leaves slot 0 null when the concrete type is trivially droppable, so
//! the indirect call needs a null guard as well.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

static mut DROPS: i64 = 0;

trait Speak {
    fn speak(&self) -> i64;
}

/// Concrete type with a destructor: vtable slot 0 is a real function.
struct D(i64);

impl Drop for D {
    fn drop(&mut self) {
        unsafe { DROPS += self.0; }
    }
}

impl Speak for D {
    fn speak(&self) -> i64 {
        self.0
    }
}

/// Concrete type without a destructor: rustc leaves vtable slot 0 null.
struct T(i64);

impl Speak for T {
    fn speak(&self) -> i64 {
        self.0
    }
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let mut v = core::mem::ManuallyDrop::new(D(5));
    let dyn_ptr: *mut dyn Speak = &mut *v as &mut D;
    let n = unsafe { (*dyn_ptr).speak() };
    if n != 5 {
        return 1;
    }
    // Virtual drop: must reach Drop for D exactly once.
    unsafe { core::ptr::drop_in_place(dyn_ptr) };

    let mut t = core::mem::ManuallyDrop::new(T(9));
    let trivial_ptr: *mut dyn Speak = &mut *t as &mut T;
    let m = unsafe { (*trivial_ptr).speak() };
    if m != 9 {
        return 2;
    }
    // Null drop slot: must be skipped, not called.
    unsafe { core::ptr::drop_in_place(trivial_ptr) };

    let drops = unsafe { DROPS };
    if drops == 5 { 0 } else { 4 }
}
