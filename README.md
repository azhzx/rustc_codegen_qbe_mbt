# rustc_codegen_qbe_mbt

A rustc codegen backend that lowers MIR to QBE IL text and compiles the IL with
[qbe.mbt](https://github.com/azhzx/qbe.mbt) through its C ABI, producing Mach-O
arm64 objects that rustc links with the system C compiler.

The architecture follows
[rustc_codegen_cranelift](https://github.com/rust-lang/rustc_codegen_cranelift):
a dylib implementing rustc_codegen_ssa::CodegenBackend, an AOT driver that
codes one codegen unit at a time, and a MIR traversal that builds the IR. The
IR layer is QBE IL text instead of Cranelift IR.

## Status

Only aarch64-apple-darwin is supported today.

| Milestone | Scope | Status |
| --- | --- | --- |
| M0 | Backend loads, produces a valid object for an empty crate | done |
| M1 | Scalar Rust: ints/floats, arithmetic, casts, comparisons, branches, switch, calls, recursion, no_std staticlibs | done |
| M2 | Aggregates by value, arrays, blits, indirect arguments, sret convention | done |
| M2 | Statics/data/vtables, drops, checked arithmetic, enums, ScalarPair values (&str/slices/tuples), unsizing | done |
| M2 | Panic messages/unwinding, i128/u128, SIMD, atomics, TLS | i128 done; panic/SIMD/atomics/TLS partial |
| M3 | Self-hosted sysroot (build-std), core/alloc/std | core+alloc+std build; hello link blocked by shared-generic instantiations; see docs/m3-progress.md |
| M4 | Weak/linkonce linkage, TLS, atomics, extern C aggregates (QBE :type), inline asm | TLS/atomics/weak/link_section/entry shim done; aggregates/inline asm/8-16-bit atomics todo |
| M5 | Full build_system, CI matrix, docs, optional JIT | sysroot/cargo-qbe/emit asm+obj/CI/docs done; no JIT or target matrix |

What works end to end today: no_std staticlibs compiled by this backend and
linked from C, covering integer/float arithmetic, casts, comparisons, loops,
switch, recursion, direct and indirect calls, structs/tuples passed and
returned by value (Rust ABI), arrays, &str/slices, statics with relocations,
function pointers, destructors, enums (including niche-encoded Option<&T>),
checked arithmetic, i128/u128, closures and trait-object vtables. Nine run-pass
tests cover these areas. See tests/run-pass.

What does not work yet: standard library programs (core and alloc build, but
std stops at portable-simd intrinsics), panic messages (assert failures trap), f16/f128,
unwinding, full atomics (32/64-bit work via OSAtomic; 8/16-bit/i128 are
plain), SIMD lowering, inline assembly, debug info, LTO and weak linkage. Every unsupported
path either reports a fatal diagnostic or carries a FIXME comment; see
docs/limitations.md and docs/m3-progress.md.

## Standard library bring-up (M3/M5)

src/rustc-qbe.rs can drive -Zbuild-std=core,alloc and -Zbuild-std builds. Set
QBE_MBT_SKIP_HOST_TOOLS=1 so build scripts, proc macros and compiler_builtins
are compiled by the real compiler (LLVM) while core/alloc/std use this backend.
For std bring-up, QBE_MBT_SKIP_DEPS=1 additionally builds third-party sysroot
dependencies with LLVM.

    ./y.sh sysroot          # builds core/alloc/std and installs dist/sysroot
    ./y.sh sysroot-test     # compiles tests/sysroot_smoke.rs with plain rustc
    ./y.sh cargo-smoke      # builds a std-using rlib through dist/cargo-qbe

The installed sysroot works for compiling rlibs with either rustc --sysroot or
dist/cargo-qbe (which injects the sysroot automatically). Binaries still hit a
link-time blocker: a few generic functions referenced only from vtables/data
are not instantiated yet. See docs/m3-progress.md.

## Requirements

- macOS on arm64 (the qbe.mbt C ABI currently emits arm64 Mach-O only)
- rustup toolchain nightly-2026-11-20 with rust-src, rustc-dev, llvm-tools and
  rustfmt (pinned by rust-toolchain.toml)
- MoonBit toolchain with moonc 0.10.21 or newer, on PATH
- git submodules (vendor/qbe.mbt is pinned to a qbe.mbt commit that exports the
  IL-text compile entry points)

    git submodule update --init --recursive

## Build

    ./y.sh build

produces target/debug/librustc_codegen_qbe_mbt.dylib. Release:

    ./y.sh release

## Usage

One-time setup (the first two are needed for every mode):

    ./y.sh build                 # target/debug/librustc_codegen_qbe_mbt.dylib
    ./y.sh dist                  # dist/rustc-qbe, dist/cargo-qbe
    scripts/sysroot-unwind.sh    # dist/sysroot-unwind (panic=unwind, needs ~10 min)
    ./y.sh sysroot               # optional: dist/sysroot (panic=abort)

Then the two wrappers pick the backend, the self-hosted sysroot, the panic
strategy and the required flags for you:

    # one file
    scripts/qbe-rustc hello.rs -o hello && ./hello

    # a cargo project (any project, or the bundled demo)
    scripts/qbe-cargo run
    scripts/qbe-cargo run --manifest-path examples/std-demo/Cargo.toml

Equivalent raw invocations, if you prefer no scripts:

    rustc --codegen-backend=$PWD/target/debug/librustc_codegen_qbe_mbt.dylib \
        --sysroot $PWD/dist/sysroot-unwind -Zunstable-options \
        -Cpanic=unwind -Cdebug-assertions=off -Coverflow-checks=off \
        -Ccodegen-units=1 -Clink-arg=-lc++abi hello.rs -o hello

    QBE_REAL_RUSTC=$(rustup which --toolchain nightly-2026-11-20 rustc) \
    QBE_MBT_BACKEND=$PWD/target/debug/librustc_codegen_qbe_mbt.dylib \
    RUSTC=$PWD/dist/rustc-qbe \
    RUSTFLAGS="--sysroot=$PWD/dist/sysroot-unwind -Zunstable-options -Cpanic=unwind \
        -Cdebug-assertions=off -Coverflow-checks=off -Ccodegen-units=1 \
        -Clink-arg=-lc++abi" \
    cargo build

Notes:

- `-Ccodegen-units=1` is required: multi-CGU builds link-fail today (see
  docs/limitations.md).
- Overflow checks are disabled because the backend does not implement them.
- `-Cpanic=unwind` needs the unwind sysroot plus `-lc++abi`; the wrappers pick
  the matching sysroot from `QBE_SYSROOT` / `QBE_PANIC`.
- `scripts/qbe-cargo` builds with `--target <host-triple>` so cargo keeps its
  normal host/target artifact split. Build scripts, proc macros and their
  dependencies use the host std; the target code uses the self-hosted sysroot
  and the QBE backend. Target artifacts live under
  `target/<host-triple>/debug`.
- Watching the backend work: `QBE_MBT_SAVE_ASM=out.s` (QBE asm),
  `QBE_MBT_SAVE_IL=dir/` (pre-pass IL, one file per module),
  `QBE_MBT_DUMP_PASS=pai` + `QBE_MBT_DUMP_PASS_OUT=file` (IL after each pass).
- `QBE_RUSTFLAGS_EXTRA` appends extra flags in both wrappers.

The bundled demo (`examples/std-demo`) exercises HashMap growth, BTreeMap,
file I/O, Arc/Mutex threads, formatting and catch_unwind in one binary.

## Tests

    ./y.sh test

This runs the qbe-mbt-ffi unit tests (including a concurrency test of the
serialized MoonBit pipeline) and tests/run.sh, which compiles every file in
tests/run-pass as a staticlib, links it with tests/harness.c, and runs it. A
test returns 0 on success or a bitmask of failed checks.

## Architecture

- src/lib.rs: CodegenBackend, target config, codegen_crate and join_codegen.
- src/driver/aot.rs: codegen unit driver, object emission through qbe-mbt-ffi.
- src/module.rs: QBE module/function builders. Functions accumulate IL lines,
  SSA temporaries are named as they are created, and locals live in one stack
  frame that QBE's promote/loadopt passes turn back into SSA.
- src/base.rs: MIR traversal (statements, terminators, values, places) and the
  aggregate construction / copy lowering.
- src/common.rs, src/abi.rs, src/cast.rs: layout/FnAbi helpers, PassMode to QBE
  signature mapping, and scalar casts.
- qbe-mbt-ffi: safe Rust wrapper around qbe.mbt's C ABI. The MoonBit pipeline
  has process-global state, so calls are serialized by a mutex; the runtime is
  initialized once. Objects are produced by qbe.mbt's own Mach-O writer.

Rust ABI convention: aggregate returns use a hidden leading pointer parameter
(sret) and aggregate arguments passed Indirect become pointer parameters.
This is self-consistent for Rust ABI functions compiled by this backend. The
platform C ABI passes aggregates differently (sret in x8, by-value
aggregates through memory), so extern "C" functions with aggregate arguments
or returns are rejected until QBE's native :type aggregate support is wired up.

## License

Apache-2.0 OR MIT. See LICENSE-APACHE, LICENSE-MIT and THIRD_PARTY_NOTICES.md.
