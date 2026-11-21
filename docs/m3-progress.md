# M3 progress: self-hosted standard library

This file records the standard-library bring-up state, the workarounds in use,
and the next blockers. It is updated whenever the furthest-reached crate
changes.

## Current state (nightly-2026-11-20, aarch64-apple-darwin)

- core: builds successfully with this backend.
- core+alloc: builds successfully with this backend.
- std: builds up to the first unsupported SIMD intrinsic (simd_bitmask) with
  -Cpanic=immediate-abort. With -Cpanic=abort it instead reaches catch_unwind.
  SIMD arguments/returns use the indirect fallback described below.
- core is built with -Cpanic=immediate-abort in the std command below, which
  avoids the catch_unwind intrinsic.
- A trivial no_std+alloc crate builds against the self-hosted core/alloc.
- tests/run-pass has a dedicated 128-bit regression test (09_i128.rs).

## Commands

core/alloc:

    cd /tmp/qbe_m3/coretest
    RUSTC=/path/to/dist/rustc-qbe \
    QBE_REAL_RUSTC=$(rustup which --toolchain nightly-2026-11-20 rustc) \
    QBE_MBT_BACKEND=/path/to/target/debug/librustc_codegen_qbe_mbt.dylib \
    QBE_MBT_SKIP_HOST_TOOLS=1 \
    RUSTFLAGS='-Cpanic=abort -Cdebug-assertions=off -Coverflow-checks=off -Ccodegen-units=1' \
    cargo +nightly-2026-11-20 build -Zbuild-std=core,alloc --target aarch64-apple-darwin

std:

    cd /tmp/qbe_m3/stdtest
    RUSTC=/path/to/dist/rustc-qbe \
    QBE_REAL_RUSTC=$(rustup which --toolchain nightly-2026-11-20 rustc) \
    QBE_MBT_BACKEND=/path/to/target/debug/librustc_codegen_qbe_mbt.dylib \
    QBE_MBT_SKIP_HOST_TOOLS=1 QBE_MBT_SKIP_DEPS=1 \
    RUSTFLAGS='-Cpanic=immediate-abort -Zunstable-options -Cdebug-assertions=off -Coverflow-checks=off -Ccodegen-units=1' \
    cargo +nightly-2026-11-20 build -Zbuild-std --target aarch64-apple-darwin

## Workarounds (all visible in the wrapper)

- Build scripts, proc macros and compiler_builtins are compiled by LLVM
  (QBE_MBT_SKIP_HOST_TOOLS=1). compiler_builtins is skipped because its Rust
  source is i128-heavy; its ABI is C-like.
- With QBE_MBT_SKIP_DEPS=1, third-party sysroot dependencies (libc, memchr,
  hashbrown, std_detect, object, gimli, miniz_oxide, addr2line, rustc-demangle,
  adler2, cfg-if, rustc-literal-escaper, rustc-std-workspace-*, proc_macro)
  are compiled by LLVM. core, alloc, std, panic_abort, panic_unwind and user
  crates still use this backend. This is a bring-up workaround, not the final
  sysroot.
- SIMD values (e.g. Simd<i8, 16>) use the memory/indirect ABI fallback because
  QBE has no vector registers; this is not the platform ABI.
- Thread-local statics are real (QBE "thread" data plus "thread $sym"
  references). The direct object writer has no TLS sections, so modules that
  contain TLS are compiled through QBE's assembly emitter and the system
  assembler (cc -c) instead; see driver/aot.rs.

## Implemented for the self-hosted core/alloc

Starting from M1/M2, core and alloc forced:

- i128/u128: memory representation (pointer to 16 bytes), Rust-ABI indirect
  arguments and sret returns, add/sub/neg/not/and/or/xor/shifts/mul,
  comparisons, casts, signed/unsigned software divmod, checked arithmetic
  (add/sub/mul overflow flags), [u8;16] transmutes, niche/direct i128 enum
  tags, and Option<i128>-style ScalarPairs passed by reference.
- monomorphizing local types and constants from generic MIR bodies, including
  projections;
- allocator shims (__rust_alloc, __rust_dealloc, __rust_realloc,
  __rust_alloc_zeroed, no-alloc-shim marker);
- drop glue (including dyn Trait fat-pointer arguments and Box unsizing);
- direct/niche enum discriminants, SetDiscriminant, variant layout offsets,
  uninhabited enums;
- statics/data/relocations/vtables, nested aggregate constants, array repeats,
  pair constants, float bit-pattern constants;
- &str, slices, str, DST-struct size_of_val, PtrMetadata and subslice
  projections with metadata;
- slice/str/struct smart-pointer unsizing, trait-object upcasting via
  supertrait_vtable_slot, instantiated bound regions in vtable allocations;
- track_caller, RustCall argument flattening and closure-shim argument
  repacking, virtual (dyn Trait) calls including RustCall (Fn/FnMut) calls;
- C ABI Cast arguments and single-register Cast returns;
- intrinsic lowering: size_of_val/align_of_val, vtable_size/vtable_align,
  ptr_metadata, copy/copy_nonoverlapping, write_bytes,
  typed_swap_nonoverlapping, volatile_load/store, select/select_unpredictable,
  black_box, likely/unlikely, abort/unreachable, assume and validity
  assertions, disjoint_bitor, exact_div, arith_offset, ptr_offset_from*,
  rotate_left/right, funnel shifts, integer min/max, compare_bytes,
  load/store/RMW/cmpxchg atomics (non-atomic fallback), ctlz/cttz/ctpop/bswap
  (including i128), saturating add/sub, carrying_mul_add, and libm-backed
  float intrinsics.

## Next blockers

1. SIMD intrinsics (simd_bitmask and the rest of the portable-simd family)
   plus scalarization or vector support and the real vector ABI.
2. catch_unwind intrinsic lowering for the panic=abort strategy.
3. Atomics: 32/64-bit/pointers use OSAtomic CAS loops; 8/16-bit and i128 are
   still plain (FIXME), and OSAtomic is deprecated.
4. TLS uses the assembly path; native TLS sections in the direct object writer
   are still TODO.
5. Panic formatting/unwinding paths (currently traps/hlt and panic=abort only).
6. Sysroot installer + cargo-qbe integration + a std smoke test.

## History

The previous blocker recorded here was i128 lowering. It is now implemented
and covered by tests/run-pass/09_i128.rs; core and alloc compile.

## M4 progress (this round)

- Real TLS: QBE thread data/references plus Mach-O assembly emission and the
  system assembler for TLS-containing modules. Verified with a pthread test
  (tests/run-pass/10_tls.rs).
- Atomics: 32/64-bit and pointer load/store/xchg/cmpxchg/RMW use OSAtomic CAS
  loops and OSMemoryBarrier; tested with four pthreads incrementing a u64
  (tests/run-pass/11_atomics.rs). 8/16-bit and i128 are still plain.
- Weak/linkonce linkage and #[link_section]: assembly path plus
  .weak_definition; tests/run-pass/12_weak.rs and 13_section.rs.
- Main entry wrapper: emits C main -> Start lang item -> user main, passing
  argc, argv and sigpipe.
- portable-simd scalarization: bitmask/splat/extract/insert, arithmetic,
  comparisons, select, shuffle, reductions, casts, and a simd_cast lane-count
  change bitcast.
- stdarch/NEON and unsupported LLVM vector intrinsics are trapping stubs.
- qbe.mbt: data alignment limit extended to 2^15 (qbe.mbt commit 7fb936c).
- All 13 run-pass tests pass. A hello-world with self-hosted std gets through
  codegen and object emission but still has undefined generic instantiations
  at link time; see docs/limitations.md.

## M5 progress

- ./y.sh sysroot builds core/alloc/std (and their dependency rlibs/rmeta) with
  the QBE backend and installs dist/sysroot/lib/rustlib/aarch64-apple-darwin.
- ./y.sh sysroot-test compiles tests/sysroot_smoke.rs with plain rustc and
  --sysroot; it exercises std Vec/slice code.
- dist/cargo-qbe injects the installed sysroot via RUSTFLAGS and builds a
  std-using rlib (tests/cargo_smoke.sh, ./y.sh cargo-smoke).
- --emit=asm and --emit=obj are implemented (tests/emit.sh).
- CI builds the backend, runs the test suite + emit checks, then builds the
  sysroot and runs both smoke tests.
- Remaining M5 work: binary linking (same generic-instantiation blocker), a
  portable build_system Rust crate, target matrix, optional JIT/debuginfo.

## M4 progress: linkable std binaries

- MIR dead-block pruning: SwitchInt on a constant discriminant keeps only the
  reachable edge, so dead generic branches no longer materialize vtables whose
  methods rustc did not collect.
- Mono-item linkage is passed to codegen: Internal copies become local,
  Hidden items become weak definitions. Generic instantiations are weak.
- Statics that are Hidden are weak; the C main shim is emitted only in the
  CGU that owns main.
- compiler_builtins is linked explicitly from the custom sysroot; ctpop is
  lowered inline (SWAR) to remove the __popcountdi2 dependency.
- Result: a std binary with an empty main now links and runs with the
  self-hosted sysroot. A hello-world using Vec/drop/formatting still lacks a
  few Drop/closure items that are referenced from user code but absent from
  the mono-item list; forcing optimized_mir for them hits rustc ICEs, so this
  remains the M4 blocker.
