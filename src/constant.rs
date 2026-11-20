//! Constants, statics and vtable data.
//!
//! Ported from cg_clif src/constant.rs. FIXME(qbe-mbt): the M0/M1 subset only
//! handles scalar constants and byte-string data; aggregate statics/vtables
//! with relocations are the next milestone (QBE data supports
//! "data $x = { l $sym+off }", so this is a lowering task, not an IR limit).

use crate::prelude::*;

pub fn codegen_static(_cx: &mut crate::base::CodegenCx<'_>, _def_id: DefId) {
    // FIXME(qbe-mbt): emit a QBE data definition for the static.
    unimplemented!("qbe-mbt: codegen_static is not implemented yet (M2)")
}
