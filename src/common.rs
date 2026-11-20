//! Layout and FnAbi helpers, ported from cg_clif src/common.rs.
//!
//! cg_clif monomorphizes every layout query with the fully-monomorphized
//! typing env; the same wrapper is used here so that layout/FnAbi errors are
//! reported the way rustc expects.

use rustc_abi::{Float, Integer, Primitive, Scalar, Size};
use rustc_middle::ty::layout::{
    self, FnAbiError, FnAbiOf, FnAbiOfHelpers, FnAbiRequest, HasTypingEnv, LayoutError, LayoutOf,
    LayoutOfHelpers, TyAndLayout, codegen_handle_fn_abi_err,
};
use rustc_span::Span;
use rustc_target::callconv::FnAbi;
use rustc_target::spec::{HasTargetSpec, Target};

use crate::module::QbeType;
use crate::prelude::*;

pub(crate) struct FullyMonomorphizedLayoutCx<'tcx>(pub(crate) TyCtxt<'tcx>);

impl<'tcx> LayoutOfHelpers<'tcx> for FullyMonomorphizedLayoutCx<'tcx> {
    #[inline]
    fn handle_layout_err(&self, err: LayoutError<'tcx>, span: Span, ty: Ty<'tcx>) -> ! {
        if let LayoutError::SizeOverflow(_)
        | LayoutError::InvalidSimd { .. }
        | LayoutError::ReferencesError(_) = err
        {
            self.0.sess.dcx().span_fatal(span, err.to_string())
        } else {
            self.0
                .sess
                .dcx()
                .span_fatal(span, format!("failed to get layout for {ty}: {err}"))
        }
    }
}

impl<'tcx> FnAbiOfHelpers<'tcx> for FullyMonomorphizedLayoutCx<'tcx> {
    #[inline]
    fn handle_fn_abi_err(
        &self,
        err: FnAbiError<'tcx>,
        span: Span,
        fn_abi_request: FnAbiRequest<'tcx>,
    ) -> ! {
        codegen_handle_fn_abi_err(self.0, err, span, fn_abi_request).raise_fatal()
    }
}

impl<'tcx> layout::HasTyCtxt<'tcx> for FullyMonomorphizedLayoutCx<'tcx> {
    fn tcx<'b>(&'b self) -> TyCtxt<'tcx> {
        self.0
    }
}

impl<'tcx> rustc_abi::HasDataLayout for FullyMonomorphizedLayoutCx<'tcx> {
    fn data_layout(&self) -> &rustc_abi::TargetDataLayout {
        &self.0.data_layout
    }
}

impl<'tcx> layout::HasTypingEnv<'tcx> for FullyMonomorphizedLayoutCx<'tcx> {
    fn typing_env(&self) -> ty::TypingEnv<'tcx> {
        ty::TypingEnv::fully_monomorphized()
    }
}

impl<'tcx> HasTargetSpec for FullyMonomorphizedLayoutCx<'tcx> {
    fn target_spec(&self) -> &Target {
        &self.0.sess.target
    }
}

impl<'tcx> FullyMonomorphizedLayoutCx<'tcx> {
    pub(crate) fn layout_of(self, ty: Ty<'tcx>) -> TyAndLayout<'tcx> {
        LayoutOf::layout_of(&self, ty)
    }

    pub(crate) fn fn_abi_of_instance(
        self,
        instance: Instance<'tcx>,
        extra_args: &'tcx ty::List<Ty<'tcx>>,
    ) -> &'tcx FnAbi<'tcx, Ty<'tcx>> {
        <Self as FnAbiOf<'tcx>>::fn_abi_of_instance(&self, instance, extra_args)
    }

    pub(crate) fn fn_abi_of_fn_ptr(
        self,
        sig: ty::PolyFnSig<'tcx>,
        extra_args: &'tcx ty::List<Ty<'tcx>>,
    ) -> &'tcx FnAbi<'tcx, Ty<'tcx>> {
        <Self as FnAbiOf<'tcx>>::fn_abi_of_fn_ptr(&self, sig, extra_args)
    }
}

pub(crate) fn layout_of<'tcx>(tcx: TyCtxt<'tcx>, ty: Ty<'tcx>) -> TyAndLayout<'tcx> {
    FullyMonomorphizedLayoutCx(tcx).layout_of(ty)
}

pub(crate) fn fn_abi_of_instance<'tcx>(
    tcx: TyCtxt<'tcx>,
    instance: Instance<'tcx>,
) -> &'tcx FnAbi<'tcx, Ty<'tcx>> {
    FullyMonomorphizedLayoutCx(tcx).fn_abi_of_instance(instance, ty::List::empty())
}

pub(crate) fn fn_abi_of_fn_ptr<'tcx>(
    tcx: TyCtxt<'tcx>,
    sig: ty::PolyFnSig<'tcx>,
) -> &'tcx FnAbi<'tcx, Ty<'tcx>> {
    FullyMonomorphizedLayoutCx(tcx).fn_abi_of_fn_ptr(sig, ty::List::empty())
}

pub(crate) fn pointer_ty(tcx: TyCtxt<'_>) -> QbeType {
    match tcx.data_layout.pointer_size().bits() {
        64 => QbeType::Ptr,
        32 => QbeType::I32,
        bits => bug!("qbe-mbt: unknown pointer size {bits}"),
    }
}

/// QBE type for a rustc scalar. QBE has no 2/16-byte scalar classes, so f16,
/// f128, i128 and SIMD go through the unimplemented path with a clear message.
pub(crate) fn scalar_to_qbe_type(tcx: TyCtxt<'_>, scalar: Scalar) -> QbeType {
    match scalar.primitive() {
        Primitive::Int(int, _signed) => match int {
            Integer::I8 => QbeType::I8,
            Integer::I16 => QbeType::I16,
            Integer::I32 => QbeType::I32,
            Integer::I64 => QbeType::I64,
            // FIXME(qbe-mbt): i128 needs a two-register representation
            // (pair of l values); tracked for M2.
            Integer::I128 => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: i128 scalars are not implemented yet (M2)"),
        },
        Primitive::Float(float) => match float {
            Float::F32 => QbeType::F32,
            Float::F64 => QbeType::F64,
            // FIXME(qbe-mbt): QBE has no f16/f128 types.
            Float::F16 | Float::F16B | Float::F128 => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: f16/f128 are not supported by QBE"),
            Float::X87F80 | Float::PpcF128 => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: x87/ppc float types are not supported"),
        },
        Primitive::Pointer(_) => pointer_ty(tcx),
    }
}

/// Scalar representation of a layout, if it is a single scalar.
pub(crate) fn layout_scalar<'tcx>(layout: TyAndLayout<'tcx>) -> Option<Scalar> {
    match layout.backend_repr {
        rustc_abi::BackendRepr::Scalar(scalar) => Some(scalar),
        _ => None,
    }
}

/// Scalar pair representation (a, b, b_offset) of a layout, if any.
pub(crate) fn layout_scalar_pair<'tcx>(
    layout: TyAndLayout<'tcx>,
) -> Option<(Scalar, Scalar, Size)> {
    match layout.backend_repr {
        rustc_abi::BackendRepr::ScalarPair { a, b, b_offset } => Some((a, b, b_offset)),
        _ => None,
    }
}

/// QBE type for a Rust type when it is a single scalar.
pub(crate) fn ty_scalar_qbe_type<'tcx>(tcx: TyCtxt<'tcx>, ty: Ty<'tcx>) -> Option<QbeType> {
    let layout = layout_of(tcx, ty);
    layout_scalar(layout).map(|s| scalar_to_qbe_type(tcx, s))
}

/// Signedness of a Rust integer type (Bool/Char count as unsigned).
pub(crate) fn ty_is_signed(ty: Ty<'_>) -> bool {
    matches!(ty.kind(), ty::Int(_))
}
