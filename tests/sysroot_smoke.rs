// Compiled with the installed self-hosted sysroot (plain rustc, no backend).
pub fn sum(v: &[u32]) -> u32 {
    v.iter().sum()
}

pub fn make() -> Vec<u32> {
    (0..4).collect()
}
