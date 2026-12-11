//! std collections on top of the panic=unwind sysroot.
//!
//! HashMap/HashSet go through hashbrown's NEON control-byte groups, so this
//! exercises the lane-wise SIMD comparisons (a broadcast of lane 0 used to make
//! every probe read the wrong control byte) as well as the allocator and the
//! hashing machinery. Growth, duplicate inserts and `contains` are all
//! covered: each of them used to fail differently.
//!
//! Run through tests/unwind/run.sh (needs dist/sysroot-unwind).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;

// CHECK: hashmap=3 get=Some(1)
// CHECK: hashset=2 contains=true
// CHECK: grown=200 sum=39800
// CHECK: btree=1 deque=2
// CHECK: fmt=   7
// CHECK: arc=6

fn main() {
    let mut map: HashMap<String, u32> = HashMap::new();
    map.insert(String::from("a"), 1);
    map.insert(String::from("b"), 2);
    map.insert(String::from("c"), 3);
    println!("hashmap={} get={:?}", map.len(), map.get("a"));

    // A duplicate insert must not confuse the probe sequence.
    let mut set: HashSet<u32> = HashSet::new();
    set.insert(10);
    set.insert(20);
    set.insert(10);
    println!("hashset={} contains={}", set.len(), set.contains(&20));

    // Table growth: several resizes.
    let mut grown: HashMap<u32, u32> = HashMap::new();
    for i in 0..200u32 {
        grown.insert(i, i * 2);
    }
    let mut sum = 0u32;
    for i in 0..200u32 {
        sum += grown.get(&i).copied().unwrap_or(0);
    }
    println!("grown={} sum={}", grown.len(), sum);

    let mut btree: BTreeMap<u32, &str> = BTreeMap::new();
    btree.insert(1, "one");
    let mut deque: VecDeque<u32> = VecDeque::new();
    deque.push_back(1);
    deque.push_front(0);
    println!("btree={} deque={}", btree.len(), deque.len());

    let mut s = String::new();
    write!(&mut s, "{:>4}", 7).unwrap();
    println!("fmt={s}");

    let shared = Arc::new(6u32);
    println!("arc={}", *shared);
}
