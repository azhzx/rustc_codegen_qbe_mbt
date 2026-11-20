//! Translation of rustc's FnAbi to the QBE-level calling convention.
//!
//! Ported from cg_clif src/abi/pass_mode.rs. QBE only has w/l/s/d parameter and
//! result classes, so aggregate ABI lowering has to be done here:
//!
//! * Direct scalar arguments become one QBE scalar parameter;
//! * ScalarPair arguments become two scalar parameters;
//! * Indirect arguments become one pointer parameter (the caller passes the
//!   address of the operand place);
//! * a Direct scalar return becomes a single QBE result;
//! * an Indirect return becomes a leading hidden pointer parameter (sret);
//! * PassMode::Cast and ScalarPair returns are not implemented yet (FIXME).
//!
//! The convention for Rust ABI functions is our own (all crates compiled by
//! this backend agree); extern "C" functions must match the platform C ABI,
//! which is what the PassMode mapping encodes.

use rustc_abi::Size;
use rustc_middle::ty::layout::TyAndLayout;
use rustc_target::callconv::{FnAbi, PassMode};

use crate::common;
use crate::module::QbeType;
use crate::prelude::*;

/// How one argument is passed in the QBE-level signature.
#[derive(Clone, Debug)]
pub(crate) enum QbeArgMode {
    Ignore,
    Direct(QbeType),
    /// Two scalars, the second located at b_offset in memory.
    Pair(QbeType, QbeType, Size),
    /// Passed by reference: one pointer argument.
    Indirect,
}

pub(crate) fn arg_mode<'tcx>(
    tcx: TyCtxt<'tcx>,
    arg: &rustc_target::callconv::ArgAbi<'tcx, Ty<'tcx>>,
) -> QbeArgMode {
    match arg.mode {
        PassMode::Ignore => QbeArgMode::Ignore,
        PassMode::Direct(_) => match common::layout_scalar(arg.layout) {
            Some(scalar) => QbeArgMode::Direct(common::scalar_to_qbe_type(tcx, scalar)),
            None => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: Direct ArgAbi without a scalar layout"),
        },
        PassMode::Pair(_, _) => match common::layout_scalar_pair(arg.layout) {
            Some((a, b, off)) => QbeArgMode::Pair(
                common::scalar_to_qbe_type(tcx, a),
                common::scalar_to_qbe_type(tcx, b),
                off,
            ),
            None => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: Pair ArgAbi without a scalar-pair layout"),
        },
        // FIXME(qbe-mbt): PassMode::Cast (C ABI small structs, some small
        // integer APIs) needs the rustc CastTarget lowering; M2.
        PassMode::Cast { .. } => {
            tcx.sess.dcx().fatal(
                "qbe-mbt: PassMode::Cast is not implemented yet (M2); this function signature cannot be compiled",
            )
        }
        PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. } => QbeArgMode::Indirect,
    }
}

/// QBE-level signature of a function.
pub(crate) struct QbeFnSig {
    pub params: Vec<(String, QbeType)>,
    pub ret: Option<QbeType>,
    /// Number of leading hidden sret parameters (0 or 1).
    pub sret: bool,
}

pub(crate) fn ret_mode<'tcx>(tcx: TyCtxt<'tcx>, fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> Option<QbeType> {
    match fn_abi.ret.mode {
        PassMode::Ignore => None,
        PassMode::Direct(_) => match common::layout_scalar(fn_abi.ret.layout) {
            Some(scalar) => Some(common::scalar_to_qbe_type(tcx, scalar)),
            None => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: Direct return without a scalar layout"),
        },
        // FIXME(qbe-mbt): ScalarPair returns (u128 and small register pairs)
        // need a two-value return, which QBE IR cannot express. Our convention
        // will use a hidden sret pointer; callers/callees compiled by this
        // backend agree, but LLVM-compiled code does not (custom sysroot is M3).
        PassMode::Pair(_, _) => tcx
            .sess
            .dcx()
            .fatal("qbe-mbt: ScalarPair returns are not implemented yet (M3)"),
        PassMode::Cast { .. } => tcx
            .sess
            .dcx()
            .fatal("qbe-mbt: Cast returns are not implemented yet (M2)"),
        PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. } => None,
    }
}

/// Whether the return value is passed through a hidden pointer.
pub(crate) fn ret_is_indirect<'tcx>(fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> bool {
    matches!(fn_abi.ret.mode, PassMode::Indirect { .. })
}

pub(crate) fn signature<'tcx>(tcx: TyCtxt<'tcx>, fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> QbeFnSig {
    if !matches!(
        fn_abi.conv,
        rustc_abi::CanonAbi::Rust | rustc_abi::CanonAbi::RustCold
    ) && (ret_is_indirect(fn_abi)
        || fn_abi.args.iter().any(|arg| {
            matches!(
                arg.mode,
                PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. }
            )
        }))
    {
        // FIXME(qbe-mbt): the platform C ABI passes aggregate returns in x8 and
        // aggregates by value through memory pointers whose placement is
        // defined by the target ABI. Our temporary convention (hidden first
        // pointer parameter) is only self-consistent for Rust ABI functions;
        // extern C aggregates need QBE's native :type aggregate support (M4).
        tcx.sess.dcx().fatal(
            "qbe-mbt: extern C functions with aggregate arguments or return values need QBE :type support (M4)",
        );
    }
    let mut params = Vec::new();
    let sret = ret_is_indirect(fn_abi);
    if sret {
        // The hidden return pointer is just parameter p0; QbeValue::Param(0)
        // must render with the same name as the signature.
        params.push((format!("p{}", params.len()), QbeType::Ptr));
    }
    for arg in &fn_abi.args {
        match arg_mode(tcx, arg) {
            QbeArgMode::Ignore => {}
            QbeArgMode::Direct(t) => {
                let n = params.len();
                params.push((format!("p{n}"), t));
            }
            QbeArgMode::Pair(a, b, _) => {
                let n = params.len();
                params.push((format!("p{n}"), a));
                params.push((format!("p{}", n + 1), b));
            }
            QbeArgMode::Indirect => {
                let n = params.len();
                params.push((format!("p{n}"), QbeType::Ptr));
            }
        }
    }
    let ret = ret_mode(tcx, fn_abi);
    QbeFnSig { params, ret, sret }
}

/// For a call site: the Rust type of the operand must be a scalar with this
/// QBE type, or the operand must be readable as a pair at the given offsets.
pub(crate) fn layout_scalar_qbe<'tcx>(
    tcx: TyCtxt<'tcx>,
    layout: TyAndLayout<'tcx>,
) -> Option<QbeType> {
    common::layout_scalar(layout).map(|s| common::scalar_to_qbe_type(tcx, s))
}
