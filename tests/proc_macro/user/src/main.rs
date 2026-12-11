use pm_smoke_macros::{make_fn, Named};

pub trait Named {
    fn name(&self) -> &'static str;
}

#[derive(Named)]
struct Widget;

make_fn!(6 * 7);

fn main() {
    println!("generated={} name={}", generated(), Widget.name());
}
