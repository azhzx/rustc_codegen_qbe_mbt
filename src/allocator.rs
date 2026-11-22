//! Allocator shims, adapted from cg_clif src/allocator.rs.
//!
//! For the default System allocator these wrappers call libc directly:
//! malloc/free/realloc/calloc, with posix_memalign for over-aligned
//! allocations. Calling __rdl_alloc instead goes through a
//! Result<*mut u8, AllocError> return that is not yet ABI-compatible with
//! this backend's aggregate lowering.
//!
//! FIXME(qbe-mbt): a user #[global_allocator] still gets these libc wrappers,
//! not the custom allocator methods. Supporting custom allocators needs the
//! AllocatorMethod special/global distinction wired through this function.

use rustc_ast::expand::allocator::{
    AllocatorMethod, AllocatorTy, NO_ALLOC_SHIM_IS_UNSTABLE, SpecialAllocatorMethod,
    default_fn_name, global_fn_name,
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
        let id = module.declare_function(&from, params.clone(), ret, true);
        let f = module.function_mut(id);
        let block = f.new_block();
        f.switch_to_block(block);
        let p = |i: usize| QbeValue::Param(i as u32);
        // A user #[global_allocator] provides its own alloc/default methods;
        // call them directly. Only the default System allocator falls back to
        // libc (its __rdl_* wrappers use an ABI we do not lower yet).
        let to = mangle_internal_symbol(tcx, &default_fn_name(method.name));
        if !to.contains("rdl_") {
            let args: Vec<(QbeType, QbeValue)> = params
                .iter()
                .enumerate()
                .map(|(i, (_, t))| (*t, QbeValue::Param(i as u32)))
                .collect();
            let result = f.emit_call(&to, ret, &args);
            f.ret(result);
            continue;
        }
        match method.special {
            Some(SpecialAllocatorMethod::Alloc) => {
                let size = p(0);
                let align = p(1);
                let small = f.emit_bin("culel", QbeType::Ptr, align.clone(), QbeValue::Int(16));
                let small_b = f.new_block();
                let large_b = f.new_block();
                f.jnz(small, small_b, large_b);
                f.switch_to_block(small_b);
                let ptr = f.emit_call(
                    "malloc",
                    Some(QbeType::Ptr),
                    &[(QbeType::Ptr, size.clone())],
                );
                f.ret(ptr);
                f.switch_to_block(large_b);
                let slot = f.emit_alloc(8, 8);
                f.emit_void("storel", QbeValue::Int(0), slot.clone());
                let r = f
                    .emit_call(
                        "posix_memalign",
                        Some(QbeType::I32),
                        &[
                            (QbeType::Ptr, slot.clone()),
                            (QbeType::Ptr, align),
                            (QbeType::Ptr, size),
                        ],
                    )
                    .unwrap();
                let ok = f.emit_bin("ceqw", QbeType::I32, r, QbeValue::Int(0));
                let ok_b = f.new_block();
                let fail_b = f.new_block();
                f.jnz(ok, ok_b, fail_b);
                f.switch_to_block(ok_b);
                let ptr = f.emit_un("loadl", QbeType::Ptr, slot);
                f.ret(Some(ptr));
                f.switch_to_block(fail_b);
                f.ret(Some(QbeValue::Int(0)));
            }
            Some(SpecialAllocatorMethod::Dealloc) => {
                f.emit_call("free", None, &[(QbeType::Ptr, p(0))]);
                f.ret(None);
            }
            Some(SpecialAllocatorMethod::Realloc) => {
                let ptr = f.emit_call(
                    "realloc",
                    Some(QbeType::Ptr),
                    &[(QbeType::Ptr, p(0)), (QbeType::Ptr, p(3))],
                );
                f.ret(ptr);
            }
            Some(SpecialAllocatorMethod::AllocZeroed) => {
                let ptr = f.emit_call(
                    "calloc",
                    Some(QbeType::Ptr),
                    &[(QbeType::Ptr, QbeValue::Int(1)), (QbeType::Ptr, p(0))],
                );
                f.ret(ptr);
            }
            None => tcx
                .sess
                .dcx()
                .fatal("qbe-mbt: non-special allocator method is not supported"),
        }
    }

    let name = mangle_internal_symbol(tcx, NO_ALLOC_SHIM_IS_UNSTABLE);
    let id = module.declare_function(&name, Vec::new(), None, true);
    let f = module.function_mut(id);
    let block = f.new_block();
    f.switch_to_block(block);
    f.ret(None);
}
