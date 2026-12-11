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

- i128/u128 and integer ScalarPairs (tuples, `&str`, slices) are returned and
  passed through QBE's native `:type` aggregate machinery, giving the LLVM /
  AAPCS64 register ABI: a 16-byte `{ l, l }` aggregate returns in x0/x1 and is
  passed in x0/x1 (was sret before). The callee is declared `function :qaN`,
  returns `ret %addr`, and callers use `%p =:qaN call $f(...)` then blit. This
  works within and across crates/CGUs because the caller re-declares the
  `:type`; no forward function declarations are needed. LLVM-built
  `compiler_builtins` (e.g. `__multi3`) now interoperates.
- Aggregates larger than 16 bytes are returned through QBE `:type`, i.e. the
  hidden result pointer travels in x8 as AAPCS64 (and LLVM) does; by-value
  arguments stay hidden pointer parameters. Both are self-consistent and match
  LLVM-compiled code, which matters when linking against host-built crates such
  as `libproc_macro`.
- extern "C" functions with aggregate arguments/returns are handled only for
  PassMode::Cast with a uniform register run and no prefix registers. The
  caller/callee pack arbitrary byte widths through an 8-byte temporary.
  - Multi-register Cast returns (e.g. 16-byte C structs) are rejected: QBE has
    a single return class and QBE's native :type support is not wired up for C.
  - Cast targets with prefix registers (mixed integer/float layouts, some
    HFAs) are rejected.
  - PassMode::Indirect for extern "C" (large by-value structs, sret in x8) is
    rejected: it needs QBE :type support.
- ScalarPair returns for extern "C" are rejected (see above).
- HFA returns/arguments: extern "C" HFAs (2-4 homogeneous f32/f64) are passed
  and returned natively through QBE `:type { s, ... }` / `{ d, ... }` (FP
  registers s0-s3 / d0-d3, AAPCS64). The previous generated C wrapper
  (`__qbe_hfa_*`) is kept only as a fallback for unusual HFA layouts. The
  HFA argument side already went through the uniform `Cast` argument lowering
  (one `s`/`d` parameter per element).
- Varargs: both sides work.
  - Calling C variadic functions (`printf(fmt, ...)`): the call is emitted with
    the `...` marker at the fixed/variadic boundary
    (`call $printf(l %fmt, ..., w %x)`), matching the C varargs ABI.
  - Defining Rust `#[c_variadic]` functions (`ap: ...`): the QBE signature gets
    `...`, the entry emits `vastart` into the `VaList` local, and
    `next_arg`/`va_arg` lower to QBE `vaarg` (`va_copy` is a blit, `va_end` a
    no-op). Verified end to end: C `sum(3, 1, 2, 3)` calls a Rust c-variadic
    function that reads the args and returns 6. On macOS/aarch64 the `VaList`
    is the ABI's single-pointer form, matching QBE's `arm64_apple_selvastart`.
- RustCall (closure) calls are flattened: the packed tuple is expanded into its
  fields and the closure environment is passed as the first argument. Closure
  shims are codegened and repack the ABI fields into the MIR tuple local.
  Virtual (dyn Trait) calls are supported, including Fn/FnMut RustCall calls.
- SIMD values (BackendRepr::SimdVector) use the indirect memory fallback
  because QBE has no vector registers; the platform vector ABI is not matched.
- Rust ABI env parameters are not implemented.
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
- stdarch/NEON wrappers on aarch64 are plain Rust built on the portable SIMD
  intrinsics, so they lower through the generic SIMD path (the old blanket
  `hlt` stub for anything under `core_arch` is gone). `HashMap`/`HashSet`
  (hashbrown's NEON control-byte groups) work; LLVM intrinsics the backend has
  no lowering for still become trapping stubs.
- Intrinsics not yet lowered: float classification and saturating_mul.
- Panics: `panic!` with a literal message (and the `panic_const_*` /
  overflow / div-by-zero / null-deref helpers) lower to the real std entry
  points, and payloads keep their concrete type. Still broken around the hook:
  the default hook prints nothing, `panic!("{}", ..)` and `panic_any` abort
  while formatting/storing the payload, and `std::panic::set_hook` panics.
- Thread-local statics work, including the address form (`&TLS`, which
  `Cell::get`/`Cell::set`, `thread_local!` and std's `local_pointer!` need).
  On Mach-O `thread $sym` expands to `adrp sym@tlvppage / ldr sym@tlvppageoff`,
  which names the TLV descriptor in `__thread_vars`; the per-thread address
  comes from calling the bootstrap routine stored in its first word. The
  backend emits that as an ordinary IL call to the weak assembly helper
  `_qbe_mbt_tls_addr` (`ldr x8, [x0]; br x8`, see `TLS_ADDR_SHIM_ASM` in
  `src/driver/aot.rs`), so register allocation sees the clobber and spills
  around it. arm64 isel deliberately stops at the descriptor; the synthesized
  TLV call it used to emit was the reason every `&TLS` use read the wrong
  storage. `tests/run-pass/30_tls_ref.rs` covers this.
- `std::thread` compiles and links (spawn/join/Arc/Mutex all resolve) but
  every thread still aborts at startup with "thread OS id already set". The
  TLS bug above is fixed, so this is a separate defect in the thread handle:
  `Thread::new` builds the `Arc<Inner>` and writes `name`/`id`/`os_id`/`parker`
  in place, and `set_os_id_to_current` then finds the fresh `os_id`
  `OnceLock` already complete. The field writes look right in the generated
  code (`os_id` lands at `Inner+0x18`), so the suspicion is the
  `OnceLock::new` chain -- `Once::new` -> `sys::sync::once::queue::Once::new`
  -> `Atomic::new(3)` -- where one of those generic instantiations returns a
  state the caller stores as non-zero. Tracking it down needs variable-level
  debugging, which our DWARF (line tables only) cannot give.
- Unwinding (`-Cpanic=unwind`) works: panic=`catch_unwind`, rethrow and
  abort behave, and cleanup landing pads run during unwinding, so the
  destructors of the frames between the panic and the catch are dropped
  (Mach-O arm64 only; see docs/P5-unwinding-handoff.md §6). `tests/unwind/`
  covers both, and `scripts/sysroot-unwind.sh` builds the matching sysroot.
  Known gaps in that area:
  - `panic!` with formatting (`panic!("{}", x)`) and `panic_any` currently
    abort inside the panic hook / payload handling; the default hook also
    prints nothing. This is the `Option<String>`-in-aggregate bug below, not
    the unwinder.
  - Only the GAS (assembly text) emission path emits LSDA tables; modules with
    unwindable calls are forced onto it, and the direct Mach-O object writer
    has no EH support.
  - Functions that only need `__rust_try` (no cleanup blocks) still rely on the
    frame-pointer chain unless debug info is on; every module that contains an
    unwind site now gets `.cfi_*` for all of its functions for that reason.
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
  -Ccodegen-units=1 works today. With several CGUs (cargo's default: 256 in
  debug, 16 in release) the link fails with "undefined symbols": a few local
  instantiations of generic std items (`panicking::catch_unwind::do_call` /
  `do_catch` over `AssertUnwindSafe<closure>`, for example) are referenced
  from one CGU but not emitted by any of them. The mono-item partition and the
  backend's extra-instance following do not agree on ownership yet, so every
  toolchain invocation in this repo passes `-Ccodegen-units=1`.
- No LTO (rejected), no cross-CGU inlining, no debug info.
- QBE runs its own promotion/loadopt/gvn; the backend does no IL optimization.

## Targets

- Only aarch64-apple-darwin. The qbe.mbt C ABI emits arm64 Mach-O; ELF support
  is exposed but untested and no other target is validated.

## Cargo build scripts and proc-macros

- Build scripts work: they are ordinary binaries, and the `$OUT_DIR`
  handling bug is fixed (see the `from_end` entry).
- `--crate-type=proc-macro` works through the host compiler. `scripts/qbe-cargo`
  now always builds with `--target <host-triple>`, so cargo keeps its normal
  host/target artifact split: build scripts, proc macros and *all* of their
  dependencies are compiled without `--target` and the wrapper gives them the
  host sysroot (rustup's std), while target code keeps this backend and
  `dist/sysroot-unwind`. This matters because a macro dylib is loaded into
  rustc: if it mixed the self-hosted panic runtime with the host unwinder,
  every caught panic looked like a "foreign exception", and the panic payload
  (a `Box<dyn Any>`) could be freed with a corrupted `String` pointer.
  `tests/proc_macro` still builds a proc-macro crate and a consumer that uses
  both a function-like macro (generating a function) and a derive (generating a
  trait impl); running it prints `generated=42 name=Widget`.
- Crates shared by a proc macro and runtime code (the first one leafc hits is
  `phf_shared`) are now built twice by cargo, once for the host and once for the
  target. They must not be forced onto one std: the host copy needs rustup's
  std to run inside rustc, and the target copy must link the self-hosted std.
- Two earlier fixes still matter for target code:
  1. a Rust static is defined only by its home crate, so cross-crate references
     stay undefined for the linker (`src/constant.rs::add_static`). That also
     removed the older `core::io::error::os_functions::OS_FUNCTIONS` (libcore vs
     libstd) and
     `core::unicode::unicode_data::white_space::WHITESPACE_MAP` duplicates.
  2. aggregate returns larger than 16 bytes are routed through QBE :type,
     which puts the hidden result pointer in x8. That is AAPCS64 and also what
     LLVM does for the Rust ABI.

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
- Cross-crate instance following (src/driver/aot.rs) only lowers instances
  whose MIR this crate can see (`tcx.is_mir_available`), otherwise it would
  request `optimized_mir` of a foreign non-#[inline] item and ICE. Extra
  instances added on top of rustc's mono-item list also follow their callees
  (`callees_of`), because those bodies were never seen by the collector.
  `tests/unwind/uw_std_collections.rs` covers HashMap/HashSet/BTreeMap/VecDeque
  and `tests/run-pass/29_neon_group.rs` covers the NEON helpers hashbrown
  needs.
- Panics with a formatted payload work end to end: `panic!("{}", ..)`
  prints the message and `catch_unwind` returns `Err`, `set_hook` installs a
  hook, `panic_any(String)` is catchable, and temporaries are dropped from
  unwind cleanups. Two miscompiles had to be fixed for that: GVN used to reuse
  a congruent instruction from another block *inside a landing pad*, and
  liveness did not treat the unwind edge as a successor, so the value a cleanup
  reads was left in a caller-saved register and clobbered by the call that
  unwound. `gvn.mbt` now restricts landing-pad blocks to local value numbering,
  `live.mbt` unions the landing pad's live-in into the block's live-out, and
  `tests/unwind/uw_panic_fmt.rs` covers the three entry points.
- Negating a `bool` must be a logical not. `!` on integers is a bitwise
  complement, but a bool is a single 0/1 byte on the ABI boundary, so the
  shared `xor -1` lowering produced 0xFE/0xFF. That single bug poisoned every
  predicate, cast and count downstream: `str::chars().count()` returned 255x
  the length (so `{:>4}`-style padding was silently dropped),
  `Iterator::count` on a filtered iterator multiplied by 255,
  `default_read_to_string`'s UTF-8 validation rejected valid files, and
  `std::thread`/`thread::current()` built garbage handles. `codegen_unop`
  now emits `xor 1` for bools; `tests/run-pass/31_bool_not.rs` and
  `tests/unwind/uw_format.rs` cover it.
- SIMD comparisons must store their mask lane by lane. A mask vector's lanes
  are as wide as the *compared* elements (`Mask<i8, 8>` is one byte per lane),
  so writing the 32-bit mask value and stepping the lane address by four wrote
  32 bytes over an 8-byte destination and made every comparison decode as a
  broadcast of lane 0. That is what broke hashbrown: its control bytes mix
  0x80/0xFF/0x00, so `match_empty_or_deleted` returned all-ones or all-zero
  depending on lane 0, which turned table growth into a corrupt probe sequence
  (stack overflow / SIGTRAP / infinite probe depending on the garbage) and
  `HashSet::contains` into a false negative. `simd_lt`/`le`/`gt`/`ge`/`eq`/
  `ne` now store with the destination's lane type. Covered by
  `tests/run-pass/32_neon_lanes.rs` (mixed lanes, plus a canary that the mask
  does not write past the vector) and by `uw_std_collections` (growth to 200,
  duplicate insert, `contains`).
- Still open (deliberately not asserted by the tests above):
  * (fixed) printing a large f64/f32 with `{}` used to trap in
    `grisu::format_shortest_opt` at the `buf[i]` bounds check with `i == 17`.
    Root cause: `carrying_mul_add` was lowered as if every operand were an
    i128. For a `u64` operand it read 16 bytes (over-reading the 8-byte slot)
    and stored two 16-byte halves, so `u64::MAX.carrying_mul(u64::MAX, 0)`
    reported `hi = 2^64-1` instead of `2^64-2`; narrower widths were wrong too
    (the halves are packed differently). grisu builds `Fp::mul` on that
    intrinsic, so the mantissa was off by one and the fractional loop never
    converged. The intrinsic now zero-extends its operands to 128 bits, packs
    the doubled-width result per operand width and stores each half with the
    field width. `tests/run-pass/35_carrying_mul.rs` and
    `36_float_display.rs` cover it (1e300, f64::MAX, 1e-300).
  * (fixed) a cargo build script used to put its output next to `$OUT_DIR`
    instead of inside it: `serde_core`'s script left `outprivate.rs` beside
    the `out` directory. The cause was the `from_end` slice-pattern
    projection (see the from_end entry), which made `slice::last` and
    `split_last` return the first element and so dropped the separator in
    `Path::join`. `serde_core` now builds and the leaf-beta dependency tree
    advances past it.
  * comparing an array/slice through `memcmp` against a *constant* array can
    report "not equal" for equal data once the function has enough locals to
    spill (small repros work, larger ones do not).
- `std::panic::set_hook` panics (the default hook also prints nothing), so the
  hook is the remaining piece of the panic path: catch_unwind, payload types and
  cross-frame drops all work.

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
- Slice patterns that bind from the end (`[.., last]`, `[init @ .., last]`,  `[first, .., last]`) use `ConstantIndex { from_end: true }`: `offset` counts
  from the end and is 1-based, so the index from the front is `len - offset`
  (the runtime length comes from the place metadata, or from the array length
  when the place is an array). Treating it as `min_length - offset` made such
  a binding read the first element while the `Subslice` length stayed
  correct, which silently broke `slice::last`/`split_last`, `Path::join` and
  every cargo build script that writes into `$OUT_DIR`.
  `tests/run-pass/34_slice_patterns.rs` covers both slices and arrays.
- tests/run-pass covers arithmetic, aggregates, scalar edge cases, statics,
  drops, enums, pair values, checked arithmetic and i128/u128. 128-bit memory
  access is included: a load blits the 16 bytes into a fresh temporary and
  yields its address, a store blits back, `integer_max`/`integer_min` compare
  the halves instead of the addresses of the temporaries, and a 128-bit shift
  amount uses its low word (Rust masks it to the operand width afterwards).
  This is what `unicode-ident`'s `[u128; N]` bitmap needs;
  `tests/run-pass/33_i128_mem.rs` covers statics, struct fields, arithmetic,
  shifts, max/min, casts and comparisons.
