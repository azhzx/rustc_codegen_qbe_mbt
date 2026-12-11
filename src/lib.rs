//! rustc codegen backend that lowers MIR to QBE IL and compiles it through the
//! qbe.mbt C ABI.
//!
//! The structure mirrors rust-lang/rustc_codegen_cranelift (cg_clif):
//! lib.rs implements rustc_codegen_ssa's CodegenBackend and hands the actual
//! crate codegen to driver/aot.rs, which codes one codegen unit at a time.
//! Instead of Cranelift IR we emit QBE IL text (module.rs/function.rs) and let
//! qbe.mbt emit a Mach-O arm64 object (M0/M1: via the FFI compile_object).

#![feature(rustc_private)]
#![allow(internal_features)]
#![warn(rust_2018_idioms)]
#![warn(unreachable_pub)]

extern crate rustc_abi;
extern crate rustc_ast;
extern crate rustc_codegen_ssa;
extern crate rustc_data_structures;
extern crate rustc_driver;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_index;
extern crate rustc_log;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;
extern crate rustc_symbol_mangling;
extern crate rustc_target;

use std::any::Any;

use rustc_codegen_ssa::traits::CodegenBackend;
use rustc_codegen_ssa::{CompiledModules, CrateInfo, TargetConfig, back};
use rustc_data_structures::unord::UnordSet;
use rustc_middle::dep_graph::WorkProductMap;
use rustc_session::config::OutputFilenames;
use rustc_session::{CodegenBackendInit, EarlySession, IncrCompSession, Session};
use rustc_span::Symbol;
use rustc_target::spec::{Arch, Os};

use crate::prelude::*;

mod abi;
mod allocator;
mod base;
mod cast;
mod common;
mod constant;
mod driver;
mod eh_shim;
mod linkage;
mod module;
mod prelude;

pub struct QbeCodegenBackend;

impl CodegenBackend for QbeCodegenBackend {
    fn name(&self) -> &'static str {
        "qbe_mbt"
    }

    fn init(&mut self, sess: &EarlySession) -> CodegenBackendInit {
        use rustc_session::config::{InstrumentCoverage, LtoCli};

        match (sess.target.requires_lto, sess.early_lto()) {
            (true, _) | (false, LtoCli::Yes | LtoCli::Fat | LtoCli::NoParam | LtoCli::Thin) => sess
                .dcx()
                .fatal("LTO is not supported by rustc_codegen_qbe_mbt"),
            (false, LtoCli::Unspecified | LtoCli::No) => {}
        }

        if sess.opts.cg.instrument_coverage() != InstrumentCoverage::No {
            sess.dcx().fatal(
                "-Cinstrument-coverage is LLVM specific and not supported by rustc_codegen_qbe_mbt",
            );
        }

        CodegenBackendInit {
            global_backend_features: vec![],
            replaced_rustc_intrinsics: vec![],
            fallback_rustc_intrinsics: vec![],
            thin_lto_supported: false,
        }
    }

    fn target_config(&self, sess: &EarlySession) -> TargetConfig {
        // FIXME(qbe-mbt): only the AArch64 Apple target is implemented (the
        // qbe.mbt C ABI currently emits arm64 only). Other targets are rejected
        // by driver/aot.rs::make_module.
        let target_features = match sess.target.arch {
            Arch::AArch64 => match &sess.target.os {
                Os::None => vec![],
                Os::MacOs => vec![
                    Symbol::intern("neon"),
                    Symbol::intern("fp-armv8"),
                    Symbol::intern("aes"),
                    Symbol::intern("sha2"),
                    Symbol::intern("sha3"),
                ],
                _ => vec![Symbol::intern("neon")],
            },
            _ => vec![],
        };

        TargetConfig {
            internal_target_features: UnordSet::from_iter(target_features),
            // QBE has no f16/f128 types.
            has_reliable_f16: false,
            has_reliable_f16_math: false,
            has_reliable_f16b: false,
            has_reliable_f128: false,
            has_reliable_f128_math: false,
        }
    }

    fn print_version(&self) {
        println!("rustc_codegen_qbe_mbt {}", env!("CARGO_PKG_VERSION"));
    }

    fn has_mnemonic(&self, sess: &Session, mnemonic: &str) -> bool {
        mnemonic == "ret" && sess.target.arch == Arch::AArch64
    }

    fn target_cpu(&self, sess: &Session) -> String {
        match sess.opts.cg.target_cpu {
            Some(ref name) => name.clone(),
            None => sess.target.cpu.as_ref().to_owned(),
        }
    }

    fn codegen_crate(&self, tcx: TyCtxt<'_>) -> Box<dyn Any> {
        Box::new(rustc_codegen_ssa::base::codegen_crate(
            driver::aot::AotDriver,
            tcx,
        ))
    }

    fn join_codegen(
        &self,
        ongoing_codegen: Box<dyn Any>,
        sess: &Session,
        incr_comp_session: Option<&IncrCompSession>,
        _outputs: &OutputFilenames,
        crate_info: &CrateInfo,
    ) -> (CompiledModules, WorkProductMap) {
        ongoing_codegen
            .downcast::<rustc_codegen_ssa::back::write::OngoingCodegen<driver::aot::AotDriver>>()
            .unwrap()
            .join(sess, incr_comp_session, crate_info)
    }
}

/// Entry point loaded by rustc for -Zcodegen-backend=<dylib>.
#[unsafe(no_mangle)]
pub fn __rustc_codegen_backend() -> Box<dyn CodegenBackend> {
    Box::new(QbeCodegenBackend)
}
