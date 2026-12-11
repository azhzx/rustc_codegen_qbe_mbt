#!/usr/bin/env bash
# Small build driver for rustc_codegen_qbe_mbt.
#
# Mirrors the useful parts of cg_clif's y.sh. The full cg_clif-style
# build_system (sysroot builder, test runner library) is not implemented yet;
# see docs/limitations.md.
set -euo pipefail

root="$(cd "$(dirname "$0")" && pwd)"
backend="$root/target/debug/librustc_codegen_qbe_mbt.dylib"

prepare() {
    rustc +nightly-2026-11-20 --version
    rustup component list --toolchain nightly-2026-11-20 --installed
    moon version 2>/dev/null || true
}

build() {
    (cd "$root" && RUSTFLAGS="-Zallow-features=rustc_private" cargo build "$@")
}

cmd="build"
if [ "$#" -gt 0 ]; then
    cmd="$1"
    shift
fi

sysroot_test() {
    sysroot
    rustc +nightly-2026-11-20 --sysroot "$root/dist/sysroot" \
        --crate-type=lib -o "$root/dist/sysroot-smoke.rlib" \
        "$root/tests/sysroot_smoke.rs"
    echo "sysroot smoke: ok"
}

sysroot() {
    local target="aarch64-apple-darwin"
    local sys="$root/dist/sysroot"
    local build_dir="$root/target/sysroot-build"
    build
    mkdir -p "$root/dist"
    rustc -O "$root/scripts/rustc-qbe.rs" -o "$root/dist/rustc-qbe"
    rustc -O "$root/scripts/cargo-qbe.rs" -o "$root/dist/cargo-qbe"
    rm -rf "$sys" "$build_dir"
    mkdir -p "$build_dir/src" "$sys/lib/rustlib/$target/lib"
    cat > "$build_dir/Cargo.toml" <<'TOML'
[package]
name = "qbe-sysroot-build"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[workspace]
TOML
    cat > "$build_dir/src/lib.rs" <<'RS'
#![no_std]
pub fn qbe_sysroot_build() {}
RS
    (
        cd "$build_dir"
        QBE_MBT_SKIP_HOST_TOOLS=1 QBE_MBT_SKIP_DEPS=1 QBE_MBT_SYSROOT_BUILD=1 \
        QBE_MBT_BACKEND="$root/target/debug/librustc_codegen_qbe_mbt.dylib" \
        RUSTC="$root/dist/rustc-qbe" \
        QBE_REAL_RUSTC="$(rustup which --toolchain nightly-2026-11-20 rustc)" \
        RUSTFLAGS='-Cpanic=immediate-abort -Zunstable-options -Cdebug-assertions=off -Coverflow-checks=off -Ccodegen-units=1' \
        cargo +nightly-2026-11-20 build -Zbuild-std=std,panic_abort --target "$target"
    )
    local deps="$build_dir/target/$target/debug"
    while IFS= read -r f; do
        cp "$f" "$sys/lib/rustlib/$target/lib/"
    done < <(find "$deps" \( -path "*/out/lib*.rlib" -o -path "*/out/lib*.rmeta" \) -type f | sort)
    echo "sysroot: $sys"
}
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
        "$root/tests/emit.sh"
        # panic=unwind needs its own sysroot; skip loudly when it is absent.
        if [ -d "$root/dist/sysroot-unwind" ]; then
            "$root/tests/unwind/run.sh"
        else
            echo "tests/unwind: skipped (no dist/sysroot-unwind; run scripts/sysroot-unwind.sh)"
        fi
        ;;
    fmt)
        (cd "$root" && cargo fmt)
        (cd "$root/qbe-mbt-ffi" && cargo fmt)
        ;;
    clean)
        (cd "$root" && cargo clean)
        rm -rf "$root/dist"
        ;;
    sysroot)
        sysroot
        ;;
    sysroot-test)
        sysroot_test
        ;;
    cargo-smoke)
        "$root/tests/cargo_smoke.sh"
        ;;
    prepare)
        prepare
        ;;
    dist)
        build --release
        mkdir -p "$root/dist"
        rustc -O "$root/scripts/rustc-qbe.rs" -o "$root/dist/rustc-qbe"
        rustc -O "$root/scripts/cargo-qbe.rs" -o "$root/dist/cargo-qbe"
        echo "built dist/rustc-qbe and dist/cargo-qbe"
        ;;
    *)
        echo "usage: $0 {prepare|build|release|test|fmt|clean|sysroot|sysroot-test|cargo-smoke|dist}" >&2
        exit 2
        ;;
esac
