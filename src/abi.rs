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
    /// Passed as a QBE `:type` aggregate parameter (integer register ABI, e.g.
    /// i128). The caller passes a pointer annotated `:name`; the callee receives
    /// a pointer to a materialized buffer.
    Aggregate {
        name: String,
    },
}

/// Whether this call uses the platform C ABI rather than Rust's.
pub(crate) fn is_c_abi(conv: rustc_abi::CanonAbi) -> bool {
    !matches!(
        conv,
        rustc_abi::CanonAbi::Rust | rustc_abi::CanonAbi::RustCold
    )
}

pub(crate) fn arg_mode<'tcx>(
    tcx: TyCtxt<'tcx>,
    arg: &rustc_target::callconv::ArgAbi<'tcx, Ty<'tcx>>,
    c_abi: bool,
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
                // i128 passed as a QBE `:type` aggregate parameter (x0/x1),
                // matching the LLVM/AAPCS64 register ABI.
                QbeArgMode::Aggregate {
                    name: "qa16".to_string(),
                }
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
        PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. } => {
            if std::env::var_os("QBE_MBT_DBG_ARG").is_some() {
                eprintln!(
                    "DBG argmode size={} cabi={}",
                    arg.layout.size.bytes(),
                    c_abi
                );
            }
            let size = arg.layout.size.bytes();
            if c_abi && size > 16 {
                // The platform C ABI passes a large by-value aggregate as a pointer
                // to a caller-made copy, which is exactly what QBE's :type machinery
                // implements (together with AAPCS64 x8 for the matching return).
                QbeArgMode::Aggregate {
                    name: format!("qa{size}"),
                }
            } else {
                QbeArgMode::Indirect
            }
        }
    }
}

/// QBE-level signature of a function.
pub(crate) struct QbeFnSig {
    pub params: Vec<(String, QbeType)>,
    /// Per-parameter aggregate class override (aligned with `params`): Some(name)
    /// renders the param as `:name %p` (an aggregate passed by value).
    pub param_aggs: Vec<Option<String>>,
    pub ret: Option<QbeType>,
    /// Number of leading hidden sret parameters (0 or 1).
    pub sret: bool,
    /// If Some, the return is an aggregate passed via QBE `:type` (the type
    /// name, e.g. "qi128"); the IL result is an `l` pointer to a materialized
    /// temporary, and no hidden sret parameter is used.
    pub ret_agg: Option<String>,
}

/// Build a QBE aggregate body covering `size` bytes with integer (`l`/`w`)
/// fields: one `l` per full 8 bytes, then a `w` for a 1..=4-byte remainder or
/// an `l` for 5..=7. This reproduces the AAPCS64 integer aggregate return
/// (ceil(size/8) GPRs) while preserving the exact byte layout, so the caller
/// can blit the materialized buffer back into the Rust return place.
pub(crate) fn int_agg_body(size: u64) -> String {
    let mut fields: Vec<&str> = Vec::new();
    let mut rem = size;
    while rem >= 8 {
        fields.push("l");
        rem -= 8;
    }
    if rem > 0 {
        fields.push(if rem <= 4 { "w" } else { "l" });
    }
    format!("{{ {} }}", fields.join(", "))
}

/// Aggregate `:type` for a by-value aggregate return routed through QBE's
/// register/native return. Returns (type_name, size_bytes, type_body).
/// Handles i128/u128 (Direct), integer/pointer ScalarPairs, small C-ABI
/// register casts, and every aggregate larger than 16 bytes (Indirect, which
/// QBE returns through the AAPCS64 x8 pointer, matching LLVM).
pub(crate) fn ret_agg_info<'tcx>(fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> Option<(String, u64, String)> {
    let layout = fn_abi.ret.layout;
    let size = layout.size.bytes();
    // Every aggregate return larger than 16 bytes goes through QBE's :type
    // machinery, which puts the hidden result pointer in x8. That is what both
    // AAPCS64 and LLVM's Rust ABI do; using a hidden first *parameter* instead
    // (the old convention) disagreed with LLVM-compiled code by one register,
    // which broke proc-macro dylibs because libproc_macro is host-built.
    if size > 16 && matches!(fn_abi.ret.mode, PassMode::Indirect { .. }) {
        return Some((format!("qa{size}"), size, int_agg_body(size)));
    }
    if size == 0 || size > 16 {
        return None;
    }
    match fn_abi.ret.mode {
        PassMode::Direct(_) => {
            // Only i128 takes the aggregate path; ordinary scalars stay direct.
            let scalar = common::layout_scalar(layout)?;
            if !matches!(
                scalar.primitive(),
                rustc_abi::Primitive::Int(rustc_abi::Integer::I128, _)
            ) {
                return None;
            }
            Some((format!("qa{size}"), size, int_agg_body(size)))
        }
        PassMode::Pair(_, _) => {
            let (a, b, _off) = common::layout_scalar_pair(layout)?;
            // HFAs must use FP registers; leave them on the sret path for now.
            let is_float =
                |s: rustc_abi::Scalar| matches!(s.primitive(), rustc_abi::Primitive::Float(_));
            if is_float(a) || is_float(b) {
                return None;
            }
            Some((format!("qa{size}"), size, int_agg_body(size)))
        }
        PassMode::Cast { ref cast, .. } => {
            // C ABI aggregate return in a uniform register run.
            if !cast.prefix.is_empty() {
                return None;
            }
            let unit = cast.rest.unit;
            match unit.kind {
                // 9..=16 byte integer struct returned in x0/x1.
                rustc_abi::RegKind::Integer => {
                    Some((format!("qa{size}"), size, int_agg_body(size)))
                }
                // HFA (homogeneous float aggregate, 2..=4 elements) returned in
                // s0-s3 / d0-d3: QBE `:type { s, s, .. }` / `{ d, d, .. }`.
                rustc_abi::RegKind::Float => {
                    let us = unit.size.bytes();
                    let n = if us == 0 { 0 } else { (size / us) as usize };
                    if (2..=4).contains(&n) && (us == 4 || us == 8) {
                        let cls = if us == 4 { "s" } else { "d" };
                        let body = format!("{{ {} }}", vec![cls; n].join(", "));
                        Some((format!("qhfa{size}"), size, body))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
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
        // Multi-register (9..=16 byte) integer Cast returns are handled by
        // ret_agg_info via QBE `:type`; signal "not a single-register cast".
        return None;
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
        PassMode::Cast { .. } => cast_return_info(tcx, fn_abi).map(|(unit, _size, _off)| unit),
        PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. } => None,
    }
}

/// Whether the return value is passed through a hidden pointer.
pub(crate) fn ret_is_indirect<'tcx>(fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> bool {
    // Aggregates routed through QBE `:type` (i128 and integer ScalarPairs) use
    // register return, not sret.
    if ret_agg_info(fn_abi).is_some() {
        return false;
    }
    if let PassMode::Direct(_) = fn_abi.ret.mode
        && matches!(
            fn_abi.ret.layout.backend_repr,
            rustc_abi::BackendRepr::SimdVector { .. }
        )
    {
        return true;
    }
    matches!(
        fn_abi.ret.mode,
        PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. } | PassMode::Pair(_, _)
    )
}

pub(crate) fn signature<'tcx>(tcx: TyCtxt<'tcx>, fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> QbeFnSig {
    // Only the shapes we do not route through QBE :type are rejected: everything
    // else (including large by-value C aggregates and their returns) is handled.
    if is_c_abi(fn_abi.conv)
        && fn_abi.args.iter().any(|arg| {
            matches!(
                arg.mode,
                PassMode::Indirect { .. } | PassMode::IndirectUnsized { .. }
            ) && arg.layout.size.bytes() <= 16
        })
    {
        // FIXME(qbe-mbt): the platform C ABI passes aggregate returns in x8 and
        // aggregates by value through memory pointers whose placement is
        // defined by the target ABI. Our temporary convention (hidden first
        // pointer parameter) is only self-consistent for Rust ABI functions;
        // extern C aggregates need QBE's native :type aggregate support (M4).
        {
            let mut detail = String::new();
            for (i, arg) in fn_abi.args.iter().enumerate() {
                detail.push_str(&format!(
                    " arg{i}: {:?} size={} align={};",
                    arg.mode,
                    arg.layout.size.bytes(),
                    arg.layout.align.bytes()
                ));
            }
            detail.push_str(&format!(
                " ret: {:?} size={};",
                fn_abi.ret.mode,
                fn_abi.ret.layout.size.bytes()
            ));
            tcx.sess.dcx().fatal(format!(
                "qbe-mbt: extern C functions with aggregate arguments or return values need QBE :type support (M4):{detail}"
            ))
        };
    }
    let mut params: Vec<(String, QbeType)> = Vec::new();
    let mut param_aggs: Vec<Option<String>> = Vec::new();
    let sret = ret_is_indirect(fn_abi);
    if sret {
        // The hidden return pointer is just parameter p0; QbeValue::Param(0)
        // must render with the same name as the signature.
        params.push((format!("p{}", params.len()), QbeType::Ptr));
        param_aggs.push(None);
    }
    for arg in &fn_abi.args {
        match arg_mode(tcx, arg, is_c_abi(fn_abi.conv)) {
            QbeArgMode::Ignore => {}
            QbeArgMode::Direct(t) => {
                let n = params.len();
                params.push((format!("p{n}"), t));
                param_aggs.push(None);
            }
            QbeArgMode::Pair(a, b, _) => {
                let n = params.len();
                params.push((format!("p{n}"), a));
                params.push((format!("p{}", n + 1), b));
                param_aggs.push(None);
                param_aggs.push(None);
            }
            QbeArgMode::Indirect => {
                let n = params.len();
                params.push((format!("p{n}"), QbeType::Ptr));
                param_aggs.push(None);
            }
            QbeArgMode::Aggregate { name } => {
                let n = params.len();
                params.push((format!("p{n}"), QbeType::Ptr));
                param_aggs.push(Some(name));
            }
            QbeArgMode::Cast { unit, count, .. } => {
                for _ in 0..count {
                    let n = params.len();
                    params.push((format!("p{n}"), unit));
                    param_aggs.push(None);
                }
            }
        }
    }
    let ret = ret_mode(tcx, fn_abi);
    let ret_agg = ret_agg_info(fn_abi).map(|(n, _s, _b)| n);
    QbeFnSig {
        params,
        param_aggs,
        ret,
        sret,
        ret_agg,
    }
}

/// For a call site: the Rust type of the operand must be a scalar with this
/// QBE type, or the operand must be readable as a pair at the given offsets.
pub(crate) fn layout_scalar_qbe<'tcx>(
    tcx: TyCtxt<'tcx>,
    layout: TyAndLayout<'tcx>,
) -> Option<QbeType> {
    common::layout_scalar(layout).map(|s| common::scalar_to_qbe_type(tcx, s))
}
