//! Allocator shims, adapted from cg_clif src/allocator.rs.
//!
//! rustc asks the backend to emit one C-ABI wrapper per allocator method:
//! __rust_alloc calls __rdl_alloc, and so on. The __rdl_* functions live in the
//! alloc crate (compiled separately), so the wrappers are simple direct calls.

use rustc_ast::expand::allocator::{
    AllocatorMethod, AllocatorTy, NO_ALLOC_SHIM_IS_UNSTABLE, default_fn_name, global_fn_name,
};
use rustc_symbol_mangling::mangle_internal_symbol;

use crate::module::{QbeModule, QbeType, QbeValue};
use crate::prelude::*;

pub(crate) fn codegen(tcx: TyCtxt<'_>, module: &mut QbeModule, methods: &[AllocatorMethod]) {
    for method in methods {
        let mut params: Vec<(String, QbeType)> = Vec::new();
        for input in method.inputs.iter() {
            match input.ty {
                AllocatorTy::Layout => {
                    params.push((format!("p{}", params.len()), QbeType::Ptr));
                    params.push((format!("p{}", params.len()), QbeType::Ptr));
                }
                AllocatorTy::Ptr | AllocatorTy::Usize => {
                    params.push((format!("p{}", params.len()), QbeType::Ptr));
                }
                AllocatorTy::Never | AllocatorTy::ResultPtr | AllocatorTy::Unit => tcx
                    .sess
                    .dcx()
                    .fatal("qbe-mbt: invalid allocator argument type"),
            }
        }
        let ret = match method.output {
            AllocatorTy::ResultPtr => Some(QbeType::Ptr),
            AllocatorTy::Unit => None,
            AllocatorTy::Never => None,
            AllocatorTy::Layout | AllocatorTy::Usize | AllocatorTy::Ptr => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: invalid allocator result type"),
        };
        let from = mangle_internal_symbol(tcx, &global_fn_name(method.name));
        let to = mangle_internal_symbol(tcx, &default_fn_name(method.name));
        let id = module.declare_function(&from, params.clone(), ret, true);
        let f = module.function_mut(id);
        let block = f.new_block();
        f.switch_to_block(block);
        let args: Vec<(QbeType, QbeValue)> = params
            .iter()
            .enumerate()
            .map(|(i, (_, t))| (*t, QbeValue::Param(i as u32)))
            .collect();
        let result = f.emit_call(&to, ret, &args);
        f.ret(result);
    }

    let name = mangle_internal_symbol(tcx, NO_ALLOC_SHIM_IS_UNSTABLE);
    let id = module.declare_function(&name, Vec::new(), None, true);
    let f = module.function_mut(id);
    let block = f.new_block();
    f.switch_to_block(block);
    f.ret(None);
}
