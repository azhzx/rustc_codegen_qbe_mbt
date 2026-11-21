//! #[link_section] on a function and a static. The names are Mach-O sections;
//! the module must go through the assembly path because the object writer does
//! not implement custom sections.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[link_section = "__DATA,__mysection"]
#[no_mangle]
pub static SECT_DATA: u64 = 0x1234;

#[link_section = "__TEXT,__mytext"]
#[no_mangle]
pub extern "C" fn sect_fn() -> u64 {
    unsafe { SECT_DATA }
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    unsafe { (sect_fn() - 0x1234) as i64 }
}
