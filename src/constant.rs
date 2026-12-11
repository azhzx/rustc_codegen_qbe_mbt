//! Statics, constants and promoted allocations, adapted from cg_clif
//! src/constant.rs.
//!
//! QBE represents read-only/writable data with the data directive:
//!
//!   data $sym = align 8 { b 1, l $other+8, ... }
//!
//! There is no relocation section: pointers in the initializer are written as
//! "l $symbol" (plus an addend), and the object writer turns them into Mach-O
//! relocations. Anonymous allocations (promoted constants, string literals,
//! vtables) get local symbols generated per codegen unit.

use rustc_data_structures::fx::{FxHashMap, FxHashSet};
use rustc_hir::def_id::DefId;
use rustc_hir::{Mutability, def::DefKind};
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags;
use rustc_middle::mir::interpret::{AllocId, GlobalAlloc, PointerArithmetic, read_target_uint};
use rustc_middle::ty::layout::HasTypingEnv;

use crate::prelude::*;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
enum TodoItem {
    Alloc(AllocId),
    Static(DefId),
}

/// Per-codegen-unit constant pool. Mirrors cg_clif's ConstantCx.
pub(crate) struct ConstantCx {
    todo: Vec<TodoItem>,
    alloc_names: FxHashMap<AllocId, String>,
    static_names: FxHashMap<DefId, String>,
    defined: FxHashSet<TodoItem>,
    next_anon: u32,
    data: Vec<String>,
    weak_statics: Vec<String>,
    weak_static_defs: FxHashSet<DefId>,
}

impl ConstantCx {
    pub(crate) fn new() -> Self {
        ConstantCx {
            todo: Vec::new(),
            alloc_names: FxHashMap::default(),
            static_names: FxHashMap::default(),
            defined: FxHashSet::default(),
            next_anon: 0,
            data: Vec::new(),
            weak_statics: Vec::new(),
            weak_static_defs: FxHashSet::default(),
        }
    }

    fn alloc_symbol(&mut self, alloc_id: AllocId) -> String {
        self.alloc_names
            .entry(alloc_id)
            .or_insert_with(|| {
                let name = format!("__qbe_mbt_data{}", self.next_anon);
                self.next_anon += 1;
                name
            })
            .clone()
    }

    fn static_symbol(&mut self, tcx: TyCtxt<'_>, def_id: DefId) -> String {
        if let Some(name) = self.static_names.get(&def_id) {
            return name.clone();
        }
        let name = tcx
            .symbol_name(Instance::mono(tcx, def_id))
            .name
            .to_string();
        self.static_names.insert(def_id, name.clone());
        name
    }

    /// Reference an anonymous allocation, emitting its definition later.
    pub(crate) fn add_alloc(&mut self, alloc_id: AllocId) -> String {
        let symbol = self.alloc_symbol(alloc_id);
        self.todo.push(TodoItem::Alloc(alloc_id));
        symbol
    }

    /// Reference a static, emitting its definition later.
    pub(crate) fn add_static(&mut self, tcx: TyCtxt<'_>, def_id: DefId) -> String {
        let symbol = self.static_symbol(tcx, def_id);
        // A Rust `static` is defined exactly once in the whole build, by the crate
        // that declares it. Referencing one from another crate must leave it
        // undefined so the linker resolves it: emitting a local copy produced
        // duplicate symbols (core's OS_FUNCTIONS vs libstd, proc_macro's
        // BRIDGE_STATE vs libproc_macro) and could bind the wrong copy.
        // An `extern` static has no initializer at all (its definition lives in a
        // C library), and asking rustc for one ICEs in type checking.
        if def_id.krate == LOCAL_CRATE && !tcx.is_foreign_item(def_id) {
            self.todo.push(TodoItem::Static(def_id));
        }
        symbol
    }

    /// Reference a vtable allocation.
    pub(crate) fn add_vtable<'tcx>(
        &mut self,
        tcx: TyCtxt<'tcx>,
        ty: Ty<'tcx>,
        predicates: &'tcx ty::List<ty::PolyExistentialPredicate<'tcx>>,
    ) -> String {
        let trait_ref = predicates
            .iter()
            .find_map(|pred| match pred.skip_binder() {
                ty::ExistentialPredicate::Trait(_) => Some(pred.map_bound(|pred| match pred {
                    ty::ExistentialPredicate::Trait(trait_ref) => trait_ref,
                    _ => unreachable!(),
                })),
                _ => None,
            })
            .map(|binder| tcx.instantiate_bound_regions_with_erased(binder));
        let alloc_id = tcx.vtable_allocation((ty, trait_ref));
        self.add_alloc(alloc_id)
    }

    /// Emit a float constant through a data item with exact bit patterns
    /// (QBE float literals are decimal, which would lose NaN payloads).
    pub(crate) fn add_float_constant(
        &mut self,
        bits: u128,
        qbe_ty: crate::module::QbeType,
    ) -> String {
        let name = format!("__qbe_mbt_fconst{}", self.next_anon);
        self.next_anon += 1;
        let text = match qbe_ty {
            crate::module::QbeType::F32 => {
                format!("data {} = align 4 {{ w {} }}\n", dollar(&name), bits as u32)
            }
            crate::module::QbeType::F64 => format!(
                "data {} = align 8 {{ l {} }}\n",
                dollar(&name),
                bits as u64 as i64
            ),
            other => panic!("qbe-mbt: float constant of type {other:?}"),
        };
        self.data.push(text);
        name
    }

    /// Render every queued allocation/static definition. Called once per
    /// codegen unit after all functions have been coded.
    pub(crate) fn finalize(&mut self, tcx: TyCtxt<'_>) {
        while let Some(item) = self.todo.pop() {
            if !self.defined.insert(item) {
                continue;
            }
            let text = match item {
                TodoItem::Alloc(alloc_id) => {
                    let alloc = match tcx.global_alloc(alloc_id) {
                        GlobalAlloc::Memory(alloc) => alloc,
                        GlobalAlloc::Function { .. }
                        | GlobalAlloc::Static(_)
                        | GlobalAlloc::TypeId { .. }
                        | GlobalAlloc::VTable(..) => tcx.sess.dcx().fatal(format!(
                            "qbe-mbt: unexpected non-memory allocation {alloc_id:?}"
                        )),
                    };
                    let symbol = self.alloc_symbol(alloc_id);
                    self.render_alloc(tcx, &symbol, alloc.inner(), false, false, None)
                }
                TodoItem::Static(def_id) => {
                    // FIXME(qbe-mbt): thread-local data needs the QBE thread
                    // directive plus Mach-O TLS relocations (M4). Until then
                    // the storage is emitted as an ordinary global, matching the
                    // ThreadLocalRef fallback (single-threaded only).
                    let alloc = tcx.eval_static_initializer(def_id).unwrap();
                    let symbol = self.static_symbol(tcx, def_id);
                    let attrs = tcx.codegen_fn_attrs(def_id);
                    let thread = attrs.flags.contains(CodegenFnAttrFlags::THREAD_LOCAL);
                    let linkage = attrs
                        .linkage
                        .map(|l| format!("{l:?}"))
                        .unwrap_or_else(|| "External".to_owned());
                    let weak = matches!(
                        linkage.as_str(),
                        "LinkOnceAny" | "LinkOnceODR" | "WeakAny" | "WeakODR"
                    );
                    if weak || self.weak_static_defs.contains(&def_id) {
                        self.weak_statics.push(symbol.clone());
                    }
                    let export = linkage != "Internal";
                    let section = attrs.link_section.map(|s| s.to_string());
                    self.render_alloc(
                        tcx,
                        &symbol,
                        alloc.inner(),
                        export,
                        thread,
                        section.as_deref(),
                    )
                }
            };
            self.data.push(text);
        }
    }

    /// Emit data definitions collected so far.
    pub(crate) fn take_data(&mut self) -> Vec<String> {
        std::mem::take(&mut self.data)
    }

    pub(crate) fn mark_static_weak(&mut self, def_id: DefId) {
        self.weak_static_defs.insert(def_id);
    }

    pub(crate) fn take_weak_statics(&mut self) -> Vec<String> {
        std::mem::take(&mut self.weak_statics)
    }

    /// Function instances referenced by emitted data (vtables and statics).
    /// The collector does not always add vtable drop glue to the mono item
    /// list, so the driver codegens any local drop-glue shims found here.
    pub(crate) fn referenced_functions<'tcx>(&self, tcx: TyCtxt<'tcx>) -> Vec<Instance<'tcx>> {
        let mut out = Vec::new();
        let mut scan = |alloc: &rustc_middle::mir::interpret::Allocation| {
            for prov in alloc.provenance().ptrs().iter() {
                let alloc_id = prov.1.alloc_id();
                if let GlobalAlloc::Function { instance, .. } = tcx.global_alloc(alloc_id) {
                    out.push(instance);
                }
            }
        };
        for item in &self.defined {
            match item {
                TodoItem::Alloc(alloc_id) => {
                    if let GlobalAlloc::Memory(alloc) = tcx.global_alloc(*alloc_id) {
                        scan(alloc.inner());
                    }
                }
                TodoItem::Static(def_id) => {
                    if let Ok(alloc) = tcx.eval_static_initializer(*def_id) {
                        scan(alloc.inner());
                    }
                }
            }
        }
        out
    }

    fn render_alloc(
        &mut self,
        tcx: TyCtxt<'_>,
        symbol: &str,
        alloc: &rustc_middle::mir::interpret::Allocation,
        export: bool,
        thread: bool,
        section: Option<&str>,
    ) -> String {
        let len = alloc.len();
        let bytes = alloc.inspect_with_uninit_and_ptr_outside_interpreter(0..len);
        let mut items: Vec<String> = Vec::new();
        let mut pos = 0usize;

        // Provenance pointers in offset order. Everything else is emitted as
        // plain bytes (QBE's z directive cannot be mixed with other items).
        let mut relocs: Vec<(usize, AllocId, i64)> = alloc
            .provenance()
            .ptrs()
            .iter()
            .map(|&(offset, prov)| {
                let offset = offset.bytes() as usize;
                let addend = {
                    let ptr_size = tcx.data_layout.pointer_size().bytes() as usize;
                    let raw = &bytes[offset..offset + ptr_size];
                    read_target_uint(tcx.data_layout.endian, raw).unwrap() as i64
                };
                (offset, prov.alloc_id(), addend)
            })
            .collect();
        relocs.sort_by_key(|&(offset, _, _)| offset);

        for (offset, target, addend) in relocs {
            while pos < offset {
                items.push(format!("b {}", bytes[pos]));
                pos += 1;
            }
            let target_alloc = tcx.global_alloc(target);
            let target_symbol = match target_alloc {
                GlobalAlloc::Function { instance, .. } => {
                    tcx.symbol_name(instance).name.to_string()
                }
                GlobalAlloc::Memory(_) => self.add_alloc(target),
                GlobalAlloc::Static(def_id) => self.add_static(tcx, def_id),
                GlobalAlloc::VTable(ty, predicates) => self.add_vtable(tcx, ty, predicates),
                GlobalAlloc::TypeId { .. } => {
                    // The address is an integer (a TypeId), already in the
                    // bytes; there is nothing to relocate.
                    continue;
                }
            };
            if addend == 0 {
                items.push(format!("l {}", dollar(&target_symbol)));
            } else {
                items.push(format!("l {}+{}", dollar(&target_symbol), addend));
            }
            pos += tcx.data_layout.pointer_size().bytes() as usize;
        }
        while pos < len {
            items.push(format!("b {}", bytes[pos]));
            pos += 1;
        }

        if items.is_empty() {
            // Give zero-sized objects a unique, valid address.
            items.push(String::from("b 0"));
        }

        let mut out = String::new();
        if let Some(section) = section {
            out.push_str(&format!("section \"{section}\"\n"));
        }
        if export {
            out.push_str("export ");
        }
        if thread {
            out.push_str("thread ");
        }
        out.push_str("data ");
        out.push_str(&dollar(symbol));
        out.push_str(&format!(" = align {} {{ ", alloc.align.bytes().max(1)));
        out.push_str(&items.join(", "));
        out.push_str(" }\n");
        out
    }
}

fn dollar(name: &str) -> String {
    String::from("$") + name
}

/// Codegen the definition of a non-generic static.
pub(crate) fn codegen_static(cx: &mut crate::base::CodegenCx<'_>, def_id: DefId) {
    debug_assert!(matches!(cx.tcx.def_kind(def_id), DefKind::Static { .. }));
    cx.consts.add_static(cx.tcx, def_id);
}

/// Symbol for a memory allocation (used by function references).
pub(crate) fn alloc_symbol(cx: &mut ConstantCx, alloc_id: AllocId) -> String {
    cx.add_alloc(alloc_id)
}
