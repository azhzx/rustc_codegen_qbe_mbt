//! Compiler-generated exception-handling shims (ported from
//! `rustc_codegen_gcc`'s `get_rust_try_fn` / `codegen_gnu_try`, and from
//! `rustc_codegen_llvm`'s `Builder::codegen_gnu_try`).
//!
//! `__rust_try` must be produced by the backend: only one personality routine
//! may be attached per function, and the `catch_unwind` intrinsic needs an
//! `invoke`-style call site, which QBE IL does not have. The function is
//! therefore written as assembly text with a hand-maintained LSDA, spliced into
//! the GAS output so the system assembler + final `ld` produce proper
//! `__eh_frame`/`__unwind_info` (see `driver::aot`; do NOT merge a clang-`-r`
//! object instead — that loses the Mach-O EH metadata).
//!
//! Semantics (identical to rustc's LLVM/GCC backends):
//!
//! ```text
//! __rust_try(try_fn, data, catch_fn) -> u8:
//!   invoke try_fn(data) normal %then unwind %catch
//!   then:  ret 0
//!   catch: ex = <raw landing-pad exception pointer>
//!          catch_fn(data, ex)
//!          ret 1
//! ```
//!
//! The catch body was originally emitted by
//! `clang++ -S -O2 -fexceptions` from a `catch (...)` written in C++, then
//! hand-adjusted — see `eh_shim_asm.s`:
//!
//! * The pointer handed to `catch_fn` is the landing pad's incoming `x0`
//!   (`__builtin_eh_pointer(0)`) untouched, saved immediately at the landing
//!   pad entry. That is the raw `_Unwind_Exception*`, which for a Rust panic
//!   is exactly `*mut panic_unwind::Exception` (its `_uwe` field is at offset
//!   0), as `__rust_panic_cleanup` expects.
//! * `__cxa_begin_catch`/`__cxa_end_catch` are *not* called. For a foreign
//!   (non-C++) exception `__cxa_begin_catch` returns `ex + sizeof(_Unwind_Exception)`
//!   rather than `ex`, so `cleanup()` would read a garbage
//!   `Box<dyn Any + Send>`; worse, its bookkeeping writes a
//!   `__cxa_exception` header into the heap memory preceding Rust's
//!   allocation. Rust's cleanup only needs the exception object itself.
//!
//! Rust's EH tables are only consulted under `-Cpanic=unwind`; `panic=abort`
//! codegen never references `$__rust_try`, so the shim is not spliced in.
pub const RUST_TRY_SHIM_ASM: &str = include_str!("eh_shim_asm.s");
