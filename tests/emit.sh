#!/usr/bin/env bash
# Check --emit=asm and --emit=obj for the QBE backend.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
backend="$root/target/debug/librustc_codegen_qbe_mbt.dylib"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
rustc +nightly-2026-11-20 --crate-type=staticlib -Zcodegen-backend="$backend" \
    -Cpanic=abort -Ccodegen-units=1 --emit=asm -o "$tmp/a.s" \
    "$root/tests/run-pass/01_arithmetic.rs"
grep -q '\.text' "$tmp/a.s"
rustc +nightly-2026-11-20 --crate-type=staticlib -Zcodegen-backend="$backend" \
    -Cpanic=abort -Ccodegen-units=1 --emit=obj -o "$tmp/a.o" \
    "$root/tests/run-pass/01_arithmetic.rs"
[ -s "$tmp/a.o" ]
echo "emit asm/obj: ok"
