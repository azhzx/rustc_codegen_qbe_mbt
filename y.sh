#!/usr/bin/env bash
# Small build driver for rustc_codegen_qbe_mbt.
#
# Mirrors the useful parts of cg_clif's y.sh. The full cg_clif-style
# build_system (sysroot builder, test runner library) is not implemented yet;
# see docs/limitations.md.
set -euo pipefail

root="$(cd "$(dirname "$0")" && pwd)"
backend="$root/target/debug/librustc_codegen_qbe_mbt.dylib"

build() {
    (cd "$root" && RUSTFLAGS="-Zallow-features=rustc_private" cargo build "$@")
}

cmd="build"
if [ "$#" -gt 0 ]; then
    cmd="$1"
    shift
fi

case "$cmd" in
    build)
        build
        echo "backend: $backend"
        ;;
    release)
        build --release
        echo "backend: $root/target/release/librustc_codegen_qbe_mbt.dylib"
        ;;
    test)
        build
        (cd "$root/qbe-mbt-ffi" && cargo test)
        "$root/tests/run.sh"
        ;;
    fmt)
        (cd "$root" && cargo fmt)
        (cd "$root/qbe-mbt-ffi" && cargo fmt)
        ;;
    clean)
        (cd "$root" && cargo clean)
        rm -rf "$root/dist"
        ;;
    dist)
        build --release
        mkdir -p "$root/dist"
        rustc -O "$root/scripts/rustc-qbe.rs" -o "$root/dist/rustc-qbe"
        rustc -O "$root/scripts/cargo-qbe.rs" -o "$root/dist/cargo-qbe"
        echo "built dist/rustc-qbe and dist/cargo-qbe"
        ;;
    *)
        echo "usage: $0 {build|release|test|fmt|clean|dist}" >&2
        exit 2
        ;;
esac
