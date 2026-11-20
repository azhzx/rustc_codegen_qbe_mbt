//! Codegen drivers: walk the mono items of a codegen unit and write objects.

pub(crate) mod aot;

use rustc_middle::mono::{MonoItem, MonoItemData};
use rustc_middle::ty::{Instance, TyCtxt};

use crate::prelude::*;

/// Declare the functions of a codegen unit before their bodies are emitted, so
/// that forward references in the QBE module are valid.
///
/// FIXME(qbe-mbt): mirrors cg_clif predefine_mono_items; needs the linkage and
/// FnAbi -> QBE signature mapping from the ABI milestone.
pub(crate) fn predefine_mono_items<'tcx>(
    tcx: TyCtxt<'tcx>,
    _module: &mut crate::module::QbeModule,
    mono_items: &[(MonoItem<'tcx>, MonoItemData)],
) {
    let _ = (tcx, mono_items);
}
