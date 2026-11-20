# Limitations and FIXME inventory

This file tracks every place where the implementation is incomplete. The rule
for this project is: no silent simplification. Unsupported paths must either
produce a fatal diagnostic or be marked with a FIXME comment at the point of
use.

## Calling convention / ABI

- Aggregate returns use a hidden leading pointer parameter, and Indirect
  arguments are plain pointer parameters. This is only valid for Rust ABI
  functions compiled by this backend.
- extern "C" functions with aggregate arguments or returns are rejected
  (src/abi.rs). QBE's native :type aggregate return support is not wired up
  yet; wiring it also requires teaching the object writer/ABI lowering to place
  sret in x8 and to pass by-value aggregates according to the platform ABI.
- ScalarPair returns (two-register returns, e.g. small tuples and u128) are
  rejected (src/abi.rs). They need either a two-value return or a sret
  convention plus caller/callee agreement.
- PassMode::Cast is rejected. It covers some C ABI small-struct and integer
  signatures and needs rustc's CastTarget lowering.
- PassMode::IndirectUnsized is mapped to Indirect but unsized argument metadata
  is not implemented.
- Arg attribute extension (zext/sext) is not applied at call sites; this only
  matters for extern C small integers.
- Variadic calls and C variadics are not implemented (vastart is absent).
- Rust ABI env parameters (closures, coroutines) are not implemented.

## MIR lowering

- Drops are skipped for types without destructors and rejected otherwise
  (Drop terminator in src/base.rs). Drop glue calls are M2.
- Assert terminators branch to hlt on failure; they do not call
  panic_bounds_check / panic / panic_const. Panic machinery is M2.
- UnwindResume and UnwindTerminate lower to hlt. Unwinding is unsupported
  (panic=abort only).
- Checked arithmetic (AddWithOverflow/SubWithOverflow/MulWithOverflow) is
  rejected. Debug builds enable overflow checks; compile with
  -Cdebug-assertions=off -Coverflow-checks=off until M2.
- Float-to-int casts use QBE's conversion directly; Rust requires saturating
  casts, so out-of-range values are wrong (FIXME in src/base.rs).
- Statics and aggregate constants are not emitted. This includes string
  literals, panics with messages, vtables, and most promoted constants.
- Function pointer constants (Scalar::Ptr constants) are rejected.
- Enums: Rvalue::Discriminant, SetDiscriminant, non-zero variant construction
  and enum layouts are not implemented. Only variant 0 of an ADT can be built.
- Slices/str/fat pointers: unsizing (Rvalue::Unsize/PointerCoercion), slice
  indexing (Index on unsized), PtrMetadata, and unsized constants are rejected.
- i128/u128 scalars and 128-bit constants are rejected (QBE has no 128-bit
  scalar class; needs a two-register convention).
- f16/f16b/f128 are rejected (QBE has no such types).
- Coroutines/generators, Yield and CoroutineDrop are rejected.
- Inline assembly is rejected.
- Global asm is rejected.
- Tail calls are rejected.
- MIR Retag, PlaceMention, FakeRead, AscribeUserType, Coverage and
  ConstEvalCounter are ignored (they are no-ops for this backend), as are
  StorageLive/StorageDead (all locals live in one frame for the whole function).
- ThreadLocalRef is rejected (TLS is M4).
- ShallowInitBox (Box::new without moving) is rejected.

## Linkage, data and relocation

- Every function is exported. Weak/linkonce/linkonce_odr and availability
  linkage are not implemented, so multiple crates instantiating the same
  generic can produce duplicate strong symbols (M4). Single codegen unit builds
  avoid most of this.
- String/promoted/data relocations are not emitted because statics are not
  implemented.
- global_allocator / codegen_allocator is unimplemented (M3, needs sysroot).
- DLL import/export storage classes and visibility are not implemented.

## Optimization / codegen units

- Codegen units are supported (each becomes its own QBE module), but the only
  tested configuration is -Ccodegen-units=1.
- No cross-CGU inlining or LTO. LTO is rejected in CodegenBackend::init.
- QBE performs its own promotion/loadopt/gvn; the backend does no MIR- or
  IL-level optimization of its own.

## Targets

- Only aarch64-apple-darwin. The qbe.mbt C ABI emits arm64 Mach-O objects; ELF
  assembly is exposed but no target support/validation exists. Other arches are
  not rejected consistently yet (target_config is permissive for non-Apple
  aarch64).

## Standard library / sysroot

- No self-hosted sysroot. Crates link against the rustup-provided core and
  compiler_builtins, which were compiled by LLVM and use the platform C ABI; the
  Rust ABI convention above only matches for scalar signatures. std/alloc
  programs therefore do not work yet (M3).
- -Zbuild-std support, a sysroot builder, cargo-qbe's RUSTFLAGS/sysroot
  injection, and the y.sh build_system are M3/M5.

## Debug info / diagnostics

- No debug info (-Cdebuginfo is ignored). QBE has no DWARF emission.
- Backend source spans are only used in fatal diagnostics; IL has no source
  locations.
- Renderable errors from qbe.mbt are forwarded with the IL appended to the
  message.

## Build / test infrastructure

- y.sh implements build/release/test/fmt/clean/dist only. cg_clif's build_system
  crate (test runner library, sysroot builder, CI helpers) is not ported yet.
- CI runs a single macOS arm64 job; no test matrix, no benchmarks, no
  cross-compilation checks.
