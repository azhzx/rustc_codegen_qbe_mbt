#!/usr/bin/env bash
# Build and run a proc-macro crate and its consumer through the QBE backend.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root"
out="$("$root/scripts/qbe-cargo" run --manifest-path tests/proc_macro/user/Cargo.toml --offline 2>&1)" || {
    echo "$out" >&2
    echo 'FAIL: proc_macro' >&2
    exit 1
}
case "$out" in
    *"generated=42 name=Widget"*) echo "PASS: proc_macro" ;;
    *)
        echo "$out" >&2
        echo 'FAIL: proc_macro (unexpected output)' >&2
        exit 1
        ;;
esac
