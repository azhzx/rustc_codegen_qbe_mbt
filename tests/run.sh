#!/usr/bin/env bash
# Compile every tests/run-pass/*.rs with the QBE backend, link it against the
# C harness, and run it. The test() function returns 0 on success or a bitmask.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
set +u
profile="$QBE_MBT_PROFILE"
set -u
if [ -z "$profile" ]; then profile=debug; fi
backend="$root/target/$profile/librustc_codegen_qbe_mbt.dylib"

if [ ! -f "$backend" ]; then
    echo "backend not found: $backend (run ./y.sh build first)" >&2
    exit 1
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
status=0

for src in "$root"/tests/run-pass/*.rs; do
    name="$(basename "$src" .rs)"
    echo "== $name"
    cd "$root"
    case "$name" in
        *_checked) extra="-Cdebug-assertions=on -Coverflow-checks=on" ;;
        *) extra="-Cdebug-assertions=off -Coverflow-checks=off" ;;
    esac
    if ! rustc --crate-type=staticlib \
        -Zcodegen-backend="$backend" \
        -Cpanic=abort \
        -Ccodegen-units=1 \
        $extra \
        -o "$tmp/lib$name.a" "$src"; then
        echo "FAIL: $name (compile)" >&2
        status=1
        continue
    fi
    extra_c=""
    if [ "$name" = 21_c_hfa ]; then extra_c="$root/tests/c_hfa.c"; fi
    if [ "$name" = 24_c_hfa4 ]; then extra_c="$root/tests/c_hfa4.c"; fi
    if ! cc -o "$tmp/$name" "$root/tests/harness.c" "$tmp/lib$name.a" $extra_c -lSystem; then
        echo "FAIL: $name (link)" >&2
        status=1
        continue
    fi
    if "$tmp/$name"; then
        echo "PASS: $name"
    else
        echo "FAIL: $name (run)" >&2
        status=1
    fi
done

exit "$status"
