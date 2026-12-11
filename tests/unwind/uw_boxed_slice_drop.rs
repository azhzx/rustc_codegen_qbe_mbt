//! Dropping a `Box<[T]>` must drop every element, then free the slice.
//!
//! The metadata word of a boxed slice is the element count, not a vtable
//! pointer. The old unsized-drop path treated every unsized place as a trait
//! object, loaded a "drop fn" from the length and jumped through it. In
//! displaydoc's derive this showed up as a recursive `drop_glue<TokenBuffer>`
//! crash while compiling tinystr.
//!
//! Run through tests/unwind/run.sh.
// CHECK: drops=6

use std::sync::atomic::{AtomicI64, Ordering};

static DROPS: AtomicI64 = AtomicI64::new(0);

struct D(i64);

impl Drop for D {
    fn drop(&mut self) {
        DROPS.fetch_add(self.0, Ordering::Relaxed);
    }
}

struct Holder {
    items: Box<[D]>,
}

fn main() {
    let h = Holder {
        items: vec![D(1), D(2), D(3)].into_boxed_slice(),
    };
    assert_eq!(h.items.len(), 3);
    drop(h);
    println!("drops={}", DROPS.load(Ordering::Relaxed));
}
