# Third-party notices

rustc_codegen_qbe_mbt is licensed under Apache-2.0 OR MIT.

## rustc_codegen_cranelift (cg_clif)

The backend architecture, the rustc_codegen_ssa driver, the ABI mapping, the
MIR traversal skeleton and parts of the build/test layout are adapted from
rust-lang/rustc_codegen_cranelift, which is dual-licensed Apache-2.0 OR MIT.
The original copyright notices are preserved in LICENSE-APACHE and LICENSE-MIT.
Adapted files:

- src/lib.rs (CodegenBackend implementation)
- src/driver/aot.rs (AOT codegen driver)
- src/abi/mod.rs, src/abi/pass_mode.rs (FnAbi/PassMode mapping)
- src/base.rs, src/common.rs, src/cast.rs, src/constant.rs, src/linkage.rs
- (planned) build_system/, y.sh and scripts/ wrappers

Cranelift-specific code was removed; the IR layer is replaced by QBE IL text.

## QBE

The vendored QBE compiler (vendor/qbe, copied into the qbe.mbt submodule) is by
Quentin Carbonneaux and contributors, licensed MIT.

## qbe.mbt

vendor/qbe.mbt is https://github.com/azhzx/qbe.mbt (Apache-2.0), pinned by the
git submodule. The C ABI entry points (include/qbe_builder.h,
ir_builder_capi/capi.mbt) and the MoonBit runtime setup are used as-is.

## qopple

qbe-mbt-ffi/build.rs and qbe-mbt-ffi/src/shim.c are adapted from the qopple
project's Rust FFI layer (Apache-2.0): they build the MoonBit C API archive and
bridge MoonBit Bytes to plain pointers.
