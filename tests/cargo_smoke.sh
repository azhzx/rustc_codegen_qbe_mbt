#!/usr/bin/env bash
# Build a std-using rlib through dist/cargo-qbe and the installed sysroot.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
[ -x "$root/dist/cargo-qbe" ] || { echo "run ./y.sh dist" >&2; exit 1; }
[ -d "$root/dist/sysroot" ] || { echo "run ./y.sh sysroot" >&2; exit 1; }
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/src"
cat > "$tmp/Cargo.toml" <<'TOML'
[package]
name = "cargo_qbe_smoke"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[workspace]
TOML
cat > "$tmp/src/lib.rs" <<'RS'
pub fn sum(v: &[u32]) -> u32 { v.iter().sum() }
pub fn make() -> Vec<u32> { (0..4).collect() }
RS
(
    cd "$tmp"
    QBE_REAL_RUSTC="$(rustup which --toolchain nightly-2026-11-20 rustc)" \
    CARGO_REAL="$(rustup which --toolchain nightly-2026-11-20 cargo)" \
    "$root/dist/cargo-qbe" build --offline
)
echo "cargo-qbe smoke: ok"
