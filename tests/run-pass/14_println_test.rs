
#![no_std]

extern crate std;

use std::println;

#[no_mangle]
pub extern "C" fn test() -> i64 {
    println!("Hello from test");
    0
}
