# Limitations and FIXME inventory

This file tracks every place where the implementation is incomplete. The rule
for this project is: no silent simplification. Unsupported paths must either
produce a fatal diagnostic or be marked with a FIXME comment at the point of
use.

## Status summary

- M0: done.
- M1: done (scalar Rust, control flow, calls).
- M2: done. Statics/data/relocations, vtables, drops, checked arithmetic,
  enums (direct tags and niches), pair values (&str/slices/tuples), aggregate
  construction/copies/repeats, function pointer constants, unsizing to slices
  and trait objects, single-register C ABI casts, track_caller.
- M3: in progress. Self-hosted core and alloc build and a 128-bit regression
  test passes; std builds up to catch_unwind. See docs/m3-progress.md.
- M4/M5: linkonce/weak linkage, real TLS, atomics, SIMD, full C aggregate ABI
  (:type), inline asm, debug info, sysroot tooling and the cg_clif-style
  build_system are not done.

## Calling convention / ABI

- Rust ABI aggregate returns (PassMode::Indirect and PassMode::Pair) use a
  hidden leading pointer parameter. This is self-consistent for functions
  compiled by this backend, but it is not LLVM's Rust ABI (LLVM returns
  ScalarPairs in x0/x1). Linking against LLVM-compiled core/std therefore does
  not work for pair-returning functions; the self-hosted sysroot is M3.
- extern "C" functions with aggregate arguments/returns are handled only for
  PassMode::Cast with a uniform register run and no prefix registers. The
  caller/callee pack arbitrary byte widths through an 8-byte temporary.
  - Multi-register Cast returns (e.g. 16-byte C structs) are rejected: QBE has
    a single return class and QBE's native :type support is not wired up.
  - Cast targets with prefix registers (mixed integer/float layouts, some
    HFAs) are rejected.
  - PassMode::Indirect for extern "C" (large by-value structs, sret in x8) is
    rejected: it needs QBE :type support.
- ScalarPair returns for extern "C" are rejected (see above).
- RustCall (closure) calls are flattened: the packed tuple is expanded into its
  fields and the closure environment is passed as the first argument. Closure
  shims are codegened and repack the ABI fields into the MIR tuple local.
  Virtual (dyn Trait) calls are supported, including Fn/FnMut RustCall calls.
- i128/u128 use a private memory representation (pointer to 16 bytes) and
  indirect/sret Rust-ABI passing. This is self-consistent but not LLVM's Rust
  ABI, so self-hosted and LLVM-built crates cannot exchange i128 values.
- SIMD values (BackendRepr::SimdVector) use the same indirect memory fallback
  because QBE has no vector registers; the platform vector ABI is not matched.
- Rust ABI env parameters, varargs, and C variadics are not implemented.
- Arg attribute extension (zext/sext) is not applied; this matters for extern C
  small integer arguments in unusual signatures.
- #[track_caller] is supported: the extra FnAbi argument is passed at call
  sites and captured on entry.

## MIR lowering

Implemented: scalar and float arithmetic/comparisons/casts, checked arithmetic
(Add/Sub/MulWithOverflow), statics and data with relocations, vtables, drops
and drop glue, direct-tag and niche enums (read and write), aggregate
construction/copy/repeat, pair values (tuple/&str/slice) as memory pairs,
unsizing to slices and trait objects, function pointer constants, and
track_caller.

Still missing or partial:

- f16/f16b/f128 and SIMD/vector types (QBE has no such scalar classes). SIMD
  values are passed/returned indirectly and are not element-wise lowered.
- Atomics: 32/64-bit and pointer operations (load/store/xchg/cmpxchg/RMW) use
  libkern OSAtomic CAS loops and OSMemoryBarrier. 8/16-bit and i128 atomics
  still use plain load/store/RMW sequences (no atomicity), a FIXME in
  codegen_intrinsic.
- Thread-local storage is real: thread-local statics are emitted with QBE's
  "thread" linkage and references use "thread $sym". Because the direct
  object writer lacks Mach-O TLS sections, modules containing TLS go through
  QBE's assembly emitter plus the system assembler (cc -c). Non-TLS modules
  still use the direct object writer.
- portable-simd: bitmask, splat, extract/insert, element-wise arithmetic and
  comparisons, select, shuffle, reductions and casts are scalarized over the
  memory representation. Float SIMD comparisons and some shape changes are
  missing.
- stdarch/NEON wrappers are emitted as trapping stubs because QBE cannot
  express their LLVM vector intrinsics; ordinary std code does not call them.
  Unsupported LLVM intrinsics elsewhere also become trapping stubs.
- Intrinsics not yet lowered: catch_unwind (panic=abort), float classification,
  and saturating_mul.
- Panic messages: Assert failures branch to hlt instead of calling
  panic_bounds_check / panic_const / panic. Unwinding is unsupported
  (panic=abort only). panic! with formatting needs statics, fat pointers and
  the formatting machinery; not implemented.
- Box/ShallowInitBox/BoxDerefTransmute beyond the reinterpret case.
- Coroutines/generators, Yield, CoroutineDrop, async drop.
- Inline assembly and global_asm (both rejected).
- Tail calls (rejected).
- Niche-encoded fieldless variant construction uses a canonical zero value for
  the untagged variant. This is correct for pointer/bool/nonzero niches but is
  not proven for every niche; constructing other tag values uses niche_start.
- Value-level Rvalue::Ref/RawPtr to unsized places only supports the simple
  deref-of-fat-pointer form; projected unsized metadata is rejected.
- Aggregate constants: Indirect and Slice constants are supported; other
  aggregate constant forms are rejected.
- MIR Retag, PlaceMention, FakeRead, AscribeUserType, Coverage,
  ConstEvalCounter, StorageLive/Dead, Nop and BackwardIncompatibleDropHint are
  ignored (no-ops for this backend).

## Linkage, data and relocation

- Every function and static is exported. Weak/linkonce/linkonce_odr and
  visibility are not implemented; multiple crates instantiating the same
  generic can produce duplicate strong symbols (M4). Use
  -Ccodegen-units=1 as a workaround.
- TLS statics are emitted as ordinary globals (single-threaded only; see the
  MIR lowering section).
- global_allocator is implemented: __rust_alloc/__rust_dealloc/
  __rust_realloc/__rust_alloc_zeroed wrappers call the __rdl_* defaults.
- String/promoted data and vtable allocations are emitted with relocations.

## Optimization / codegen units

- Codegen units are supported (one QBE module each), but only
  -Ccodegen-units=1 is tested.
- No LTO (rejected), no cross-CGU inlining, no debug info.
- QBE runs its own promotion/loadopt/gvn; the backend does no IL optimization.

## Targets

- Only aarch64-apple-darwin. The qbe.mbt C ABI emits arm64 Mach-O; ELF support
  is exposed but untested and no other target is validated.

## Standard library / sysroot

- ./y.sh sysroot installs a self-hosted sysroot at dist/sysroot (core, alloc,
  std, compiler_builtins and dependency rlibs/rmeta). Plain rustc --sysroot
  and dist/cargo-qbe can compile std-using rlibs (y.sh sysroot-test and
  y.sh cargo-smoke). Empty and hello-world std binaries now link and run:
  println!, Vec, iterators/collect, formatting, pthread mutexes and custom
  global allocators work. Remaining M4 gaps are 8/16-bit and i128 atomic
  instructions (plain load/store), the full extern-C aggregate/HFA ABI, and
  inline asm/global_asm!.
- The backend has a main entry wrapper (main calling the Start lang item), so
  bin crates produce a _main symbol once the remaining generics link.
- Weak/linkonce definitions and #[link_section] use the assembly path (the
  object writer has no weak/section support): .weak_definition plus unquoted
  Mach-O section names. Explicit #[linkage] is handled; implicit generic
  sharing across crates is still incomplete.
- qbe.mbt's data alignment limit is extended to 2^15 for Rust statics
  (upstream caps at CHAR_MAX); the assembly/object writers emit the alignment.
- Build scripts, proc macros and compiler_builtins are compiled by LLVM
  (QBE_MBT_SKIP_HOST_TOOLS=1). With QBE_MBT_SKIP_DEPS=1, third-party sysroot
  dependencies (libc, memchr, hashbrown, std_detect, object, gimli,
  miniz_oxide, addr2line, ...) are also LLVM-built during std bring-up.
- No sysroot installation, no -Zbuild-std automation in y.sh, no
  cargo-qbe sysroot RUSTFLAGS injection.

## Debug info / diagnostics

- No debug info and no source locations in IL.
- qbe.mbt diagnostics are forwarded with the IL appended to fatal messages.
- The backend keeps QBE_MBT_DUMP_IL / QBE_MBT_SAVE_IL debugging hooks.

## Build / test infrastructure

- y.sh implements prepare/build/release/test/fmt/clean/sysroot/sysroot-test/
  cargo-smoke/dist. The cg_clif-style build_system Rust crate is not ported;
  sysroot and smoke tests are shell targets.
- --emit=asm emits QBE's aarch64 assembly text; --emit=obj emits the direct
  Mach-O object. tests/emit.sh checks both.
- CI is a single macOS arm64 job (build + FFI tests + run-pass + emit +
  sysroot smoke + cargo-qbe smoke).
- tests/run-pass covers arithmetic, aggregates, scalar edge cases, statics,
  drops, enums, pair values, checked arithmetic and i128/u128.
