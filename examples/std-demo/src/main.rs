//! A small std program built by the QBE backend against this repo's
//! self-hosted std.
//!
//! Run it with:
//!
//!     scripts/qbe-cargo run --manifest-path examples/std-demo/Cargo.toml
//!
//! It touches the parts of std that exercise the interesting codegen: hashing
//! with SIMD control-byte groups (including table growth), file I/O, threads
//! with Arc/Mutex, formatting, and catch_unwind.

mod util;

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::{Arc, Mutex};

fn main() {
    let mut map: HashMap<u32, String> = HashMap::new();
    for i in 0..300u32 {
        map.insert(i, format!("v{i}"));
    }
    println!("hashmap: len={} get={:?}", map.len(), map.get(&42));

    let mut btree: BTreeMap<&str, u32> = BTreeMap::new();
    btree.insert("a", 1);
    btree.insert("b", 2);
    println!("btree: len={}", btree.len());

    println!("cross-module: sum_to(10)={}", util::sum_to(10));

    let path = std::env::temp_dir().join("qbe-std-demo.txt");
    {
        let mut f = std::fs::File::create(&path).expect("create");
        f.write_all(b"hello from std\n").expect("write");
    }
    let text = std::fs::read_to_string(&path).expect("read");
    println!("io: {:?}", text.trim());
    std::fs::remove_file(&path).expect("remove");

    let shared = Arc::new(Mutex::new(0u32));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let shared = Arc::clone(&shared);
        handles.push(std::thread::spawn(move || {
            *shared.lock().unwrap() += 1;
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    println!("threads: counter={}", *shared.lock().unwrap());

    let caught = std::panic::catch_unwind(|| panic!("boom {}", 7));
    println!("panic: caught={}", caught.is_err());

    println!("formatting: [{:>4}] [{:.2}]", "ok", 1.5);
}
