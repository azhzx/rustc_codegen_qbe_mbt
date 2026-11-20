//! Re-exports of the rustc internal crates and our IR types, mirroring the
//! cg_clif prelude (src/prelude.rs) with the Cranelift items replaced by the
//! QBE module/function types.

pub(crate) use rustc_abi::{FieldIdx, Size, VariantIdx};
pub(crate) use rustc_data_structures::fx::FxHashMap;
pub(crate) use rustc_hir::def_id::{DefId, LOCAL_CRATE};
pub(crate) use rustc_index::Idx;
pub(crate) use rustc_middle::mir::{self, *};
pub(crate) use rustc_middle::ty::layout::{LayoutOf, TyAndLayout};
pub(crate) use rustc_middle::ty::{
    self, FloatTy, Instance, InstanceKind, IntTy, Ty, TyCtxt, UintTy,
};
pub(crate) use rustc_span::{Span, Symbol, bug, span_bug, sym};

pub(crate) use crate::base::{CodegenCx, FunctionCx};
pub(crate) use crate::module::{QbeBlock, QbeFunction, QbeModule, QbeType, QbeValue};
