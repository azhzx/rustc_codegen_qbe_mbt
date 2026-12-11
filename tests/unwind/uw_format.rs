//! Formatting details that depend on exact predicate/count results: string
//! padding needs `str::chars().count()`, which counts non-continuation bytes
//! through a negated predicate, and `Iterator::count` on a filtered iterator
//! goes through `predicate(x) as usize`.

// CHECK: right=[  ok] left=[ok  ] center=[ ok ]
// CHECK: num=[   7]
// CHECK: count=2
// CHECK: chars=2
// CHECK: filtered=2

fn main() {
    println!("right=[{:>4}] left=[{:<4}] center=[{:^4}]", "ok", "ok", "ok");
    println!("num=[{:>4}]", 7);

    let s = "ok";
    println!("count={}", s.chars().count());
    println!("chars={}", s.len());

    let a: &[u8] = b"ok";
    let filtered = a.iter().filter(|&&b| !((b as i8) < -0x40)).count();
    println!("filtered={}", filtered);

    std::process::exit(0);
}
