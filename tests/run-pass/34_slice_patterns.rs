//! Slice patterns that bind from the end (`[.., last]`, `[init @ .., last]`,
//! `[first, .., last]`) lower to `ConstantIndex { from_end: true }`
//! projections. Their offset counts from the end, 1-based, so the index from
//! the front is `len - offset`; using `min_length - offset` made every such
//! binding read the *first* element, which silently broke `slice::last`,
//! `slice::split_last`, `Path::join` and everything built on them.
//!
//! Returns 0 on success, a nonzero code identifying the failing step.

#![no_std]

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

fn last_u8(s: &[u8]) -> Option<u8> {
    if let [.., l] = s { Some(*l) } else { None }
}

fn last_u32(s: &[u32]) -> Option<u32> {
    if let [.., l] = s { Some(*l) } else { None }
}

fn rest_and_last(s: &[u8]) -> Option<(usize, u8)> {
    if let [init @ .., l] = s { Some((init.len(), *l)) } else { None }
}

fn ends(s: &[u8]) -> Option<(u8, u8)> {
    if let [f, .., l] = s { Some((*f, *l)) } else { None }
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    let s: &[u8] = b"abcdef";
    if last_u8(s) != Some(102) {
        return 10;
    }
    if last_u8(b"") != None {
        return 11;
    }
    let w: &[u32] = &[10, 20, 30];
    if last_u32(w) != Some(30) {
        return 20;
    }
    if rest_and_last(s) != Some((5, 102)) {
        return 30;
    }
    if ends(s) != Some((97, 102)) {
        return 40;
    }
    // A fixed-size array lowers to a plain index, which must keep working.
    let a = [1u8, 2, 3, 4];
    let (f, l) = match a {
        [f, .., l] => (f, l),
        _ => (0, 0),
    };
    if f != 1 || l != 4 {
        return 50;
    }
    0
}
