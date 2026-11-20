//! Mapping from rustc linkage/visibility to QBE linkage.
//!
//! Ported from cg_clif src/linkage.rs. QBE only has local vs exported symbols
//! in its text form; weak/linkonce linkage needs asm post-processing, which is
//! a FIXME (see docs/limitations.md).

use rustc_hir::def_id::DefId;

/// How a symbol is declared in the QBE module.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QbeLinkage {
    /// Exported (globl) definition.
    External,
    /// Local definition.
    Internal,
}

pub fn get_linkage(export: bool) -> QbeLinkage {
    if export {
        QbeLinkage::External
    } else {
        QbeLinkage::Internal
    }
}

/// FIXME(qbe-mbt): rustc distinguishes External/Internal/ExternalWeak/
/// AvailableExternally/LinkOnce*/WeakAny etc. QBE IL text can only express
/// local vs export today, so monomorphized/inline items are emitted as local
/// (they are only needed within a crate when -Ccodegen-units=1; cross-crate
/// duplicates need weak symbols, tracked as an M4 task).
pub fn needs_export(def_id: DefId) -> bool {
    let _ = def_id;
    true
}
