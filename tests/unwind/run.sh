#!/usr/bin/env bash
# panic=unwind tests: compile each tests/unwind/*.rs with the QBE backend
# against dist/sysroot-unwind (see scripts/sysroot-unwind.sh) and check every
# `// CHECK: <substring>` line against the program's stdout.
#
# These cannot live in tests/run-pass: that harness links the panic=abort
# sysroot and a C main, and none of the unwinding machinery exists there.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
backend="$root/target/debug/librustc_codegen_qbe_mbt.dylib"
sysroot="$root/dist/sysroot-unwind"
real_rustc="$(rustup which --toolchain nightly-2026-11-20 rustc)"

if [ ! -f "$backend" ]; then
    echo "backend not found: $backend (run ./y.sh build)" >&2
    exit 1
fi
if [ ! -d "$sysroot" ]; then
    echo "missing $sysroot; run scripts/sysroot-unwind.sh" >&2
    exit 1
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
status=0

for src in "$root"/tests/unwind/*.rs; do
    name="$(basename "$src" .rs)"
    echo "== $name"
    if ! QBE_REAL_RUSTC="$real_rustc" \
         QBE_MBT_BACKEND="$backend" \
         "$root/dist/rustc-qbe" "$src" \
            --sysroot "$sysroot" -Zunstable-options \
            -Cpanic=unwind -O -g \
            -Cdebug-assertions=off -Coverflow-checks=off -Ccodegen-units=1 \
            -Clink-arg=-lc++abi -o "$tmp/$name" \
            > "$tmp/$name.build.log" 2>&1; then
        echo "FAIL: $name (compile)" >&2
        tail -20 "$tmp/$name.build.log" >&2
        status=1
        continue
    fi
    if ! RUST_BACKTRACE=0 "$tmp/$name" > "$tmp/$name.out" 2> "$tmp/$name.err"; then
        echo "FAIL: $name (run)" >&2
        sed -n '1,20p' "$tmp/$name.out" >&2
        sed -n '1,20p' "$tmp/$name.err" >&2
        status=1
        continue
    fi
    failed=0
    while IFS= read -r want; do
        if ! grep -qxF -- "$want" "$tmp/$name.out"; then
            echo "FAIL: $name: missing output line: $want" >&2
            failed=1
        fi
    done < <(sed -n 's|^// CHECK: ||p' "$src")
    if [ "$failed" = 0 ]; then
        echo "PASS: $name"
    else
        sed -n '1,20p' "$tmp/$name.out" >&2
        status=1
    fi
done

exit "$status"
