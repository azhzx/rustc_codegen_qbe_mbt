# M3 progress: building core with the QBE backend

This file records the current standard-library bring-up attempt, the
workarounds in use, and the exact blocker.

## Command

    cd /tmp/qbe_m3/coretest
    RUSTC=/path/to/dist/rustc-qbe QBE_REAL_RUSTC=$(rustup which --toolchain nightly-2026-11-20 rustc) QBE_MBT_BACKEND=/path/to/target/debug/librustc_codegen_qbe_mbt.dylib QBE_MBT_SKIP_HOST_TOOLS=1 RUSTFLAGS='-Cpanic=abort -Cdebug-assertions=off -Coverflow-checks=off -Ccodegen-units=1' cargo +nightly-2026-11-20 build -Zbuild-std=core --target aarch64-apple-darwin

The crate is a trivial no_std rlib.

## Workarounds

- Build scripts, proc macros and compiler_builtins are compiled by the real
  rustc (LLVM) instead of this backend. The wrapper skips the backend when
  QBE_MBT_SKIP_HOST_TOOLS=1 is set and the crate is build_script_build,
  build_script_main, compiler_builtins or a proc-macro. compiler_builtins is
  skipped only because its Rust source uses i128 heavily; its ABI is C-like,
  so an LLVM-built copy is usable by core.
- Compilation uses panic=abort and disables debug assertions/overflow checks
  for speed of iteration (checked arithmetic itself does work now).

## What had to be implemented to get here

Starting from M1/M2, core compilation forced: monomorphizing local types and
constants from the generic MIR body, allocator shims, drop glue, checked
arithmetic, direct and niche enum discriminants, enum variant construction,
statics/data/relocations/vtables, pair values and hidden-pointer pair returns,
slice and trait-object unsizing, track_caller, RustCall argument flattening,
C ABI Cast arguments and single-register Cast returns, array repeat, nested
aggregate constants, fat-to-thin pointer casts, and generic MIR fixes.

## Current blocker

    error: qbe-mbt: i128 scalars are not implemented yet (M2)

QBE has no 128-bit scalar class. Supporting i128/u128 requires either a
two-register/memory value representation throughout the backend (operands,
places, arithmetic, shifts, comparisons, ABI) or lowering 128-bit operations to
runtime calls with a non-standard convention. core contains unconditional
u128/i128 implementations, so this is unavoidable for a self-hosted core.

## Next steps

1. Represent i128/u128 as two l values in memory (locals are already memory),
   with dedicated rvalue lowering for constants, arithmetic, shifts,
   comparisons, casts and ABI (x0/x1 for C ABI calls, hidden pointer for Rust
   ABI self-consistency).
2. Re-run the core build; then handle atomics, thread-locals, SIMD types and
   the remaining intrinsics that core instantiates.
3. Build core+alloc, install a sysroot, and teach cargo-qbe to use it.
4. Only then attempt std; std additionally needs TLS, atomics, panic
   formatting and platform libc calls.
