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
    /// C ABI cast target: a run of uniform scalar registers (integer or float).
    /// Currently only prefix-free uniform casts are supported.
    Cast {
        unit: QbeType,
        unit_size: u64,
        count: usize,
        base_offset: u64,
    },
}

pub(crate) fn arg_mode<'tcx>(
    tcx: TyCtxt<'tcx>,
    arg: &rustc_target::callconv::ArgAbi<'tcx, Ty<'tcx>>,
) -> QbeArgMode {
    match arg.mode {
        PassMode::Ignore => QbeArgMode::Ignore,
        PassMode::Direct(_) => match common::layout_scalar(arg.layout) {
            _ if matches!(
                arg.layout.backend_repr,
                rustc_abi::BackendRepr::SimdVector { .. }
            ) =>
            {
                // QBE has no SIMD registers. SIMD values are passed by
                // reference under our Rust-ABI convention (M3 workaround; not
                // the platform C ABI).
                QbeArgMode::Indirect
            }
            Some(scalar)
                if matches!(
                    scalar.primitive(),
                    rustc_abi::Primitive::Int(rustc_abi::Integer::I128, _)
                ) =>
            {
                // i128 is passed as a pointer to a 16-byte temporary under our
                // Rust-ABI convention (see docs/limitations.md); this is not
                // the platform C ABI.
                QbeArgMode::Indirect
            }
            Some(scalar) => QbeArgMode::Direct(common::scalar_to_qbe_type(tcx, scalar)),
            None => tcx.sess.dcx().fatal(format!(
                "qbe-mbt: Direct ArgAbi without a scalar layout in crate {}: {:?}",
                tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE),
                arg.layout
            )),
        },
        PassMode::Pair(_, _) => match common::layout_scalar_pair(arg.layout) {
            Some((a, b, off)) => {
                let a_ty = common::scalar_to_qbe_type(tcx, a);
                let b_ty = common::scalar_to_qbe_type(tcx, b);
                if a_ty == crate::module::QbeType::I128 || b_ty == crate::module::QbeType::I128 {
                    // A ScalarPair with 128-bit components is passed by
                    // reference under our Rust-ABI convention (QBE has no
                    // multi-register values). This is deeper than 16 bytes and
                    // therefore not the platform C ABI either.
                    QbeArgMode::Indirect
                } else {
                    QbeArgMode::Pair(a_ty, b_ty, off)
                }
            }
            None => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: Pair ArgAbi without a scalar-pair layout"),
        },
        // FIXME(qbe-mbt): PassMode::Cast (C ABI small structs, some small
        // integer APIs) needs the rustc CastTarget lowering; M2.
        PassMode::Cast { ref cast, .. } => {
            // FIXME(qbe-mbt): only prefix-free uniform casts are implemented.
            // Mixed prefix/rest casts and HFA (float) casts need the full
            // rustc CastTarget lowering (M4).
            if !cast.prefix.is_empty() {
                tcx.sess.dcx().fatal(
                    "qbe-mbt: PassMode::Cast with prefix registers is not implemented yet (M4)",
                );
            }
            let reg = cast.rest.unit;
            let unit_size = reg.size.bytes();
            let total = cast.rest.total.bytes();
            if unit_size == 0 || total % unit_size != 0 {
                tcx.sess.dcx().fatal("qbe-mbt: invalid uniform cast target");
            }
            let unit = match (reg.kind, unit_size) {
                // Integer registers are always passed in an x register. The
                // callee/caller pack/unpack non-power-of-two byte widths
                // through an 8-byte temporary (C ABI pads the value).
                (rustc_abi::RegKind::Integer, 1..=8) => QbeType::I64,
                (rustc_abi::RegKind::Float, 4) => QbeType::F32,
                (rustc_abi::RegKind::Float, 8) => QbeType::F64,
                (kind, size) => tcx.sess.dcx().fatal(format!(
                    "qbe-mbt: unsupported cast register {kind:?} of size {size}"
                )),
            };
            QbeArgMode::Cast {
                unit,
                unit_size,
                count: (total / unit_size) as usize,
                base_offset: cast.rest_offset.unwrap_or(rustc_abi::Size::ZERO).bytes(),
            }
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

/// If the return value uses the C ABI Cast mode with a single uniform
/// register, return (unit type, unit byte size, offset). Multi-register returns
/// are not representable in QBE's single return class yet.
pub(crate) fn cast_return_info<'tcx>(
    tcx: TyCtxt<'tcx>,
    fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
) -> Option<(QbeType, u64, u64)> {
    let PassMode::Cast { cast, .. } = &fn_abi.ret.mode else {
        return None;
    };
    if !cast.prefix.is_empty() {
        tcx.sess
            .dcx()
            .fatal("qbe-mbt: Cast returns with prefix registers are not implemented yet (M4)");
    }
    let reg = cast.rest.unit;
    let unit_size = reg.size.bytes();
    let total = cast.rest.total.bytes();
    if total > 8 {
        tcx.sess
            .dcx()
            .fatal("qbe-mbt: multi-register Cast returns are not implemented yet (M4)");
    }
    let unit = match (reg.kind, unit_size) {
        (rustc_abi::RegKind::Integer, 1..=8) => QbeType::I64,
        (rustc_abi::RegKind::Float, 4) => QbeType::F32,
        (rustc_abi::RegKind::Float, 8) => QbeType::F64,
        (kind, size) => tcx.sess.dcx().fatal(format!(
            "qbe-mbt: unsupported cast return register {kind:?} of size {size}"
        )),
    };
    Some((
        unit,
        unit_size,
        cast.rest_offset.unwrap_or(rustc_abi::Size::ZERO).bytes(),
    ))
}

pub(crate) fn ret_mode<'tcx>(tcx: TyCtxt<'tcx>, fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> Option<QbeType> {
    match fn_abi.ret.mode {
        PassMode::Ignore => None,
        PassMode::Direct(_) => match common::layout_scalar(fn_abi.ret.layout) {
            _ if matches!(
                fn_abi.ret.layout.backend_repr,
                rustc_abi::BackendRepr::SimdVector { .. }
            ) =>
            {
                None
            }
            Some(scalar)
                if matches!(
                    scalar.primitive(),
                    rustc_abi::Primitive::Int(rustc_abi::Integer::I128, _)
                ) =>
            {
                None
            }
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
        // Two-register Rust ABI returns (slices, &str, small tuples) use our
        // hidden-pointer convention internally so they return through memory.
        // This is self-consistent for Rust ABI functions compiled by this
        // backend; extern C pair returns are rejected below.
        PassMode::Pair(_, _) => None,
        PassMode::Cast { .. } => Some(
            cast_return_info(tcx, fn_abi)
                .expect("Cast return without cast info")
                .0,
        ),
        PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. } => None,
    }
}

/// Whether the return value is passed through a hidden pointer.
pub(crate) fn ret_is_indirect<'tcx>(fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> bool {
    if let PassMode::Direct(_) = fn_abi.ret.mode
        && (matches!(
            fn_abi.ret.layout.backend_repr,
            rustc_abi::BackendRepr::SimdVector { .. }
        ) || common::layout_scalar(fn_abi.ret.layout).is_some_and(|scalar| {
            matches!(
                scalar.primitive(),
                rustc_abi::Primitive::Int(rustc_abi::Integer::I128, _)
            )
        }))
    {
        return true;
    }
    matches!(
        fn_abi.ret.mode,
        PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. } | PassMode::Pair(_, _)
    )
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
            QbeArgMode::Cast { unit, count, .. } => {
                for _ in 0..count {
                    let n = params.len();
                    params.push((format!("p{n}"), unit));
                }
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
