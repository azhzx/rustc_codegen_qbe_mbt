//! MIR-to-QBE lowering: CodegenCx (crate/module context) and FunctionCx
//! (per-function builder).
//!
//! Structure follows cg_clif src/base.rs + src/value_and_place.rs. The main
//! difference is the IR: instead of Cranelift values we emit QBE IL text into a
//! QbeFunction, and MIR locals live in a single stack frame that QBE's
//! promote/loadopt passes turn back into SSA.
//!
//! Status: M1 subset -- scalar parameters/results, scalar locals, integer and
//! float arithmetic, comparisons, casts, branches, switch, direct and indirect
//! calls, asserts (failure traps until the panic lowering lands), and simple
//! data emission. Aggregates, drops, checked arithmetic, unwinding, atomics,
//! SIMD, inline asm and debug info are marked FIXME at the point of use.

use rustc_abi::{FieldIdx, Size};
use rustc_middle::mir::ConstValue;
use rustc_middle::mir::interpret::GlobalAlloc;
use rustc_middle::ty::layout::HasTypingEnv;
use rustc_target::callconv::FnAbi;

use crate::abi::{self, QbeArgMode};
use crate::cast;
use crate::common;
use crate::module::{QbeFunction, QbeModule, QbeType, QbeValue};
use crate::prelude::*;

/// Instantiate a type from a generic MIR body for the given instance.
fn monomorphize_ty<'tcx>(tcx: TyCtxt<'tcx>, instance: Instance<'tcx>, ty: Ty<'tcx>) -> Ty<'tcx> {
    instance.instantiate_mir_and_normalize_erasing_regions(
        tcx,
        ty::TypingEnv::fully_monomorphized(),
        ty::EarlyBinder::bind(tcx, ty),
    )
}

/// The cleanup block a terminator unwinds to, if it can unwind at all.
fn unwind_cleanup_target<'tcx>(term: &mir::Terminator<'tcx>) -> Option<mir::BasicBlock> {
    let action = match &term.kind {
        mir::TerminatorKind::Call { unwind, .. }
        | mir::TerminatorKind::Drop { unwind, .. }
        | mir::TerminatorKind::Assert { unwind, .. } => unwind,
        mir::TerminatorKind::FalseUnwind { unwind, .. } => unwind,
        _ => return None,
    };
    match action {
        mir::UnwindAction::Cleanup(bb) => Some(*bb),
        _ => None,
    }
}

/// Follow the last field of struct wrappers down to the unsized tail (dyn Trait
/// or a slice). Box<Wrapper<Concrete>> unsizing needs the *tail* types for the
/// vtable and metadata: syn's NoDrop<T>(ManuallyDrop<T>) is the common case.
fn unsized_tail<'tcx>(tcx: TyCtxt<'tcx>, mut ty: Ty<'tcx>) -> Ty<'tcx> {
    loop {
        match ty.kind() {
            ty::Adt(def, args) if !def.is_union() && !def.is_enum() => {
                let variant = def.non_enum_variant();
                let Some(field) = variant.fields.raw.last() else {
                    return ty;
                };
                let raw = field.ty(tcx, *args);
                ty = tcx.normalize_erasing_regions(ty::TypingEnv::fully_monomorphized(), raw);
            }
            _ => return ty,
        }
    }
}
/// Per-codegen-unit context.
pub struct CodegenCx<'tcx> {
    pub tcx: TyCtxt<'tcx>,
    pub module: QbeModule,
    pub consts: crate::constant::ConstantCx,
    /// Drop-glue instances referenced from function bodies but not in the
    /// mono-item list (resolved after the CGU body loop).
    pub pending_drop_glue: std::rc::Rc<std::cell::RefCell<Vec<Instance<'tcx>>>>,
    pub c_wrappers: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    pub cpp_wrappers: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    /// Aggregate `:type` declarations referenced from call sites in this CGU
    /// (name without colon, body). Drained into the module before emit.
    pub pending_types: std::rc::Rc<std::cell::RefCell<Vec<(String, String)>>>,
}

impl<'tcx> CodegenCx<'tcx> {
    pub fn new(tcx: TyCtxt<'tcx>, module: QbeModule) -> Self {
        CodegenCx {
            tcx,
            module,
            consts: crate::constant::ConstantCx::new(),
            pending_drop_glue: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            c_wrappers: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            cpp_wrappers: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            pending_types: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
        }
    }

    pub fn layout_of(&self, ty: Ty<'tcx>) -> TyAndLayout<'tcx> {
        common::layout_of(self.tcx, ty)
    }
}

/// Per-function state.
pub struct FunctionCx<'a, 'tcx> {
    pub tcx: TyCtxt<'tcx>,
    pub instance: Instance<'tcx>,
    pub mir: &'tcx mir::Body<'tcx>,
    pub fn_abi: &'tcx FnAbi<'tcx, Ty<'tcx>>,
    pub f: &'a mut QbeFunction,
    pub consts: &'a mut crate::constant::ConstantCx,
    pub pending_drop_glue: std::rc::Rc<std::cell::RefCell<Vec<Instance<'tcx>>>>,
    pub c_wrappers: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    pub cpp_wrappers: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    pub pending_types: std::rc::Rc<std::cell::RefCell<Vec<(String, String)>>>,
    pub hfa_counter: usize,
    pub tramp_counter: usize,
    pub local_offsets: Vec<u64>,
    pub local_types: Vec<Ty<'tcx>>,
    pub frame: QbeValue,
    pub blocks: Vec<QbeBlock>,
    pub sret_param: Option<u32>,
    pub indirect_params: Vec<(Local, QbeValue)>,
    /// Aggregate class names for the call being lowered, in argument order.
    /// Aggregates are the only `QbeType::I128` arguments, so the emitter pops one
    /// name per such argument to build the `:qaN` class token.
    pub agg_arg_names: std::collections::VecDeque<String>,
    pub return_type: Option<QbeType>,
    pub caller_location: Option<QbeValue>,
    pub ret_cast: Option<(QbeType, u64, u64)>,
    /// If Some((type_name, size)), the return is an aggregate sent via QBE
    /// `:type`; `Return` emits `ret %addr_of_return_place`.
    pub ret_agg: Option<(String, u64)>,
    /// panic=unwind: frame offset of the slot holding the exception object of
    /// the landing pad currently in flight. A cleanup block stores it on entry
    /// and `UnwindResume` reloads it, so the value does not have to be threaded
    /// through the cleanup chain as an SSA value (which would need a phi in
    /// every join block). It lives in the MIR frame rather than in its own
    /// `alloc` because QBE promotes `alloc` slots to SSA values, which would
    /// insert a phi into the landing pad.
    pub eh_off: Option<u64>,
    /// panic=unwind: MIR blocks that are the cleanup target of some
    /// terminator. They are entered by the unwinder, so they start with a
    /// `landingpad`.
    pub cleanup_blocks: Vec<bool>,
}

impl<'a, 'tcx> FunctionCx<'a, 'tcx> {
    fn layout_of(&self, ty: Ty<'tcx>) -> TyAndLayout<'tcx> {
        common::layout_of(self.tcx, ty)
    }

    /// Instantiate a value from the current instance. MIR bodies returned by
    /// instance_mir are monomorphic, but Const operands can still carry the
    /// instance's generic arguments, so constants must be monomorphized before
    /// layout/eval just like cg_clif does.
    fn monomorphize<T>(&self, value: T) -> T
    where
        T: rustc_middle::ty::TypeFoldable<TyCtxt<'tcx>> + Copy,
    {
        self.instance.instantiate_mir_and_normalize_erasing_regions(
            self.tcx,
            ty::TypingEnv::fully_monomorphized(),
            ty::EarlyBinder::bind(self.tcx, value),
        )
    }

    fn qbe_type_of(&self, ty: Ty<'tcx>) -> QbeType {
        match common::ty_scalar_qbe_type(self.tcx, ty) {
            Some(t) => t,
            None => self.tcx.sess.dcx().fatal(format!(
                "qbe-mbt: type {ty} is not a supported scalar in {}",
                self.tcx.def_path_str(self.instance.def_id())
            )),
        }
    }

    fn fatal(&self, msg: impl std::fmt::Display) -> ! {
        self.tcx.sess.dcx().fatal(msg.to_string())
    }

    fn add_off(&mut self, base: QbeValue, off: u64) -> QbeValue {
        if off == 0 {
            base
        } else {
            self.f
                .emit_bin("add", QbeType::Ptr, base, QbeValue::Int(off as i64))
        }
    }

    fn local_addr(&mut self, local: Local) -> QbeValue {
        if local == mir::RETURN_PLACE && self.sret_param.is_some() {
            return QbeValue::Param(0);
        }
        for (l, ptr) in &self.indirect_params {
            if *l == local {
                return ptr.clone();
            }
        }
        let off = self.local_offsets[local.index()];
        self.add_off(self.frame.clone(), off)
    }

    fn place_parts(&mut self, place: Place<'tcx>) -> (QbeValue, Ty<'tcx>, Option<QbeValue>) {
        let mut addr = self.local_addr(place.local);
        let mut ty = self.local_types[place.local.index()];
        let mut meta: Option<QbeValue> = None;
        let mut variant_idx: Option<VariantIdx> = None;
        for proj in place.projection.iter() {
            match proj {
                mir::ProjectionElem::Deref => {
                    variant_idx = None;
                    let pointee = match ty.kind() {
                        ty::Ref(_, inner, _) | ty::RawPtr(inner, _) => *inner,
                        other => self.fatal(format!(
                            "qbe-mbt: Deref projection on non-pointer {other:?}"
                        )),
                    };
                    if self.layout_of(pointee).is_sized() {
                        addr = self.load_scalar(addr, ty);
                        meta = None;
                    } else {
                        // Fat pointer: the data pointer is the first word; the
                        // metadata (length or vtable) is the second word.
                        let data = self.f.emit_un("loadl", QbeType::Ptr, addr.clone());
                        let meta_addr = self.add_off(addr, 8);
                        let m = self.load_typed(meta_addr, QbeType::Ptr);
                        addr = data;
                        meta = Some(m);
                    }
                    ty = self.monomorphize(pointee);
                }
                mir::ProjectionElem::Field(field, field_ty) => {
                    let layout = self.layout_of(self.monomorphize(ty));
                    let layout = match variant_idx {
                        Some(variant) => layout.for_variant(
                            &crate::common::FullyMonomorphizedLayoutCx(self.tcx),
                            variant,
                        ),
                        None => layout,
                    };
                    let off = layout.fields.offset(field.index()).bytes();
                    addr = self.add_off(addr, off);
                    let field_ty = self.monomorphize(field_ty);
                    if self.layout_of(field_ty).is_sized() {
                        meta = None;
                    }
                    ty = field_ty;
                    variant_idx = None;
                }
                mir::ProjectionElem::Index(index_local) => {
                    let elem_ty = match self.monomorphize(ty).builtin_index() {
                        Some(t) => t,
                        None => {
                            // FIXME(qbe-mbt): slice indexing needs the length
                            // half of the fat pointer (M2).
                            self.fatal(
                                "qbe-mbt: indexing an unsized type is not implemented yet (M2)",
                            )
                        }
                    };
                    let elem_size = self.layout_of(elem_ty).size.bytes();
                    let idx_place = mir::Place::from(index_local);
                    let (idx_addr, idx_ty) = self.place_addr(idx_place);
                    let idx = self.load_scalar(idx_addr, idx_ty);
                    let idx_l = cast::canon_to_l(self.f, idx, self.qbe_type_of(idx_ty), false);
                    let size = self.f.emit_bin(
                        "mul",
                        QbeType::Ptr,
                        idx_l,
                        QbeValue::Int(elem_size as i64),
                    );
                    addr = self.f.emit_bin("add", QbeType::Ptr, addr, size);
                    ty = elem_ty;
                    meta = None;
                }
                mir::ProjectionElem::ConstantIndex {
                    offset,
                    min_length,
                    from_end,
                } => {
                    let elem_ty = match self.monomorphize(ty).builtin_index() {
                        Some(t) => t,
                        None => self.fatal("qbe-mbt: ConstantIndex on a non-array type"),
                    };
                    let elem_size = self.layout_of(elem_ty).size.bytes();
                    if from_end {
                        // rustc's convention: the index from the front is
                        // `len - min_length + offset`, so the runtime length is
                        // needed. (Using `min_length - offset` here made every
                        // `from_end` pattern element read from the front:
                        // `[init @ .., last]` returned the *first* element, which
                        // broke `slice::last`/`split_last`, `Path::join` and
                        // everything else built on them.)
                        let len = match meta.clone() {
                            Some(len) => len,
                            None => match self.monomorphize(ty).kind() {
                                ty::Array(_, len) => QbeValue::Int(
                                    (*len).try_to_target_usize(self.tcx).unwrap_or_else(|| {
                                        self.fatal("qbe-mbt: array length is not a usize")
                                    }) as i64,
                                ),
                                _ => self
                                    .fatal("qbe-mbt: from_end index on a slice without metadata"),
                            },
                        };
                        // `offset` counts from the end, 1-based (`[.., last]` is
                        // offset 1), so the index from the front is `len - offset`.
                        // `min_length` only feeds the pattern's length check.
                        let _ = min_length;
                        let idx =
                            self.f
                                .emit_bin("sub", QbeType::I64, len, QbeValue::Int(offset as i64));
                        let byte_off = if elem_size == 1 {
                            idx
                        } else {
                            self.f.emit_bin(
                                "mul",
                                QbeType::I64,
                                idx,
                                QbeValue::Int(elem_size as i64),
                            )
                        };
                        addr = self.f.emit_bin("add", QbeType::Ptr, addr, byte_off);
                    } else {
                        addr = self.add_off(addr, offset * elem_size);
                    }
                    ty = elem_ty;
                    meta = None;
                }
                mir::ProjectionElem::Downcast(_, variant) => {
                    variant_idx = Some(variant);
                }
                mir::ProjectionElem::Subslice { from, to, from_end } => {
                    let elem_ty = match self.monomorphize(ty).builtin_index() {
                        Some(t) => t,
                        None => self.fatal("qbe-mbt: Subslice on a non-slice type"),
                    };
                    let elem_size = self.layout_of(elem_ty).size.bytes();
                    let start = from;
                    addr = self.add_off(addr, start * elem_size);
                    let end = if from_end {
                        let len = match meta.clone() {
                            Some(len) => len,
                            None => match self.monomorphize(ty).kind() {
                                ty::Array(_, len) => QbeValue::Int(
                                    (*len).try_to_target_usize(self.tcx).unwrap_or_else(|| {
                                        self.fatal("qbe-mbt: array length is not a usize")
                                    }) as i64,
                                ),
                                _ => self.fatal("qbe-mbt: Subslice from a slice without metadata"),
                            },
                        };
                        self.f
                            .emit_bin("sub", QbeType::I64, len, QbeValue::Int(to as i64))
                    } else {
                        QbeValue::Int(to as i64)
                    };
                    let len = self
                        .f
                        .emit_bin("sub", QbeType::I64, end, QbeValue::Int(from as i64));
                    meta = Some(len);
                    ty = Ty::new_slice(self.tcx, elem_ty);
                }
                mir::ProjectionElem::OpaqueCast(new_ty)
                | mir::ProjectionElem::UnwrapUnsafeBinder(new_ty) => {
                    ty = self.monomorphize(new_ty);
                }
                mir::ProjectionElem::PhantomDeref => {
                    self.fatal(format!(
                        "qbe-mbt: place projection {proj:?} on {ty} is not implemented yet (M3) in {}",
                        self.tcx.def_path_str(self.instance.def_id())
                    ));
                }
            }
        }
        (addr, self.monomorphize(ty), meta)
    }

    fn place_addr(&mut self, place: Place<'tcx>) -> (QbeValue, Ty<'tcx>) {
        let (addr, ty, _meta) = self.place_parts(place);
        (addr, ty)
    }

    fn load_op(&self, ty: QbeType, signed: bool) -> &'static str {
        match ty {
            QbeType::I8 => {
                if signed {
                    "loadsb"
                } else {
                    "loadub"
                }
            }
            QbeType::I16 => {
                if signed {
                    "loadsh"
                } else {
                    "loaduh"
                }
            }
            QbeType::I32 => {
                if signed {
                    "loadsw"
                } else {
                    "loaduw"
                }
            }
            QbeType::I64 | QbeType::Ptr => "loadl",
            QbeType::F32 => "loads",
            QbeType::F64 => "loadd",
            QbeType::I128 => self.fatal(format!(
                "qbe-mbt: i128 loads are not implemented yet (M2) in {}",
                self.tcx.def_path_str(self.instance.def_id())
            )),
        }
    }

    fn load_scalar(&mut self, addr: QbeValue, ty: Ty<'tcx>) -> QbeValue {
        if self.layout_of(ty).is_zst() {
            return QbeValue::Int(0);
        }
        let qbe_ty = self.qbe_type_of(ty);
        // A 128-bit scalar is represented as a pointer to its two 64-bit words
        // (see the i128 section below), so a load materialises a copy in a
        // temporary and yields the address of that copy.
        if qbe_ty == QbeType::I128 {
            let tmp = self.i128_alloc();
            self.f.emit_blit(tmp.clone(), addr, 16);
            return tmp;
        }
        let op = self.load_op(qbe_ty, common::ty_is_signed(ty));
        self.f.emit_un(op, qbe_ty, addr)
    }

    fn store_scalar(&mut self, addr: QbeValue, ty: Ty<'tcx>, val: QbeValue) {
        if self.layout_of(ty).is_zst() {
            return;
        }
        // See load_scalar: a 128-bit value is a pointer to its 16 bytes.
        if self.qbe_type_of(ty) == QbeType::I128 {
            self.f.emit_blit(addr, val, 16);
            return;
        }
        let op = match self.qbe_type_of(ty) {
            QbeType::I8 => "storeb",
            QbeType::I16 => "storeh",
            QbeType::I32 => "storew",
            QbeType::I64 | QbeType::Ptr => "storel",
            QbeType::F32 => "stores",
            QbeType::F64 => "stored",
            QbeType::I128 => self.fatal(format!(
                "qbe-mbt: i128 stores are not implemented yet (M2) in {}",
                self.tcx.def_path_str(self.instance.def_id())
            )),
        };
        self.f.emit_void(op, val, addr);
    }

    fn write_place(&mut self, place: Place<'tcx>, val: QbeValue) {
        let (addr, ty) = self.place_addr(place);
        if self.layout_of(ty).is_zst() {
            return;
        }
        if common::ty_scalar_qbe_type(self.tcx, ty).is_some() {
            self.store_scalar(addr, ty, val);
        } else {
            // FIXME(qbe-mbt): aggregate assignments (struct/tuple/array values)
            // need a memory copy; M2.
            self.fatal(format!(
                "qbe-mbt: assignment of aggregate place {ty} is not implemented yet (M2)"
            ));
        }
    }

    fn operand_ty(&self, op: &Operand<'tcx>) -> Ty<'tcx> {
        match op {
            Operand::Copy(place) | Operand::Move(place) => self.place_ty(*place),
            Operand::Constant(c) => self.monomorphize(c.const_).ty(),
            Operand::RuntimeChecks(_) => self.tcx.types.bool,
        }
    }

    fn static_qbe_value(&mut self, def_id: DefId) -> QbeValue {
        let symbol = self.consts.add_static(self.tcx, def_id);
        if self
            .tcx
            .codegen_fn_attrs(def_id)
            .flags
            .contains(rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags::THREAD_LOCAL)
        {
            self.tls_addr(symbol)
        } else {
            QbeValue::Global(symbol)
        }
    }

    /// Address of the current thread's copy of a thread-local static.
    ///
    /// On Mach-O a thread symbol names the variable's TLV descriptor in
    /// __thread_vars, not the variable itself: the per-thread address comes
    /// from calling the bootstrap routine stored in the descriptor's first
    /// word. The bootstrap call lives in the __qbe_mbt_tls_addr helper (see
    /// TLS_ADDR_HELPER) so register allocation sees a plain call and spills
    /// around it; doing it inline in the emitter would silently clobber the
    /// caller-saved registers.
    fn tls_addr(&mut self, symbol: String) -> QbeValue {
        let desc = QbeValue::ThreadGlobal(symbol);
        if !self.tcx.sess.target.is_like_darwin {
            return desc;
        }
        let arg = self.f.emit_un("copy", QbeType::Ptr, desc);
        self.f
            .emit_call(
                "_qbe_mbt_tls_addr",
                Some(QbeType::Ptr),
                &[(QbeType::Ptr, arg)],
            )
            .unwrap_or(QbeValue::Int(0))
    }

    fn operand_scalar(&mut self, op: &Operand<'tcx>) -> QbeValue {
        match op {
            Operand::Copy(place) | Operand::Move(place) => {
                let (addr, ty) = self.place_addr(*place);
                if self.layout_of(ty).is_zst() {
                    QbeValue::Int(0)
                } else {
                    self.load_scalar(addr, ty)
                }
            }
            Operand::Constant(c) => {
                let typing_env = ty::TypingEnv::fully_monomorphized();
                let konst = self.monomorphize(c.const_);
                let cv = match konst.eval(self.tcx, typing_env, c.span) {
                    Ok(cv) => cv,
                    Err(err) => self.tcx.sess.dcx().span_fatal(
                        c.span,
                        format!("qbe-mbt: constant evaluation failed: {err:?}"),
                    ),
                };
                self.const_value(cv, konst.ty())
            }
            // FIXME(qbe-mbt): rustc runtime checks are an uninitialized-memory
            // checking feature; report false until implemented.
            Operand::RuntimeChecks(_) => QbeValue::Int(0),
        }
    }

    fn const_value(&mut self, cv: ConstValue, ty: Ty<'tcx>) -> QbeValue {
        let layout = self.layout_of(ty);
        if layout.is_zst() {
            return QbeValue::Int(0);
        }
        match cv {
            ConstValue::Scalar(scalar) => match scalar {
                rustc_middle::mir::interpret::Scalar::Int(int) => {
                    if int.size().bytes() > 8 {
                        // 128-bit constants use the same pointer convention.
                        return self.i128_const(int.to_bits(int.size()));
                    }
                    let bits = int.to_bits(int.size());
                    let primitive = common::layout_scalar(layout)
                        .expect("qbe-mbt: scalar const without a scalar layout")
                        .primitive();
                    match primitive {
                        rustc_abi::Primitive::Int(_, _) => QbeValue::Int(bits as u64 as i64),
                        rustc_abi::Primitive::Float(float) => {
                            let qbe_ty = match float {
                                rustc_abi::Float::F32 => QbeType::F32,
                                rustc_abi::Float::F64 => QbeType::F64,
                                other => self.fatal(format!(
                                    "qbe-mbt: float constant {other:?} is not supported"
                                )),
                            };
                            self.float_const(qbe_ty, bits)
                        }
                        // A pointer without provenance (null, dangling, or an
                        // integer-cast address) is just its bit pattern.
                        rustc_abi::Primitive::Pointer(_) => QbeValue::Int(bits as u64 as i64),
                    }
                }
                rustc_middle::mir::interpret::Scalar::Ptr(ptr, _size) => {
                    let (prov, offset) = ptr.prov_and_relative_offset();
                    let alloc_id = prov.alloc_id();
                    let is_type_id =
                        matches!(self.tcx.global_alloc(alloc_id), GlobalAlloc::TypeId { .. });
                    let base = match self.tcx.global_alloc(alloc_id) {
                        GlobalAlloc::Memory(alloc) => {
                            if alloc.inner().len() == 0 {
                                QbeValue::Int(alloc.inner().align.bytes() as i64)
                            } else {
                                QbeValue::Global(self.consts.add_alloc(alloc_id))
                            }
                        }
                        GlobalAlloc::Function { instance, .. } => {
                            self.pending_drop_glue.borrow_mut().push(instance);
                            QbeValue::Global(self.tcx.symbol_name(instance).name.to_string())
                        }
                        GlobalAlloc::Static(def_id) => self.static_qbe_value(def_id),
                        GlobalAlloc::VTable(ty, predicates) => {
                            QbeValue::Global(self.consts.add_vtable(self.tcx, ty, predicates))
                        }
                        // A TypeId constant is an integer address; the offset
                        // already is the value (cg_clif does the same).
                        GlobalAlloc::TypeId { .. } => QbeValue::Int(offset.bytes() as i64),
                    };
                    if offset.bytes() == 0 || is_type_id {
                        base
                    } else {
                        self.f.emit_bin(
                            "add",
                            QbeType::Ptr,
                            base,
                            QbeValue::Int(offset.bytes() as i64),
                        )
                    }
                }
            },
            ConstValue::ZeroSized => QbeValue::Int(0),
            ConstValue::Indirect { alloc_id, offset } => {
                let symbol = self.consts.add_alloc(alloc_id);
                let base = QbeValue::Global(symbol);
                if offset.bytes() == 0 {
                    base
                } else {
                    self.f.emit_bin(
                        "add",
                        QbeType::Ptr,
                        base,
                        QbeValue::Int(offset.bytes() as i64),
                    )
                }
            }
            ConstValue::Slice { .. } => {
                // Slice constants are scalar pairs (pointer, length); they are
                // handled by operand_pair / aggregate copies.
                self.fatal("qbe-mbt: slice constant used as a scalar value")
            }
        }
    }

    /// Emit a float constant through a module data item so its exact bits are
    /// preserved (QBE float literals are decimal and would lose NaN payloads).
    fn float_const(&mut self, qbe_ty: QbeType, bits: u128) -> QbeValue {
        let name = self.consts.add_float_constant(bits, qbe_ty);
        let addr = self.f.emit_un("copy", QbeType::Ptr, QbeValue::Global(name));
        self.f.emit_un("load", qbe_ty, addr)
    }

    /// Load one C ABI cast register from memory. Integer registers are always
    /// 64-bit values; widths that are not a power of two are packed through an
    /// 8-byte temporary so the caller never reads or writes past the value.
    fn load_cast_reg(&mut self, addr: QbeValue, ty: QbeType, size: u64) -> QbeValue {
        if ty.is_float() {
            return self.load_typed(addr, ty);
        }
        if size == 8 {
            self.load_typed(addr, QbeType::I64)
        } else {
            let tmp = self.f.emit_alloc(8, 8);
            self.f.emit_blit(tmp.clone(), addr, size);
            self.load_typed(tmp, QbeType::I64)
        }
    }

    fn store_cast_reg(&mut self, addr: QbeValue, ty: QbeType, size: u64, val: QbeValue) {
        if ty.is_float() {
            self.store_typed(addr, ty, val);
        } else if size == 8 {
            self.store_typed(addr, QbeType::I64, val);
        } else {
            let tmp = self.f.emit_alloc(8, 8);
            self.f.emit_void("storel", val, tmp.clone());
            self.f.emit_blit(addr, tmp, size);
        }
    }

    fn load_typed(&mut self, addr: QbeValue, ty: QbeType) -> QbeValue {
        let op = match ty {
            QbeType::I8 => "loadub",
            QbeType::I16 => "loaduh",
            QbeType::I32 => "loaduw",
            QbeType::I64 | QbeType::Ptr => "loadl",
            QbeType::F32 => "loads",
            QbeType::F64 => "loadd",
            QbeType::I128 => {
                let tmp = self.i128_alloc();
                self.f.emit_blit(tmp.clone(), addr, 16);
                return tmp;
            }
        };
        self.f.emit_un(op, ty, addr)
    }

    fn operand_pair(
        &mut self,
        op: &Operand<'tcx>,
        a_ty: QbeType,
        b_ty: QbeType,
        b_offset: Size,
    ) -> (QbeValue, QbeValue) {
        let place = match op {
            Operand::Copy(place) | Operand::Move(place) => *place,
            Operand::Constant(c) => {
                let typing_env = ty::TypingEnv::fully_monomorphized();
                let konst = self.monomorphize(c.const_);
                let cv = match konst.eval(self.tcx, typing_env, c.span) {
                    Ok(cv) => cv,
                    Err(err) => self.tcx.sess.dcx().span_fatal(
                        c.span,
                        format!("qbe-mbt: constant evaluation failed: {err:?}"),
                    ),
                };
                return match cv {
                    ConstValue::Slice { alloc_id, meta } => {
                        let symbol = self.consts.add_alloc(alloc_id);
                        let ptr = QbeValue::Global(symbol);
                        let len = QbeValue::Int(meta as i64);
                        (ptr, len)
                    }
                    ConstValue::Indirect { alloc_id, offset } => {
                        let symbol = self.consts.add_alloc(alloc_id);
                        let base = QbeValue::Global(symbol);
                        let base = if offset.bytes() == 0 {
                            base
                        } else {
                            self.f.emit_bin(
                                "add",
                                QbeType::Ptr,
                                base,
                                QbeValue::Int(offset.bytes() as i64),
                            )
                        };
                        let a = self.load_typed(base.clone(), a_ty);
                        let addr_b = self.add_off(base, b_offset.bytes());
                        let b = self.load_typed(addr_b, b_ty);
                        return (a, b);
                    }
                    other => self.fatal(format!(
                        "qbe-mbt: ScalarPair constant {other:?} is not implemented yet (M2)"
                    )),
                };
            }
            Operand::RuntimeChecks(_) => self.fatal("qbe-mbt: RuntimeChecks operand in pair"),
        };
        let (addr, _ty) = self.place_addr(place);
        let a = self.load_typed(addr.clone(), a_ty);
        let addr_b = self.add_off(addr, b_offset.bytes());
        let b = self.load_typed(addr_b, b_ty);
        (a, b)
    }
}
impl<'a, 'tcx> FunctionCx<'a, 'tcx> {
    fn new(
        tcx: TyCtxt<'tcx>,
        instance: Instance<'tcx>,
        mir: &'tcx mir::Body<'tcx>,
        fn_abi: &'tcx FnAbi<'tcx, Ty<'tcx>>,
        f: &'a mut QbeFunction,
        consts: &'a mut crate::constant::ConstantCx,
        pending_drop_glue: std::rc::Rc<std::cell::RefCell<Vec<Instance<'tcx>>>>,
        c_wrappers: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        cpp_wrappers: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        pending_types: std::rc::Rc<std::cell::RefCell<Vec<(String, String)>>>,
        sret: bool,
        return_type: Option<QbeType>,
        ret_agg: Option<(String, u64)>,
    ) -> Self {
        let mut local_offsets = Vec::with_capacity(mir.local_decls.len());
        let mut local_types = Vec::with_capacity(mir.local_decls.len());
        let mut off = 0u64;
        let mut max_align = 8u64;
        for decl in &mir.local_decls {
            let ty = monomorphize_ty(tcx, instance, decl.ty);
            let layout = common::layout_of(tcx, ty);
            local_types.push(ty);
            let align = layout.align.bytes().max(1);
            max_align = max_align.max(align);
            if layout.is_zst() {
                local_offsets.push(off);
            } else {
                off = align_up(off, align);
                local_offsets.push(off);
                off += layout.size.bytes();
            }
        }
        // panic=unwind: one 8-byte slot in the frame holds the exception
        // object of the landing pad currently in flight, and the set of blocks
        // the unwinder can enter has to be known up front.
        let unwinds = tcx.sess.panic_strategy() == rustc_target::spec::PanicStrategy::Unwind;
        let mut cleanup_blocks = vec![false; mir.basic_blocks.len()];
        let mut has_cleanup = false;
        if unwinds {
            for data in mir.basic_blocks.iter() {
                if let Some(target) = unwind_cleanup_target(data.terminator()) {
                    if !cleanup_blocks[target.index()] {
                        cleanup_blocks[target.index()] = true;
                        has_cleanup = true;
                    }
                }
            }
        }
        let eh_off = if has_cleanup {
            let at = align_up(off, 8);
            off = at + 8;
            Some(at)
        } else {
            None
        };

        // Allocate at least 16 bytes so the frame base is valid and 8-aligned.
        let total = align_up(off.max(16), max_align.max(8));

        let blocks: Vec<QbeBlock> = (0..mir.basic_blocks.len()).map(|_| f.new_block()).collect();
        f.switch_to_block(blocks[0]);
        let frame = f.emit_alloc(total, max_align.max(8));
        // QBE rejects loads from never-stored slots. MIR permits uninitialized
        // locals (notably MaybeUninit), so zero the frame before the MIR body
        // runs; initializing memory is always sound.
        let mut zero_off = 0;
        while zero_off + 8 <= total {
            let addr = f.emit_bin(
                "add",
                QbeType::Ptr,
                frame.clone(),
                QbeValue::Int(zero_off as i64),
            );
            f.emit_void("storel", QbeValue::Int(0), addr);
            zero_off += 8;
        }
        if zero_off < total {
            let addr = f.emit_bin(
                "add",
                QbeType::Ptr,
                frame.clone(),
                QbeValue::Int(zero_off as i64),
            );
            f.emit_void("storeb", QbeValue::Int(0), addr);
        }

        let mut fx = FunctionCx {
            tcx,
            instance,
            mir,
            fn_abi,
            f,
            consts,
            pending_drop_glue,
            c_wrappers,
            cpp_wrappers,
            pending_types,
            hfa_counter: 0,
            tramp_counter: 0,
            local_offsets,
            local_types,
            frame,
            blocks,
            sret_param: if sret { Some(0) } else { None },
            indirect_params: Vec::new(),
            agg_arg_names: std::collections::VecDeque::new(),
            return_type,
            caller_location: None,
            ret_cast: abi::cast_return_info(tcx, fn_abi),
            ret_agg,
            eh_off,
            cleanup_blocks,
        };

        // Store the incoming parameter values into their MIR argument locals so
        // the rest of the MIR can treat every local uniformly as memory.
        let mut cursor = if sret { 1 } else { 0 };
        let requires_caller_location = instance.def.requires_caller_location(tcx);
        let rust_call_pack =
            mir.arg_count == 2 && matches!(fx.local_types[2].kind(), ty::Tuple(_)) && {
                let tys = match fx.local_types[2].kind() {
                    ty::Tuple(tys) => *tys,
                    _ => unreachable!(),
                };
                fn_abi.args.len() == 1 + tys.len() + usize::from(requires_caller_location)
            };
        if rust_call_pack {
            // Closure shim: MIR keeps the packed argument tuple in local 2,
            // while the RustCall ABI passes the environment plus the unpacked
            // tuple fields. Repack them into the tuple local.
            let env_local = Local::new(1);
            let env_ty = fx.local_types[1];
            match crate::abi::arg_mode(tcx, &fn_abi.args[0], crate::abi::is_c_abi(fn_abi.conv)) {
                QbeArgMode::Ignore => {}
                QbeArgMode::Direct(_t) => {
                    let v = QbeValue::Param(cursor);
                    cursor += 1;
                    let addr = fx.local_addr(env_local);
                    fx.store_scalar(addr, env_ty, v);
                }
                QbeArgMode::Indirect | QbeArgMode::Aggregate { .. } => {
                    let v = QbeValue::Param(cursor);
                    cursor += 1;
                    fx.indirect_params.push((env_local, v));
                }
                QbeArgMode::Pair(a, b, b_off) => {
                    let va = QbeValue::Param(cursor);
                    let vb = QbeValue::Param(cursor + 1);
                    cursor += 2;
                    let addr = fx.local_addr(env_local);
                    fx.store_typed(addr.clone(), a, va);
                    let addr_b = fx.add_off(addr, b_off.bytes());
                    fx.store_typed(addr_b, b, vb);
                }
                QbeArgMode::Cast {
                    unit,
                    unit_size,
                    count,
                    base_offset,
                } => {
                    let addr = fx.local_addr(env_local);
                    for i in 0..count {
                        let v = QbeValue::Param(cursor);
                        cursor += 1;
                        let off = base_offset + i as u64 * unit_size;
                        let field_addr = fx.add_off(addr.clone(), off);
                        fx.store_cast_reg(field_addr, unit, unit_size, v);
                    }
                }
            }
            let tuple_local = Local::new(2);
            let tuple_ty = fx.local_types[2];
            let tys = match tuple_ty.kind() {
                ty::Tuple(tys) => *tys,
                _ => unreachable!(),
            };
            let tuple_layout = fx.layout_of(tuple_ty);
            let tuple_addr = fx.local_addr(tuple_local);
            for (j, field_ty) in tys.iter().enumerate() {
                let field_addr =
                    fx.add_off(tuple_addr.clone(), tuple_layout.fields.offset(j).bytes());
                match crate::abi::arg_mode(
                    tcx,
                    &fn_abi.args[1 + j],
                    crate::abi::is_c_abi(fn_abi.conv),
                ) {
                    QbeArgMode::Ignore => {}
                    QbeArgMode::Direct(t) => {
                        let v = QbeValue::Param(cursor);
                        cursor += 1;
                        fx.store_typed(field_addr, t, v);
                    }
                    QbeArgMode::Pair(a, b, b_off) => {
                        let va = QbeValue::Param(cursor);
                        let vb = QbeValue::Param(cursor + 1);
                        cursor += 2;
                        fx.store_typed(field_addr.clone(), a, va);
                        let addr_b = fx.add_off(field_addr, b_off.bytes());
                        fx.store_typed(addr_b, b, vb);
                    }
                    QbeArgMode::Indirect | QbeArgMode::Aggregate { .. } => {
                        let ptr = QbeValue::Param(cursor);
                        cursor += 1;
                        let size = fx.layout_of(field_ty).size.bytes();
                        fx.copy_place(field_addr, ptr, size);
                    }
                    QbeArgMode::Cast {
                        unit,
                        unit_size,
                        count,
                        base_offset,
                    } => {
                        for i in 0..count {
                            let v = QbeValue::Param(cursor);
                            cursor += 1;
                            let off = base_offset + i as u64 * unit_size;
                            let addr = fx.add_off(field_addr.clone(), off);
                            fx.store_cast_reg(addr, unit, unit_size, v);
                        }
                    }
                }
            }
        }
        let regular_args = if rust_call_pack {
            0
        } else {
            fn_abi.args.len() - usize::from(requires_caller_location)
        };
        for (i, arg) in fn_abi.args.iter().take(regular_args).enumerate() {
            let local = Local::new(1 + i);
            match crate::abi::arg_mode(tcx, arg, crate::abi::is_c_abi(fn_abi.conv)) {
                QbeArgMode::Ignore => {}
                QbeArgMode::Direct(_t) => {
                    let v = QbeValue::Param(cursor);
                    cursor += 1;
                    let local_ty = fx.local_types[local.index()];
                    let addr = fx.local_addr(local);
                    fx.store_scalar(addr, local_ty, v);
                }
                QbeArgMode::Pair(a, b, b_off) => {
                    let va = QbeValue::Param(cursor);
                    let vb = QbeValue::Param(cursor + 1);
                    cursor += 2;
                    let addr = fx.local_addr(local);
                    fx.store_typed(addr.clone(), a, va);
                    let addr_b = fx.add_off(addr, b_off.bytes());
                    fx.store_typed(addr_b, b, vb);
                }
                QbeArgMode::Indirect | QbeArgMode::Aggregate { .. } => {
                    let v = QbeValue::Param(cursor);
                    cursor += 1;
                    fx.indirect_params.push((local, v));
                }
                QbeArgMode::Cast {
                    unit,
                    unit_size,
                    count,
                    base_offset,
                } => {
                    let addr = fx.local_addr(local);
                    for i in 0..count {
                        let v = QbeValue::Param(cursor);
                        cursor += 1;
                        let off = base_offset + i as u64 * unit_size;
                        let field_addr = fx.add_off(addr.clone(), off);
                        fx.store_cast_reg(field_addr, unit, unit_size, v);
                    }
                }
            }
        }
        if requires_caller_location {
            let v = QbeValue::Param(cursor);
            cursor += 1;
            fx.caller_location = Some(v);
        }
        let _ = cursor;
        // C-variadic function: initialize the `...` (VaList) argument local with
        // QBE's `vastart`, which sets up the platform va_list (on macOS/aarch64 a
        // single pointer into the register-save/stack area).
        if fn_abi.c_variadic {
            let ap_local = Local::new(mir.arg_count);
            let ap_addr = fx.local_addr(ap_local);
            fx.f.emit_void("vastart", ap_addr, QbeValue::None);
        }
        fx
    }

    fn store_typed(&mut self, addr: QbeValue, qbe_ty: QbeType, val: QbeValue) {
        let op = match qbe_ty {
            QbeType::I8 => "storeb",
            QbeType::I16 => "storeh",
            QbeType::I32 => "storew",
            QbeType::I64 | QbeType::Ptr => "storel",
            QbeType::F32 => "stores",
            QbeType::F64 => "stored",
            QbeType::I128 => {
                self.f.emit_blit(addr, val, 16);
                return;
            }
        };
        self.f.emit_void(op, val, addr);
    }

    fn place_ty(&self, place: Place<'tcx>) -> Ty<'tcx> {
        let mut ty = self.local_types[place.local.index()];
        for proj in place.projection.iter() {
            match proj {
                mir::ProjectionElem::Deref => {
                    ty = match ty.kind() {
                        ty::Ref(_, inner, _) | ty::RawPtr(inner, _) => *inner,
                        _ => self.fatal("qbe-mbt: Deref on non-pointer in place_ty"),
                    };
                }
                mir::ProjectionElem::Field(_, field_ty) => ty = field_ty,
                mir::ProjectionElem::Index(_) | mir::ProjectionElem::ConstantIndex { .. } => {
                    ty = ty.builtin_index().unwrap_or_else(|| {
                        self.fatal("qbe-mbt: index projection on non-array type")
                    });
                }
                mir::ProjectionElem::Downcast(_, _) => {}
                mir::ProjectionElem::Subslice { .. } => {
                    let elem = ty
                        .builtin_index()
                        .unwrap_or_else(|| self.fatal("qbe-mbt: Subslice on a non-slice place"));
                    ty = Ty::new_slice(self.tcx, elem);
                }
                mir::ProjectionElem::OpaqueCast(new_ty)
                | mir::ProjectionElem::UnwrapUnsafeBinder(new_ty) => {
                    ty = new_ty;
                }
                mir::ProjectionElem::PhantomDeref => {
                    self.fatal("qbe-mbt: unsupported projection in place_ty (M3)")
                }
            }
        }
        self.monomorphize(ty)
    }

    fn const_uint_operand(&self, op: &Operand<'tcx>) -> Option<u128> {
        let Operand::Constant(c) = op else {
            return None;
        };
        let konst = self.monomorphize(c.const_);
        let cv = konst
            .eval(self.tcx, ty::TypingEnv::fully_monomorphized(), c.span)
            .ok()?;
        match cv {
            ConstValue::Scalar(rustc_middle::mir::interpret::Scalar::Int(int)) => {
                Some(int.to_bits(int.size()))
            }
            _ => None,
        }
    }

    fn reachable_blocks(&self) -> Vec<bool> {
        let mut reachable = vec![false; self.mir.basic_blocks.len()];
        let mut stack = vec![mir::START_BLOCK];
        while let Some(bb) = stack.pop() {
            if reachable[bb.index()] {
                continue;
            }
            reachable[bb.index()] = true;
            let term = self.mir[bb].terminator();
            let next: Vec<mir::BasicBlock> = match &term.kind {
                mir::TerminatorKind::SwitchInt { discr, targets } => {
                    if let Some(value) = self.const_uint_operand(discr) {
                        vec![targets.target_for_value(value)]
                    } else {
                        targets.all_targets().to_vec()
                    }
                }
                _ => term.successors().collect(),
            };
            stack.extend(next);
        }
        reachable
    }

    fn codegen_body(&mut self) {
        let reachable = self.reachable_blocks();
        for (bb, data) in self.mir.basic_blocks.iter_enumerated() {
            if !reachable[bb.index()] {
                continue;
            }
            self.f.switch_to_block(self.blocks[bb.index()]);
            // A cleanup block is entered by the unwinder, which leaves the
            // exception object in x0. Save it before anything else can clobber
            // the register; `UnwindResume` reloads it later.
            if self.cleanup_blocks[bb.index()] {
                // `landingpad` reads x0, so it has to be the first instruction
                // of the block: anything emitted before it could be assigned
                // x0 by the register allocator.
                let exc = self.f.emit_landingpad();
                if let Some(off) = self.eh_off {
                    let slot = self.add_off(self.frame.clone(), off);
                    self.f.emit_void("storel", exc, slot);
                }
            }
            for stmt in &data.statements {
                self.dbg_point(stmt.source_info.span);
                self.codegen_statement(stmt);
            }
            let term = data.terminator();
            self.dbg_point(term.source_info.span);
            self.codegen_terminator(&term.kind, term.source_info.span);
        }
    }

    fn codegen_statement(&mut self, stmt: &mir::Statement<'tcx>) {
        match &stmt.kind {
            mir::StatementKind::Assign(to_place_and_rval) => {
                let place = to_place_and_rval.0;
                let rvalue = &to_place_and_rval.1;
                let ty = self.place_ty(place);
                if self.layout_of(ty).is_zst() {
                    return;
                }
                if self.is_i128_ty(ty) {
                    self.codegen_i128_assign(place, rvalue, stmt.source_info.span);
                } else if common::ty_scalar_qbe_type(self.tcx, ty).is_some() {
                    let val = self.codegen_rvalue(ty, rvalue, stmt.source_info.span);
                    self.write_place(place, val);
                } else {
                    self.codegen_aggregate_assign(place, ty, rvalue, stmt.source_info.span);
                }
            }
            mir::StatementKind::StorageLive(_)
            | mir::StatementKind::StorageDead(_)
            | mir::StatementKind::FakeRead(_)
            | mir::StatementKind::Nop
            | mir::StatementKind::BackwardIncompatibleDropHint { .. }
            | mir::StatementKind::AscribeUserType(_, _)
            | mir::StatementKind::PlaceMention(_)
            | mir::StatementKind::Coverage(_)
            | mir::StatementKind::ConstEvalCounter => {}
            mir::StatementKind::SetDiscriminant {
                place,
                variant_index,
            } => {
                self.codegen_set_discriminant(**place, *variant_index);
            }
            mir::StatementKind::Intrinsic(intrinsic) => match &**intrinsic {
                mir::NonDivergingIntrinsic::Assume(_) => {}
                mir::NonDivergingIntrinsic::CopyNonOverlapping(copy) => {
                    let dst_ty = self.operand_ty(&copy.dst);
                    let pointee = match dst_ty.kind() {
                        ty::RawPtr(pointee, _) => *pointee,
                        other => self.fatal(format!(
                            "qbe-mbt: CopyNonOverlapping destination is {other:?}"
                        )),
                    };
                    let elem_size = self.layout_of(pointee).size.bytes();
                    let dst = self.operand_scalar(&copy.dst);
                    let src = self.operand_scalar(&copy.src);
                    let count_ty = self.operand_ty(&copy.count);
                    let count_qbe = self.qbe_type_of(count_ty);
                    let count = self.operand_scalar(&copy.count);
                    let count = cast::canon_to_l(self.f, count, count_qbe, false);
                    let bytes = if elem_size != 1 {
                        self.f
                            .emit_bin("mul", QbeType::I64, count, QbeValue::Int(elem_size as i64))
                    } else {
                        count
                    };
                    self.f.emit_call(
                        "memcpy",
                        None,
                        &[
                            (QbeType::Ptr, dst),
                            (QbeType::Ptr, src),
                            (QbeType::I64, bytes),
                        ],
                    );
                }
            },
            other => {
                self.fatal(format!("qbe-mbt: unsupported MIR statement {other:?} (M2)"));
            }
        }
    }

    /// True when the crate is compiled with panic=unwind (real unwinding).
    fn unwinds(&self) -> bool {
        self.tcx.sess.panic_strategy() == rustc_target::spec::PanicStrategy::Unwind
    }

    /// QBE class token for a call argument. `QbeType::I128` is used as the
    /// sentinel for a by-value i128 aggregate argument (class `:qa16`).
    /// Register the `:qaN` declaration for an aggregate class name. Any name a
    /// signature or call mentions must have a matching `type` line in the module.
    fn note_agg_type(&mut self, name: &str) {
        let size: u64 = name.trim_start_matches("qa").parse().unwrap_or(16);
        let body = crate::abi::int_agg_body(size);
        self.pending_types
            .borrow_mut()
            .push((name.to_string(), body));
    }

    fn qbe_class_token(&self, t: QbeType) -> String {
        if t == QbeType::I128 {
            ":qa16".to_string()
        } else {
            t.class().to_string()
        }
    }

    /// Emit a `dbgfile` (once, on first use) and a `dbgloc` for `span` when
    /// debug info is enabled. No-op otherwise.
    fn dbg_point(&mut self, span: rustc_span::Span) {
        if self.tcx.sess.opts.debuginfo == rustc_session::config::DebugInfo::None {
            return;
        }
        if span.is_dummy() {
            return;
        }
        let info = {
            let sm = self.tcx.sess.source_map();
            let loc = sm.lookup_char_pos(span.lo());
            let path = sm
                .span_to_filename(span)
                .prefer_local_unconditionally()
                .to_string_lossy()
                .into_owned();
            (loc.line, path)
        };
        let (line, path) = info;
        let line = match u32::try_from(line) {
            Ok(l) if l != 0 => l,
            _ => return,
        };
        if self.f.dbg_file.is_none() {
            self.f.dbg_file = Some(path);
        }
        self.f.emit_dbgloc(line, 0);
    }

    fn copy_place(&mut self, dst: QbeValue, src: QbeValue, size: u64) {
        if size == 0 {
            return;
        }
        self.f.emit_blit(dst, src, size);
    }

    // ---- i128 lowering -------------------------------------------------
    //
    // QBE has no 128-bit scalar class. i128/u128 values are represented as a
    // pointer to 16 bytes (two l words, little endian) under our Rust-ABI
    // convention: by-value arguments are pointers, returns use the hidden
    // result pointer. This is not the platform C ABI (see limitations).

    fn is_i128_ty(&self, ty: Ty<'tcx>) -> bool {
        matches!(
            common::layout_scalar(self.layout_of(ty)).map(|s| s.primitive()),
            Some(rustc_abi::Primitive::Int(rustc_abi::Integer::I128, _))
        )
    }

    fn i128_alloc(&mut self) -> QbeValue {
        self.f.emit_alloc(16, 8)
    }

    fn load_i128(&mut self, addr: QbeValue) -> (QbeValue, QbeValue) {
        let lo = self.load_typed(addr.clone(), QbeType::I64);
        let hi_addr = self.add_off(addr, 8);
        let hi = self.load_typed(hi_addr, QbeType::I64);
        (lo, hi)
    }

    fn store_i128(&mut self, addr: QbeValue, lo: QbeValue, hi: QbeValue) {
        self.store_typed(addr.clone(), QbeType::I64, lo);
        let hi_addr = self.add_off(addr, 8);
        self.store_typed(hi_addr, QbeType::I64, hi);
    }

    fn i128_const(&mut self, bits: u128) -> QbeValue {
        let addr = self.i128_alloc();
        self.store_i128(
            addr.clone(),
            QbeValue::Int(bits as u64 as i64),
            QbeValue::Int((bits >> 64) as u64 as i64),
        );
        addr
    }

    /// Address of an i128 operand (places already live in memory; constants
    /// are materialized in a temporary).
    fn operand_i128(&mut self, op: &Operand<'tcx>) -> QbeValue {
        match op {
            Operand::Copy(place) | Operand::Move(place) => self.place_addr(*place).0,
            Operand::Constant(c) => {
                let typing_env = ty::TypingEnv::fully_monomorphized();
                let konst = self.monomorphize(c.const_);
                let cv = match konst.eval(self.tcx, typing_env, c.span) {
                    Ok(cv) => cv,
                    Err(err) => self.tcx.sess.dcx().span_fatal(
                        c.span,
                        format!("qbe-mbt: constant evaluation failed: {err:?}"),
                    ),
                };
                match cv {
                    ConstValue::Scalar(rustc_middle::mir::interpret::Scalar::Int(int)) => {
                        let ty = self.operand_ty(op);
                        let size = self.layout_of(ty).size;
                        if size.bytes() != 16 {
                            self.fatal("qbe-mbt: i128 constant has a non-16-byte type");
                        }
                        self.i128_const(int.to_bits(size))
                    }
                    other => self.fatal(format!("qbe-mbt: unsupported i128 constant {other:?}")),
                }
            }
            Operand::RuntimeChecks(_) => self.fatal("qbe-mbt: RuntimeChecks i128 operand"),
        }
    }

    fn bool_l(&mut self, flag: QbeValue) -> QbeValue {
        self.f.emit_un("extuw", QbeType::I64, flag)
    }

    fn i128_cmp_flag(
        &mut self,
        op: mir::BinOp,
        a_lo: QbeValue,
        a_hi: QbeValue,
        b_lo: QbeValue,
        b_hi: QbeValue,
        signed: bool,
    ) -> QbeValue {
        let eq_hi = self
            .f
            .emit_bin("ceql", QbeType::I32, a_hi.clone(), b_hi.clone());
        let eq_lo = self
            .f
            .emit_bin("ceql", QbeType::I32, a_lo.clone(), b_lo.clone());
        let eq = self
            .f
            .emit_bin("and", QbeType::I32, eq_hi.clone(), eq_lo.clone());
        match op {
            mir::BinOp::Eq => eq,
            mir::BinOp::Ne => self.f.emit_bin("xor", QbeType::I32, eq, QbeValue::Int(1)),
            mir::BinOp::Lt | mir::BinOp::Le | mir::BinOp::Gt | mir::BinOp::Ge => {
                let hi_lt_name = if signed { "csltl" } else { "cultl" };
                let hi_gt_name = if signed { "csgtl" } else { "cugtl" };
                let hi_lt = self
                    .f
                    .emit_bin(hi_lt_name, QbeType::I32, a_hi.clone(), b_hi.clone());
                let hi_gt = self.f.emit_bin(hi_gt_name, QbeType::I32, a_hi, b_hi);
                let lo_lt = self
                    .f
                    .emit_bin("cultl", QbeType::I32, a_lo.clone(), b_lo.clone());
                let lo_gt = self.f.emit_bin("cugtl", QbeType::I32, a_lo, b_lo);
                let lt = {
                    let t = self.f.emit_bin("and", QbeType::I32, eq_hi.clone(), lo_lt);
                    self.f.emit_bin("or", QbeType::I32, hi_lt, t)
                };
                let gt = {
                    let t = self.f.emit_bin("and", QbeType::I32, eq_hi, lo_gt);
                    self.f.emit_bin("or", QbeType::I32, hi_gt, t)
                };
                match op {
                    mir::BinOp::Lt => lt,
                    mir::BinOp::Le => self.f.emit_bin("or", QbeType::I32, lt, eq),
                    mir::BinOp::Gt => gt,
                    mir::BinOp::Ge => self.f.emit_bin("or", QbeType::I32, gt, eq),
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }
    }

    fn i128_mul(
        &mut self,
        a_lo: QbeValue,
        a_hi: QbeValue,
        b_lo: QbeValue,
        b_hi: QbeValue,
    ) -> (QbeValue, QbeValue) {
        let mask = QbeValue::Int(0xFFFF_FFFF);
        let cross1 = self
            .f
            .emit_bin("mul", QbeType::I64, a_lo.clone(), b_hi.clone());
        let cross2 = self
            .f
            .emit_bin("mul", QbeType::I64, a_hi.clone(), b_lo.clone());
        let a0 = self
            .f
            .emit_bin("and", QbeType::I64, a_lo.clone(), mask.clone());
        let a1 = self
            .f
            .emit_bin("shr", QbeType::I64, a_lo.clone(), QbeValue::Int(32));
        let b0 = self.f.emit_bin("and", QbeType::I64, b_lo.clone(), mask);
        let b1 = self
            .f
            .emit_bin("shr", QbeType::I64, b_lo.clone(), QbeValue::Int(32));
        let p00 = self.f.emit_bin("mul", QbeType::I64, a0.clone(), b0.clone());
        let p01 = self.f.emit_bin("mul", QbeType::I64, a0, b1.clone());
        let p10 = self.f.emit_bin("mul", QbeType::I64, a1.clone(), b0);
        let p11 = self.f.emit_bin("mul", QbeType::I64, a1, b1);
        let mid = self
            .f
            .emit_bin("add", QbeType::I64, p01.clone(), p10.clone());
        let carry = self.f.emit_bin("cultl", QbeType::I32, mid.clone(), p01);
        let carry_l = self.bool_l(carry);
        let mid_shl = self
            .f
            .emit_bin("shl", QbeType::I64, mid.clone(), QbeValue::Int(32));
        let lo = self.f.emit_bin("add", QbeType::I64, p00.clone(), mid_shl);
        let lo_carry = self.f.emit_bin("cultl", QbeType::I32, lo.clone(), p00);
        let lo_carry_l = self.bool_l(lo_carry);
        let mid_shr = self.f.emit_bin("shr", QbeType::I64, mid, QbeValue::Int(32));
        let hi0 = self.f.emit_bin("add", QbeType::I64, p11, mid_shr);
        let carry_shl = self
            .f
            .emit_bin("shl", QbeType::I64, carry_l, QbeValue::Int(32));
        let hi1 = self.f.emit_bin("add", QbeType::I64, hi0, carry_shl);
        let hi2 = self.f.emit_bin("add", QbeType::I64, hi1, lo_carry_l);
        let hi3 = self.f.emit_bin("add", QbeType::I64, hi2, cross1);
        let hi = self.f.emit_bin("add", QbeType::I64, hi3, cross2);
        (lo, hi)
    }

    fn i128_shift(
        &mut self,
        a_lo: QbeValue,
        a_hi: QbeValue,
        amt: QbeValue,
        left: bool,
        arith: bool,
    ) -> (QbeValue, QbeValue) {
        let ge = self
            .f
            .emit_bin("cugel", QbeType::I32, amt.clone(), QbeValue::Int(64));
        let ge_blk = self.f.new_block();
        let lt_blk = self.f.new_block();
        let zero_blk = self.f.new_block();
        let nz_blk = self.f.new_block();
        let merge = self.f.new_block();
        self.f.jnz(ge, ge_blk, lt_blk);

        self.f.switch_to_block(ge_blk);
        let shamt_l = self
            .f
            .emit_bin("sub", QbeType::I64, amt.clone(), QbeValue::Int(64));
        let shamt = cast::truncate_int(self.f, shamt_l, QbeType::I64, QbeType::I32);
        let (ge_lo, ge_hi) = if left {
            (
                QbeValue::Int(0),
                self.f.emit_bin("shl", QbeType::I64, a_lo.clone(), shamt),
            )
        } else if arith {
            (
                self.f.emit_bin("sar", QbeType::I64, a_hi.clone(), shamt),
                self.f
                    .emit_bin("sar", QbeType::I64, a_hi.clone(), QbeValue::Int(63)),
            )
        } else {
            (
                self.f.emit_bin("shr", QbeType::I64, a_hi.clone(), shamt),
                QbeValue::Int(0),
            )
        };
        self.f.jmp(merge);

        self.f.switch_to_block(lt_blk);
        let is_zero = self
            .f
            .emit_bin("ceql", QbeType::I32, amt.clone(), QbeValue::Int(0));
        self.f.jnz(is_zero, zero_blk, nz_blk);

        self.f.switch_to_block(zero_blk);
        let zero_lo = self.f.emit_un("copy", QbeType::I64, a_lo.clone());
        let zero_hi = self.f.emit_un("copy", QbeType::I64, a_hi.clone());
        self.f.jmp(merge);

        self.f.switch_to_block(nz_blk);
        let shamt = cast::truncate_int(self.f, amt.clone(), QbeType::I64, QbeType::I32);
        let inv = self
            .f
            .emit_bin("sub", QbeType::I64, QbeValue::Int(64), amt.clone());
        let inv = cast::truncate_int(self.f, inv, QbeType::I64, QbeType::I32);
        let (nz_lo, nz_hi) = if left {
            let lo = self
                .f
                .emit_bin("shl", QbeType::I64, a_lo.clone(), shamt.clone());
            let a_hi_shl = self
                .f
                .emit_bin("shl", QbeType::I64, a_hi.clone(), shamt.clone());
            let a_lo_shr = self.f.emit_bin("shr", QbeType::I64, a_lo.clone(), inv);
            let hi = self.f.emit_bin("or", QbeType::I64, a_hi_shl, a_lo_shr);
            (lo, hi)
        } else {
            let a_lo_shr = self
                .f
                .emit_bin("shr", QbeType::I64, a_lo.clone(), shamt.clone());
            let a_hi_shl = self.f.emit_bin("shl", QbeType::I64, a_hi.clone(), inv);
            let lo = self.f.emit_bin("or", QbeType::I64, a_lo_shr, a_hi_shl);
            let hi = if arith {
                self.f.emit_bin("sar", QbeType::I64, a_hi.clone(), shamt)
            } else {
                self.f.emit_bin("shr", QbeType::I64, a_hi.clone(), shamt)
            };
            (lo, hi)
        };
        self.f.jmp(merge);

        self.f.switch_to_block(merge);
        let lo = self.f.emit_phi(
            QbeType::I64,
            &[(ge_blk, ge_lo), (zero_blk, zero_lo), (nz_blk, nz_lo)],
        );
        let hi = self.f.emit_phi(
            QbeType::I64,
            &[(ge_blk, ge_hi), (zero_blk, zero_hi), (nz_blk, nz_hi)],
        );
        (lo, hi)
    }

    fn i128_to_float(&mut self, lo: QbeValue, hi: QbeValue, signed: bool, to: QbeType) -> QbeValue {
        let hi_f = if signed {
            self.f.emit_un("sltof", QbeType::F64, hi)
        } else {
            self.f.emit_un("ultof", QbeType::F64, hi)
        };
        let lo_f = self.f.emit_un("ultof", QbeType::F64, lo);
        let scale = self.float_const(QbeType::F64, 0x43F0_0000_0000_0000u128);
        let scaled = self.f.emit_bin("mul", QbeType::F64, hi_f, scale);
        let sum = self.f.emit_bin("add", QbeType::F64, scaled, lo_f);
        if to == QbeType::F32 {
            self.f.emit_un("truncd", QbeType::F32, sum)
        } else {
            sum
        }
    }

    fn i128_from_int(
        &mut self,
        v: QbeValue,
        from_ty: Ty<'tcx>,
        signed: bool,
    ) -> (QbeValue, QbeValue) {
        let qbe = self.qbe_type_of(from_ty);
        let lo = cast::canon_to_l(self.f, v, qbe, signed);
        let hi = if signed {
            let neg = self
                .f
                .emit_bin("csltl", QbeType::I32, lo.clone(), QbeValue::Int(0));
            let neg_l = self.bool_l(neg);
            self.f
                .emit_bin("sub", QbeType::I64, QbeValue::Int(0), neg_l)
        } else {
            QbeValue::Int(0)
        };
        (lo, hi)
    }

    fn i128_from_float(
        &mut self,
        v: QbeValue,
        from_ty: Ty<'tcx>,
        signed: bool,
    ) -> (QbeValue, QbeValue) {
        let qbe = self.qbe_type_of(from_ty);
        let op = match (qbe, signed) {
            (QbeType::F32, true) => "stosi",
            (QbeType::F32, false) => "stoui",
            (QbeType::F64, true) => "dtosi",
            (QbeType::F64, false) => "dtoui",
            _ => self.fatal("qbe-mbt: unsupported float to i128 conversion"),
        };
        let bits = self.f.emit_un(op, QbeType::I64, v);
        if signed {
            let neg = self
                .f
                .emit_bin("csltl", QbeType::I32, bits.clone(), QbeValue::Int(0));
            let neg_l = self.bool_l(neg);
            let hi = self
                .f
                .emit_bin("sub", QbeType::I64, QbeValue::Int(0), neg_l);
            (bits, hi)
        } else {
            (bits, QbeValue::Int(0))
        }
    }

    fn i128_apply_sign(
        &mut self,
        lo: QbeValue,
        hi: QbeValue,
        neg: QbeValue,
    ) -> (QbeValue, QbeValue) {
        let mask = self.bool_l(neg);
        let mask = self.f.emit_bin("sub", QbeType::I64, QbeValue::Int(0), mask);
        let t_lo = self.f.emit_bin("xor", QbeType::I64, lo, mask.clone());
        let t_hi = self.f.emit_bin("xor", QbeType::I64, hi, mask.clone());
        let borrow = self
            .f
            .emit_bin("cultl", QbeType::I32, t_lo.clone(), mask.clone());
        let borrow = self.bool_l(borrow);
        let new_lo = self.f.emit_bin("sub", QbeType::I64, t_lo, mask.clone());
        let new_hi0 = self.f.emit_bin("sub", QbeType::I64, t_hi, mask);
        let new_hi = self.f.emit_bin("sub", QbeType::I64, new_hi0, borrow);
        (new_lo, new_hi)
    }

    fn i128_abs(&mut self, lo: QbeValue, hi: QbeValue) -> (QbeValue, QbeValue, QbeValue) {
        let neg = self
            .f
            .emit_bin("csltl", QbeType::I32, hi.clone(), QbeValue::Int(0));
        let (lo, hi) = self.i128_apply_sign(lo, hi, neg.clone());
        (lo, hi, neg)
    }

    fn i128_udivmod_parts(
        &mut self,
        a_lo: QbeValue,
        a_hi: QbeValue,
        b_lo: QbeValue,
        b_hi: QbeValue,
    ) -> (QbeValue, QbeValue, QbeValue, QbeValue) {
        let b_zero = {
            let l = self
                .f
                .emit_bin("ceql", QbeType::I32, b_lo.clone(), QbeValue::Int(0));
            let h = self
                .f
                .emit_bin("ceql", QbeType::I32, b_hi.clone(), QbeValue::Int(0));
            self.f.emit_bin("and", QbeType::I32, l, h)
        };
        let zero_blk = self.f.new_block();
        let entry_blk = self.f.new_block();
        let loop_blk = self.f.new_block();
        let body_blk = self.f.new_block();
        let sub_blk = self.f.new_block();
        let nosub_blk = self.f.new_block();
        let end_blk = self.f.new_block();
        self.f.jnz(b_zero, zero_blk, entry_blk);

        self.f.switch_to_block(zero_blk);
        self.f.emit_void0("hlt");

        self.f.switch_to_block(entry_blk);
        let a_lo_s = self.f.emit_alloc(8, 8);
        let a_hi_s = self.f.emit_alloc(8, 8);
        let q_lo_s = self.f.emit_alloc(8, 8);
        let q_hi_s = self.f.emit_alloc(8, 8);
        let r_lo_s = self.f.emit_alloc(8, 8);
        let r_hi_s = self.f.emit_alloc(8, 8);
        let i_s = self.f.emit_alloc(8, 8);
        self.store_typed(a_lo_s.clone(), QbeType::I64, a_lo);
        self.store_typed(a_hi_s.clone(), QbeType::I64, a_hi);
        self.store_typed(q_lo_s.clone(), QbeType::I64, QbeValue::Int(0));
        self.store_typed(q_hi_s.clone(), QbeType::I64, QbeValue::Int(0));
        self.store_typed(r_lo_s.clone(), QbeType::I64, QbeValue::Int(0));
        self.store_typed(r_hi_s.clone(), QbeType::I64, QbeValue::Int(0));
        self.store_typed(i_s.clone(), QbeType::I64, QbeValue::Int(0));
        self.f.jmp(loop_blk);

        self.f.switch_to_block(loop_blk);
        let i = self.load_typed(i_s.clone(), QbeType::I64);
        let done = self
            .f
            .emit_bin("cugel", QbeType::I32, i, QbeValue::Int(128));
        self.f.jnz(done, end_blk, body_blk);

        self.f.switch_to_block(body_blk);
        let a_lo = self.load_typed(a_lo_s.clone(), QbeType::I64);
        let a_hi = self.load_typed(a_hi_s.clone(), QbeType::I64);
        let q_lo = self.load_typed(q_lo_s.clone(), QbeType::I64);
        let q_hi = self.load_typed(q_hi_s.clone(), QbeType::I64);
        let r_lo = self.load_typed(r_lo_s.clone(), QbeType::I64);
        let r_hi = self.load_typed(r_hi_s.clone(), QbeType::I64);
        let bit = self
            .f
            .emit_bin("shr", QbeType::I64, a_hi.clone(), QbeValue::Int(63));
        let bit = self.f.emit_bin("and", QbeType::I64, bit, QbeValue::Int(1));
        let a_next_lo = self
            .f
            .emit_bin("shl", QbeType::I64, a_lo.clone(), QbeValue::Int(1));
        let a_hi_shl = self
            .f
            .emit_bin("shl", QbeType::I64, a_hi.clone(), QbeValue::Int(1));
        let a_lo_shr = self
            .f
            .emit_bin("shr", QbeType::I64, a_lo, QbeValue::Int(63));
        let a_next_hi = self.f.emit_bin("or", QbeType::I64, a_hi_shl, a_lo_shr);
        let r_next_lo = self
            .f
            .emit_bin("shl", QbeType::I64, r_lo.clone(), QbeValue::Int(1));
        let r_next_lo = self.f.emit_bin("or", QbeType::I64, r_next_lo, bit);
        let r_hi_shl = self
            .f
            .emit_bin("shl", QbeType::I64, r_hi.clone(), QbeValue::Int(1));
        let r_lo_shr = self
            .f
            .emit_bin("shr", QbeType::I64, r_lo, QbeValue::Int(63));
        let r_next_hi = self.f.emit_bin("or", QbeType::I64, r_hi_shl, r_lo_shr);
        let q_next_lo = self
            .f
            .emit_bin("shl", QbeType::I64, q_lo.clone(), QbeValue::Int(1));
        let q_hi_shl = self.f.emit_bin("shl", QbeType::I64, q_hi, QbeValue::Int(1));
        let q_lo_shr = self
            .f
            .emit_bin("shr", QbeType::I64, q_lo, QbeValue::Int(63));
        let q_next_hi = self.f.emit_bin("or", QbeType::I64, q_hi_shl, q_lo_shr);
        let ge = self.i128_cmp_flag(
            mir::BinOp::Ge,
            r_next_lo.clone(),
            r_next_hi.clone(),
            b_lo.clone(),
            b_hi.clone(),
            false,
        );
        let i = self.load_typed(i_s.clone(), QbeType::I64);
        let i_next = self.f.emit_bin("add", QbeType::I64, i, QbeValue::Int(1));
        self.f.jnz(ge, sub_blk, nosub_blk);

        self.f.switch_to_block(sub_blk);
        let new_r_lo = self
            .f
            .emit_bin("sub", QbeType::I64, r_next_lo.clone(), b_lo.clone());
        let borrow = self
            .f
            .emit_bin("cultl", QbeType::I32, r_next_lo.clone(), b_lo.clone());
        let borrow = self.bool_l(borrow);
        let new_r_hi0 = self
            .f
            .emit_bin("sub", QbeType::I64, r_next_hi.clone(), b_hi.clone());
        let new_r_hi = self.f.emit_bin("sub", QbeType::I64, new_r_hi0, borrow);
        let new_q_lo = self
            .f
            .emit_bin("or", QbeType::I64, q_next_lo.clone(), QbeValue::Int(1));
        self.store_typed(a_lo_s.clone(), QbeType::I64, a_next_lo.clone());
        self.store_typed(a_hi_s.clone(), QbeType::I64, a_next_hi.clone());
        self.store_typed(q_lo_s.clone(), QbeType::I64, new_q_lo);
        self.store_typed(q_hi_s.clone(), QbeType::I64, q_next_hi.clone());
        self.store_typed(r_lo_s.clone(), QbeType::I64, new_r_lo);
        self.store_typed(r_hi_s.clone(), QbeType::I64, new_r_hi);
        self.store_typed(i_s.clone(), QbeType::I64, i_next.clone());
        self.f.jmp(loop_blk);

        self.f.switch_to_block(nosub_blk);
        self.store_typed(a_lo_s.clone(), QbeType::I64, a_next_lo.clone());
        self.store_typed(a_hi_s.clone(), QbeType::I64, a_next_hi.clone());
        self.store_typed(q_lo_s.clone(), QbeType::I64, q_next_lo.clone());
        self.store_typed(q_hi_s.clone(), QbeType::I64, q_next_hi.clone());
        self.store_typed(r_lo_s.clone(), QbeType::I64, r_next_lo.clone());
        self.store_typed(r_hi_s.clone(), QbeType::I64, r_next_hi.clone());
        self.store_typed(i_s.clone(), QbeType::I64, i_next.clone());
        self.f.jmp(loop_blk);

        self.f.switch_to_block(end_blk);
        let q_lo = self.load_typed(q_lo_s.clone(), QbeType::I64);
        let q_hi = self.load_typed(q_hi_s.clone(), QbeType::I64);
        let r_lo = self.load_typed(r_lo_s.clone(), QbeType::I64);
        let r_hi = self.load_typed(r_hi_s.clone(), QbeType::I64);
        (q_lo, q_hi, r_lo, r_hi)
    }

    fn codegen_i128_with_overflow(
        &mut self,
        op: mir::BinOp,
        a: &Operand<'tcx>,
        b: &Operand<'tcx>,
        dst: QbeValue,
        layout: TyAndLayout<'tcx>,
    ) {
        let operand_ty = self.operand_ty(a);
        let signed = common::ty_is_signed(operand_ty);
        let a_addr = self.operand_i128(a);
        let b_addr = self.operand_i128(b);
        let (a_lo, a_hi) = self.load_i128(a_addr);
        let (b_lo, b_hi) = self.load_i128(b_addr);
        let (lo, hi, flag) = match op {
            mir::BinOp::AddWithOverflow | mir::BinOp::SubWithOverflow => {
                let is_add = matches!(op, mir::BinOp::AddWithOverflow);
                let lo = self.f.emit_bin(
                    if is_add { "add" } else { "sub" },
                    QbeType::I64,
                    a_lo.clone(),
                    b_lo.clone(),
                );
                let carry = self.f.emit_bin(
                    if is_add { "cultl" } else { "cultl" },
                    QbeType::I32,
                    if is_add { lo.clone() } else { a_lo.clone() },
                    if is_add { a_lo.clone() } else { b_lo.clone() },
                );
                let carry_l = self.bool_l(carry);
                let hi0 = self.f.emit_bin(
                    if is_add { "add" } else { "sub" },
                    QbeType::I64,
                    a_hi.clone(),
                    b_hi.clone(),
                );
                let hi = self.f.emit_bin(
                    if is_add { "add" } else { "sub" },
                    QbeType::I64,
                    hi0,
                    carry_l,
                );
                let flag = if signed {
                    let sign = |this: &mut Self, v: QbeValue| {
                        this.f.emit_bin("csltl", QbeType::I32, v, QbeValue::Int(0))
                    };
                    let sa = sign(self, a_hi.clone());
                    let sb = sign(self, b_hi.clone());
                    let sr = sign(self, hi.clone());
                    if is_add {
                        let same = self.f.emit_bin("ceqw", QbeType::I32, sa.clone(), sb);
                        let changed = self.f.emit_bin("cnew", QbeType::I32, sr, sa);
                        self.f.emit_bin("and", QbeType::I32, same, changed)
                    } else {
                        let diff = self.f.emit_bin("cnew", QbeType::I32, sa.clone(), sb);
                        let changed = self.f.emit_bin("cnew", QbeType::I32, sr, sa);
                        self.f.emit_bin("and", QbeType::I32, diff, changed)
                    }
                } else if is_add {
                    self.i128_cmp_flag(
                        mir::BinOp::Lt,
                        lo.clone(),
                        hi.clone(),
                        a_lo.clone(),
                        a_hi.clone(),
                        false,
                    )
                } else {
                    self.i128_cmp_flag(
                        mir::BinOp::Lt,
                        a_lo.clone(),
                        a_hi.clone(),
                        b_lo.clone(),
                        b_hi.clone(),
                        false,
                    )
                };
                (lo, hi, flag)
            }
            mir::BinOp::MulWithOverflow => {
                let (lo, hi) =
                    self.i128_mul(a_lo.clone(), a_hi.clone(), b_lo.clone(), b_hi.clone());
                // 256-bit product via 32-bit limbs to detect overflow.
                let mask = QbeValue::Int(0xFFFF_FFFF);
                let mut al: Vec<QbeValue> = (0..4).map(|_| QbeValue::Int(0)).collect();
                let mut bl: Vec<QbeValue> = (0..4).map(|_| QbeValue::Int(0)).collect();
                al[0] = self
                    .f
                    .emit_bin("and", QbeType::I64, a_lo.clone(), mask.clone());
                al[1] = self
                    .f
                    .emit_bin("shr", QbeType::I64, a_lo, QbeValue::Int(32));
                al[2] = self
                    .f
                    .emit_bin("and", QbeType::I64, a_hi.clone(), mask.clone());
                al[3] = self
                    .f
                    .emit_bin("shr", QbeType::I64, a_hi, QbeValue::Int(32));
                bl[0] = self
                    .f
                    .emit_bin("and", QbeType::I64, b_lo.clone(), mask.clone());
                bl[1] = self
                    .f
                    .emit_bin("shr", QbeType::I64, b_lo, QbeValue::Int(32));
                bl[2] = self
                    .f
                    .emit_bin("and", QbeType::I64, b_hi.clone(), mask.clone());
                bl[3] = self
                    .f
                    .emit_bin("shr", QbeType::I64, b_hi, QbeValue::Int(32));
                let mut p: Vec<QbeValue> = (0..8).map(|_| QbeValue::Int(0)).collect();
                for i in 0..4 {
                    let mut carry = QbeValue::Int(0);
                    for j in 0..4 {
                        let prod =
                            self.f
                                .emit_bin("mul", QbeType::I64, al[i].clone(), bl[j].clone());
                        let t0 = self.f.emit_bin("add", QbeType::I64, p[i + j].clone(), prod);
                        let t = self.f.emit_bin("add", QbeType::I64, t0, carry.clone());
                        p[i + j] = self
                            .f
                            .emit_bin("and", QbeType::I64, t.clone(), mask.clone());
                        carry = self.f.emit_bin("shr", QbeType::I64, t, QbeValue::Int(32));
                    }
                    p[i + 4] = carry;
                }
                let flag = if signed {
                    let sign = self.f.emit_bin(
                        "and",
                        QbeType::I64,
                        p[3].clone(),
                        QbeValue::Int(0x8000_0000),
                    );
                    let sign = self
                        .f
                        .emit_bin("cnel", QbeType::I32, sign, QbeValue::Int(0));
                    let sign_l = self.bool_l(sign);
                    let exp = self
                        .f
                        .emit_bin("sub", QbeType::I64, QbeValue::Int(0), sign_l);
                    let mut flag = QbeValue::Int(0);
                    for k in 4..8 {
                        let ne = self
                            .f
                            .emit_bin("cnel", QbeType::I32, p[k].clone(), exp.clone());
                        flag = self.f.emit_bin("or", QbeType::I32, flag, ne);
                    }
                    flag
                } else {
                    let mut flag = QbeValue::Int(0);
                    for k in 4..8 {
                        let ne =
                            self.f
                                .emit_bin("cnel", QbeType::I32, p[k].clone(), QbeValue::Int(0));
                        flag = self.f.emit_bin("or", QbeType::I32, flag, ne);
                    }
                    flag
                };
                (lo, hi, flag)
            }
            _ => unreachable!(),
        };
        let off_value = layout.fields.offset(0).bytes();
        let off_flag = layout.fields.offset(1).bytes();
        let value_addr = self.add_off(dst.clone(), off_value);
        self.store_i128(value_addr, lo, hi);
        let flag_addr = self.add_off(dst, off_flag);
        self.store_typed(flag_addr, QbeType::I8, flag);
    }

    fn codegen_i128_assign(&mut self, place: Place<'tcx>, rvalue: &mir::Rvalue<'tcx>, span: Span) {
        let (dst, _ty) = self.place_addr(place);
        match rvalue {
            mir::Rvalue::Use(op, _) => {
                let src = self.operand_i128(op);
                self.copy_place(dst, src, 16);
            }
            mir::Rvalue::BinaryOp(op, operands) => {
                let (a, b) = &**operands;
                let a_addr = self.operand_i128(a);
                let (a_lo, a_hi) = self.load_i128(a_addr);
                let is_shift = matches!(
                    op,
                    mir::BinOp::Shl
                        | mir::BinOp::ShlUnchecked
                        | mir::BinOp::Shr
                        | mir::BinOp::ShrUnchecked
                );
                let shift_amt = if is_shift {
                    Some(self.i128_shift_amount(b))
                } else {
                    None
                };
                let (b_lo, b_hi) = if is_shift {
                    (QbeValue::Int(0), QbeValue::Int(0))
                } else {
                    let b_addr = self.operand_i128(b);
                    self.load_i128(b_addr)
                };
                let signed = common::ty_is_signed(self.operand_ty(a));
                let (lo, hi) = match op {
                    mir::BinOp::Add | mir::BinOp::AddUnchecked => {
                        let lo = self
                            .f
                            .emit_bin("add", QbeType::I64, a_lo.clone(), b_lo.clone());
                        let carry = self.f.emit_bin("cultl", QbeType::I32, lo.clone(), a_lo);
                        let carry = self.bool_l(carry);
                        let hi0 = self.f.emit_bin("add", QbeType::I64, a_hi, b_hi);
                        let hi = self.f.emit_bin("add", QbeType::I64, hi0, carry);
                        (lo, hi)
                    }
                    mir::BinOp::Sub | mir::BinOp::SubUnchecked => {
                        let lo = self
                            .f
                            .emit_bin("sub", QbeType::I64, a_lo.clone(), b_lo.clone());
                        let borrow = self.f.emit_bin("cultl", QbeType::I32, a_lo, b_lo);
                        let borrow = self.bool_l(borrow);
                        let hi0 = self.f.emit_bin("sub", QbeType::I64, a_hi, b_hi);
                        let hi = self.f.emit_bin("sub", QbeType::I64, hi0, borrow);
                        (lo, hi)
                    }
                    mir::BinOp::Mul | mir::BinOp::MulUnchecked => {
                        self.i128_mul(a_lo, a_hi, b_lo, b_hi)
                    }
                    mir::BinOp::BitAnd => (
                        self.f.emit_bin("and", QbeType::I64, a_lo, b_lo),
                        self.f.emit_bin("and", QbeType::I64, a_hi, b_hi),
                    ),
                    mir::BinOp::BitOr => (
                        self.f.emit_bin("or", QbeType::I64, a_lo, b_lo),
                        self.f.emit_bin("or", QbeType::I64, a_hi, b_hi),
                    ),
                    mir::BinOp::BitXor => (
                        self.f.emit_bin("xor", QbeType::I64, a_lo, b_lo),
                        self.f.emit_bin("xor", QbeType::I64, a_hi, b_hi),
                    ),
                    mir::BinOp::Shl | mir::BinOp::ShlUnchecked => {
                        self.i128_shift(a_lo, a_hi, shift_amt.unwrap(), true, false)
                    }
                    mir::BinOp::Shr | mir::BinOp::ShrUnchecked => {
                        self.i128_shift(a_lo, a_hi, shift_amt.unwrap(), false, signed)
                    }
                    mir::BinOp::Div | mir::BinOp::Rem => {
                        let (q_lo, q_hi, r_lo, r_hi) = if signed {
                            let (aa_lo, aa_hi, sa) = self.i128_abs(a_lo, a_hi);
                            let (bb_lo, bb_hi, sb) = self.i128_abs(b_lo, b_hi);
                            let (q_lo, q_hi, r_lo, r_hi) =
                                self.i128_udivmod_parts(aa_lo, aa_hi, bb_lo, bb_hi);
                            let q_neg = self.f.emit_bin("xor", QbeType::I32, sa.clone(), sb);
                            let (q_lo, q_hi) = self.i128_apply_sign(q_lo, q_hi, q_neg);
                            let (r_lo, r_hi) = self.i128_apply_sign(r_lo, r_hi, sa);
                            (q_lo, q_hi, r_lo, r_hi)
                        } else {
                            self.i128_udivmod_parts(a_lo, a_hi, b_lo, b_hi)
                        };
                        if matches!(op, mir::BinOp::Div) {
                            (q_lo, q_hi)
                        } else {
                            (r_lo, r_hi)
                        }
                    }
                    other => self.fatal(format!(
                        "qbe-mbt: unsupported i128 binary operation {other:?}"
                    )),
                };
                self.store_i128(dst, lo, hi);
            }
            mir::Rvalue::UnaryOp(op, a) => {
                let a_addr = self.operand_i128(a);
                let (a_lo, a_hi) = self.load_i128(a_addr);
                let (lo, hi) = match op {
                    mir::UnOp::Not => (
                        self.f
                            .emit_bin("xor", QbeType::I64, a_lo, QbeValue::Int(-1)),
                        self.f
                            .emit_bin("xor", QbeType::I64, a_hi, QbeValue::Int(-1)),
                    ),
                    mir::UnOp::Neg => {
                        let lo =
                            self.f
                                .emit_bin("sub", QbeType::I64, QbeValue::Int(0), a_lo.clone());
                        let borrow = self
                            .f
                            .emit_bin("cnel", QbeType::I32, a_lo, QbeValue::Int(0));
                        let borrow = self.bool_l(borrow);
                        let hi0 = self.f.emit_bin("sub", QbeType::I64, QbeValue::Int(0), a_hi);
                        let hi = self.f.emit_bin("sub", QbeType::I64, hi0, borrow);
                        (lo, hi)
                    }
                    mir::UnOp::PtrMetadata => self.fatal("qbe-mbt: PtrMetadata on i128"),
                };
                self.store_i128(dst, lo, hi);
            }
            mir::Rvalue::Cast(kind, op, _to_ty) => {
                let from_ty = self.operand_ty(op);
                if self.is_i128_ty(from_ty) {
                    let src = self.operand_i128(op);
                    self.copy_place(dst, src, 16);
                    return;
                }
                let from_layout = self.layout_of(from_ty);
                if matches!(
                    kind,
                    mir::CastKind::Transmute | mir::CastKind::BoxDerefTransmute
                ) && from_layout.size.bytes() == 16
                    && !self.is_i128_ty(from_ty)
                {
                    let place = match op {
                        Operand::Copy(place) | Operand::Move(place) => *place,
                        _ => self.fatal("qbe-mbt: transmute of a constant to i128"),
                    };
                    let (addr, _ty) = self.place_addr(place);
                    let (lo, hi) = self.load_i128(addr);
                    self.store_i128(dst, lo, hi);
                    return;
                }
                let signed = common::ty_is_signed(from_ty);
                let (lo, hi) = if common::layout_scalar(from_layout)
                    .is_some_and(|s| matches!(s.primitive(), rustc_abi::Primitive::Float(_)))
                {
                    let v = self.operand_scalar(op);
                    self.i128_from_float(v, from_ty, signed)
                } else if matches!(
                    kind,
                    mir::CastKind::Transmute
                        | mir::CastKind::BoxDerefTransmute
                        | mir::CastKind::Subtype
                        | mir::CastKind::PtrToPtr
                ) {
                    let v = self.operand_scalar(op);
                    self.i128_from_int(v, from_ty, false)
                } else {
                    let v = self.operand_scalar(op);
                    self.i128_from_int(v, from_ty, signed)
                };
                self.store_i128(dst, lo, hi);
            }
            other => self
                .tcx
                .sess
                .dcx()
                .span_fatal(span, format!("qbe-mbt: unsupported i128 rvalue {other:?}")),
        }
    }

    fn i128_shift_amount(&mut self, b: &Operand<'tcx>) -> QbeValue {
        let ty = self.operand_ty(b);
        let qbe = self.qbe_type_of(ty);
        // A 128-bit shift amount is a pointer to its two words; only the low word
        // can matter because the amount is masked to 127 right below.
        let v = if qbe == QbeType::I128 {
            let addr = self.operand_i128(b);
            self.load_i128(addr).0
        } else {
            let v = self.operand_scalar(b);
            cast::canon_to_l(self.f, v, qbe, false)
        };
        self.f.emit_bin("and", QbeType::I64, v, QbeValue::Int(127))
    }

    /// Build an unsized reference/raw pointer value (data pointer + metadata)
    /// into a memory destination.
    fn codegen_unsized_ref(
        &mut self,
        place: Place<'tcx>,
        dst: QbeValue,
        layout: TyAndLayout<'tcx>,
    ) {
        let (a, b, b_off) = common::layout_scalar_pair(layout)
            .unwrap_or_else(|| self.fatal("qbe-mbt: unsized reference without a pair layout"));
        let a_qbe = common::scalar_to_qbe_type(self.tcx, a);
        let b_qbe = common::scalar_to_qbe_type(self.tcx, b);
        let (addr, _ty, meta) = self.place_parts(place);
        self.store_typed(dst.clone(), a_qbe, addr);
        let meta = match meta {
            Some(meta) => meta,
            None => {
                // The place itself is a fat pointer in memory (rare); use its
                // metadata word.
                let base = self.local_addr(place.local);
                let meta_addr = self.add_off(base, b_off.bytes());
                self.load_typed(meta_addr, b_qbe)
            }
        };
        let dst_b = self.add_off(dst, b_off.bytes());
        self.store_typed(dst_b, b_qbe, meta);
    }

    /// Lower an assignment whose destination is an aggregate (struct, tuple,
    /// array). Aggregates live in memory; constructing one stores each field in
    /// place or copies the source bytes.
    fn codegen_aggregate_assign(
        &mut self,
        place: Place<'tcx>,
        ty: Ty<'tcx>,
        rvalue: &mir::Rvalue<'tcx>,
        span: Span,
    ) {
        let (dst, _) = self.place_addr(place);
        let layout = self.layout_of(ty);
        if let mir::Rvalue::BinaryOp(op, operands) = rvalue {
            if matches!(
                op,
                mir::BinOp::AddWithOverflow
                    | mir::BinOp::SubWithOverflow
                    | mir::BinOp::MulWithOverflow
            ) {
                let (a, b) = &**operands;
                if self.is_i128_ty(self.operand_ty(a)) {
                    self.codegen_i128_with_overflow(*op, a, b, dst, layout);
                } else {
                    self.codegen_with_overflow(*op, a, b, dst, layout);
                }
                return;
            }
        }
        match rvalue {
            mir::Rvalue::Use(op, _) => {
                match op {
                    Operand::Copy(src) | Operand::Move(src) => {
                        let (src_addr, src_ty) = self.place_addr(*src);
                        let size = self.layout_of(src_ty).size.bytes();
                        self.copy_place(dst, src_addr, size);
                    }
                    Operand::Constant(c) => {
                        let typing_env = ty::TypingEnv::fully_monomorphized();
                        let konst = self.monomorphize(c.const_);
                        let cv = match konst.eval(self.tcx, typing_env, c.span) {
                            Ok(cv) => cv,
                            Err(err) => self.tcx.sess.dcx().span_fatal(
                                c.span,
                                format!("qbe-mbt: constant evaluation failed: {err:?}"),
                            ),
                        };
                        match cv {
                        ConstValue::Indirect { alloc_id, offset } => {
                            let symbol = self.consts.add_alloc(alloc_id);
                            let base = QbeValue::Global(symbol);
                            let src = if offset.bytes() == 0 {
                                base
                            } else {
                                self.f.emit_bin(
                                    "add",
                                    QbeType::Ptr,
                                    base,
                                    QbeValue::Int(offset.bytes() as i64),
                                )
                            };
                            let size = self.layout_of(ty).size.bytes();
                            self.copy_place(dst, src, size);
                        }
                        ConstValue::Slice { alloc_id, meta } => {
                            // A slice constant is a (data pointer, length) pair.
                            let symbol = self.consts.add_alloc(alloc_id);
                            let ptr = QbeValue::Global(symbol);
                            let (a, b, b_off) = common::layout_scalar_pair(self.layout_of(ty))
                                .unwrap_or_else(|| {
                                    self.fatal("qbe-mbt: slice constant assigned to a non-pair layout")
                                });
                            let a_ty = common::scalar_to_qbe_type(self.tcx, a);
                            let b_ty = common::scalar_to_qbe_type(self.tcx, b);
                            self.store_typed(dst.clone(), a_ty, ptr);
                            let dst_b = self.add_off(dst, b_off.bytes());
                            self.store_typed(dst_b, b_ty, QbeValue::Int(meta as i64));
                        }
                        other => self.tcx.sess.dcx().span_fatal(
                            span,
                            format!(
                                "qbe-mbt: aggregate constant {other:?} is not implemented yet (M2)"
                            ),
                        ),
                    }
                    }
                    Operand::RuntimeChecks(_) => {
                        self.fatal("qbe-mbt: RuntimeChecks aggregate operand");
                    }
                }
            }
            mir::Rvalue::Cast(kind, op, _to_ty) => {
                if matches!(
                    kind,
                    mir::CastKind::Transmute | mir::CastKind::BoxDerefTransmute
                ) {
                    let from_ty = self.operand_ty(op);
                    let from_layout = self.layout_of(from_ty);
                    let to_size = self.layout_of(ty).size;
                    if self.is_i128_ty(from_ty) && to_size.bytes() == 16 {
                        let src = self.operand_i128(op);
                        self.copy_place(dst, src, 16);
                        return;
                    }
                    if common::layout_scalar(from_layout).is_some()
                        && from_layout.size == to_size
                        && to_size.bytes() <= 8
                    {
                        let v = self.operand_scalar(op);
                        let tmp = self.f.emit_alloc(8, 8);
                        self.store_typed(tmp.clone(), self.qbe_type_of(from_ty), v);
                        self.copy_place(dst, tmp, to_size.bytes());
                        return;
                    }
                }
                if matches!(
                    kind,
                    mir::CastKind::PointerCoercion(
                        rustc_middle::ty::adjustment::PointerCoercion::Unsize,
                        _
                    )
                ) {
                    // Unsizing to a slice or trait object: data pointer plus
                    // length/vtable metadata.
                    let from_ty = self.operand_ty(op);
                    if let ty::Adt(def, args) = from_ty.kind() {
                        let dst_args = match ty.kind() {
                            ty::Adt(dst_def, dst_args) if dst_def == def => Some(dst_args),
                            _ => None,
                        };
                        if let Some(dst_args) = dst_args {
                            // Wrappers such as NoDrop<ManuallyDrop<dyn T>> are
                            // unsized through their tail, and the vtable/metadata must
                            // be built for the tail type.
                            let src_inner = unsized_tail(self.tcx, args.type_at(0));
                            let dst_inner = unsized_tail(self.tcx, dst_args.type_at(0));
                            if self.layout_of(dst_inner).is_sized() {
                                self.fatal(format!(
                                    "qbe-mbt: struct unsizing without an unsized tail: {from_ty} -> {ty}"
                                ));
                            }
                            let (a, b, b_off) = common::layout_scalar_pair(self.layout_of(ty))
                                .unwrap_or_else(|| {
                                    self.fatal("qbe-mbt: Box unsizing to a non-pair layout")
                                });
                            let a_ty = common::scalar_to_qbe_type(self.tcx, a);
                            let b_ty = common::scalar_to_qbe_type(self.tcx, b);
                            let src_pair =
                                common::layout_scalar_pair(self.layout_of(from_ty)).is_some();
                            let (data, old_meta) = if src_pair {
                                let place = match op {
                                    Operand::Copy(place) | Operand::Move(place) => *place,
                                    _ => self.fatal("qbe-mbt: Box unsizing of a constant"),
                                };
                                let (addr, _ty) = self.place_addr(place);
                                let data = self.load_typed(addr.clone(), QbeType::Ptr);
                                let meta_addr = self.add_off(addr, 8);
                                let meta = self.load_typed(meta_addr, QbeType::Ptr);
                                (data, Some(meta))
                            } else {
                                (self.operand_scalar(op), None)
                            };
                            self.store_typed(dst.clone(), a_ty, data);
                            let meta = match dst_inner.kind() {
                                ty::Dynamic(predicates, _) => {
                                    let dst_principal =
                                        predicates.iter().find_map(|pred| {
                                            match pred.skip_binder() {
                                                ty::ExistentialPredicate::Trait(tr) => Some((
                                                    tr.def_id,
                                                    pred.map_bound(|p| match p {
                                                        ty::ExistentialPredicate::Trait(tr) => tr,
                                                        _ => unreachable!(),
                                                    }),
                                                )),
                                                _ => None,
                                            }
                                        });
                                    if let Some(old_meta) = old_meta {
                                        let src_principal = match src_inner.kind() {
                                            ty::Dynamic(preds, _) => {
                                                preds.iter().find_map(|pred| {
                                                    match pred.skip_binder() {
                                                        ty::ExistentialPredicate::Trait(tr) => {
                                                            Some(tr.def_id)
                                                        }
                                                        _ => None,
                                                    }
                                                })
                                            }
                                            _ => None,
                                        };
                                        let dst_pid = dst_principal.as_ref().map(|(id, _)| *id);
                                        if src_principal != dst_pid && dst_pid.is_some() {
                                            match self
                                                .tcx
                                                .supertrait_vtable_slot((src_inner, dst_inner))
                                            {
                                                Some(slot) => {
                                                    let entry =
                                                        self.add_off(old_meta, slot as u64 * 8);
                                                    self.load_typed(entry, QbeType::Ptr)
                                                }
                                                None => old_meta,
                                            }
                                        } else {
                                            old_meta
                                        }
                                    } else {
                                        let principal = dst_principal.map(|(_, binder)| {
                                            self.tcx.instantiate_bound_regions_with_erased(binder)
                                        });
                                        let alloc_id =
                                            self.tcx.vtable_allocation((src_inner, principal));
                                        let symbol = self.consts.add_alloc(alloc_id);
                                        QbeValue::Global(symbol)
                                    }
                                }
                                ty::Slice(_) => {
                                    if let Some(old_meta) = old_meta {
                                        old_meta
                                    } else {
                                        match src_inner.kind() {
                                            ty::Array(_, len) => QbeValue::Int(
                                                (*len).try_to_target_usize(self.tcx).unwrap_or_else(
                                                    || {
                                                        self.fatal(
                                                            "qbe-mbt: array length is not a usize",
                                                        )
                                                    },
                                                )
                                                    as i64,
                                            ),
                                            other => self.fatal(format!(
                                                "qbe-mbt: unsizing Box slice from {other:?}"
                                            )),
                                        }
                                    }
                                }
                                other => self.fatal(format!(
                                    "qbe-mbt: unsizing Box to {other:?} is not implemented yet (M4)"
                                )),
                            };
                            let dst_b = self.add_off(dst, b_off.bytes());
                            self.store_typed(dst_b, b_ty, meta);
                            return;
                        }
                    }

                    let src_pointee = match from_ty.kind() {
                        ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                        other => self.fatal(format!(
                            "qbe-mbt: unsizing cast from non-pointer type {other:?}"
                        )),
                    };
                    let dst_pointee = match ty.kind() {
                        ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                        other => self.fatal(format!(
                            "qbe-mbt: unsizing cast to non-pointer type {other:?}"
                        )),
                    };
                    let (a, b, b_off) = common::layout_scalar_pair(self.layout_of(ty))
                        .unwrap_or_else(|| {
                            self.fatal("qbe-mbt: unsizing cast to a non-pair layout")
                        });
                    let a_ty = common::scalar_to_qbe_type(self.tcx, a);
                    let b_ty = common::scalar_to_qbe_type(self.tcx, b);
                    let src_pair = common::layout_scalar_pair(self.layout_of(from_ty)).is_some();
                    let (data, src_meta) = if src_pair {
                        let place = match op {
                            Operand::Copy(place) | Operand::Move(place) => *place,
                            _ => self.fatal("qbe-mbt: unsizing cast of a pair constant"),
                        };
                        let (addr, _ty) = self.place_addr(place);
                        let data = self.load_typed(addr.clone(), QbeType::Ptr);
                        let meta_addr = self.add_off(addr, 8);
                        let meta = self.load_typed(meta_addr, QbeType::Ptr);
                        (data, Some(meta))
                    } else {
                        (self.operand_scalar(op), None)
                    };
                    self.store_typed(dst.clone(), a_ty, data);
                    let meta = if let Some(meta) = src_meta {
                        // Adding auto traits to an existing trait object keeps
                        // the vtable. Principal changes (dyn upcasting) need
                        // vtable-slot adjustment and are M4.
                        let src_principal = match src_pointee.kind() {
                            ty::Dynamic(preds, _) => {
                                preds.iter().find_map(|pred| match pred.skip_binder() {
                                    ty::ExistentialPredicate::Trait(tr) => Some(tr.def_id),
                                    _ => None,
                                })
                            }
                            _ => None,
                        };
                        let dst_principal = match dst_pointee.kind() {
                            ty::Dynamic(preds, _) => {
                                preds.iter().find_map(|pred| match pred.skip_binder() {
                                    ty::ExistentialPredicate::Trait(tr) => Some(tr.def_id),
                                    _ => None,
                                })
                            }
                            _ => None,
                        };
                        if src_principal != dst_principal && dst_principal.is_some() {
                            match self.tcx.supertrait_vtable_slot((src_pointee, dst_pointee)) {
                                Some(slot) => {
                                    let entry = self.add_off(meta, slot as u64 * 8);
                                    self.load_typed(entry, QbeType::Ptr)
                                }
                                // rustc's codegen reuses the vtable when no
                                // slot is reported (entries are already at the
                                // same offset or the upcast is impossible).
                                None => meta,
                            }
                        } else {
                            meta
                        }
                    } else {
                        match dst_pointee.kind() {
                            ty::Slice(_) => {
                                let len = match src_pointee.kind() {
                                    ty::Array(_, len) => {
                                        (*len).try_to_target_usize(self.tcx).unwrap_or_else(|| {
                                            self.fatal("qbe-mbt: array length is not a usize")
                                        })
                                    }
                                    other => self
                                        .fatal(format!("qbe-mbt: unsizing slice from {other:?}")),
                                };
                                QbeValue::Int(len as i64)
                            }
                            ty::Dynamic(predicates, _) => {
                                let trait_ref = predicates
                                    .iter()
                                    .find_map(|pred| match pred.skip_binder() {
                                        ty::ExistentialPredicate::Trait(_) => {
                                            Some(pred.map_bound(|pred| match pred {
                                                ty::ExistentialPredicate::Trait(trait_ref) => {
                                                    trait_ref
                                                }
                                                _ => unreachable!(),
                                            }))
                                        }
                                        _ => None,
                                    })
                                    .map(|binder| {
                                        self.tcx.instantiate_bound_regions_with_erased(binder)
                                    });
                                let alloc_id = self.tcx.vtable_allocation((src_pointee, trait_ref));
                                let symbol = self.consts.add_alloc(alloc_id);
                                QbeValue::Global(symbol)
                            }
                            _ if !self.layout_of(dst_pointee).is_sized() => {
                                // Struct unsizing: the metadata is the length of
                                // the array in the sized source's tail field.
                                let src_layout = self.layout_of(src_pointee);
                                let cx = common::FullyMonomorphizedLayoutCx(self.tcx);
                                let mut len = None;
                                for i in 0..src_layout.fields.count() {
                                    let f = src_layout.field(&cx, i);
                                    if let ty::Array(_, l) = f.ty.kind() {
                                        len = Some(
                                            (*l).try_to_target_usize(self.tcx).unwrap_or_else(
                                                || {
                                                    self.fatal(
                                                        "qbe-mbt: array length is not a usize",
                                                    )
                                                },
                                            ),
                                        );
                                    }
                                }
                                QbeValue::Int(len.unwrap_or_else(|| {
                                self.fatal(format!(
                                    "qbe-mbt: cannot find the array tail when unsizing to {dst_pointee}"
                                ))
                            }) as i64)
                            }
                            other => self.fatal(format!(
                                "qbe-mbt: unsizing cast to unsupported pointee {other:?}"
                            )),
                        }
                    };
                    let dst_b = self.add_off(dst, b_off.bytes());
                    self.store_typed(dst_b, b_ty, meta);
                    return;
                }
                // Pair/DST values live in memory. Reinterpret casts between
                // layouts of the same size are a byte copy (e.g. &str -> &[u8]).
                let same_layout = match kind {
                    mir::CastKind::Transmute
                    | mir::CastKind::BoxDerefTransmute
                    | mir::CastKind::PtrToPtr
                    | mir::CastKind::FnPtrToPtr
                    | mir::CastKind::Subtype
                    | mir::CastKind::PointerCoercion(_, _) => true,
                    _ => false,
                };
                if !same_layout {
                    self.tcx.sess.dcx().span_fatal(
                        span,
                        format!(
                            "qbe-mbt: aggregate cast kind {kind:?} is not implemented yet (M3)"
                        ),
                    );
                }
                match op {
                    Operand::Copy(src) | Operand::Move(src) => {
                        let (src_addr, src_ty) = self.place_addr(*src);
                        let src_size = self.layout_of(src_ty).size.bytes();
                        let dst_size = self.layout_of(ty).size.bytes();
                        if src_size != dst_size {
                            self.tcx.sess.dcx().span_fatal(
                                span,
                                "qbe-mbt: aggregate reinterpret cast between differently sized types",
                            );
                        }
                        self.copy_place(dst, src_addr, src_size);
                    }
                    Operand::Constant(_) => {
                        let src_ty = self.operand_ty(op);
                        let src_layout = self.layout_of(src_ty);
                        let size = src_layout.size.bytes();
                        let dst_size = self.layout_of(ty).size.bytes();
                        if size != dst_size {
                            self.tcx.sess.dcx().span_fatal(
                                span,
                                "qbe-mbt: aggregate reinterpret cast between differently sized types",
                            );
                        }
                        if size == 0 {
                            return;
                        }
                        let tmp = self.f.emit_alloc(size, src_layout.align.bytes().max(1));
                        if let Some((a, b, off)) = common::layout_scalar_pair(src_layout) {
                            let a_ty = common::scalar_to_qbe_type(self.tcx, a);
                            let b_ty = common::scalar_to_qbe_type(self.tcx, b);
                            let (va, vb) = self.operand_pair(op, a_ty, b_ty, off);
                            self.store_typed(tmp.clone(), a_ty, va);
                            let addr_b = self.add_off(tmp.clone(), off.bytes());
                            self.store_typed(addr_b, b_ty, vb);
                        } else if common::layout_scalar(src_layout).is_some() {
                            let v = self.operand_scalar(op);
                            self.store_typed(tmp.clone(), self.qbe_type_of(src_ty), v);
                        } else {
                            let ptr = self.operand_scalar(op);
                            self.copy_place(tmp.clone(), ptr, size);
                        }
                        self.copy_place(dst, tmp, size);
                    }
                    _ => self.tcx.sess.dcx().span_fatal(
                        span,
                        "qbe-mbt: aggregate reinterpret cast of an unsupported operand",
                    ),
                }
            }
            mir::Rvalue::RawPtr(..) | mir::Rvalue::Ref(..) => {
                let place = match rvalue {
                    mir::Rvalue::RawPtr(_, place) => *place,
                    mir::Rvalue::Ref(_, _, place) => *place,
                    _ => unreachable!(),
                };
                let place = place;
                self.codegen_unsized_ref(place, dst, layout);
            }
            mir::Rvalue::Repeat(op, count) => {
                let n = match ty.kind() {
                    ty::Array(_, len) => (*len)
                        .try_to_target_usize(self.tcx)
                        .unwrap_or_else(|| self.fatal("qbe-mbt: array length is not a usize")),
                    _ => (*count).try_to_target_usize(self.tcx).unwrap_or_else(|| {
                        self.fatal("qbe-mbt: array repeat count is not a usize")
                    }),
                };
                let elem_ty = self.operand_ty(op);
                let elem_layout = self.layout_of(elem_ty);
                let stride = elem_layout.size.bytes();
                for i in 0..n {
                    let addr = self.add_off(dst.clone(), i * stride);
                    if common::ty_scalar_qbe_type(self.tcx, elem_ty).is_some() {
                        let v = self.operand_scalar(op);
                        self.store_typed(addr, self.qbe_type_of(elem_ty), v);
                    } else {
                        match op {
                            Operand::Copy(src) | Operand::Move(src) => {
                                let (src_addr, src_ty) = self.place_addr(*src);
                                let size = self.layout_of(src_ty).size.bytes();
                                self.copy_place(addr, src_addr, size);
                            }
                            Operand::Constant(_) => {
                                let src = self.const_operand_addr(op);
                                self.copy_place(addr, src, stride);
                            }
                            _ => self.fatal("qbe-mbt: array repeat of an unsupported operand"),
                        }
                    }
                }
            }
            mir::Rvalue::Aggregate(kind, ops) => {
                if let mir::AggregateKind::RawPtr(..) = &**kind {
                    let (a, b, b_off) = common::layout_scalar_pair(layout).unwrap_or_else(|| {
                        self.fatal("qbe-mbt: RawPtr aggregate without a pair layout")
                    });
                    let a_ty = common::scalar_to_qbe_type(self.tcx, a);
                    let b_ty = common::scalar_to_qbe_type(self.tcx, b);
                    let mut it = ops.iter();
                    let data = self.operand_scalar(it.next().unwrap());
                    self.store_typed(dst.clone(), a_ty, data);
                    if let Some(meta_op) = it.next() {
                        let meta = self.operand_scalar(meta_op);
                        let dst_b = self.add_off(dst, b_off.bytes());
                        self.store_typed(dst_b, b_ty, meta);
                    }
                    return;
                }
                let field_layout = match &**kind {
                    mir::AggregateKind::Array(..)
                    | mir::AggregateKind::Tuple
                    | mir::AggregateKind::Closure(_, _) => layout,
                    mir::AggregateKind::Adt(_, variant, _args, _user_ty, _field) => {
                        layout.for_variant(&common::FullyMonomorphizedLayoutCx(self.tcx), *variant)
                    }
                    other => {
                        self.tcx.sess.dcx().span_fatal(
                            span,
                            format!(
                                "qbe-mbt: aggregate kind {other:?} is not implemented yet (M3)"
                            ),
                        );
                    }
                };
                let array_elem_size = match ty.kind() {
                    ty::Array(elem, _) => Some(self.layout_of(*elem).size.bytes()),
                    _ => None,
                };
                for (i, op) in ops.iter().enumerate() {
                    let off = match array_elem_size {
                        Some(elem_size) => i as u64 * elem_size,
                        None => field_layout.fields.offset(i).bytes(),
                    };
                    let field_addr = self.add_off(dst.clone(), off);
                    let operand_ty = self.operand_ty(op);
                    if self.is_i128_ty(operand_ty) {
                        let src = self.operand_i128(op);
                        self.copy_place(field_addr, src, 16);
                    } else if common::ty_scalar_qbe_type(self.tcx, operand_ty).is_some() {
                        let v = self.operand_scalar(op);
                        self.store_typed(field_addr, self.qbe_type_of(operand_ty), v);
                    } else {
                        match op {
                            Operand::Copy(src) | Operand::Move(src) => {
                                let (src_addr, src_ty) = self.place_addr(*src);
                                let size = self.layout_of(src_ty).size.bytes();
                                self.copy_place(field_addr, src_addr, size);
                            }
                            Operand::Constant(c) => {
                                let typing_env = ty::TypingEnv::fully_monomorphized();
                                let konst = self.monomorphize(c.const_);
                                let cv = match konst.eval(self.tcx, typing_env, c.span) {
                                    Ok(cv) => cv,
                                    Err(err) => self.tcx.sess.dcx().span_fatal(
                                        c.span,
                                        format!("qbe-mbt: constant evaluation failed: {err:?}"),
                                    ),
                                };
                                let field_ty = self.operand_ty(op);
                                match cv {
                                    ConstValue::Indirect { alloc_id, offset } => {
                                        let symbol = self.consts.add_alloc(alloc_id);
                                        let base = QbeValue::Global(symbol);
                                        let src = if offset.bytes() == 0 {
                                            base
                                        } else {
                                            self.f.emit_bin(
                                                "add",
                                                QbeType::Ptr,
                                                base,
                                                QbeValue::Int(offset.bytes() as i64),
                                            )
                                        };
                                        let size = self.layout_of(field_ty).size.bytes();
                                        self.copy_place(field_addr, src, size);
                                    }
                                    ConstValue::Slice { alloc_id, meta } => {
                                        let symbol = self.consts.add_alloc(alloc_id);
                                        let ptr = QbeValue::Global(symbol);
                                        let (a, b, b_off) =
                                            common::layout_scalar_pair(self.layout_of(field_ty))
                                                .unwrap_or_else(|| {
                                                    self.fatal("qbe-mbt: slice field without a pair layout")
                                                });
                                        let a_ty = common::scalar_to_qbe_type(self.tcx, a);
                                        let b_ty = common::scalar_to_qbe_type(self.tcx, b);
                                        self.store_typed(field_addr.clone(), a_ty, ptr);
                                        let dst_b =
                                            self.add_off(field_addr, b_off.bytes());
                                        self.store_typed(
                                            dst_b,
                                            b_ty,
                                            QbeValue::Int(meta as i64),
                                        );
                                    }
                                    ConstValue::ZeroSized => {}
                                    other => self.tcx.sess.dcx().span_fatal(
                                        span,
                                        format!(
                                            "qbe-mbt: nested aggregate constant {other:?} is not implemented yet (M2)"
                                        ),
                                    ),
                                }
                            }
                            Operand::RuntimeChecks(_) => {
                                self.fatal("qbe-mbt: RuntimeChecks aggregate operand");
                            }
                        }
                    }
                }
                if let mir::AggregateKind::Adt(_, variant, _, _, _) = &**kind {
                    self.codegen_set_discriminant(place, *variant);
                }
            }
            other => {
                self.tcx.sess.dcx().span_fatal(
                    span,
                    format!("qbe-mbt: unsupported aggregate rvalue {other:?} (M2)"),
                );
            }
        }
    }

    /// Lower a CheckedBinaryOp rvalue into its (value, overflow) pair.
    fn codegen_with_overflow(
        &mut self,
        op: mir::BinOp,
        a_op: &Operand<'tcx>,
        b_op: &Operand<'tcx>,
        dst: QbeValue,
        layout: TyAndLayout<'tcx>,
    ) {
        let operand_ty = self.operand_ty(a_op);
        let qbe_ty = self.qbe_type_of(operand_ty);
        let signed = common::ty_is_signed(operand_ty);
        let width = self.layout_of(operand_ty).size.bytes() * 8;
        let a = self.operand_scalar(a_op);
        let b = self.operand_scalar(b_op);
        let a_l = cast::canon_to_l(self.f, a, qbe_ty, signed);
        let b_l = cast::canon_to_l(self.f, b, qbe_ty, signed);
        let (_a_scalar, _b_scalar, b_off) =
            common::layout_scalar_pair(layout).unwrap_or_else(|| {
                self.fatal("qbe-mbt: checked arithmetic result is not a scalar pair")
            });

        let (wrapped, flag) = match op {
            mir::BinOp::AddWithOverflow | mir::BinOp::SubWithOverflow => {
                let is_add = matches!(op, mir::BinOp::AddWithOverflow);
                let r_l = self.f.emit_bin(
                    if is_add { "add" } else { "sub" },
                    QbeType::I64,
                    a_l.clone(),
                    b_l.clone(),
                );
                let wrapped = cast::truncate_int(self.f, r_l.clone(), QbeType::I64, qbe_ty);
                let r_sx = cast::canon_to_l(self.f, wrapped.clone(), qbe_ty, signed);
                let flag = if signed {
                    let x = self
                        .f
                        .emit_bin("xor", QbeType::I64, a_l.clone(), r_sx.clone());
                    let y = if is_add {
                        self.f.emit_bin("xor", QbeType::I64, b_l.clone(), r_sx)
                    } else {
                        self.f
                            .emit_bin("xor", QbeType::I64, a_l.clone(), b_l.clone())
                    };
                    let z = self.f.emit_bin("and", QbeType::I64, x, y);
                    self.f.emit_bin("csltl", QbeType::I32, z, QbeValue::Int(0))
                } else if is_add {
                    if width == 64 {
                        self.f.emit_bin("cultl", QbeType::I32, wrapped.clone(), a_l)
                    } else {
                        let max = ((1u128 << width) - 1) as i64;
                        self.f
                            .emit_bin("cugtl", QbeType::I32, r_l, QbeValue::Int(max))
                    }
                } else {
                    self.f.emit_bin("cultl", QbeType::I32, a_l, b_l)
                };
                (wrapped, flag)
            }
            mir::BinOp::MulWithOverflow => {
                let r_l = self
                    .f
                    .emit_bin("mul", QbeType::I64, a_l.clone(), b_l.clone());
                let wrapped = cast::truncate_int(self.f, r_l.clone(), QbeType::I64, qbe_ty);
                let flag = if width < 64 {
                    if signed {
                        let min = -((1i128 << (width - 1)) as i64);
                        let max = ((1i128 << (width - 1)) - 1) as i64;
                        let lo =
                            self.f
                                .emit_bin("csltl", QbeType::I32, r_l.clone(), QbeValue::Int(min));
                        let hi = self
                            .f
                            .emit_bin("csgtl", QbeType::I32, r_l, QbeValue::Int(max));
                        self.f.emit_bin("or", QbeType::I32, lo, hi)
                    } else {
                        let max = ((1u128 << width) - 1) as i64;
                        self.f
                            .emit_bin("cugtl", QbeType::I32, r_l, QbeValue::Int(max))
                    }
                } else if signed {
                    // overflow = a == 0 || b == 0 ? false
                    //          : a == -1 ? b == MIN
                    //          : wrapped / a != b
                    let zero_a =
                        self.f
                            .emit_bin("ceql", QbeType::I32, a_l.clone(), QbeValue::Int(0));
                    let zero_a_blk = self.f.new_block();
                    let neg1_blk = self.f.new_block();
                    let general_blk = self.f.new_block();
                    let merge_blk = self.f.new_block();
                    self.f.jnz(zero_a, zero_a_blk, neg1_blk);

                    self.f.switch_to_block(zero_a_blk);
                    let f_zero = self.f.emit_un("copy", QbeType::I32, QbeValue::Int(0));
                    self.f.jmp(merge_blk);

                    self.f.switch_to_block(neg1_blk);
                    let neg1 =
                        self.f
                            .emit_bin("ceql", QbeType::I32, a_l.clone(), QbeValue::Int(-1));
                    let neg1_taken = self.f.new_block();
                    self.f.jnz(neg1, neg1_taken, general_blk);

                    self.f.switch_to_block(neg1_taken);
                    let f_neg1 =
                        self.f
                            .emit_bin("ceql", QbeType::I32, b_l.clone(), QbeValue::Int(i64::MIN));
                    self.f.jmp(merge_blk);

                    self.f.switch_to_block(general_blk);
                    let div = self.f.emit_bin("div", QbeType::I64, r_l, a_l.clone());
                    let f_general = self.f.emit_bin("cnel", QbeType::I32, div, b_l.clone());
                    self.f.jmp(merge_blk);

                    self.f.switch_to_block(merge_blk);
                    self.f.emit_phi(
                        QbeType::I32,
                        &[
                            (zero_a_blk, f_zero),
                            (neg1_taken, f_neg1),
                            (general_blk, f_general),
                        ],
                    )
                } else {
                    let zero_b =
                        self.f
                            .emit_bin("ceql", QbeType::I32, b_l.clone(), QbeValue::Int(0));
                    let zero_blk = self.f.new_block();
                    let div_blk = self.f.new_block();
                    let merge_blk = self.f.new_block();
                    self.f.jnz(zero_b, zero_blk, div_blk);

                    self.f.switch_to_block(zero_blk);
                    let f_zero = self.f.emit_un("copy", QbeType::I32, QbeValue::Int(0));
                    self.f.jmp(merge_blk);

                    self.f.switch_to_block(div_blk);
                    let q = self
                        .f
                        .emit_bin("udiv", QbeType::I64, QbeValue::Int(-1), b_l.clone());
                    let f_div = self.f.emit_bin("cugtl", QbeType::I32, a_l.clone(), q);
                    self.f.jmp(merge_blk);

                    self.f.switch_to_block(merge_blk);
                    self.f
                        .emit_phi(QbeType::I32, &[(zero_blk, f_zero), (div_blk, f_div)])
                };
                (wrapped, flag)
            }
            _ => unreachable!(),
        };

        self.store_typed(dst.clone(), qbe_ty, wrapped);
        let dst_b = self.add_off(dst, b_off.bytes());
        self.store_typed(dst_b, QbeType::I8, flag);
    }

    /// Read the discriminant of an enum place. Mirrors cg_clif
    /// src/discriminant.rs::codegen_get_discriminant.
    fn codegen_discriminant(&mut self, place: Place<'tcx>, dest_ty: Ty<'tcx>) -> QbeValue {
        let (addr, ty) = self.place_addr(place);
        let layout = self.layout_of(ty);
        if layout.is_uninhabited() {
            return QbeValue::Int(0);
        }
        let dest_qbe = self.qbe_type_of(dest_ty);
        if dest_qbe == QbeType::I128 {
            self.fatal("qbe-mbt: i128 discriminants are not implemented yet (M3)");
        }
        let discr_for = |this: &Self, variant: VariantIdx| {
            layout
                .ty
                .discriminant_for_variant(this.tcx, variant)
                .map_or(u128::from(variant.as_u32()), |d| d.val)
        };
        match &layout.variants {
            rustc_abi::Variants::Empty => {
                self.fatal("qbe-mbt: discriminant of an uninhabited enum")
            }
            rustc_abi::Variants::Single { index } => QbeValue::Int(discr_for(self, *index) as i64),
            rustc_abi::Variants::Multiple {
                tag,
                tag_field,
                tag_encoding,
                ..
            } => {
                let tag_qbe = common::scalar_to_qbe_type(self.tcx, *tag);
                let tag_off = layout.fields.offset(tag_field.index()).bytes();
                let tag_addr = self.add_off(addr, tag_off);
                if tag_qbe == QbeType::I128 {
                    let (lo, hi) = self.load_i128(tag_addr);
                    return match tag_encoding {
                        rustc_abi::TagEncoding::Direct => {
                            cast::int_to_int(self.f, lo, QbeType::I64, dest_qbe, false)
                        }
                        rustc_abi::TagEncoding::Niche {
                            untagged_variant,
                            niche_variants,
                            niche_start,
                        } => {
                            if dest_qbe == QbeType::I128 {
                                self.fatal("qbe-mbt: i128 enum discriminants are not implemented");
                            }
                            let ns_lo = QbeValue::Int(*niche_start as u64 as i64);
                            let ns_hi = QbeValue::Int((*niche_start >> 64) as u64 as i64);
                            let rel_lo =
                                self.f
                                    .emit_bin("sub", QbeType::I64, lo.clone(), ns_lo.clone());
                            let borrow = self.f.emit_bin("cultl", QbeType::I32, lo, ns_lo);
                            let borrow = self.bool_l(borrow);
                            let hi0 = self.f.emit_bin("sub", QbeType::I64, hi.clone(), ns_hi);
                            let rel_hi = self.f.emit_bin("sub", QbeType::I64, hi0, borrow);
                            let relative_max =
                                niche_variants.last.as_u32() - niche_variants.start.as_u32();
                            let is_niche = if relative_max == 0 {
                                let a = self.f.emit_bin(
                                    "ceql",
                                    QbeType::I32,
                                    rel_lo.clone(),
                                    QbeValue::Int(0),
                                );
                                let b = self.f.emit_bin(
                                    "ceql",
                                    QbeType::I32,
                                    rel_hi.clone(),
                                    QbeValue::Int(0),
                                );
                                self.f.emit_bin("and", QbeType::I32, a, b)
                            } else {
                                self.i128_cmp_flag(
                                    mir::BinOp::Le,
                                    rel_lo.clone(),
                                    rel_hi.clone(),
                                    QbeValue::Int(relative_max as i64),
                                    QbeValue::Int(0),
                                    false,
                                )
                            };
                            let niche_blk = self.f.new_block();
                            let untagged_blk = self.f.new_block();
                            let merge_blk = self.f.new_block();
                            self.f.jnz(is_niche, niche_blk, untagged_blk);

                            self.f.switch_to_block(niche_blk);
                            let tagged = self.f.emit_bin(
                                "add",
                                QbeType::I64,
                                rel_lo,
                                QbeValue::Int(niche_variants.start.as_u32() as i64),
                            );
                            let tagged =
                                cast::int_to_int(self.f, tagged, QbeType::I64, dest_qbe, false);
                            let tagged = self.f.emit_un("copy", dest_qbe, tagged);
                            self.f.jmp(merge_blk);

                            self.f.switch_to_block(untagged_blk);
                            let untagged = QbeValue::Int(untagged_variant.as_u32() as i64);
                            let untagged = self.f.emit_un("copy", dest_qbe, untagged);
                            self.f.jmp(merge_blk);

                            self.f.switch_to_block(merge_blk);
                            self.f.emit_phi(
                                dest_qbe,
                                &[(niche_blk, tagged), (untagged_blk, untagged)],
                            )
                        }
                    };
                }
                let tag_val = self.load_typed(tag_addr, tag_qbe);
                match tag_encoding {
                    rustc_abi::TagEncoding::Direct => {
                        cast::int_to_int(self.f, tag_val, tag_qbe, dest_qbe, false)
                    }
                    rustc_abi::TagEncoding::Niche {
                        untagged_variant,
                        niche_variants,
                        niche_start,
                    } => {
                        let relative_max =
                            niche_variants.last.as_u32() - niche_variants.start.as_u32();
                        let (is_niche, tagged) = if relative_max == 0 {
                            let cmp_name = if tag_qbe == QbeType::I64 {
                                "ceql"
                            } else {
                                "ceqw"
                            };
                            let eq = self.f.emit_bin(
                                cmp_name,
                                QbeType::I32,
                                tag_val.clone(),
                                QbeValue::Int(*niche_start as i64),
                            );
                            let tagged = QbeValue::Int(niche_variants.start.as_u32() as i64);
                            (eq, tagged)
                        } else {
                            let rel = self.f.emit_bin(
                                "sub",
                                tag_qbe,
                                tag_val.clone(),
                                QbeValue::Int(*niche_start as i64),
                            );
                            let cmp_name = if tag_qbe == QbeType::I64 {
                                "culel"
                            } else {
                                "culew"
                            };
                            let is_niche = self.f.emit_bin(
                                cmp_name,
                                QbeType::I32,
                                rel.clone(),
                                QbeValue::Int(relative_max as i64),
                            );
                            let tagged = self.f.emit_bin(
                                "add",
                                tag_qbe,
                                rel,
                                QbeValue::Int(niche_variants.start.as_u32() as i64),
                            );
                            (is_niche, tagged)
                        };
                        let untagged = QbeValue::Int(untagged_variant.as_u32() as i64);
                        let niche_blk = self.f.new_block();
                        let untagged_blk = self.f.new_block();
                        let merge_blk = self.f.new_block();
                        self.f.jnz(is_niche, niche_blk, untagged_blk);

                        self.f.switch_to_block(niche_blk);
                        let tagged = cast::int_to_int(self.f, tagged, tag_qbe, dest_qbe, false);
                        let tagged = self.f.emit_un("copy", dest_qbe, tagged);
                        self.f.jmp(merge_blk);

                        self.f.switch_to_block(untagged_blk);
                        let untagged = cast::int_to_int(self.f, untagged, tag_qbe, dest_qbe, false);
                        let untagged = self.f.emit_un("copy", dest_qbe, untagged);
                        self.f.jmp(merge_blk);

                        self.f.switch_to_block(merge_blk);
                        self.f
                            .emit_phi(dest_qbe, &[(niche_blk, tagged), (untagged_blk, untagged)])
                    }
                }
            }
        }
    }

    /// Write the discriminant of an enum place (SetDiscriminant).
    fn codegen_set_discriminant(&mut self, place: Place<'tcx>, variant: VariantIdx) {
        let (addr, ty) = self.place_addr(place);
        let layout = self.layout_of(ty);
        if layout.is_variant_uninhabited(variant) {
            return;
        }
        match &layout.variants {
            rustc_abi::Variants::Empty => {
                self.fatal("qbe-mbt: setting the discriminant of an uninhabited enum")
            }
            rustc_abi::Variants::Single { index } => {
                assert_eq!(*index, variant);
            }
            rustc_abi::Variants::Multiple {
                tag,
                tag_field,
                tag_encoding,
                ..
            } => {
                let tag_qbe = common::scalar_to_qbe_type(self.tcx, *tag);
                let tag_off = layout.fields.offset(tag_field.index()).bytes();
                let tag_addr = self.add_off(addr, tag_off);
                let value: u128 = match tag_encoding {
                    rustc_abi::TagEncoding::Direct => {
                        layout
                            .ty
                            .discriminant_for_variant(self.tcx, variant)
                            .unwrap()
                            .val
                    }
                    rustc_abi::TagEncoding::Niche {
                        untagged_variant,
                        niche_variants,
                        niche_start,
                    } => {
                        if variant == *untagged_variant {
                            return;
                        }
                        let rel = variant.as_u32() - niche_variants.start.as_u32();
                        rel as u128 + *niche_start
                    }
                };
                if tag_qbe == QbeType::I128 {
                    self.store_i128(
                        tag_addr,
                        QbeValue::Int(value as u64 as i64),
                        QbeValue::Int((value >> 64) as u64 as i64),
                    );
                } else {
                    let mask: u128 = match tag_qbe {
                        QbeType::I8 => 0xFF,
                        QbeType::I16 => 0xFFFF,
                        QbeType::I32 => 0xFFFF_FFFF,
                        _ => u64::MAX as u128,
                    };
                    self.store_typed(tag_addr, tag_qbe, QbeValue::Int((value & mask) as i64));
                }
            }
        }
    }

    fn codegen_rvalue(
        &mut self,
        target_ty: Ty<'tcx>,
        rvalue: &mir::Rvalue<'tcx>,
        span: Span,
    ) -> QbeValue {
        match rvalue {
            mir::Rvalue::Use(op, _retag) => {
                let ty = self.operand_ty(op);
                if common::ty_scalar_qbe_type(self.tcx, ty).is_some() {
                    self.operand_scalar(op)
                } else if self.layout_of(ty).is_zst() {
                    QbeValue::Int(0)
                } else {
                    // FIXME(qbe-mbt): moving/copying aggregates as values (M2).
                    self.fatal(format!(
                        "qbe-mbt: aggregate operand of type {ty} in {} is not implemented yet (M2)",
                        self.tcx.def_path_str(self.instance.def_id())
                    ));
                }
            }
            mir::Rvalue::Ref(_, _, place) | mir::Rvalue::RawPtr(_, place) => {
                let (addr, _ty) = self.place_addr(*place);
                addr
            }
            mir::Rvalue::Cast(kind, op, to_ty) => self.codegen_cast(*kind, op, *to_ty, span),
            mir::Rvalue::BinaryOp(op, operands) => {
                let (a, b) = &**operands;
                self.codegen_binop(*op, a, b, target_ty)
            }
            mir::Rvalue::UnaryOp(op, a) => self.codegen_unop(*op, a, target_ty),
            mir::Rvalue::Repeat(..) => {
                // FIXME(qbe-mbt): array repeat expressions (M2).
                self.fatal("qbe-mbt: Rvalue::Repeat is not implemented yet (M2)");
            }
            mir::Rvalue::Aggregate(kind, ops) => {
                if let mir::AggregateKind::RawPtr(..) = &**kind {
                    // A thin raw pointer: the metadata operand is a ZST.
                    return self.operand_scalar(ops.iter().next().unwrap());
                }
                // An aggregate whose ABI representation is a single scalar
                // (newtype structs, single-field variants, niche-encoded
                // enums) is represented by that scalar.
                if common::ty_scalar_qbe_type(self.tcx, target_ty).is_some() {
                    let layout = self.layout_of(target_ty);
                    let variant = match &**kind {
                        mir::AggregateKind::Adt(_, variant, _, _, _) => Some(*variant),
                        _ => None,
                    };
                    if ops.len() == 1 {
                        if layout.size.bytes() <= 1 {
                            if let (
                                Some(variant),
                                rustc_abi::Variants::Multiple { tag_encoding, .. },
                            ) = (variant, &layout.variants)
                            {
                                match tag_encoding {
                                    rustc_abi::TagEncoding::Direct => {
                                        let value = layout
                                            .ty
                                            .discriminant_for_variant(self.tcx, variant)
                                            .unwrap()
                                            .val;
                                        return QbeValue::Int(value as u64 as i64);
                                    }
                                    rustc_abi::TagEncoding::Niche {
                                        untagged_variant,
                                        niche_variants,
                                        niche_start,
                                    } => {
                                        if variant != *untagged_variant {
                                            let rel =
                                                variant.as_u32() - niche_variants.start.as_u32();
                                            return QbeValue::Int(
                                                (rel as u128 + *niche_start) as u64 as i64,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        return self.operand_scalar(ops.iter().next().unwrap());
                    }
                    return match &layout.variants {
                        rustc_abi::Variants::Single { .. } => {
                            let mut value = QbeValue::Int(0);
                            for op in ops.iter() {
                                if !self.layout_of(self.operand_ty(op)).is_zst() {
                                    value = self.operand_scalar(op);
                                    break;
                                }
                            }
                            value
                        }
                        rustc_abi::Variants::Multiple {
                            tag_encoding: rustc_abi::TagEncoding::Direct,
                            ..
                        } => {
                            let variant = variant.expect("enum variant missing");
                            let value = layout
                                .ty
                                .discriminant_for_variant(self.tcx, variant)
                                .unwrap()
                                .val;
                            QbeValue::Int(value as u64 as i64)
                        }
                        rustc_abi::Variants::Multiple {
                            tag_encoding:
                                rustc_abi::TagEncoding::Niche {
                                    untagged_variant,
                                    niche_variants,
                                    niche_start,
                                },
                            ..
                        } => {
                            let variant = variant.expect("enum variant missing");
                            if variant == *untagged_variant {
                                // A canonical value outside the niche range.
                                // Zero is outside every niche rustc creates for
                                // pointer/bool/nonzero scalars.
                                QbeValue::Int(0)
                            } else {
                                let rel = variant.as_u32() - niche_variants.start.as_u32();
                                QbeValue::Int((rel as u128 + *niche_start) as i64)
                            }
                        }
                        rustc_abi::Variants::Empty => QbeValue::Int(0),
                    };
                }
                // Other aggregates are handled by the memory path in
                // codegen_aggregate_assign.
                self.fatal("qbe-mbt: Rvalue::Aggregate reached the scalar path (M2)");
            }
            mir::Rvalue::ThreadLocalRef(def_id) => self.static_qbe_value(*def_id),
            mir::Rvalue::Discriminant(place) => self.codegen_discriminant(*place, target_ty),
            mir::Rvalue::WrapUnsafeBinder(op, _ty) => self.operand_scalar(op),
            mir::Rvalue::Reborrow(_, _, place) => {
                let (addr, ty) = self.place_addr(*place);
                if common::ty_scalar_qbe_type(self.tcx, ty).is_some() {
                    self.load_scalar(addr, ty)
                } else {
                    self.fatal("qbe-mbt: Reborrow of an aggregate is not implemented yet (M3)");
                }
            }
            mir::Rvalue::CopyForDeref(_) => {
                self.fatal("qbe-mbt: Rvalue::CopyForDeref is not implemented yet (M2)");
            }
            other => {
                self.fatal(format!("qbe-mbt: unsupported MIR rvalue {other:?} (M2)"));
            }
        }
    }

    fn codegen_unop(&mut self, op: mir::UnOp, a: &Operand<'tcx>, target_ty: Ty<'tcx>) -> QbeValue {
        if let mir::UnOp::PtrMetadata = op {
            let place = match a {
                Operand::Copy(place) | Operand::Move(place) => *place,
                _ => self.fatal("qbe-mbt: PtrMetadata on a non-place operand"),
            };
            let (addr, ty, meta) = self.place_parts(place);
            if let Some(meta) = meta {
                return meta;
            }
            let layout = self.layout_of(ty);
            let (_a, _b, b_off) = common::layout_scalar_pair(layout).unwrap_or_else(|| {
                self.fatal(format!("qbe-mbt: PtrMetadata on non-pair type {ty}"))
            });
            let md_addr = self.add_off(addr, b_off.bytes());
            let result_ty = self.qbe_type_of(target_ty);
            return self.load_typed(md_addr, result_ty);
        }
        let v = self.operand_scalar(a);
        let qbe_ty = self.qbe_type_of(target_ty);
        match op {
            mir::UnOp::Neg => {
                if qbe_ty.is_float() {
                    self.f.emit_un("neg", qbe_ty, v)
                } else {
                    self.f.emit_bin("sub", qbe_ty, QbeValue::Int(0), v)
                }
            }
            mir::UnOp::Not => {
                // `!` on a bool is a logical not. A bool is a single 0/1 byte on
                // the ABI boundary, so XOR with all-ones would produce 0xFE/0xFF
                // and poison everything downstream (iterate counts, padding,
                // predicates). Integers keep the bitwise complement.
                let mask = if self.operand_ty(a).is_bool() { 1 } else { -1 };
                self.f.emit_bin("xor", qbe_ty, v, QbeValue::Int(mask))
            }
            mir::UnOp::PtrMetadata => unreachable!("handled before operand_scalar"),
        }
    }

    fn codegen_cast(
        &mut self,
        kind: mir::CastKind,
        op: &Operand<'tcx>,
        to_ty: Ty<'tcx>,
        span: Span,
    ) -> QbeValue {
        let to_ty = self.monomorphize(to_ty);
        let from_ty = self.operand_ty(op);
        if matches!(
            kind,
            mir::CastKind::Transmute | mir::CastKind::BoxDerefTransmute
        ) {
            let from_layout = self.layout_of(from_ty);
            let to_layout = self.layout_of(to_ty);
            if common::layout_scalar(from_layout).is_none()
                && common::layout_scalar(to_layout).is_some()
                && from_layout.size == to_layout.size
                && to_layout.size.bytes() <= 8
            {
                let place = match op {
                    Operand::Copy(place) | Operand::Move(place) => *place,
                    _ => self.fatal("qbe-mbt: transmute of a constant aggregate"),
                };
                let (addr, _ty) = self.place_addr(place);
                let to_qbe = self.qbe_type_of(to_ty);
                return self.load_typed(addr, to_qbe);
            }
        }
        if self.is_i128_ty(from_ty) {
            let src = self.operand_i128(op);
            let (lo, hi) = self.load_i128(src);
            return match kind {
                mir::CastKind::IntToInt => {
                    if matches!(to_ty.kind(), ty::Bool) {
                        let or = self.f.emit_bin("or", QbeType::I64, lo, hi);
                        self.f.emit_bin("cnel", QbeType::I32, or, QbeValue::Int(0))
                    } else {
                        let to = self.qbe_type_of(to_ty);
                        cast::int_to_int(self.f, lo, QbeType::I64, to, true)
                    }
                }
                mir::CastKind::IntToFloat | mir::CastKind::FloatToFloat => self.i128_to_float(
                    lo,
                    hi,
                    common::ty_is_signed(from_ty),
                    self.qbe_type_of(to_ty),
                ),
                mir::CastKind::PtrToPtr
                | mir::CastKind::FnPtrToPtr
                | mir::CastKind::Subtype
                | mir::CastKind::Transmute
                | mir::CastKind::PointerExposeProvenance => lo,
                other => self.fatal(format!(
                    "qbe-mbt: unsupported cast from i128 to {to_ty} ({other:?})"
                )),
            };
        }
        // A fat pointer cast to a thin pointer keeps only the data half.
        if matches!(
            kind,
            mir::CastKind::PtrToPtr
                | mir::CastKind::FnPtrToPtr
                | mir::CastKind::Subtype
                | mir::CastKind::Transmute
                | mir::CastKind::PointerCoercion(_, _)
        ) {
            let from_layout = self.layout_of(from_ty);
            let to_layout = self.layout_of(to_ty);
            if common::layout_scalar_pair(from_layout).is_some()
                && common::layout_scalar(to_layout).is_some()
            {
                let place = match op {
                    Operand::Copy(place) | Operand::Move(place) => *place,
                    _ => self.fatal("qbe-mbt: fat-to-thin pointer cast of a constant"),
                };
                let (addr, _ty) = self.place_addr(place);
                let data = self.load_typed(addr, QbeType::Ptr);
                return cast::int_to_int(
                    self.f,
                    data,
                    QbeType::Ptr,
                    self.qbe_type_of(to_ty),
                    false,
                );
            }
        }
        if let mir::CastKind::PointerCoercion(coercion, _) = kind {
            if matches!(
                coercion,
                rustc_middle::ty::adjustment::PointerCoercion::ReifyFnPointer(_)
            ) {
                let (def_id, args) = match from_ty.kind() {
                    ty::FnDef(def_id, args) => (*def_id, args),
                    other => self.fatal(format!(
                        "qbe-mbt: ReifyFnPointer on non-FnDef type {other:?}"
                    )),
                };
                let instance = ty::Instance::expect_resolve(
                    self.tcx,
                    ty::TypingEnv::fully_monomorphized(),
                    def_id,
                    args.no_bound_vars()
                        .unwrap_or_else(|| bug!("qbe-mbt: bound FnDef args in monomorphic MIR")),
                    span,
                );
                return QbeValue::Global(self.tcx.symbol_name(instance).name.to_string());
            }
        }
        let v = self.operand_scalar(op);
        let from_signed = common::ty_is_signed(from_ty);
        let to_signed = common::ty_is_signed(to_ty);
        match kind {
            mir::CastKind::IntToInt => {
                let from = self.qbe_type_of(from_ty);
                let to = self.qbe_type_of(to_ty);
                cast::int_to_int(self.f, v, from, to, from_signed)
            }
            mir::CastKind::IntToFloat => {
                let from = self.qbe_type_of(from_ty);
                let to = self.qbe_type_of(to_ty);
                cast::int_to_float(self.f, v, from, to, from_signed)
            }
            mir::CastKind::FloatToInt => {
                let from = self.qbe_type_of(from_ty);
                let to = self.qbe_type_of(to_ty);
                // FIXME(qbe-mbt): Rust float-to-int casts are saturating;
                // QBE's conversion instruction traps/poisons on out-of-range
                // values. The saturating clamp sequence is M2.
                let _ = to_signed;
                cast::float_to_int(self.f, v, from, to, true)
            }
            mir::CastKind::FloatToFloat => {
                let from = self.qbe_type_of(from_ty);
                let to = self.qbe_type_of(to_ty);
                cast::float_to_float(self.f, v, from, to)
            }
            mir::CastKind::PtrToPtr
            | mir::CastKind::FnPtrToPtr
            | mir::CastKind::Subtype
            | mir::CastKind::PointerCoercion(_, _) => v,
            mir::CastKind::PointerExposeProvenance => {
                let from = QbeType::Ptr;
                let to = self.qbe_type_of(to_ty);
                cast::int_to_int(self.f, v, from, to, false)
            }
            mir::CastKind::PointerWithExposedProvenance => {
                let from = self.qbe_type_of(from_ty);
                cast::int_to_int(self.f, v, from, QbeType::Ptr, from_signed)
            }
            mir::CastKind::Transmute | mir::CastKind::BoxDerefTransmute => {
                let from = self.qbe_type_of(from_ty);
                let to = self.qbe_type_of(to_ty);
                let from_size = self.layout_of(from_ty).size.bytes();
                let to_size = self.layout_of(to_ty).size.bytes();
                if from_size != to_size {
                    self.tcx
                        .sess
                        .dcx()
                        .span_fatal(span, "qbe-mbt: transmute between differently sized types");
                }
                match (from.is_float(), to.is_float()) {
                    (true, false) => cast::bitcast_float_to_int(self.f, v, from, to),
                    (false, true) => cast::bitcast_int_to_float(self.f, v, from, to),
                    (true, true) => cast::float_to_float(self.f, v, from, to),
                    (false, false) => cast::int_to_int(self.f, v, from, to, false),
                }
            }
            other => {
                self.fatal(format!("qbe-mbt: unsupported cast kind {other:?} (M2)"));
            }
        }
    }

    fn codegen_binop(
        &mut self,
        op: mir::BinOp,
        a: &Operand<'tcx>,
        b: &Operand<'tcx>,
        target_ty: Ty<'tcx>,
    ) -> QbeValue {
        let operand_ty = self.operand_ty(a);
        if self.is_i128_ty(operand_ty) {
            let signed = common::ty_is_signed(operand_ty);
            let a_addr = self.operand_i128(a);
            let b_addr = self.operand_i128(b);
            let (a_lo, a_hi) = self.load_i128(a_addr);
            let (b_lo, b_hi) = self.load_i128(b_addr);
            match op {
                mir::BinOp::Eq
                | mir::BinOp::Ne
                | mir::BinOp::Lt
                | mir::BinOp::Le
                | mir::BinOp::Gt
                | mir::BinOp::Ge => {
                    return self.i128_cmp_flag(op, a_lo, a_hi, b_lo, b_hi, signed);
                }
                mir::BinOp::Cmp => {
                    let lt = self.i128_cmp_flag(
                        mir::BinOp::Lt,
                        a_lo.clone(),
                        a_hi.clone(),
                        b_lo.clone(),
                        b_hi.clone(),
                        signed,
                    );
                    let gt = self.i128_cmp_flag(mir::BinOp::Gt, a_lo, a_hi, b_lo, b_hi, signed);
                    let diff = self.f.emit_bin("sub", QbeType::I32, gt, lt);
                    let to = self.qbe_type_of(target_ty);
                    return cast::truncate_int(self.f, diff, QbeType::I32, to);
                }
                other => self.fatal(format!(
                    "qbe-mbt: i128 binary op {other:?} outside an i128 assignment"
                )),
            }
        }
        let va = self.operand_scalar(a);
        let vb = self.operand_scalar(b);
        let qbe_ty = self.qbe_type_of(operand_ty);
        let signed = common::ty_is_signed(operand_ty);
        match op {
            mir::BinOp::Add
            | mir::BinOp::AddUnchecked
            | mir::BinOp::Sub
            | mir::BinOp::SubUnchecked
            | mir::BinOp::Mul
            | mir::BinOp::MulUnchecked => {
                if qbe_ty.is_float() {
                    let name = match op {
                        mir::BinOp::Add | mir::BinOp::AddUnchecked => "add",
                        mir::BinOp::Sub | mir::BinOp::SubUnchecked => "sub",
                        _ => "mul",
                    };
                    self.f.emit_bin(name, qbe_ty, va, vb)
                } else {
                    let name = match op {
                        mir::BinOp::Add | mir::BinOp::AddUnchecked => "add",
                        mir::BinOp::Sub | mir::BinOp::SubUnchecked => "sub",
                        _ => "mul",
                    };
                    let r = self.f.emit_bin(name, qbe_ty, va, vb);
                    let _ = target_ty;
                    r
                }
            }
            mir::BinOp::Div | mir::BinOp::Rem => {
                if qbe_ty.is_float() {
                    if matches!(op, mir::BinOp::Div) {
                        self.f.emit_bin("div", qbe_ty, va, vb)
                    } else {
                        // QBE's `rem` is integer-only; Rust's float `%` is fmod.
                        let name = if qbe_ty == QbeType::F32 {
                            "fmodf"
                        } else {
                            "fmod"
                        };
                        self.f
                            .emit_call(name, Some(qbe_ty), &[(qbe_ty, va), (qbe_ty, vb)])
                            .unwrap()
                    }
                } else if signed {
                    let (a, b) = self.canon_pair(va, vb, qbe_ty, true);
                    let name = if matches!(op, mir::BinOp::Div) {
                        "div"
                    } else {
                        "rem"
                    };
                    self.f.emit_bin(name, self.wide_ty(qbe_ty), a, b)
                } else {
                    let (a, b) = self.canon_pair(va, vb, qbe_ty, false);
                    let name = if matches!(op, mir::BinOp::Div) {
                        "udiv"
                    } else {
                        "urem"
                    };
                    self.f.emit_bin(name, self.wide_ty(qbe_ty), a, b)
                }
            }
            mir::BinOp::BitAnd | mir::BinOp::BitOr | mir::BinOp::BitXor => {
                let name = match op {
                    mir::BinOp::BitAnd => "and",
                    mir::BinOp::BitOr => "or",
                    _ => "xor",
                };
                self.f.emit_bin(name, qbe_ty, va, vb)
            }
            mir::BinOp::Shl
            | mir::BinOp::ShlUnchecked
            | mir::BinOp::Shr
            | mir::BinOp::ShrUnchecked => {
                let lshift = matches!(op, mir::BinOp::Shl | mir::BinOp::ShlUnchecked);
                let sar = !lshift && signed;
                let width = qbe_ty.size().unwrap_or(8) * 8;
                let a = if lshift {
                    va
                } else {
                    // Logical/signed right shift needs a defined upper half.
                    if self.wide_ty(qbe_ty) == QbeType::I64 {
                        cast::canon_to_l(self.f, va, qbe_ty, signed)
                    } else {
                        cast::canon_to_w(self.f, va, qbe_ty, signed)
                    }
                };
                let rhs_ty = self.qbe_type_of(self.operand_ty(b));
                let b_w = if rhs_ty == QbeType::I128 {
                    // A 128-bit shift amount: only its low word can affect the
                    // masked amount computed below.
                    let addr = self.operand_i128(b);
                    let lo = self.load_i128(addr).0;
                    cast::truncate_int(self.f, lo, QbeType::I64, QbeType::I32)
                } else if rhs_ty == QbeType::I64 || rhs_ty == QbeType::Ptr {
                    cast::truncate_int(self.f, vb, rhs_ty, QbeType::I32)
                } else {
                    cast::canon_to_w(self.f, vb, rhs_ty, false)
                };
                // Rust masks the shift amount to the operand width.
                let mask = QbeValue::Int((width - 1) as i64);
                let b_masked = self.f.emit_bin("and", QbeType::I32, b_w, mask);
                let name = if lshift {
                    "shl"
                } else if sar {
                    "sar"
                } else {
                    "shr"
                };
                self.f.emit_bin(name, self.wide_ty(qbe_ty), a, b_masked)
            }
            mir::BinOp::Eq
            | mir::BinOp::Ne
            | mir::BinOp::Lt
            | mir::BinOp::Le
            | mir::BinOp::Gt
            | mir::BinOp::Ge => self.codegen_cmp(op, va, vb, operand_ty),
            mir::BinOp::AddWithOverflow
            | mir::BinOp::SubWithOverflow
            | mir::BinOp::MulWithOverflow => {
                // FIXME(qbe-mbt): checked arithmetic returns (value, overflow)
                // which needs a ScalarPair return; M2.
                self.fatal(
                    "qbe-mbt: checked arithmetic (WithOverflow) is not implemented yet (M2)",
                );
            }
            mir::BinOp::Cmp => self.codegen_three_way_cmp(va, vb, operand_ty),
            mir::BinOp::Offset => {
                let a = va;
                let b_l = cast::canon_to_l(self.f, vb, self.qbe_type_of(self.operand_ty(b)), true);
                let pointee = match operand_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: offset on non-pointer {other:?}")),
                };
                let elem_size = self.layout_of(pointee).size.bytes();
                let b_l = if elem_size == 1 {
                    b_l
                } else {
                    self.f
                        .emit_bin("mul", QbeType::I64, b_l, QbeValue::Int(elem_size as i64))
                };
                self.f.emit_bin("add", QbeType::Ptr, a, b_l)
            }
            other => self.fatal(format!(
                "qbe-mbt: unsupported binary operation {other:?} (M2)"
            )),
        }
    }

    fn wide_ty(&self, ty: QbeType) -> QbeType {
        match ty {
            QbeType::I8 | QbeType::I16 | QbeType::I32 => QbeType::I32,
            QbeType::I64 | QbeType::Ptr => QbeType::I64,
            other => other,
        }
    }

    fn canon_pair(
        &mut self,
        a: QbeValue,
        b: QbeValue,
        ty: QbeType,
        signed: bool,
    ) -> (QbeValue, QbeValue) {
        if self.wide_ty(ty) == QbeType::I64 {
            (
                cast::canon_to_l(self.f, a, ty, signed),
                cast::canon_to_l(self.f, b, ty, signed),
            )
        } else {
            (
                cast::canon_to_w(self.f, a, ty, signed),
                cast::canon_to_w(self.f, b, ty, signed),
            )
        }
    }

    fn codegen_cmp(
        &mut self,
        op: mir::BinOp,
        a: QbeValue,
        b: QbeValue,
        operand_ty: Ty<'tcx>,
    ) -> QbeValue {
        let qbe_ty = self.qbe_type_of(operand_ty);
        if qbe_ty.is_float() {
            let suffix = if qbe_ty == QbeType::F32 { "s" } else { "d" };
            let base = match op {
                mir::BinOp::Eq => "ceq",
                mir::BinOp::Ne => "cne",
                mir::BinOp::Lt => "clt",
                mir::BinOp::Le => "cle",
                mir::BinOp::Gt => "cgt",
                mir::BinOp::Ge => "cge",
                _ => unreachable!(),
            };
            let name = format!("{base}{suffix}");
            self.f.emit_bin(&name, QbeType::I32, a, b)
        } else if operand_ty.is_bool() {
            // A bool value is an i1 held in a `w` temporary, so comparing two of
            // them must use the word forms. Going through canon_pair widened to
            // `l` and emitted `ceql` on a `w` operand (QBE type error), which is
            // what broke `core::num::<isize>::saturating_add`.
            let base = match op {
                mir::BinOp::Eq => "ceq",
                mir::BinOp::Ne => "cne",
                mir::BinOp::Lt => "cult",
                mir::BinOp::Le => "cule",
                mir::BinOp::Gt => "cugt",
                mir::BinOp::Ge => "cuge",
                _ => unreachable!(),
            };
            let name = format!("{base}w");
            self.f.emit_bin(&name, QbeType::I32, a, b)
        } else {
            let signed = common::ty_is_signed(operand_ty);
            let (a, b) = self.canon_pair(
                a,
                b,
                qbe_ty,
                if matches!(op, mir::BinOp::Eq | mir::BinOp::Ne) {
                    false
                } else {
                    signed
                },
            );
            let long = self.wide_ty(qbe_ty) == QbeType::I64;
            if std::env::var_os("QBE_MBT_DBG_CMP").is_some() {
                eprintln!("DBG cmp ty={operand_ty:?} qbe={qbe_ty:?} long={long} op={op:?}");
            }
            let name = match op {
                mir::BinOp::Eq => {
                    if long {
                        "ceql"
                    } else {
                        "ceqw"
                    }
                }
                mir::BinOp::Ne => {
                    if long {
                        "cnel"
                    } else {
                        "cnew"
                    }
                }
                mir::BinOp::Lt => match (signed, long) {
                    (true, false) => "csltw",
                    (true, true) => "csltl",
                    (false, false) => "cultw",
                    (false, true) => "cultl",
                },
                mir::BinOp::Le => match (signed, long) {
                    (true, false) => "cslew",
                    (true, true) => "cslel",
                    (false, false) => "culew",
                    (false, true) => "culel",
                },
                mir::BinOp::Gt => match (signed, long) {
                    (true, false) => "csgtw",
                    (true, true) => "csgtl",
                    (false, false) => "cugtw",
                    (false, true) => "cugtl",
                },
                mir::BinOp::Ge => match (signed, long) {
                    (true, false) => "csgew",
                    (true, true) => "csgel",
                    (false, false) => "cugew",
                    (false, true) => "cugel",
                },
                _ => unreachable!(),
            };
            self.f.emit_bin(name, QbeType::I32, a, b)
        }
    }

    /// Three-way comparison used by Ord implementations: -1, 0, 1.
    fn codegen_three_way_cmp(
        &mut self,
        a: QbeValue,
        b: QbeValue,
        operand_ty: Ty<'tcx>,
    ) -> QbeValue {
        let lt = self.codegen_cmp(mir::BinOp::Lt, a.clone(), b.clone(), operand_ty);
        let gt = self.codegen_cmp(mir::BinOp::Gt, a, b, operand_ty);
        let diff = self.f.emit_bin("sub", QbeType::I32, gt, lt);
        // The MIR result type is i8/i16/i32 -- truncate to it by masking.
        let out_ty = self.qbe_type_of(operand_ty);
        cast::truncate_int(self.f, diff, QbeType::I32, out_ty)
    }

    fn codegen_inline_asm(
        &mut self,
        template: &[rustc_ast::InlineAsmTemplatePiece],
        operands: &[rustc_middle::mir::InlineAsmOperand<'tcx>],
        options: rustc_ast::InlineAsmOptions,
        targets: &[mir::BasicBlock],
    ) {
        use rustc_ast::InlineAsmTemplatePiece;
        use rustc_middle::mir::InlineAsmOperand;

        let out_indices: Vec<usize> = operands
            .iter()
            .enumerate()
            .filter(|(_, op)| {
                matches!(
                    op,
                    InlineAsmOperand::Out { .. } | InlineAsmOperand::InOut { .. }
                )
            })
            .map(|(i, _)| i)
            .collect();
        let multi = out_indices.len() > 1;

        let mut consts: Vec<Option<String>> = vec![None; operands.len()];
        let mut args: Vec<QbeValue> = Vec::new();
        let mut arg_indices: Vec<Option<usize>> = vec![None; operands.len()];
        let mut out_places: Vec<Option<Place<'tcx>>> = Vec::new();
        let mut out_tys: Vec<QbeType> = Vec::new();
        let mut asm_labels: Vec<(String, usize)> = Vec::new();
        let mut out_map: Vec<usize> = vec![usize::MAX; operands.len()];
        let mut init_value = None;
        let mut next_out = 0usize;
        let mut next_arg = out_indices.len();
        for (i, op) in operands.iter().enumerate() {
            match op {
                InlineAsmOperand::In { value, .. } => {
                    arg_indices[i] = Some(next_arg);
                    args.push(self.operand_scalar(value));
                    next_arg += 1;
                }
                InlineAsmOperand::Out { place, .. } => {
                    if place.is_none() {
                        // lateout with `_`: a clobbered register, not a result.
                        continue;
                    }
                    out_map[i] = next_out;
                    arg_indices[i] = Some(next_out);
                    next_out += 1;
                    let ty = place
                        .map(|p| self.qbe_type_of(self.place_ty(p)))
                        .unwrap_or(QbeType::I64);
                    out_places.push(*place);
                    out_tys.push(ty);
                }
                InlineAsmOperand::InOut {
                    in_value,
                    out_place: p,
                    ..
                } => {
                    if multi {
                        self.fatal(
                            "qbe-mbt: multi-output asm with inout operands is not supported yet",
                        );
                    }
                    out_map[i] = next_out;
                    arg_indices[i] = Some(next_out);
                    next_out += 1;
                    let ty = p
                        .map(|p| self.qbe_type_of(self.place_ty(p)))
                        .unwrap_or(QbeType::I64);
                    out_places.push(*p);
                    out_tys.push(ty);
                    init_value = Some(self.operand_scalar(in_value));
                }
                InlineAsmOperand::Const { value } => {
                    let konst = self.monomorphize(value.const_);
                    let cv = konst
                        .eval(self.tcx, ty::TypingEnv::fully_monomorphized(), value.span)
                        .unwrap_or_else(|e| self.fatal(format!("inline asm const: {e:?}")));
                    let text = match cv {
                        ConstValue::Scalar(rustc_middle::mir::interpret::Scalar::Int(int)) => {
                            int.to_bits(int.size()).to_string()
                        }
                        _ => self.fatal("qbe-mbt: unsupported inline asm const"),
                    };
                    consts[i] = Some(text);
                }
                InlineAsmOperand::SymFn { value } => {
                    let konst = self.monomorphize(value.const_);
                    let cv = konst
                        .eval(self.tcx, ty::TypingEnv::fully_monomorphized(), value.span)
                        .unwrap_or_else(|e| self.fatal(format!("inline asm sym: {e:?}")));
                    let sym = match cv {
                        ConstValue::Scalar(rustc_middle::mir::interpret::Scalar::Ptr(ptr, _)) => {
                            match self
                                .tcx
                                .global_alloc(ptr.prov_and_relative_offset().0.alloc_id())
                            {
                                GlobalAlloc::Function { instance, .. } => {
                                    self.tcx.symbol_name(instance).name.to_string()
                                }
                                other => self.fatal(format!("inline asm sym fn: {other:?}")),
                            }
                        }
                        _ => self.fatal("qbe-mbt: unsupported inline asm sym"),
                    };
                    let mut s = String::from("$");
                    s.push_str(&sym);
                    consts[i] = Some(s);
                }
                InlineAsmOperand::SymStatic { def_id } => {
                    let instance = Instance::mono(self.tcx, *def_id);
                    let mut s = String::from("$");
                    s.push_str(&self.tcx.symbol_name(instance).name.to_string());
                    consts[i] = Some(s);
                }
                InlineAsmOperand::Label { target_index } => {
                    let name = format!(
                        ".Lqbe_asm_{}_{}",
                        self.instance.def_id().index.as_usize(),
                        self.hfa_counter
                    );
                    self.hfa_counter += 1;
                    consts[i] = Some(name.clone());
                    asm_labels.push((name, *target_index));
                }
            }
        }

        let mut text = String::new();
        for piece in template {
            match piece {
                InlineAsmTemplatePiece::String(s) => text.push_str(s),
                InlineAsmTemplatePiece::Placeholder {
                    operand_idx,
                    modifier,
                    ..
                } => {
                    let i = *operand_idx;
                    if let Some(c) = consts[i].as_ref() {
                        text.push_str(c);
                        continue;
                    }
                    let idx = arg_indices[i].unwrap_or_else(|| {
                        self.fatal("qbe-mbt: inline asm placeholder without an operand")
                    });
                    text.push('%');
                    if let Some(m) = modifier {
                        text.push(*m);
                    }
                    text.push_str(&idx.to_string());
                }
            }
        }

        if multi {
            let temps = self.f.emit_asm_multi(&out_tys, &text, &args);
            for (place, value) in out_places.into_iter().zip(temps) {
                if let Some(place) = place {
                    self.write_place(place, value);
                }
            }
        } else {
            let ret_ty = out_tys.first().copied();
            let result = match init_value {
                Some(init) => {
                    let ty = ret_ty.unwrap_or(QbeType::I64);
                    let tmp = self.f.emit_un("copy", ty, init);
                    self.f.emit_asm_into(tmp.clone(), &text, &args);
                    Some(tmp)
                }
                None => self.f.emit_asm(ret_ty, &text, &args),
            };
            if let (Some(Some(place)), Some(value)) = (out_places.first().copied(), result) {
                self.write_place(place, value);
            }
        }
        if options.contains(rustc_ast::InlineAsmOptions::NORETURN) || targets.is_empty() {
            self.f.emit_void0("hlt");
        } else {
            let fall = self.blocks[targets[0].index()];
            if let Some((name, target_index)) = asm_labels.first() {
                let label_block = self.blocks[targets[*target_index].index()];
                self.f.prepend_asm_label(label_block, name);
                // Keep the label target in the CFG: the asm branch itself is
                // opaque to QBE. The condition is an opaque zero, so the edge
                // is never taken but the block is reachable and retained.
                let zero = self
                    .f
                    .emit_asm(Some(QbeType::I32), "mov %w0, #0", &[])
                    .unwrap();
                self.f.jnz(zero, label_block, fall);
            } else {
                self.f.jmp(fall);
            }
        }
    }

    fn codegen_terminator(&mut self, kind: &mir::TerminatorKind<'tcx>, span: Span) {
        match kind {
            mir::TerminatorKind::Goto { target, .. } => {
                let b = self.blocks[target.index()];
                self.f.jmp(b);
            }
            mir::TerminatorKind::Return => {
                if self.ret_agg.is_some() {
                    // Aggregate return via QBE `:type`: return the address of
                    // the return place; QBE loads it into the ABI registers.
                    let place = mir::Place::from(mir::RETURN_PLACE);
                    let (addr, _ty) = self.place_addr(place);
                    self.f.ret(Some(addr));
                } else if self.sret_param.is_some() {
                    self.f.ret(None);
                } else if let Some((unit, unit_size, offset)) = self.ret_cast {
                    let place = mir::Place::from(mir::RETURN_PLACE);
                    let (addr, _ty) = self.place_addr(place);
                    let addr = self.add_off(addr, offset);
                    let v = self.load_cast_reg(addr, unit, unit_size);
                    self.f.ret(Some(v));
                } else {
                    match self.return_type {
                        Some(_qbe_ty) => {
                            let place = mir::Place::from(mir::RETURN_PLACE);
                            let (addr, ty) = self.place_addr(place);
                            let v = self.load_scalar(addr, ty);
                            self.f.ret(Some(v));
                        }
                        None => self.f.ret(None),
                    }
                }
            }
            mir::TerminatorKind::Unreachable => {
                self.f.emit_void0("hlt");
            }
            mir::TerminatorKind::UnwindResume => {
                if self.unwinds() {
                    // Rethrow through the platform unwinder. The exception
                    // object is whatever the enclosing landing pad saved on
                    // entry (x0 is clobbered by the cleanup calls by now).
                    match self.eh_off {
                        Some(off) => {
                            let slot = self.add_off(self.frame.clone(), off);
                            let exc = self.load_typed(slot, QbeType::Ptr);
                            self.f.emit_resume(exc);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    self.f.emit_void0("hlt");
                } else {
                    self.f.emit_void0("hlt");
                }
            }
            mir::TerminatorKind::UnwindTerminate(_) => {
                self.f.emit_void0("hlt");
            }
            mir::TerminatorKind::CoroutineDrop => {
                self.fatal("qbe-mbt: coroutine drop is not implemented yet (M3)");
            }
            mir::TerminatorKind::Yield { .. } => {
                self.fatal("qbe-mbt: generators/coroutines are not implemented yet (M4)");
            }
            mir::TerminatorKind::FalseEdge { .. } | mir::TerminatorKind::FalseUnwind { .. } => {
                self.fatal("qbe-mbt: false-edge terminators should not reach codegen");
            }
            mir::TerminatorKind::InlineAsm {
                template,
                operands,
                options,
                targets,
                ..
            } => {
                self.codegen_inline_asm(template, operands, *options, targets);
            }
            mir::TerminatorKind::SwitchInt { discr, targets } => {
                self.codegen_switchint(discr, targets);
            }
            mir::TerminatorKind::Call {
                func,
                args,
                destination,
                target,
                unwind,
                ..
            } => {
                let args: Vec<Operand<'tcx>> = args.iter().map(|arg| arg.node.clone()).collect();
                self.codegen_call(func, &args, *destination, *target, span, *unwind);
            }
            mir::TerminatorKind::Assert {
                cond,
                expected,
                msg,
                target,
                ..
            } => {
                let v = self.operand_scalar(cond);
                let qbe_ty = self.qbe_type_of(self.operand_ty(cond));
                let v = if qbe_ty.is_float() {
                    v
                } else {
                    cast::truncate_int(self.f, v, qbe_ty, QbeType::I32)
                };
                let target_blk = self.blocks[target.index()];
                // Elide an optional overflow-check panic when overflow checks
                // are disabled (matches cg_ssa; e.g. inlined core::num code).
                if msg.is_optional_overflow_check() && !self.tcx.sess.overflow_checks() {
                    self.f.jmp(target_blk);
                } else {
                    let expected_val = QbeValue::Int(i64::from(*expected));
                    let eq = self.f.emit_bin("ceqw", QbeType::I32, v, expected_val);
                    let panic_blk = self.f.new_block();
                    self.f.jnz(eq, target_blk, panic_blk);
                    self.f.switch_to_block(panic_blk);
                    // On failure call the panic machinery (like cg_ssa) instead
                    // of trapping: panic_bounds_check(index, len, loc) for bounds
                    // checks, misaligned-pointer for that kind, and the lang
                    // item's const-panic fn (loc only) otherwise. `#[track_caller]`
                    // makes the location the trailing argument.
                    let loc = {
                        let cv = self.tcx.span_as_caller_location(span);
                        self.const_value(cv, self.tcx.caller_location_ty())
                    };
                    match &**msg {
                        mir::AssertKind::BoundsCheck { .. }
                        | mir::AssertKind::MisalignedPointerDereference { .. } => {
                            // These need PanicBoundsCheck / PanicMisalignedPointer-
                            // Dereference with dynamic args; the LangItem enum is
                            // only available in the rmeta-only rustc_attr_ir crate,
                            // so they still trap for now.
                            self.f.emit_void0("hlt");
                        }
                        other => {
                            let def_id = self.tcx.require_lang_item(other.panic_function(), span);
                            let instance = rustc_middle::ty::Instance::mono(self.tcx, def_id);
                            let sym = self.tcx.symbol_name(instance).name.to_string();
                            self.f.emit_call(&sym, None, &[(QbeType::Ptr, loc)]);
                            self.f.emit_void0("hlt");
                        }
                    }
                }
            }
            mir::TerminatorKind::Drop {
                place,
                target,
                replace: _,
                unwind,
                drop: _,
            } => {
                let ty = self.place_ty(*place);
                let drop_instance = ty::Instance::resolve_drop_glue(self.tcx, ty);
                let needs_drop = ty.needs_drop(self.tcx, ty::TypingEnv::fully_monomorphized());
                // A destructor can panic, so the drop call is an invoke too.
                let unwind_lbl = if self.unwinds() {
                    match unwind {
                        mir::UnwindAction::Cleanup(bb) => {
                            Some(format!("b{}", self.blocks[bb.index()].0))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if !needs_drop
                    || matches!(
                        drop_instance.def,
                        ty::InstanceKind::Shim(ty::ShimKind::DropGlue(_, None))
                    )
                {
                    // A type without drop glue needs no code.
                } else if matches!(ty.kind(), ty::Dynamic(..)) {
                    // Dropping a `dyn Trait` place has to go through the vtable:
                    // slot 0 holds `drop_in_place::<Concrete>`. That is exactly what
                    // the trait object's own drop glue body (`drop(*_1)` on the
                    // unsized place) means. Emitting the direct call below instead
                    // resolves to `drop_glue::<dyn T>` itself and recurses until the
                    // stack dies.
                    //
                    // Slices are unsized too, but their metadata is the element
                    // count, not a vtable pointer, and rustc elaborates a slice drop
                    // into a loop that calls the element drop glue. Treating every
                    // unsized place as a trait object (the old `is_unsized()` test)
                    // loaded a "drop fn" from the slice length and jumped through it;
                    // that is how dropping `Box<[syn::buffer::Entry]>` crashed inside
                    // `drop_glue::<TokenBuffer>`.
                    let (addr, _ty, meta) = self.place_parts(*place);
                    let meta = meta.unwrap_or_else(|| {
                        self.fatal(format!("qbe-mbt: unsized drop place {ty} without metadata"))
                    });
                    let drop_fn = self.load_typed(meta, QbeType::Ptr);
                    // rustc leaves vtable slot 0 null when the concrete type is
                    // trivially droppable, so only call through it when it is set
                    // (this is the check rustc's own backends emit as well).
                    let is_null =
                        self.f
                            .emit_bin("ceql", QbeType::I32, drop_fn.clone(), QbeValue::Int(0));
                    let call_blk = self.f.new_block();
                    let cont_blk = self.f.new_block();
                    self.f.jnz(is_null, cont_blk, call_blk);
                    self.f.switch_to_block(call_blk);
                    let arg_cls = [(self.qbe_class_token(QbeType::Ptr), addr)];
                    self.f
                        .emit_call_indirect_agg(drop_fn, None, &arg_cls, unwind_lbl);
                    self.f.switch_to_block(cont_blk);
                } else {
                    self.pending_drop_glue.borrow_mut().push(drop_instance);
                    let fn_abi = common::fn_abi_of_instance(self.tcx, drop_instance);
                    let name = self.tcx.symbol_name(drop_instance).name.to_string();
                    let (addr, _ty, meta) = self.place_parts(*place);
                    if fn_abi.args.len() != 1 || abi::ret_is_indirect(fn_abi) {
                        self.fatal(format!(
                            "qbe-mbt: unexpected drop glue signature for {ty}: {fn_abi:?}"
                        ));
                    }
                    let arg = match crate::abi::arg_mode(
                        self.tcx,
                        &fn_abi.args[0],
                        crate::abi::is_c_abi(fn_abi.conv),
                    ) {
                        QbeArgMode::Ignore => Vec::new(),
                        QbeArgMode::Direct(t) => vec![(t, addr)],
                        QbeArgMode::Pair(a, b, _off) => {
                            let meta = meta.unwrap_or_else(|| {
                                self.fatal("qbe-mbt: drop glue fat pointer without metadata")
                            });
                            vec![(a, addr), (b, meta)]
                        }
                        QbeArgMode::Indirect | QbeArgMode::Aggregate { .. } => {
                            vec![(QbeType::Ptr, addr)]
                        }
                        QbeArgMode::Cast { .. } => self
                            .fatal("qbe-mbt: Cast drop glue argument is not implemented yet (M4)"),
                    };
                    let ret = abi::ret_mode(self.tcx, fn_abi);
                    self.f.emit_call_eh(&name, ret, &arg, unwind_lbl);
                }
                let b = self.blocks[target.index()];
                self.f.jmp(b);
            }
            mir::TerminatorKind::TailCall { fn_span, .. } => {
                // FIXME(qbe-mbt): explicit tail calls are LLVM-specific here.
                self.tcx
                    .sess
                    .dcx()
                    .span_fatal(*fn_span, "qbe-mbt: tail calls are not supported");
            }
            mir::TerminatorKind::InlineAsm { .. } => {
                // FIXME(qbe-mbt): inline assembly (M4).
                self.fatal("qbe-mbt: inline assembly is not supported yet (M4)");
            }
            other => {
                self.fatal(format!(
                    "qbe-mbt: unsupported MIR terminator {other:?} (M3)"
                ));
            }
        }
    }

    fn codegen_switchint(&mut self, discr: &Operand<'tcx>, targets: &mir::SwitchTargets) {
        let discr_ty = self.operand_ty(discr);
        let qbe_ty = self.qbe_type_of(discr_ty);
        let v = self.operand_scalar(discr);
        let long = self.wide_ty(qbe_ty) == QbeType::I64;
        let v = if long {
            cast::canon_to_l(self.f, v, qbe_ty, false)
        } else {
            cast::canon_to_w(self.f, v, qbe_ty, false)
        };
        let width = qbe_ty.size().unwrap_or(8) * 8;
        let mask: u128 = if width >= 64 {
            u64::MAX as u128
        } else {
            (1u128 << width) - 1
        };
        let cases: Vec<(u128, BasicBlock)> = targets.iter().collect();
        let otherwise = self.blocks[targets.otherwise().index()];
        if cases.is_empty() {
            self.f.jmp(otherwise);
            return;
        }
        for (i, (val, target)) in cases.iter().enumerate() {
            let next = if i + 1 < cases.len() {
                Some(self.f.new_block())
            } else {
                None
            };
            let then_blk = self.blocks[target.index()];
            let else_blk = next.unwrap_or(otherwise);
            let masked = (val & mask) as i64;
            let cmp_name = if long { "ceql" } else { "ceqw" };
            let cmp = self
                .f
                .emit_bin(cmp_name, QbeType::I32, v.clone(), QbeValue::Int(masked));
            self.f.jnz(cmp, then_blk, else_blk);
            if let Some(next) = next {
                self.f.switch_to_block(next);
            }
        }
    }

    fn operand_metadata(&mut self, op: &Operand<'tcx>) -> QbeValue {
        match op {
            Operand::Copy(place) | Operand::Move(place) => {
                let (addr, ty, meta) = self.place_parts(*place);
                if let Some(meta) = meta {
                    return meta;
                }
                let layout = self.layout_of(ty);
                let (_a, _b, b_off) = common::layout_scalar_pair(layout).unwrap_or_else(|| {
                    self.fatal(format!("qbe-mbt: metadata of non-fat pointer {ty}"))
                });
                let md_addr = self.add_off(addr, b_off.bytes());
                self.load_typed(md_addr, QbeType::Ptr)
            }
            Operand::Constant(c) => {
                let ty = self.monomorphize(c.const_).ty();
                let layout = self.layout_of(ty);
                let (_a, _b, b_off) = common::layout_scalar_pair(layout).unwrap_or_else(|| {
                    self.fatal(format!("qbe-mbt: metadata of non-fat pointer {ty}"))
                });
                let tmp = self.f.emit_alloc(layout.size.bytes(), layout.align.bytes());
                let v = self.operand_pair(op, QbeType::Ptr, QbeType::Ptr, b_off);
                self.store_typed(tmp.clone(), QbeType::Ptr, v.0);
                let addr_b = self.add_off(tmp, b_off.bytes());
                self.store_typed(addr_b.clone(), QbeType::Ptr, v.1);
                self.load_typed(addr_b, QbeType::Ptr)
            }
            _ => self.fatal("qbe-mbt: metadata of a RuntimeChecks operand"),
        }
    }

    fn i128_mul_limbs(
        &mut self,
        a_lo: QbeValue,
        a_hi: QbeValue,
        b_lo: QbeValue,
        b_hi: QbeValue,
    ) -> Vec<QbeValue> {
        let mask = QbeValue::Int(0xFFFF_FFFF);
        let mut al: Vec<QbeValue> = (0..4).map(|_| QbeValue::Int(0)).collect();
        let mut bl: Vec<QbeValue> = (0..4).map(|_| QbeValue::Int(0)).collect();
        al[0] = self
            .f
            .emit_bin("and", QbeType::I64, a_lo.clone(), mask.clone());
        al[1] = self
            .f
            .emit_bin("shr", QbeType::I64, a_lo, QbeValue::Int(32));
        al[2] = self
            .f
            .emit_bin("and", QbeType::I64, a_hi.clone(), mask.clone());
        al[3] = self
            .f
            .emit_bin("shr", QbeType::I64, a_hi, QbeValue::Int(32));
        bl[0] = self
            .f
            .emit_bin("and", QbeType::I64, b_lo.clone(), mask.clone());
        bl[1] = self
            .f
            .emit_bin("shr", QbeType::I64, b_lo, QbeValue::Int(32));
        bl[2] = self
            .f
            .emit_bin("and", QbeType::I64, b_hi.clone(), mask.clone());
        bl[3] = self
            .f
            .emit_bin("shr", QbeType::I64, b_hi, QbeValue::Int(32));
        let mut p: Vec<QbeValue> = (0..8).map(|_| QbeValue::Int(0)).collect();
        for i in 0..4 {
            let mut carry = QbeValue::Int(0);
            for j in 0..4 {
                let prod = self
                    .f
                    .emit_bin("mul", QbeType::I64, al[i].clone(), bl[j].clone());
                let t0 = self.f.emit_bin("add", QbeType::I64, p[i + j].clone(), prod);
                let t = self.f.emit_bin("add", QbeType::I64, t0, carry.clone());
                p[i + j] = self
                    .f
                    .emit_bin("and", QbeType::I64, t.clone(), mask.clone());
                carry = self.f.emit_bin("shr", QbeType::I64, t, QbeValue::Int(32));
            }
            p[i + 4] = carry;
        }
        p
    }

    fn limbs_add128(&mut self, p: &mut [QbeValue], lo: QbeValue, hi: QbeValue) {
        let mask = QbeValue::Int(0xFFFF_FFFF);
        let chunks = [
            self.f
                .emit_bin("and", QbeType::I64, lo.clone(), mask.clone()),
            self.f.emit_bin("shr", QbeType::I64, lo, QbeValue::Int(32)),
            self.f
                .emit_bin("and", QbeType::I64, hi.clone(), mask.clone()),
            self.f.emit_bin("shr", QbeType::I64, hi, QbeValue::Int(32)),
        ];
        let mut carry = QbeValue::Int(0);
        for i in 0..4 {
            let t0 = self
                .f
                .emit_bin("add", QbeType::I64, p[i].clone(), chunks[i].clone());
            let t = self.f.emit_bin("add", QbeType::I64, t0, carry.clone());
            p[i] = self
                .f
                .emit_bin("and", QbeType::I64, t.clone(), mask.clone());
            carry = self.f.emit_bin("shr", QbeType::I64, t, QbeValue::Int(32));
        }
        for i in 4..8 {
            let t = self
                .f
                .emit_bin("add", QbeType::I64, p[i].clone(), carry.clone());
            p[i] = self
                .f
                .emit_bin("and", QbeType::I64, t.clone(), mask.clone());
            carry = self.f.emit_bin("shr", QbeType::I64, t, QbeValue::Int(32));
        }
    }

    fn limbs_to_pair(&mut self, p: &[QbeValue], start: usize) -> (QbeValue, QbeValue) {
        let lo_hi = self
            .f
            .emit_bin("shl", QbeType::I64, p[start + 1].clone(), QbeValue::Int(32));
        let lo = self.f.emit_bin("or", QbeType::I64, p[start].clone(), lo_hi);
        let hi_hi = self
            .f
            .emit_bin("shl", QbeType::I64, p[start + 3].clone(), QbeValue::Int(32));
        let hi = self
            .f
            .emit_bin("or", QbeType::I64, p[start + 2].clone(), hi_hi);
        (lo, hi)
    }

    fn qbe_select(
        &mut self,
        cond: QbeValue,
        a: QbeValue,
        b: QbeValue,
        qbe_ty: QbeType,
    ) -> QbeValue {
        let then_blk = self.f.new_block();
        let else_blk = self.f.new_block();
        let merge_blk = self.f.new_block();
        self.f.jnz(cond, then_blk, else_blk);
        self.f.switch_to_block(then_blk);
        let a = self.f.emit_un("copy", qbe_ty, a);
        self.f.jmp(merge_blk);
        self.f.switch_to_block(else_blk);
        let b = self.f.emit_un("copy", qbe_ty, b);
        self.f.jmp(merge_blk);
        self.f.switch_to_block(merge_blk);
        self.f.emit_phi(qbe_ty, &[(then_blk, a), (else_blk, b)])
    }

    fn codegen_funnel_shift(
        &mut self,
        a: QbeValue,
        b: QbeValue,
        s: QbeValue,
        qbe_ty: QbeType,
        width: u64,
        left: bool,
    ) -> QbeValue {
        let wide = matches!(qbe_ty, QbeType::I64 | QbeType::Ptr);
        let zero = QbeValue::Int(0);
        let s_zero = self.f.emit_bin(
            if wide { "ceql" } else { "ceqw" },
            QbeType::I32,
            s.clone(),
            zero,
        );
        let zero_blk = self.f.new_block();
        let shift_blk = self.f.new_block();
        let merge_blk = self.f.new_block();
        self.f.jnz(s_zero, zero_blk, shift_blk);
        self.f.switch_to_block(zero_blk);
        let zero_val = if left { a.clone() } else { b.clone() };
        let zero_val = self.f.emit_un("copy", qbe_ty, zero_val);
        self.f.jmp(merge_blk);
        self.f.switch_to_block(shift_blk);
        let width_val = QbeValue::Int(width as i64);
        let inv = self.f.emit_bin(
            if wide { "sub" } else { "sub" },
            qbe_ty,
            width_val,
            s.clone(),
        );
        let shifted = if left {
            let hi = self.f.emit_bin("shl", qbe_ty, a.clone(), s.clone());
            let lo = self.f.emit_bin("shr", qbe_ty, b.clone(), inv);
            self.f.emit_bin("or", qbe_ty, hi, lo)
        } else {
            let lo = self.f.emit_bin("shr", qbe_ty, b.clone(), s.clone());
            let hi = self.f.emit_bin("shl", qbe_ty, a.clone(), inv);
            self.f.emit_bin("or", qbe_ty, hi, lo)
        };
        self.f.jmp(merge_blk);
        self.f.switch_to_block(merge_blk);
        self.f
            .emit_phi(qbe_ty, &[(zero_blk, zero_val), (shift_blk, shifted)])
    }

    fn atomic_barrier(&mut self) {
        self.f.emit_call("OSMemoryBarrier", None, &[]);
    }

    fn atomic_spin_lock(&mut self) {
        let lock = QbeValue::Global("__qbe_mbt_atomic_lock".into());
        let header = self.f.new_block();
        let done = self.f.new_block();
        let retry = self.f.new_block();
        self.f.jmp(header);
        self.f.switch_to_block(header);
        let ok = self
            .f
            .emit_call(
                "OSAtomicCompareAndSwap32Barrier",
                Some(QbeType::I32),
                &[
                    (QbeType::I32, QbeValue::Int(0)),
                    (QbeType::I32, QbeValue::Int(1)),
                    (QbeType::Ptr, lock),
                ],
            )
            .unwrap();
        self.f.jnz(ok, done, retry);
        self.f.switch_to_block(retry);
        self.f.jmp(header);
        self.f.switch_to_block(done);
    }

    fn atomic_spin_unlock(&mut self) {
        let lock = QbeValue::Global("__qbe_mbt_atomic_lock".into());
        self.f.emit_call(
            "OSAtomicCompareAndSwap32Barrier",
            Some(QbeType::I32),
            &[
                (QbeType::I32, QbeValue::Int(1)),
                (QbeType::I32, QbeValue::Int(0)),
                (QbeType::Ptr, lock),
            ],
        );
    }

    fn atomic_cas(
        &mut self,
        ptr: QbeValue,
        expected: QbeValue,
        new: QbeValue,
        qbe_ty: QbeType,
    ) -> QbeValue {
        let (sym, ty) = if matches!(qbe_ty, QbeType::I64 | QbeType::Ptr) {
            ("OSAtomicCompareAndSwap64Barrier", QbeType::I64)
        } else {
            ("OSAtomicCompareAndSwap32Barrier", QbeType::I32)
        };
        self.f
            .emit_call(
                sym,
                Some(QbeType::I32),
                &[(ty, expected), (ty, new), (QbeType::Ptr, ptr)],
            )
            .unwrap()
    }

    fn atomic_compute(
        &mut self,
        op: &str,
        old: QbeValue,
        rhs: QbeValue,
        qbe_ty: QbeType,
        signed: bool,
    ) -> QbeValue {
        match op {
            "atomic_add" | "atomic_xadd" => self.f.emit_bin("add", qbe_ty, old, rhs),
            "atomic_sub" | "atomic_xsub" => self.f.emit_bin("sub", qbe_ty, old, rhs),
            "atomic_and" => self.f.emit_bin("and", qbe_ty, old, rhs),
            "atomic_or" => self.f.emit_bin("or", qbe_ty, old, rhs),
            "atomic_xor" => self.f.emit_bin("xor", qbe_ty, old, rhs),
            "atomic_andn" => {
                let not = self.f.emit_bin("xor", qbe_ty, rhs, QbeValue::Int(-1));
                self.f.emit_bin("and", qbe_ty, old, not)
            }
            "atomic_nand" => {
                let and = self.f.emit_bin("and", qbe_ty, old, rhs);
                self.f.emit_bin("xor", qbe_ty, and, QbeValue::Int(-1))
            }
            "atomic_max" | "atomic_min" | "atomic_umax" | "atomic_umin" => {
                let is_max = op.ends_with("max");
                let wide = matches!(qbe_ty, QbeType::I64 | QbeType::Ptr);
                let cmp = match (signed, is_max, wide) {
                    (true, true, true) => "csgtl",
                    (true, false, true) => "csltl",
                    (false, true, true) => "cugtl",
                    (false, false, true) => "cultl",
                    (true, true, false) => "csgtw",
                    (true, false, false) => "csltw",
                    (false, true, false) => "cugtw",
                    (false, false, false) => "cultw",
                };
                let cond = self.f.emit_bin(cmp, QbeType::I32, old.clone(), rhs.clone());
                self.qbe_select(cond, rhs, old, qbe_ty)
            }
            other => self.fatal(format!("qbe-mbt: unsupported atomic RMW {other}")),
        }
    }

    fn atomic_rmw(
        &mut self,
        op: &str,
        ptr: QbeValue,
        rhs: QbeValue,
        qbe_ty: QbeType,
        signed: bool,
    ) -> QbeValue {
        let slot = self.f.emit_alloc(8, 8);
        let initial = self.load_typed(ptr.clone(), qbe_ty);
        self.store_typed(slot.clone(), qbe_ty, initial);
        let header = self.f.new_block();
        let try_blk = self.f.new_block();
        let fail_blk = self.f.new_block();
        let done = self.f.new_block();
        self.f.jmp(header);
        self.f.switch_to_block(header);
        let old = self.load_typed(slot.clone(), qbe_ty);
        let new = if op == "atomic_xchg" {
            rhs.clone()
        } else {
            self.atomic_compute(op, old.clone(), rhs.clone(), qbe_ty, signed)
        };
        self.f.jmp(try_blk);
        self.f.switch_to_block(try_blk);
        let ok = self.atomic_cas(ptr.clone(), old.clone(), new, qbe_ty);
        self.f.jnz(ok, done, fail_blk);
        self.f.switch_to_block(fail_blk);
        let cur = self.load_typed(ptr, qbe_ty);
        self.store_typed(slot, qbe_ty, cur);
        self.f.jmp(header);
        self.f.switch_to_block(done);
        // The header value dominates the success path.
        self.f.emit_un("copy", qbe_ty, old)
    }

    fn atomic_cmpxchg(
        &mut self,
        ptr: QbeValue,
        expected: QbeValue,
        new: QbeValue,
        qbe_ty: QbeType,
    ) -> (QbeValue, QbeValue) {
        let slot = self.f.emit_alloc(8, 8);
        let initial = self.load_typed(ptr.clone(), qbe_ty);
        self.store_typed(slot.clone(), qbe_ty, initial);
        let header = self.f.new_block();
        let try_blk = self.f.new_block();
        let fail_blk = self.f.new_block();
        let success_blk = self.f.new_block();
        let failure_blk = self.f.new_block();
        let merge = self.f.new_block();
        self.f.jmp(header);
        self.f.switch_to_block(header);
        let old = self.load_typed(slot.clone(), qbe_ty);
        let eq = self.f.emit_bin(
            if matches!(qbe_ty, QbeType::I64 | QbeType::Ptr) {
                "ceql"
            } else {
                "ceqw"
            },
            QbeType::I32,
            old.clone(),
            expected.clone(),
        );
        self.f.jnz(eq, try_blk, failure_blk);
        self.f.switch_to_block(try_blk);
        let ok = self.atomic_cas(ptr.clone(), expected.clone(), new, qbe_ty);
        self.f.jnz(ok, success_blk, fail_blk);
        self.f.switch_to_block(fail_blk);
        let cur = self.load_typed(ptr, qbe_ty);
        self.store_typed(slot, qbe_ty, cur);
        self.f.jmp(header);
        self.f.switch_to_block(success_blk);
        let old_s = self.f.emit_un("copy", qbe_ty, old.clone());
        self.f.jmp(merge);
        self.f.switch_to_block(failure_blk);
        let old_f = self.f.emit_un("copy", qbe_ty, old);
        self.f.jmp(merge);
        self.f.switch_to_block(merge);
        let out = self
            .f
            .emit_phi(qbe_ty, &[(success_blk, old_s), (failure_blk, old_f)]);
        let success = self.f.emit_phi(
            QbeType::I32,
            &[
                (success_blk, QbeValue::Int(1)),
                (failure_blk, QbeValue::Int(0)),
            ],
        );
        (out, success)
    }

    fn ctpop64(&mut self, mut x: QbeValue) -> QbeValue {
        let m1 = QbeValue::Int(0x5555_5555_5555_5555u64 as i64);
        let m2 = QbeValue::Int(0x3333_3333_3333_3333u64 as i64);
        let m4 = QbeValue::Int(0x0F0F_0F0F_0F0F_0F0Fu64 as i64);
        let m8 = QbeValue::Int(0x0101_0101_0101_0101u64 as i64);
        let s1 = self
            .f
            .emit_bin("shr", QbeType::I64, x.clone(), QbeValue::Int(1));
        let s1 = self.f.emit_bin("and", QbeType::I64, s1, m1);
        x = self.f.emit_bin("sub", QbeType::I64, x, s1);
        let s2 = self
            .f
            .emit_bin("shr", QbeType::I64, x.clone(), QbeValue::Int(2));
        let s2 = self.f.emit_bin("and", QbeType::I64, s2, m2.clone());
        let x2 = self.f.emit_bin("and", QbeType::I64, x, m2);
        x = self.f.emit_bin("add", QbeType::I64, x2, s2);
        let s4 = self
            .f
            .emit_bin("shr", QbeType::I64, x.clone(), QbeValue::Int(4));
        let s4 = self.f.emit_bin("add", QbeType::I64, x, s4);
        x = self.f.emit_bin("and", QbeType::I64, s4, m4);
        let x8 = self.f.emit_bin("mul", QbeType::I64, x, m8);
        self.f.emit_bin("shr", QbeType::I64, x8, QbeValue::Int(56))
    }

    fn simd_info(&mut self, ty: Ty<'tcx>) -> Option<(QbeType, u64, u64, bool)> {
        let layout = self.layout_of(ty);
        match layout.backend_repr {
            rustc_abi::BackendRepr::SimdVector { element, count } => {
                let qbe_ty = common::scalar_to_qbe_type(self.tcx, element);
                let size = qbe_ty.size().unwrap_or(8);
                let signed = match element.primitive() {
                    rustc_abi::Primitive::Int(_, signed) => signed,
                    rustc_abi::Primitive::Float(_) => true,
                    rustc_abi::Primitive::Pointer(_) => false,
                };
                Some((qbe_ty, size, count.as_u64(), signed))
            }
            _ => None,
        }
    }

    fn const_operand_addr(&mut self, op: &Operand<'tcx>) -> QbeValue {
        match op {
            Operand::Copy(place) | Operand::Move(place) => self.place_addr(*place).0,
            Operand::Constant(c) => {
                let ty = self.operand_ty(op);
                let layout = self.layout_of(ty);
                let typing_env = ty::TypingEnv::fully_monomorphized();
                let konst = self.monomorphize(c.const_);
                let cv = konst
                    .eval(self.tcx, typing_env, c.span)
                    .unwrap_or_else(|err| {
                        self.tcx.sess.dcx().span_fatal(
                            c.span,
                            format!("qbe-mbt: constant evaluation failed: {err:?}"),
                        )
                    });
                match cv {
                    ConstValue::Indirect { alloc_id, offset } => {
                        let base = QbeValue::Global(self.consts.add_alloc(alloc_id));
                        if offset.bytes() == 0 {
                            base
                        } else {
                            self.f.emit_bin(
                                "add",
                                QbeType::Ptr,
                                base,
                                QbeValue::Int(offset.bytes() as i64),
                            )
                        }
                    }
                    _ => {
                        let tmp = self
                            .f
                            .emit_alloc(layout.size.bytes().max(1), layout.align.bytes().max(1));
                        if let Some((a, b, off)) = common::layout_scalar_pair(layout) {
                            let a_ty = common::scalar_to_qbe_type(self.tcx, a);
                            let b_ty = common::scalar_to_qbe_type(self.tcx, b);
                            let (va, vb) = self.operand_pair(op, a_ty, b_ty, off);
                            self.store_typed(tmp.clone(), a_ty, va);
                            let addr_b = self.add_off(tmp.clone(), off.bytes());
                            self.store_typed(addr_b, b_ty, vb);
                        } else if common::layout_scalar(layout).is_some() {
                            let v = self.const_value(cv, ty);
                            self.store_typed(tmp.clone(), self.qbe_type_of(ty), v);
                        } else {
                            self.fatal("qbe-mbt: unsupported SIMD constant form");
                        }
                        tmp
                    }
                }
            }
            _ => self.fatal("qbe-mbt: SIMD operand is RuntimeChecks"),
        }
    }

    fn simd_load_lane(&mut self, addr: QbeValue, elem: QbeType, i: u64) -> QbeValue {
        let size = elem.size().unwrap_or(8);
        let lane_addr = self.add_off(addr, i * size);
        self.f.emit_un(self.load_op(elem, true), elem, lane_addr)
    }

    fn simd_store_lane(&mut self, addr: QbeValue, elem: QbeType, i: u64, value: QbeValue) {
        let size = elem.size().unwrap_or(8);
        let lane_addr = self.add_off(addr, i * size);
        self.store_typed(lane_addr, elem, value);
    }

    fn subword_atomic(
        &mut self,
        name: &str,
        ptr: QbeValue,
        args: &[Operand<'tcx>],
        destination: Place<'tcx>,
        qbe_ty: QbeType,
    ) {
        let suffix = if qbe_ty == QbeType::I8 { "b" } else { "h" };
        let ldar = format!("ldar{suffix} %w0, [%x1]");
        let stlr = format!("stlr{suffix} %w0, [%x1]");
        let swpal = format!("swpal{suffix} %w1, %w0, [%x2]");
        let ldadd = format!("ldaddal{suffix} %w1, %w0, [%x2]");
        let ldclr = format!("ldclral{suffix} %w1, %w0, [%x2]");
        let ldset = format!("ldsetal{suffix} %w1, %w0, [%x2]");
        let ldeor = format!("ldeoral{suffix} %w1, %w0, [%x2]");
        let ldsmax = format!("ldsmaxal{suffix} %w1, %w0, [%x2]");
        let ldsmin = format!("ldsminal{suffix} %w1, %w0, [%x2]");
        let ldumax = format!("ldumaxal{suffix} %w1, %w0, [%x2]");
        let ldumin = format!("lduminal{suffix} %w1, %w0, [%x2]");
        let cast_to =
            |this: &mut Self, v: QbeValue| cast::int_to_int(this.f, v, QbeType::I32, qbe_ty, false);
        match name {
            "atomic_load" => {
                let v = self
                    .f
                    .emit_un(&format!("atomicload{suffix}"), QbeType::I32, ptr);
                let v = cast_to(self, v);
                self.write_place(destination, v);
            }
            "atomic_store" => {
                let v = self.operand_scalar(&args[1]);
                let v = cast::int_to_int(self.f, v, qbe_ty, QbeType::I32, false);
                self.f.emit_void(&format!("atomicstore{suffix}"), v, ptr);
            }
            "atomic_fence" => self.atomic_barrier(),
            "atomic_xchg" => {
                let rhs = self.operand_scalar(&args[1]);
                let rhs = cast::int_to_int(self.f, rhs, qbe_ty, QbeType::I32, false);
                let old = self
                    .f
                    .emit_asm(Some(QbeType::I32), &swpal, &[rhs, ptr])
                    .unwrap();
                let old = cast_to(self, old);
                self.write_place(destination, old);
            }
            "atomic_cxchg" | "atomic_cxchgweak" => {
                let expected = self.operand_scalar(&args[1]);
                let new = self.operand_scalar(&args[2]);
                let expected = cast::int_to_int(self.f, expected, qbe_ty, QbeType::I32, false);
                let new = cast::int_to_int(self.f, new, qbe_ty, QbeType::I32, false);
                let text = format!("casal{suffix} %w0, %w2, [%x1]");
                let expected_success = expected.clone();
                let old = self.f.emit_un("copy", QbeType::I32, expected);
                self.f.emit_asm_into(old.clone(), &text, &[ptr, new]);
                let success = self
                    .f
                    .emit_bin("ceqw", QbeType::I32, old.clone(), expected_success);
                let old_ty = cast_to(self, old);
                let dest_layout = self.layout_of(self.place_ty(destination));
                let (dest_addr, _) = self.place_addr(destination);
                let off0 = dest_layout.fields.offset(0).bytes();
                let off1 = dest_layout.fields.offset(1).bytes();
                let a0 = self.add_off(dest_addr.clone(), off0);
                let a1 = self.add_off(dest_addr, off1);
                self.store_typed(a0, qbe_ty, old_ty);
                self.store_typed(a1, QbeType::I8, success);
            }
            n if n.starts_with("atomic_") => {
                let rhs = self.operand_scalar(&args[1]);
                let rhs = cast::int_to_int(self.f, rhs, qbe_ty, QbeType::I32, false);
                let sub = match n {
                    "atomic_add" | "atomic_xadd" => "add",
                    "atomic_sub" | "atomic_xsub" => "sub",
                    "atomic_and" | "atomic_andn" => "and",
                    "atomic_or" => "or",
                    "atomic_xor" => "xor",
                    other => self.fatal(format!("qbe-mbt: {other} on 8/16-bit atomics")),
                };
                let old = self.f.emit_atomic_rmw(
                    &format!("atomicrmw{suffix}"),
                    sub,
                    QbeType::I32,
                    ptr,
                    rhs,
                );
                let old = cast_to(self, old);
                self.write_place(destination, old);
            }
            _ => self.fatal(format!("qbe-mbt: unsupported subword atomic {name}")),
        }
    }

    fn codegen_intrinsic(
        &mut self,
        name: &str,
        args: &[Operand<'tcx>],
        destination: Place<'tcx>,
        target: Option<BasicBlock>,
        span: Span,
    ) {
        let mut write = |this: &mut Self, value: QbeValue| {
            this.write_place(destination, value);
        };
        match name {
            "catch_unwind" => {
                // Lowered to the std-provided __rust_try shim:
                //   __rust_try(try_fn, data, catch_fn) -> u8
                let try_fn = self.operand_scalar(&args[0]);
                let data = self.operand_scalar(&args[1]);
                let catch_fn = self.operand_scalar(&args[2]);
                let ret_ty = self.qbe_type_of(self.place_ty(destination));
                let r = self.f.emit_call(
                    "__rust_try",
                    Some(ret_ty),
                    &[
                        (QbeType::Ptr, try_fn),
                        (QbeType::Ptr, data),
                        (QbeType::Ptr, catch_fn),
                    ],
                );
                if let Some(r) = r {
                    write(self, r);
                }
            }
            "caller_location" => {
                // The implicit #[track_caller] argument holds a &Location.
                if let Some(loc) = self.caller_location.clone() {
                    write(self, loc);
                } else {
                    self.fatal("qbe-mbt: caller_location outside a #[track_caller] fn");
                }
            }
            "size_of_val" | "min_align_of_val" | "align_of_val" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: {name} on non-pointer type {other:?}")),
                };
                let layout = self.layout_of(pointee);
                let is_size = name == "size_of_val";
                let value = if !is_size {
                    // Alignment does not depend on the value's length.
                    QbeValue::Int(layout.align.bytes() as i64)
                } else if layout.is_sized() {
                    QbeValue::Int(layout.size.bytes() as i64)
                } else {
                    let meta = self.operand_metadata(&args[0]);
                    match pointee.kind() {
                        ty::Str => meta,
                        ty::Slice(elem) => {
                            let elem_layout = self.layout_of(*elem);
                            self.f.emit_bin(
                                "mul",
                                QbeType::I64,
                                meta,
                                QbeValue::Int(elem_layout.size.bytes() as i64),
                            )
                        }
                        ty::Dynamic(..) => {
                            let addr = self.add_off(meta, 8);
                            self.load_typed(addr, QbeType::I64)
                        }
                        _ => {
                            let tail = self.tcx.struct_tail_for_codegen(
                                pointee,
                                ty::TypingEnv::fully_monomorphized(),
                            );
                            match tail.kind() {
                                ty::Slice(elem) => {
                                    let elem_layout = self.layout_of(*elem);
                                    let off =
                                        layout.fields.offset(layout.fields.count() - 1).bytes();
                                    let len = self.f.emit_bin(
                                        "mul",
                                        QbeType::I64,
                                        meta,
                                        QbeValue::Int(elem_layout.size.bytes() as i64),
                                    );
                                    self.f.emit_bin(
                                        "add",
                                        QbeType::I64,
                                        QbeValue::Int(off as i64),
                                        len,
                                    )
                                }
                                ty::Str => {
                                    // A str tail is one byte per unit of metadata.
                                    let off =
                                        layout.fields.offset(layout.fields.count() - 1).bytes();
                                    self.f.emit_bin(
                                        "add",
                                        QbeType::I64,
                                        QbeValue::Int(off as i64),
                                        meta,
                                    )
                                }
                                ty::Dynamic(..) => {
                                    let addr = self.add_off(meta, 8);
                                    self.load_typed(addr, QbeType::I64)
                                }
                                other => self
                                    .fatal(format!("qbe-mbt: {name} on unsized pointee {other:?}")),
                            }
                        }
                    }
                };
                write(self, value);
            }
            "vtable_size" | "vtable_align" => {
                let vtable = self.operand_scalar(&args[0]);
                let off = if name == "vtable_size" { 8 } else { 16 };
                let addr = self.add_off(vtable, off);
                let value = self.load_typed(addr, QbeType::I64);
                write(self, value);
            }
            "ptr_metadata" => {
                let meta = self.operand_metadata(&args[0]);
                write(self, meta);
            }
            "aggregate_raw_ptr" => {
                let data = self.operand_scalar(&args[0]);
                let dest_ty = self.place_ty(destination);
                let layout = self.layout_of(dest_ty);
                if layout.size.bytes() <= 8 {
                    write(self, data);
                } else {
                    let meta = self.operand_scalar(&args[1]);
                    let (addr, _) = self.place_addr(destination);
                    self.store_typed(addr.clone(), QbeType::Ptr, data);
                    let hi = self.add_off(addr, 8);
                    self.store_typed(hi, QbeType::Ptr, meta);
                }
            }
            "unchecked_funnel_shl" | "unchecked_funnel_shr" | "funnel_shl" | "funnel_shr" => {
                let ty = self.operand_ty(&args[0]);
                if self.is_i128_ty(ty) {
                    self.fatal("qbe-mbt: 128-bit funnel shifts are not implemented yet (M4)");
                }
                let width = self.layout_of(ty).size.bytes() * 8;
                let qbe_ty = self.qbe_type_of(ty);
                let wide = matches!(qbe_ty, QbeType::I64 | QbeType::Ptr);
                let a = self.operand_scalar(&args[0]);
                let b = self.operand_scalar(&args[1]);
                let a = if wide {
                    cast::canon_to_l(self.f, a, qbe_ty, false)
                } else {
                    cast::canon_to_w(self.f, a, qbe_ty, false)
                };
                let b = if wide {
                    cast::canon_to_l(self.f, b, qbe_ty, false)
                } else {
                    cast::canon_to_w(self.f, b, qbe_ty, false)
                };
                let s = self.operand_scalar(&args[2]);
                let s_ty = self.qbe_type_of(self.operand_ty(&args[2]));
                let s = if wide {
                    if s_ty == QbeType::I64 || s_ty == QbeType::Ptr {
                        s
                    } else {
                        cast::canon_to_l(self.f, s, s_ty, false)
                    }
                } else {
                    cast::truncate_int(self.f, s, s_ty, QbeType::I32)
                };
                let left = name.ends_with("shl");
                let v = self.codegen_funnel_shift(a, b, s, qbe_ty, width, left);
                write(self, v);
            }
            n if matches!(
                n,
                "fabs"
                    | "sqrt"
                    | "floor"
                    | "ceil"
                    | "trunc"
                    | "round"
                    | "rint"
                    | "nearbyint"
                    | "roundeven"
                    | "sin"
                    | "cos"
                    | "tan"
                    | "exp"
                    | "exp2"
                    | "log"
                    | "log2"
                    | "log10"
                    | "fma"
                    | "copysign"
                    | "minnum"
                    | "maxnum"
                    | "pow"
                    | "powf"
                    | "powi"
                    | "fmod"
            ) =>
            {
                let ty = self.operand_ty(&args[0]);
                let qbe_ty = self.qbe_type_of(ty);
                let is_f32 = qbe_ty == QbeType::F32;
                let sym = match (name, is_f32) {
                    ("fabs", false) => "fabs",
                    ("fabs", true) => "fabsf",
                    ("sqrt", false) => "sqrt",
                    ("sqrt", true) => "sqrtf",
                    ("floor", false) => "floor",
                    ("floor", true) => "floorf",
                    ("ceil", false) => "ceil",
                    ("ceil", true) => "ceilf",
                    ("trunc", false) => "trunc",
                    ("trunc", true) => "truncf",
                    ("round", false) => "round",
                    ("round", true) => "roundf",
                    ("rint", false) => "rint",
                    ("rint", true) => "rintf",
                    ("nearbyint", false) => "nearbyint",
                    ("nearbyint", true) => "nearbyintf",
                    ("roundeven", false) => "rint",
                    ("roundeven", true) => "rintf",
                    ("sin", false) => "sin",
                    ("sin", true) => "sinf",
                    ("cos", false) => "cos",
                    ("cos", true) => "cosf",
                    ("tan", false) => "tan",
                    ("tan", true) => "tanf",
                    ("exp", false) => "exp",
                    ("exp", true) => "expf",
                    ("exp2", false) => "exp2",
                    ("exp2", true) => "exp2f",
                    ("log", false) => "log",
                    ("log", true) => "logf",
                    ("log2", false) => "log2",
                    ("log2", true) => "log2f",
                    ("log10", false) => "log10",
                    ("log10", true) => "log10f",
                    ("fma", false) => "fma",
                    ("fma", true) => "fmaf",
                    ("copysign", false) => "copysign",
                    ("copysign", true) => "copysignf",
                    ("minnum", false) => "fmin",
                    ("minnum", true) => "fminf",
                    ("maxnum", false) => "fmax",
                    ("maxnum", true) => "fmaxf",
                    ("pow", false) | ("powf", false) | ("powi", false) => "pow",
                    ("pow", true) | ("powf", true) | ("powi", true) => "powf",
                    ("fmod", false) => "fmod",
                    ("fmod", true) => "fmodf",
                    _ => self.fatal(format!("qbe-mbt: unsupported float intrinsic {name}")),
                };
                let mut call_args = Vec::new();
                let nargs = if name == "fma" {
                    3
                } else if name == "fabs"
                    || name == "sqrt"
                    || name == "floor"
                    || name == "ceil"
                    || name == "trunc"
                    || name == "round"
                    || name == "rint"
                    || name == "nearbyint"
                    || name == "roundeven"
                    || name == "sin"
                    || name == "cos"
                    || name == "tan"
                    || name == "exp"
                    || name == "exp2"
                    || name == "log"
                    || name == "log2"
                    || name == "log10"
                {
                    1
                } else {
                    2
                };
                for i in 0..nargs {
                    if name == "powi" && i == 1 {
                        let exp = self.operand_scalar(&args[1]);
                        let exp = cast::int_to_float(self.f, exp, QbeType::I32, qbe_ty, true);
                        call_args.push((qbe_ty, exp));
                    } else {
                        let v = self.operand_scalar(&args[i]);
                        call_args.push((qbe_ty, v));
                    }
                }
                let res = self.f.emit_call(sym, Some(qbe_ty), &call_args);
                write(self, res.unwrap_or(QbeValue::Int(0)));
            }
            n if n.starts_with("atomic_") => {
                if n == "atomic_fence" || n == "atomic_singlethreadfence" {
                    self.atomic_barrier();
                    match target {
                        Some(t) => {
                            let b = self.blocks[t.index()];
                            self.f.jmp(b);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    return;
                }
                // FIXME(qbe-mbt): QBE has no atomic instructions. 8/16-bit and
                // i128 operations use plain load/store/RMW sequences, so their
                // multi-threaded atomicity and ordering are not guaranteed yet.
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: {name} on {other:?}")),
                };
                if self.is_i128_ty(pointee) {
                    let ptr = self.operand_scalar(&args[0]);
                    self.atomic_spin_lock();
                    match name {
                        "atomic_load" => {
                            let (lo, hi) = self.load_i128(ptr);
                            let (dest_addr, _) = self.place_addr(destination);
                            self.store_i128(dest_addr, lo, hi);
                        }
                        "atomic_store" => {
                            let src = self.operand_i128(&args[1]);
                            let (lo, hi) = self.load_i128(src);
                            self.store_i128(ptr, lo, hi);
                        }
                        "atomic_xchg" => {
                            let (lo, hi) = self.load_i128(ptr.clone());
                            let src = self.operand_i128(&args[1]);
                            let (new_lo, new_hi) = self.load_i128(src);
                            self.store_i128(ptr, new_lo, new_hi);
                            let (dest_addr, _) = self.place_addr(destination);
                            self.store_i128(dest_addr, lo, hi);
                        }
                        "atomic_cxchg" | "atomic_cxchgweak" => {
                            let (old_lo, old_hi) = self.load_i128(ptr.clone());
                            let cmp_addr = self.operand_i128(&args[1]);
                            let (cmp_lo, cmp_hi) = self.load_i128(cmp_addr);
                            let eq = self.i128_cmp_flag(
                                mir::BinOp::Eq,
                                old_lo.clone(),
                                old_hi.clone(),
                                cmp_lo,
                                cmp_hi,
                                false,
                            );
                            let store_blk = self.f.new_block();
                            let merge_blk = self.f.new_block();
                            self.f.jnz(eq.clone(), store_blk, merge_blk);
                            self.f.switch_to_block(store_blk);
                            let new_addr = self.operand_i128(&args[2]);
                            let (new_lo, new_hi) = self.load_i128(new_addr);
                            self.store_i128(ptr, new_lo, new_hi);
                            self.f.jmp(merge_blk);
                            self.f.switch_to_block(merge_blk);
                            let dest_layout = self.layout_of(self.place_ty(destination));
                            let (dest_addr, _) = self.place_addr(destination);
                            let off0 = dest_layout.fields.offset(0).bytes();
                            let off1 = dest_layout.fields.offset(1).bytes();
                            let addr0 = self.add_off(dest_addr.clone(), off0);
                            self.store_i128(addr0, old_lo, old_hi);
                            let addr1 = self.add_off(dest_addr, off1);
                            self.store_typed(addr1, QbeType::I8, eq);
                        }
                        "atomic_fence" => {}
                        n if n.starts_with("atomic_") => {
                            let rhs_addr = self.operand_i128(&args[1]);
                            let (rlo, rhi) = self.load_i128(rhs_addr);
                            let (olo, ohi) = self.load_i128(ptr.clone());
                            let olo_old = olo.clone();
                            let ohi_old = ohi.clone();
                            let (nlo, nhi) = match n {
                                "atomic_add" | "atomic_xadd" => {
                                    let lo = self.f.emit_bin("add", QbeType::I64, olo.clone(), rlo);
                                    let carry = self.f.emit_bin(
                                        "cultl",
                                        QbeType::I32,
                                        lo.clone(),
                                        olo.clone(),
                                    );
                                    let carry = cast::int_to_int(
                                        self.f,
                                        carry,
                                        QbeType::I32,
                                        QbeType::I64,
                                        false,
                                    );
                                    let hi = self.f.emit_bin("add", QbeType::I64, ohi, rhi);
                                    let hi = self.f.emit_bin("add", QbeType::I64, hi, carry);
                                    (lo, hi)
                                }
                                "atomic_sub" | "atomic_xsub" => {
                                    let rlo_copy = rlo.clone();
                                    let lo = self.f.emit_bin("sub", QbeType::I64, olo.clone(), rlo);
                                    let borrow =
                                        self.f.emit_bin("cultl", QbeType::I32, olo, rlo_copy);
                                    let borrow = cast::int_to_int(
                                        self.f,
                                        borrow,
                                        QbeType::I32,
                                        QbeType::I64,
                                        false,
                                    );
                                    let hi = self.f.emit_bin("sub", QbeType::I64, ohi, rhi);
                                    let hi = self.f.emit_bin("sub", QbeType::I64, hi, borrow);
                                    (lo, hi)
                                }
                                "atomic_and" => (
                                    self.f.emit_bin("and", QbeType::I64, olo, rlo),
                                    self.f.emit_bin("and", QbeType::I64, ohi, rhi),
                                ),
                                "atomic_or" => (
                                    self.f.emit_bin("or", QbeType::I64, olo, rlo),
                                    self.f.emit_bin("or", QbeType::I64, ohi, rhi),
                                ),
                                "atomic_xor" => (
                                    self.f.emit_bin("xor", QbeType::I64, olo, rlo),
                                    self.f.emit_bin("xor", QbeType::I64, ohi, rhi),
                                ),
                                other => self.fatal(format!(
                                    "qbe-mbt: {other} on i128 is not implemented yet (M4)"
                                )),
                            };
                            self.store_i128(ptr, nlo, nhi);
                            let (dest_addr, _) = self.place_addr(destination);
                            self.store_i128(dest_addr, olo_old, ohi_old);
                        }
                        other => self.fatal(format!(
                            "qbe-mbt: {other} on i128 is not implemented yet (M4)"
                        )),
                    }
                    self.atomic_spin_unlock();
                    match target {
                        Some(t) => {
                            let b = self.blocks[t.index()];
                            self.f.jmp(b);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    return;
                }
                let qbe_ty = self.qbe_type_of(pointee);
                let ptr = self.operand_scalar(&args[0]);
                if qbe_ty == QbeType::I32 || qbe_ty == QbeType::I64 || qbe_ty == QbeType::Ptr {
                    let signed = common::ty_is_signed(pointee);
                    match name {
                        "atomic_load" => {
                            let v = self.load_typed(ptr, qbe_ty);
                            self.atomic_barrier();
                            write(self, v);
                        }
                        "atomic_store" => {
                            self.atomic_barrier();
                            let v = self.operand_scalar(&args[1]);
                            self.store_typed(ptr, qbe_ty, v);
                        }
                        "atomic_fence" => self.atomic_barrier(),
                        "atomic_xchg" => {
                            let rhs = self.operand_scalar(&args[1]);
                            let old = self.atomic_rmw("atomic_xchg", ptr, rhs, qbe_ty, signed);
                            write(self, old);
                        }
                        "atomic_cxchg" | "atomic_cxchgweak" => {
                            let expected = self.operand_scalar(&args[1]);
                            let new = self.operand_scalar(&args[2]);
                            let (old, success) = self.atomic_cmpxchg(ptr, expected, new, qbe_ty);
                            let dest_layout = self.layout_of(self.place_ty(destination));
                            let (dest_addr, _) = self.place_addr(destination);
                            let off0 = dest_layout.fields.offset(0).bytes();
                            let off1 = dest_layout.fields.offset(1).bytes();
                            let addr0 = self.add_off(dest_addr.clone(), off0);
                            self.store_typed(addr0, qbe_ty, old);
                            let addr1 = self.add_off(dest_addr, off1);
                            self.store_typed(addr1, QbeType::I8, success);
                        }
                        n if n.starts_with("atomic_") => {
                            let rhs = self.operand_scalar(&args[1]);
                            let old = self.atomic_rmw(n, ptr, rhs, qbe_ty, signed);
                            write(self, old);
                        }
                        _ => {}
                    }
                    match target {
                        Some(t) => {
                            let b = self.blocks[t.index()];
                            self.f.jmp(b);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    return;
                }
                if qbe_ty == QbeType::I8 || qbe_ty == QbeType::I16 {
                    self.subword_atomic(name, ptr, args, destination, qbe_ty);
                    match target {
                        Some(t) => {
                            let b = self.blocks[t.index()];
                            self.f.jmp(b);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    return;
                }
                match name {
                    "atomic_load" => {
                        let v = self.load_typed(ptr, qbe_ty);
                        write(self, v);
                    }
                    "atomic_store" => {
                        let v = self.operand_scalar(&args[1]);
                        self.store_typed(ptr, qbe_ty, v);
                    }
                    "atomic_xchg" => {
                        let old = self.load_typed(ptr.clone(), qbe_ty);
                        let new = self.operand_scalar(&args[1]);
                        self.store_typed(ptr, qbe_ty, new);
                        write(self, old);
                    }
                    "atomic_cxchg" | "atomic_cxchgweak" => {
                        let old = self.load_typed(ptr.clone(), qbe_ty);
                        let cmp = self.operand_scalar(&args[1]);
                        let new = self.operand_scalar(&args[2]);
                        let eq = self.f.emit_bin(
                            if qbe_ty == QbeType::I64 || qbe_ty == QbeType::Ptr {
                                "ceql"
                            } else {
                                "ceqw"
                            },
                            QbeType::I32,
                            old.clone(),
                            cmp,
                        );
                        let store_blk = self.f.new_block();
                        let merge_blk = self.f.new_block();
                        self.f.jnz(eq.clone(), store_blk, merge_blk);
                        self.f.switch_to_block(store_blk);
                        self.store_typed(ptr.clone(), qbe_ty, new);
                        self.f.jmp(merge_blk);
                        self.f.switch_to_block(merge_blk);
                        let dest_layout = self.layout_of(self.place_ty(destination));
                        let off0 = dest_layout.fields.offset(0).bytes();
                        let off1 = dest_layout.fields.offset(1).bytes();
                        let (dest_addr, _) = self.place_addr(destination);
                        let addr0 = self.add_off(dest_addr.clone(), off0);
                        self.store_typed(addr0, qbe_ty, old);
                        let addr1 = self.add_off(dest_addr, off1);
                        self.store_typed(addr1, QbeType::I8, eq);
                    }
                    "atomic_fence" => {}
                    _ => {
                        let old = self.load_typed(ptr.clone(), qbe_ty);
                        let rhs = self.operand_scalar(&args[1]);
                        let new = match name {
                            "atomic_add" | "atomic_xadd" => {
                                self.f.emit_bin("add", qbe_ty, old.clone(), rhs)
                            }
                            "atomic_sub" | "atomic_xsub" => {
                                self.f.emit_bin("sub", qbe_ty, old.clone(), rhs)
                            }
                            "atomic_and" => self.f.emit_bin("and", qbe_ty, old.clone(), rhs),
                            "atomic_andn" => {
                                let not = self.f.emit_bin("xor", qbe_ty, rhs, QbeValue::Int(-1));
                                self.f.emit_bin("and", qbe_ty, old.clone(), not)
                            }
                            "atomic_or" => self.f.emit_bin("or", qbe_ty, old.clone(), rhs),
                            "atomic_xor" => self.f.emit_bin("xor", qbe_ty, old.clone(), rhs),
                            "atomic_nand" => {
                                let and = self.f.emit_bin("and", qbe_ty, old.clone(), rhs);
                                self.f.emit_bin("xor", qbe_ty, and, QbeValue::Int(-1))
                            }
                            "atomic_max" | "atomic_min" | "atomic_umax" | "atomic_umin" => {
                                let signed = name == "atomic_max" || name == "atomic_min";
                                let is_max = name.ends_with("max");
                                let cmp = match (signed, is_max) {
                                    (true, true) => "csgtl",
                                    (true, false) => "csltl",
                                    (false, true) => "cugtl",
                                    (false, false) => "cultl",
                                };
                                let cond =
                                    self.f.emit_bin(cmp, QbeType::I32, old.clone(), rhs.clone());
                                self.qbe_select(cond, rhs, old.clone(), qbe_ty)
                            }
                            other => {
                                self.fatal(format!("qbe-mbt: {other} is not implemented yet (M4)"))
                            }
                        };
                        self.store_typed(ptr, qbe_ty, new);
                        write(self, old);
                    }
                }
            }
            "ctpop" | "ctlz" | "cttz" | "ctlz_nonzero" | "cttz_nonzero" | "bswap" => {
                let ty = self.operand_ty(&args[0]);
                if self.is_i128_ty(ty) {
                    let src = self.operand_i128(&args[0]);
                    let (lo, hi) = self.load_i128(src);
                    let (dest_addr, _) = self.place_addr(destination);
                    match name {
                        "ctpop" => {
                            let lo = self.ctpop64(lo);
                            let hi = self.ctpop64(hi);
                            let sum = self.f.emit_bin("add", QbeType::I64, lo, hi);
                            self.store_i128(dest_addr, sum, QbeValue::Int(0));
                        }
                        n if n.starts_with("cttz") => {
                            let zero =
                                self.f
                                    .emit_bin("ceql", QbeType::I32, lo.clone(), QbeValue::Int(0));
                            let lo_c = self
                                .f
                                .emit_call("__ctzdi2", Some(QbeType::I32), &[(QbeType::I64, lo)])
                                .unwrap();
                            let hi_c = self
                                .f
                                .emit_call("__ctzdi2", Some(QbeType::I32), &[(QbeType::I64, hi)])
                                .unwrap();
                            let hi_c =
                                self.f
                                    .emit_bin("add", QbeType::I32, hi_c, QbeValue::Int(64));
                            let v = self.qbe_select(zero, hi_c, lo_c, QbeType::I32);
                            let v = cast::int_to_int(self.f, v, QbeType::I32, QbeType::I64, false);
                            self.store_i128(dest_addr, v, QbeValue::Int(0));
                        }
                        n if n.starts_with("ctlz") => {
                            let zero =
                                self.f
                                    .emit_bin("ceql", QbeType::I32, hi.clone(), QbeValue::Int(0));
                            let lo_c = self
                                .f
                                .emit_call("__clzdi2", Some(QbeType::I32), &[(QbeType::I64, lo)])
                                .unwrap();
                            let hi_c = self
                                .f
                                .emit_call("__clzdi2", Some(QbeType::I32), &[(QbeType::I64, hi)])
                                .unwrap();
                            let lo_c =
                                self.f
                                    .emit_bin("add", QbeType::I32, lo_c, QbeValue::Int(64));
                            let v = self.qbe_select(zero, lo_c, hi_c, QbeType::I32);
                            let v = cast::int_to_int(self.f, v, QbeType::I32, QbeType::I64, false);
                            self.store_i128(dest_addr, v, QbeValue::Int(0));
                        }
                        "bswap" => {
                            let lo = self
                                .f
                                .emit_call("__bswapdi2", Some(QbeType::I64), &[(QbeType::I64, lo)])
                                .unwrap();
                            let hi = self
                                .f
                                .emit_call("__bswapdi2", Some(QbeType::I64), &[(QbeType::I64, hi)])
                                .unwrap();
                            self.store_i128(dest_addr, hi, lo);
                        }
                        other => self.fatal(format!(
                            "qbe-mbt: 128-bit {other} is not implemented yet (M4)"
                        )),
                    }
                    match target {
                        Some(t) => {
                            let b = self.blocks[t.index()];
                            self.f.jmp(b);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    return;
                }
                let width = self.layout_of(ty).size.bytes() * 8;
                let qbe_ty = self.qbe_type_of(ty);
                let mut v = self.operand_scalar(&args[0]);
                if width <= 16 {
                    v = cast::canon_to_w(self.f, v, qbe_ty, false);
                } else if width == 32 {
                    v = cast::canon_to_w(self.f, v, qbe_ty, false);
                } else {
                    v = cast::canon_to_l(self.f, v, qbe_ty, false);
                }
                let (sym, arg_ty, ret_ty) = if name == "bswap" {
                    if width <= 16 {
                        // 16-bit byte swap, done with shifts.
                        let mask = QbeValue::Int(0xFF);
                        let lo = self
                            .f
                            .emit_bin("and", QbeType::I32, v.clone(), mask.clone());
                        let hi = self.f.emit_bin("shr", QbeType::I32, v, QbeValue::Int(8));
                        let lo = self.f.emit_bin("shl", QbeType::I32, lo, QbeValue::Int(8));
                        let swapped = self.f.emit_bin("or", QbeType::I32, lo, hi);
                        write(self, swapped);
                        match target {
                            Some(t) => {
                                let b = self.blocks[t.index()];
                                self.f.jmp(b);
                            }
                            None => self.f.emit_void0("hlt"),
                        }
                        return;
                    } else if width == 32 {
                        ("__bswapsi2", QbeType::I32, QbeType::I32)
                    } else {
                        ("__bswapdi2", QbeType::I64, QbeType::I64)
                    }
                } else if width <= 32 {
                    match name {
                        "ctpop" => ("__popcountsi2", QbeType::I32, QbeType::I32),
                        n if n.starts_with("ctlz") => ("__clzsi2", QbeType::I32, QbeType::I32),
                        _ => ("__ctzsi2", QbeType::I32, QbeType::I32),
                    }
                } else {
                    match name {
                        "ctpop" => ("__popcountdi2", QbeType::I64, QbeType::I32),
                        n if n.starts_with("ctlz") => ("__clzdi2", QbeType::I64, QbeType::I32),
                        _ => ("__ctzdi2", QbeType::I64, QbeType::I32),
                    }
                };
                if name == "ctpop" {
                    let v = if qbe_ty == QbeType::I64 || qbe_ty == QbeType::Ptr {
                        v
                    } else {
                        cast::canon_to_l(self.f, v, qbe_ty, false)
                    };
                    let pop = self.ctpop64(v);
                    let res = cast::int_to_int(self.f, pop, QbeType::I64, qbe_ty, false);
                    write(self, res);
                    match target {
                        Some(t) => {
                            let b = self.blocks[t.index()];
                            self.f.jmp(b);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    return;
                }
                let res = self.f.emit_call(sym, Some(ret_ty), &[(arg_ty, v)]);
                let mut res = res.unwrap_or(QbeValue::Int(0));
                if name.starts_with("ctlz") && width < 32 {
                    res = self.f.emit_bin(
                        "sub",
                        QbeType::I32,
                        res,
                        QbeValue::Int((32 - width) as i64),
                    );
                }
                let res = cast::int_to_int(self.f, res, ret_ty, qbe_ty, false);
                write(self, res);
            }
            "ptr_offset_from" | "ptr_offset_from_unsigned" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: {name} on {other:?}")),
                };
                let size = self.layout_of(pointee).size.bytes();
                let ptr = self.operand_scalar(&args[0]);
                let base = self.operand_scalar(&args[1]);
                let diff = self.f.emit_bin("sub", QbeType::I64, ptr, base);
                let v = if size == 1 {
                    diff
                } else {
                    self.f.emit_bin(
                        if name.ends_with("unsigned") {
                            "udiv"
                        } else {
                            "div"
                        },
                        QbeType::I64,
                        diff,
                        QbeValue::Int(size as i64),
                    )
                };
                write(self, v);
            }
            "ptr_mask" => {
                let ptr = self.operand_scalar(&args[0]);
                let mask = self.operand_scalar(&args[1]);
                let mask = cast::canon_to_l(
                    self.f,
                    mask,
                    self.qbe_type_of(self.operand_ty(&args[1])),
                    false,
                );
                let v = self.f.emit_bin("and", QbeType::Ptr, ptr, mask);
                write(self, v);
            }
            "arith_offset" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: arith_offset on {other:?}")),
                };
                let size = self.layout_of(pointee).size.bytes();
                let ptr = self.operand_scalar(&args[0]);
                let off = self.operand_scalar(&args[1]);
                let off = cast::canon_to_l(
                    self.f,
                    off,
                    self.qbe_type_of(self.operand_ty(&args[1])),
                    true,
                );
                let bytes = self
                    .f
                    .emit_bin("mul", QbeType::I64, off, QbeValue::Int(size as i64));
                let v = self.f.emit_bin("add", QbeType::Ptr, ptr, bytes);
                write(self, v);
            }
            "rotate_left" | "rotate_right" => {
                let ty = self.operand_ty(&args[0]);
                let left = name == "rotate_left";
                if self.is_i128_ty(ty) {
                    let src = self.operand_i128(&args[0]);
                    let (lo, hi) = self.load_i128(src);
                    let s = self.operand_scalar(&args[1]);
                    let s = cast::canon_to_l(
                        self.f,
                        s,
                        self.qbe_type_of(self.operand_ty(&args[1])),
                        false,
                    );
                    let s = self.f.emit_bin("and", QbeType::I64, s, QbeValue::Int(127));
                    let inv = self
                        .f
                        .emit_bin("sub", QbeType::I64, QbeValue::Int(128), s.clone());
                    let (a_lo, a_hi) =
                        self.i128_shift(lo.clone(), hi.clone(), s.clone(), left, false);
                    let (b_lo, b_hi) = self.i128_shift(lo, hi, inv, !left, false);
                    let out_lo = self.f.emit_bin("or", QbeType::I64, a_lo, b_lo);
                    let out_hi = self.f.emit_bin("or", QbeType::I64, a_hi, b_hi);
                    let (dest_addr, _) = self.place_addr(destination);
                    self.store_i128(dest_addr, out_lo, out_hi);
                } else {
                    let qbe_ty = self.qbe_type_of(ty);
                    let width = self.layout_of(ty).size.bytes() * 8;
                    let wide = matches!(qbe_ty, QbeType::I64 | QbeType::Ptr);
                    let a = self.operand_scalar(&args[0]);
                    let a = if wide {
                        cast::canon_to_l(self.f, a, qbe_ty, false)
                    } else {
                        cast::canon_to_w(self.f, a, qbe_ty, false)
                    };
                    let s = self.operand_scalar(&args[1]);
                    let s_ty = self.qbe_type_of(self.operand_ty(&args[1]));
                    let s = if wide {
                        if s_ty == QbeType::I64 || s_ty == QbeType::Ptr {
                            s
                        } else {
                            cast::canon_to_l(self.f, s, s_ty, false)
                        }
                    } else {
                        cast::truncate_int(self.f, s, s_ty, QbeType::I32)
                    };
                    let s = self.f.emit_bin(
                        "and",
                        if wide { QbeType::I64 } else { QbeType::I32 },
                        s,
                        QbeValue::Int((width - 1) as i64),
                    );
                    let v = self.codegen_funnel_shift(a.clone(), a, s, qbe_ty, width, left);
                    write(self, v);
                }
            }
            "carrying_mul_add" => {
                // `a * b + c + d` where all operands have the *same* integer width,
                // which may be anything from u8 to u128. The result is `(lo, hi)` of
                // the doubled-width sum. Reading the operands as i128 (16 bytes)
                // over-read the 8-byte u64 slots and stored 16 bytes per field, so
                // e.g. `u64::MAX.carrying_mul(u64::MAX, 0)` reported hi = 2^64-1
                // instead of 2^64-2. grisu's `Fp::mul` is built on this, which is why
                // printing large floats diverged.
                let op_ty = self.operand_ty(&args[0]);
                let op_qbe = self.qbe_type_of(op_ty);
                let load = |cx: &mut Self, op: &Operand<'tcx>| -> (QbeValue, QbeValue) {
                    if op_qbe == QbeType::I128 {
                        let addr = cx.operand_i128(op);
                        cx.load_i128(addr)
                    } else {
                        let v = cx.operand_scalar(op);
                        (cast::canon_to_l(cx.f, v, op_qbe, false), QbeValue::Int(0))
                    }
                };
                let (a_lo, a_hi) = load(self, &args[0]);
                let (b_lo, b_hi) = load(self, &args[1]);
                let (c_lo, c_hi) = load(self, &args[2]);
                let (d_lo, d_hi) = load(self, &args[3]);
                let mut p = self.i128_mul_limbs(a_lo, a_hi, b_lo, b_hi);
                self.limbs_add128(&mut p, c_lo, c_hi);
                self.limbs_add128(&mut p, d_lo, d_hi);
                let (low_lo, low_hi) = self.limbs_to_pair(&p, 0);
                let (high_lo, high_hi) = self.limbs_to_pair(&p, 4);
                let dest_ty = self.place_ty(destination);
                let dest_layout = self.layout_of(dest_ty);
                let (dest_addr, _) = self.place_addr(destination);
                let off0 = dest_layout.fields.offset(0).bytes();
                let off1 = dest_layout.fields.offset(1).bytes();
                // `carrying_mul_add` returns `(Self, Self)`, so both result fields
                // have the operand width.
                let f0 = op_qbe;
                let f1 = op_qbe;
                let addr0 = self.add_off(dest_addr.clone(), off0);
                let addr1 = self.add_off(dest_addr, off1);
                if f0 == QbeType::I128 {
                    self.store_i128(addr0, low_lo, low_hi);
                    self.store_i128(addr1, high_lo, high_hi);
                } else {
                    // Narrower than 128 bits: the doubled-width result lives in the
                    // first 128-bit chunk, so the high half is either its upper word
                    // (64-bit operands) or a shift of its lower word.
                    let bits = f0.size().unwrap_or(8) * 8;
                    let hi_val = if bits >= 64 {
                        low_hi
                    } else {
                        self.f.emit_bin(
                            "shr",
                            QbeType::I64,
                            low_lo.clone(),
                            QbeValue::Int(bits as i64),
                        )
                    };
                    self.store_typed(addr0, f0, low_lo);
                    self.store_typed(addr1, f1, hi_val);
                }
            }
            "simd_reduce_all" | "simd_reduce_any" => {
                let (elem, _size, count, _signed) = self
                    .simd_info(self.operand_ty(&args[0]))
                    .unwrap_or_else(|| self.fatal("qbe-mbt: SIMD reduce on non-SIMD"));
                let addr = self.const_operand_addr(&args[0]);
                let is_all = name == "simd_reduce_all";
                let mut acc = if is_all {
                    QbeValue::Int(1)
                } else {
                    QbeValue::Int(0)
                };
                for i in 0..count {
                    let lane = self.simd_load_lane(addr.clone(), elem, i);
                    let nz = self
                        .f
                        .emit_bin("cnew", QbeType::I32, lane, QbeValue::Int(0));
                    acc = self
                        .f
                        .emit_bin(if is_all { "and" } else { "or" }, QbeType::I32, acc, nz);
                }
                write(self, acc);
            }
            n if n.starts_with("simd_reduce_add")
                || n.starts_with("simd_reduce_mul")
                || n.starts_with("simd_reduce_and")
                || n.starts_with("simd_reduce_or")
                || n.starts_with("simd_reduce_xor")
                || n.starts_with("simd_reduce_min")
                || n.starts_with("simd_reduce_max") =>
            {
                let vec_ty = self.operand_ty(&args[0]);
                let (elem, _size, count, signed) = self
                    .simd_info(vec_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: SIMD reduce on non-SIMD"));
                let addr = self.const_operand_addr(&args[0]);
                let mut acc = self.simd_load_lane(addr.clone(), elem, 0);
                for i in 1..count {
                    let lane = self.simd_load_lane(addr.clone(), elem, i);
                    acc = if n.contains("min") || n.contains("max") {
                        let wide = elem == QbeType::I64;
                        let is_max = n.contains("max");
                        let cmp = match (signed, is_max, wide) {
                            (true, true, true) => "csgtl",
                            (true, false, true) => "csltl",
                            (false, true, true) => "cugtl",
                            (false, false, true) => "cultl",
                            (true, true, false) => "csgtw",
                            (true, false, false) => "csltw",
                            (false, true, false) => "cugtw",
                            (false, false, false) => "cultw",
                        };
                        let cond = self
                            .f
                            .emit_bin(cmp, QbeType::I32, acc.clone(), lane.clone());
                        self.qbe_select(cond, acc, lane, elem)
                    } else {
                        let op = if n.contains("add") {
                            "add"
                        } else if n.contains("mul") {
                            "mul"
                        } else if n.contains("and") {
                            "and"
                        } else if n.contains("or") {
                            "or"
                        } else {
                            "xor"
                        };
                        self.f.emit_bin(op, elem, acc, lane)
                    };
                }
                write(self, acc);
            }
            "simd_shuffle" => {
                let (elem, size, count_a, _signed) = self
                    .simd_info(self.operand_ty(&args[0]))
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_shuffle on non-SIMD"));
                let dest_ty = self.place_ty(destination);
                let (_relem, _rsize, count, _rsigned) = self
                    .simd_info(dest_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_shuffle result is not SIMD"));
                let a_addr = self.const_operand_addr(&args[0]);
                let b_addr = self.const_operand_addr(&args[1]);
                let idx_addr = self.const_operand_addr(&args[2]);
                let dst = self.place_addr(destination).0;
                for j in 0..count {
                    let idx_lane = self.add_off(idx_addr.clone(), j * 4);
                    let idx = self.load_typed(idx_lane, QbeType::I32);
                    let idx = cast::canon_to_l(self.f, idx, QbeType::I32, false);
                    let idx_w = cast::truncate_int(self.f, idx.clone(), QbeType::I64, QbeType::I32);
                    let cond = self.f.emit_bin(
                        "cultw",
                        QbeType::I32,
                        idx_w,
                        QbeValue::Int(count_a as i64),
                    );
                    let off_a = self.f.emit_bin(
                        "mul",
                        QbeType::I64,
                        idx.clone(),
                        QbeValue::Int(size as i64),
                    );
                    let addr_a = self.f.emit_bin("add", QbeType::Ptr, a_addr.clone(), off_a);
                    let idx_b =
                        self.f
                            .emit_bin("sub", QbeType::I64, idx, QbeValue::Int(count_a as i64));
                    let off_b =
                        self.f
                            .emit_bin("mul", QbeType::I64, idx_b, QbeValue::Int(size as i64));
                    let addr_b = self.f.emit_bin("add", QbeType::Ptr, b_addr.clone(), off_b);
                    let addr = self.qbe_select(cond, addr_a, addr_b, QbeType::Ptr);
                    let v = self.f.emit_un(self.load_op(elem, true), elem, addr);
                    self.simd_store_lane(dst.clone(), elem, j, v);
                }
            }
            "simd_cast" | "simd_as" => {
                let (se, ss, sc, ssig) = self
                    .simd_info(self.operand_ty(&args[0]))
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_cast from non-SIMD"));
                let dest_ty = self.place_ty(destination);
                let (de, ds, dc, dsig) = self
                    .simd_info(dest_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_cast to non-SIMD"));
                let src = self.const_operand_addr(&args[0]);
                let dst = self.place_addr(destination).0;
                if sc == dc {
                    for i in 0..dc {
                        let v = self.simd_load_lane(src.clone(), se, i);
                        let v = if se.is_float() && de.is_float() {
                            cast::float_to_float(self.f, v, se, de)
                        } else if se.is_float() {
                            cast::float_to_int(self.f, v, se, de, dsig)
                        } else if de.is_float() {
                            cast::int_to_float(self.f, v, se, de, ssig)
                        } else {
                            cast::int_to_int(self.f, v, se, de, ssig)
                        };
                        self.simd_store_lane(dst.clone(), de, i, v);
                    }
                } else if ss * sc == ds * dc {
                    // Lane-count change with the same total size is a bitcast.
                    self.copy_place(dst, src, ss * sc);
                } else {
                    self.fatal("qbe-mbt: simd_cast with different total sizes");
                }
            }
            "simd_bitmask" => {
                let ty = self.operand_ty(&args[0]);
                let (elem, _size, count, _signed) = self
                    .simd_info(ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_bitmask on non-SIMD"));
                if count > 64 || elem.is_float() {
                    self.fatal("qbe-mbt: unsupported simd_bitmask shape");
                }
                let addr = self.const_operand_addr(&args[0]);
                let mut bits = QbeValue::Int(0);
                for i in 0..count {
                    let lane = self.simd_load_lane(addr.clone(), elem, i);
                    let neg = self
                        .f
                        .emit_bin("csltw", QbeType::I32, lane, QbeValue::Int(0));
                    let bit = self.bool_l(neg);
                    let shifted =
                        self.f
                            .emit_bin("shl", QbeType::I64, bit, QbeValue::Int(i as i64));
                    bits = self.f.emit_bin("or", QbeType::I64, bits, shifted);
                }
                let dest_ty = self.place_ty(destination);
                let dest_qbe = self.qbe_type_of(dest_ty);
                let value = cast::int_to_int(self.f, bits, QbeType::I64, dest_qbe, false);
                write(self, value);
            }
            "simd_splat" => {
                let dest_ty = self.place_ty(destination);
                let (elem, _size, count, _signed) = self
                    .simd_info(dest_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_splat to non-SIMD"));
                let value = self.operand_scalar(&args[0]);
                let dst = self.place_addr(destination).0;
                for i in 0..count {
                    self.simd_store_lane(dst.clone(), elem, i, value.clone());
                }
            }
            "simd_extract" => {
                let vec_ty = self.operand_ty(&args[0]);
                let (elem, size, _count, _signed) = self
                    .simd_info(vec_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_extract on non-SIMD"));
                let addr = self.const_operand_addr(&args[0]);
                let idx = self.operand_scalar(&args[1]);
                let idx = cast::canon_to_l(
                    self.f,
                    idx,
                    self.qbe_type_of(self.operand_ty(&args[1])),
                    false,
                );
                let off = self
                    .f
                    .emit_bin("mul", QbeType::I64, idx, QbeValue::Int(size as i64));
                let lane_addr = self.f.emit_bin("add", QbeType::Ptr, addr, off);
                let value = self.f.emit_un(self.load_op(elem, true), elem, lane_addr);
                let dest_ty = self.place_ty(destination);
                let value = cast::int_to_int(self.f, value, elem, self.qbe_type_of(dest_ty), false);
                write(self, value);
            }
            "simd_insert" => {
                let (elem, size, _count, _signed) = self
                    .simd_info(self.operand_ty(&args[0]))
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_insert on non-SIMD"));
                let src = self.const_operand_addr(&args[0]);
                let dst = self.place_addr(destination).0;
                let vec_size = self.layout_of(self.operand_ty(&args[0])).size.bytes();
                self.copy_place(dst.clone(), src, vec_size);
                let idx = self.operand_scalar(&args[1]);
                let idx = cast::canon_to_l(
                    self.f,
                    idx,
                    self.qbe_type_of(self.operand_ty(&args[1])),
                    false,
                );
                let off = self
                    .f
                    .emit_bin("mul", QbeType::I64, idx, QbeValue::Int(size as i64));
                let lane_addr = self.f.emit_bin("add", QbeType::Ptr, dst, off);
                let value = self.operand_scalar(&args[2]);
                self.store_typed(lane_addr, elem, value);
            }
            n if n.starts_with("simd_add")
                || n.starts_with("simd_sub")
                || n.starts_with("simd_mul")
                || n.starts_with("simd_div")
                || n.starts_with("simd_rem")
                || n.starts_with("simd_and")
                || n.starts_with("simd_or")
                || n.starts_with("simd_xor")
                || n.starts_with("simd_shl")
                || n.starts_with("simd_shr") =>
            {
                let vec_ty = self.operand_ty(&args[0]);
                let (elem, _size, count, _signed) = self
                    .simd_info(vec_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: SIMD binop on non-SIMD"));
                let a_addr = self.const_operand_addr(&args[0]);
                let b_addr = self.const_operand_addr(&args[1]);
                let dst = self.place_addr(destination).0;
                let op = match n.trim_start_matches("simd_") {
                    "add" => "add",
                    "sub" => "sub",
                    "mul" => "mul",
                    "div" => "div",
                    "rem" => "rem",
                    "and" => "and",
                    "or" => "or",
                    "xor" => "xor",
                    "shl" => "shl",
                    "shr" => "shr",
                    other => self.fatal(format!("qbe-mbt: unsupported SIMD op {other}")),
                };
                for i in 0..count {
                    let a = self.simd_load_lane(a_addr.clone(), elem, i);
                    let b = self.simd_load_lane(b_addr.clone(), elem, i);
                    let v = self.f.emit_bin(op, elem, a, b);
                    self.simd_store_lane(dst.clone(), elem, i, v);
                }
            }
            n if (n.starts_with("simd_eq")
                || n.starts_with("simd_ne")
                || n.starts_with("simd_lt")
                || n.starts_with("simd_le")
                || n.starts_with("simd_gt")
                || n.starts_with("simd_ge"))
                // "simd_neg" also starts with "simd_ne"; keep it out of the
                // binary compare path (it is handled as a unary op below).
                && n != "simd_neg" =>
            {
                let vec_ty = self.operand_ty(&args[0]);
                let (elem, esize, count, signed) = self
                    .simd_info(vec_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: SIMD compare on non-SIMD"));
                let delem = if esize == 8 {
                    QbeType::I64
                } else {
                    QbeType::I32
                };
                let a_addr = self.const_operand_addr(&args[0]);
                let b_addr = self.const_operand_addr(&args[1]);
                let dst = self.place_addr(destination).0;
                let op = if elem.is_float() {
                    let fwide = elem == QbeType::F64;
                    let (eq, ne, lt, le, gt, ge) = if fwide {
                        ("ceqd", "cned", "cltd", "cled", "cgtd", "cged")
                    } else {
                        ("ceqs", "cnes", "clts", "cles", "cgts", "cges")
                    };
                    match n.trim_start_matches("simd_") {
                        "eq" => eq,
                        "ne" => ne,
                        "lt" => lt,
                        "le" => le,
                        "gt" => gt,
                        "ge" => ge,
                        other => {
                            self.fatal(format!("qbe-mbt: unsupported SIMD float compare {other}"))
                        }
                    }
                } else {
                    let wide = elem == QbeType::I64;
                    let (eq, ne, lt, le, gt, ge) = match (wide, signed) {
                        (true, true) => ("ceql", "cnel", "csltl", "cslel", "csgtl", "csgel"),
                        (true, false) => ("ceql", "cnel", "cultl", "culel", "cugtl", "cugel"),
                        (false, true) => ("ceqw", "cnew", "csltw", "cslew", "csgtw", "csgew"),
                        (false, false) => ("ceqw", "cnew", "cultw", "culew", "cugtw", "cugew"),
                    };
                    match n.trim_start_matches("simd_") {
                        "eq" => eq,
                        "ne" => ne,
                        "lt" => lt,
                        "le" => le,
                        "gt" => gt,
                        "ge" => ge,
                        other => self.fatal(format!("qbe-mbt: unsupported SIMD compare {other}")),
                    }
                };
                // The result is a mask vector: its lanes are as wide as the
                // *compared* elements (Mask<i8, 8> has one byte per lane), so the
                // mask has to be stored with the destination's lane type. Using
                // the 32/64-bit value type here wrote four bytes per lane and
                // stepped the lane address by four, which overflowed the
                // destination and made every comparison look like a broadcast of
                // lane 0 (hashbrown's mixed control bytes tripped over it).
                let dst_ty = self.place_ty(destination);
                let (dlane, dcount) = match self.simd_info(dst_ty) {
                    Some((t, _sz, n, _)) => (t, n),
                    None => (delem, count),
                };
                for i in 0..count.min(dcount) {
                    let a = self.simd_load_lane(a_addr.clone(), elem, i);
                    let b = self.simd_load_lane(b_addr.clone(), elem, i);
                    let c = self.f.emit_bin(op, QbeType::I32, a, b);
                    // The mask lane is all-ones (true) / 0 (false); storing it as
                    // the destination lane type keeps the sign bit Mask::to_bitmask
                    // reads.
                    let v = if delem == QbeType::I64 {
                        let c64 = self.f.emit_un("extuw", QbeType::I64, c);
                        self.f.emit_bin("sub", QbeType::I64, QbeValue::Int(0), c64)
                    } else {
                        self.f.emit_bin("sub", QbeType::I32, QbeValue::Int(0), c)
                    };
                    self.simd_store_lane(dst.clone(), dlane, i, v);
                }
            }
            "simd_select" => {
                let vec_ty = self.operand_ty(&args[1]);
                let (elem, _size, count, _signed) = self
                    .simd_info(vec_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: simd_select on non-SIMD"));
                let mask_addr = self.const_operand_addr(&args[0]);
                let a_addr = self.const_operand_addr(&args[1]);
                let b_addr = self.const_operand_addr(&args[2]);
                let dst = self.place_addr(destination).0;
                for i in 0..count {
                    let m = self.simd_load_lane(mask_addr.clone(), elem, i);
                    let cond = self.f.emit_bin("cnew", QbeType::I32, m, QbeValue::Int(0));
                    let a = self.simd_load_lane(a_addr.clone(), elem, i);
                    let b = self.simd_load_lane(b_addr.clone(), elem, i);
                    let v = self.qbe_select(cond, a, b, elem);
                    self.simd_store_lane(dst.clone(), elem, i, v);
                }
            }
            n if n == "simd_neg" || n == "simd_fabs" => {
                let vec_ty = self.operand_ty(&args[0]);
                let (elem, size, count, _signed) = self
                    .simd_info(vec_ty)
                    .unwrap_or_else(|| self.fatal("qbe-mbt: SIMD unary on non-SIMD"));
                let is_neg = n == "simd_neg";
                if !elem.is_float() && !is_neg {
                    self.fatal("qbe-mbt: integer simd fabs/abs is not lowered yet");
                }
                let a_addr = self.const_operand_addr(&args[0]);
                let dst = self.place_addr(destination).0;
                for i in 0..count {
                    if elem.is_float() {
                        // Negate/abs via the raw-bit view (QBE has no float neg).
                        let it = if size == 4 {
                            QbeType::I32
                        } else {
                            QbeType::I64
                        };
                        let lane_addr = self.add_off(a_addr.clone(), i * size);
                        let bits = self.load_typed(lane_addr, it);
                        let mask = if size == 4 {
                            QbeValue::Int(if is_neg { 0x8000_0000 } else { 0x7fff_ffff })
                        } else {
                            QbeValue::Int(if is_neg { i64::MIN } else { i64::MAX })
                        };
                        let op = if is_neg { "xor" } else { "and" };
                        let r = self.f.emit_bin(op, it, bits, mask);
                        let dst_addr = self.add_off(dst.clone(), i * size);
                        self.store_typed(dst_addr, it, r);
                    } else {
                        let lane = self.simd_load_lane(a_addr.clone(), elem, i);
                        let v = self.f.emit_bin("sub", elem, QbeValue::Int(0), lane);
                        self.simd_store_lane(dst.clone(), elem, i, v);
                    }
                }
            }
            "raw_eq" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: raw_eq on {other:?}")),
                };
                let size = self.layout_of(pointee).size.bytes();
                if size == 0 {
                    write(self, QbeValue::Int(1));
                } else {
                    let a = self.operand_scalar(&args[0]);
                    let b = self.operand_scalar(&args[1]);
                    let r = self
                        .f
                        .emit_call(
                            "memcmp",
                            Some(QbeType::I32),
                            &[
                                (QbeType::Ptr, a),
                                (QbeType::Ptr, b),
                                (QbeType::I64, QbeValue::Int(size as i64)),
                            ],
                        )
                        .unwrap();
                    let eq = self.f.emit_bin("ceqw", QbeType::I32, r, QbeValue::Int(0));
                    write(self, eq);
                }
            }
            "type_id_eq" => {
                let a_addr = self.operand_i128(&args[0]);
                let b_addr = self.operand_i128(&args[1]);
                let (a_lo, a_hi) = self.load_i128(a_addr);
                let (b_lo, b_hi) = self.load_i128(b_addr);
                let eq = self.i128_cmp_flag(mir::BinOp::Eq, a_lo, a_hi, b_lo, b_hi, false);
                write(self, eq);
            }
            "saturating_add" | "saturating_sub" => {
                let ty = self.operand_ty(&args[0]);
                let op = if name == "saturating_add" {
                    mir::BinOp::Add
                } else {
                    mir::BinOp::Sub
                };
                let signed = common::ty_is_signed(ty);
                if self.is_i128_ty(ty) {
                    let tuple_ty = Ty::new_tup(self.tcx, &[ty, self.tcx.types.bool]);
                    let tuple_layout = self.layout_of(tuple_ty);
                    let tmp = self
                        .f
                        .emit_alloc(tuple_layout.size.bytes(), tuple_layout.align.bytes());
                    self.codegen_i128_with_overflow(
                        if op == mir::BinOp::Add {
                            mir::BinOp::AddWithOverflow
                        } else {
                            mir::BinOp::SubWithOverflow
                        },
                        &args[0],
                        &args[1],
                        tmp.clone(),
                        tuple_layout,
                    );
                    let off0 = tuple_layout.fields.offset(0).bytes();
                    let off1 = tuple_layout.fields.offset(1).bytes();
                    let value_addr = self.add_off(tmp.clone(), off0);
                    let (res_lo, res_hi) = self.load_i128(value_addr);
                    let flag_addr = self.add_off(tmp, off1);
                    let overflow = self.load_typed(flag_addr, QbeType::I8);
                    let a_addr = self.operand_i128(&args[0]);
                    let (_, a_hi) = self.load_i128(a_addr);
                    let neg = self
                        .f
                        .emit_bin("csltl", QbeType::I32, a_hi, QbeValue::Int(0));
                    let (min_lo, min_hi, max_lo, max_hi) = if signed {
                        (
                            QbeValue::Int(0),
                            QbeValue::Int(i64::MIN),
                            QbeValue::Int(-1),
                            QbeValue::Int(-1),
                        )
                    } else {
                        (
                            QbeValue::Int(0),
                            QbeValue::Int(0),
                            QbeValue::Int(-1),
                            QbeValue::Int(-1),
                        )
                    };
                    let sat_lo = self.qbe_select(neg.clone(), min_lo, max_lo, QbeType::I64);
                    let sat_hi = self.qbe_select(neg, min_hi, max_hi, QbeType::I64);
                    let out_lo = self.qbe_select(overflow.clone(), sat_lo, res_lo, QbeType::I64);
                    let out_hi = self.qbe_select(overflow, sat_hi, res_hi, QbeType::I64);
                    let (dest_addr, _) = self.place_addr(destination);
                    self.store_i128(dest_addr, out_lo, out_hi);
                } else {
                    let qbe_ty = self.qbe_type_of(ty);
                    let width = self.layout_of(ty).size.bytes() * 8;
                    let val = self.codegen_binop(op, &args[0], &args[1], ty);
                    let wide = matches!(qbe_ty, QbeType::I64 | QbeType::Ptr);
                    let a = self.operand_scalar(&args[0]);
                    let a = if wide {
                        cast::canon_to_l(self.f, a, qbe_ty, signed)
                    } else {
                        cast::canon_to_w(self.f, a, qbe_ty, signed)
                    };
                    let b = self.operand_scalar(&args[1]);
                    let b = if wide {
                        cast::canon_to_l(self.f, b, qbe_ty, signed)
                    } else {
                        cast::canon_to_w(self.f, b, qbe_ty, signed)
                    };
                    let (cslt, cult) = if wide {
                        ("csltl", "cultl")
                    } else {
                        ("csltw", "cultw")
                    };
                    let overflow = if signed {
                        let sa = self
                            .f
                            .emit_bin(cslt, QbeType::I32, a.clone(), QbeValue::Int(0));
                        let sb = self
                            .f
                            .emit_bin(cslt, QbeType::I32, b.clone(), QbeValue::Int(0));
                        let sr = self
                            .f
                            .emit_bin(cslt, QbeType::I32, val.clone(), QbeValue::Int(0));
                        // The three sign tests above are *flags* (word class), so the
                        // comparisons between them are word compares even when the
                        // values themselves are 64-bit wide.
                        if op == mir::BinOp::Add {
                            let same = self.f.emit_bin("ceqw", QbeType::I32, sa.clone(), sb);
                            let changed = self.f.emit_bin("cnew", QbeType::I32, sr, sa);
                            self.f.emit_bin("and", QbeType::I32, same, changed)
                        } else {
                            let diff = self.f.emit_bin("cnew", QbeType::I32, sa.clone(), sb);
                            let changed = self.f.emit_bin("cnew", QbeType::I32, sr, sa);
                            self.f.emit_bin("and", QbeType::I32, diff, changed)
                        }
                    } else if op == mir::BinOp::Add {
                        self.f.emit_bin(cult, QbeType::I32, val.clone(), a.clone())
                    } else {
                        self.f.emit_bin(cult, QbeType::I32, a.clone(), b.clone())
                    };
                    let (min, max) = if signed {
                        if wide {
                            (i64::MIN, i64::MAX)
                        } else if width == 32 {
                            (i32::MIN as i64, i32::MAX as i64)
                        } else {
                            (-(1i64 << (width - 1)), (1i64 << (width - 1)) - 1)
                        }
                    } else if wide {
                        (0, -1)
                    } else if width == 32 {
                        (0, u32::MAX as i64)
                    } else {
                        (0, ((1i64 << width) - 1))
                    };
                    let neg = self.f.emit_bin(cslt, QbeType::I32, a, QbeValue::Int(0));
                    let sat = if signed {
                        self.qbe_select(neg, QbeValue::Int(min), QbeValue::Int(max), qbe_ty)
                    } else {
                        QbeValue::Int(max)
                    };
                    let out = self.qbe_select(overflow, sat, val, qbe_ty);
                    write(self, out);
                }
            }
            "integer_max" | "integer_min" => {
                let ty = self.operand_ty(&args[0]);
                let qbe_ty = self.qbe_type_of(ty);
                let signed = common::ty_is_signed(ty);
                // 128-bit operands are pointers to their two words, so the scalar
                // path below would compare addresses. Compare the halves and copy
                // the winning value instead.
                if qbe_ty == QbeType::I128 {
                    let is_max = name == "integer_max";
                    let a_addr = self.operand_i128(&args[0]);
                    let b_addr = self.operand_i128(&args[1]);
                    let (a_lo, a_hi) = self.load_i128(a_addr.clone());
                    let (b_lo, b_hi) = self.load_i128(b_addr.clone());
                    let op = if is_max {
                        mir::BinOp::Gt
                    } else {
                        mir::BinOp::Lt
                    };
                    let cond = self.i128_cmp_flag(op, a_lo, a_hi, b_lo, b_hi, signed);
                    let tmp = self.i128_alloc();
                    let then_blk = self.f.new_block();
                    let else_blk = self.f.new_block();
                    let merge_blk = self.f.new_block();
                    self.f.jnz(cond, then_blk, else_blk);
                    self.f.switch_to_block(then_blk);
                    self.f.emit_blit(tmp.clone(), a_addr, 16);
                    self.f.jmp(merge_blk);
                    self.f.switch_to_block(else_blk);
                    self.f.emit_blit(tmp.clone(), b_addr, 16);
                    self.f.jmp(merge_blk);
                    self.f.switch_to_block(merge_blk);
                    write(self, tmp);
                    match target {
                        Some(t) => {
                            let b = self.blocks[t.index()];
                            self.f.jmp(b);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    return;
                }
                let wide = matches!(qbe_ty, QbeType::I64 | QbeType::Ptr);
                let a = self.operand_scalar(&args[0]);
                let b = self.operand_scalar(&args[1]);
                let is_max = name == "integer_max";
                let cmp = match (signed, is_max, wide) {
                    (true, true, true) => "csgtl",
                    (true, false, true) => "csltl",
                    (false, true, true) => "cugtl",
                    (false, false, true) => "cultl",
                    (true, true, false) => "csgtw",
                    (true, false, false) => "csltw",
                    (false, true, false) => "cugtw",
                    (false, false, false) => "cultw",
                };
                let cond = self.f.emit_bin(cmp, QbeType::I32, a.clone(), b.clone());
                let v = self.qbe_select(cond, a, b, qbe_ty);
                write(self, v);
            }
            "disjoint_bitor" => {
                let ty = self.operand_ty(&args[0]);
                let v = self.codegen_binop(mir::BinOp::BitOr, &args[0], &args[1], ty);
                write(self, v);
            }
            "exact_div" => {
                let ty = self.operand_ty(&args[0]);
                let v = self.codegen_binop(mir::BinOp::Div, &args[0], &args[1], ty);
                write(self, v);
            }
            "select" | "select_unpredictable" => {
                let ty = self.operand_ty(&args[1]);
                let qbe_ty = self.qbe_type_of(ty);
                let cond = self.operand_scalar(&args[0]);
                let va = self.operand_scalar(&args[1]);
                let vb = self.operand_scalar(&args[2]);
                let then_blk = self.f.new_block();
                let else_blk = self.f.new_block();
                let merge_blk = self.f.new_block();
                self.f.jnz(cond, then_blk, else_blk);
                self.f.switch_to_block(then_blk);
                let va = self.f.emit_un("copy", qbe_ty, va);
                self.f.jmp(merge_blk);
                self.f.switch_to_block(else_blk);
                let vb = self.f.emit_un("copy", qbe_ty, vb);
                self.f.jmp(merge_blk);
                self.f.switch_to_block(merge_blk);
                let v = self.f.emit_phi(qbe_ty, &[(then_blk, va), (else_blk, vb)]);
                write(self, v);
                // NOTE: the call site closes this block (see codegen_call).
            }
            "likely" | "unlikely" => {
                let v = self.operand_scalar(&args[0]);
                write(self, v);
            }
            "compare_bytes" => {
                let a = self.operand_scalar(&args[0]);
                let b = self.operand_scalar(&args[1]);
                let len = self.operand_scalar(&args[2]);
                let r = self
                    .f
                    .emit_call(
                        "memcmp",
                        Some(QbeType::I32),
                        &[(QbeType::Ptr, a), (QbeType::Ptr, b), (QbeType::I64, len)],
                    )
                    .unwrap();
                let neg = self
                    .f
                    .emit_bin("csltw", QbeType::I32, r.clone(), QbeValue::Int(0));
                let pos = self.f.emit_bin("csgtw", QbeType::I32, r, QbeValue::Int(0));
                let out = self.f.emit_bin("sub", QbeType::I32, pos, neg);
                write(self, out);
            }
            "copy" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: copy on {other:?}")),
                };
                let size = self.layout_of(pointee).size.bytes();
                let count = self.operand_scalar(&args[2]);
                let bytes = self
                    .f
                    .emit_bin("mul", QbeType::I64, count, QbeValue::Int(size as i64));
                let dst = self.operand_scalar(&args[1]);
                let src = self.operand_scalar(&args[0]);
                self.f.emit_call(
                    "memmove",
                    None,
                    &[
                        (QbeType::Ptr, dst),
                        (QbeType::Ptr, src),
                        (QbeType::I64, bytes),
                    ],
                );
            }
            "copy_nonoverlapping" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: copy_nonoverlapping on {other:?}")),
                };
                let size = self.layout_of(pointee).size.bytes();
                let count = self.operand_scalar(&args[2]);
                let bytes = self
                    .f
                    .emit_bin("mul", QbeType::I64, count, QbeValue::Int(size as i64));
                let dst = self.operand_scalar(&args[1]);
                let src = self.operand_scalar(&args[0]);
                self.f.emit_call(
                    "memcpy",
                    None,
                    &[
                        (QbeType::Ptr, dst),
                        (QbeType::Ptr, src),
                        (QbeType::I64, bytes),
                    ],
                );
            }
            "typed_swap_nonoverlapping" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: typed_swap_nonoverlapping on {other:?}")),
                };
                let layout = self.layout_of(pointee);
                let size = layout.size.bytes();
                let tmp = self.f.emit_alloc(size, layout.align.bytes());
                let x = self.operand_scalar(&args[0]);
                let y = self.operand_scalar(&args[1]);
                self.f.emit_call(
                    "memcpy",
                    None,
                    &[
                        (QbeType::Ptr, tmp.clone()),
                        (QbeType::Ptr, x.clone()),
                        (QbeType::I64, QbeValue::Int(size as i64)),
                    ],
                );
                self.f.emit_call(
                    "memcpy",
                    None,
                    &[
                        (QbeType::Ptr, x),
                        (QbeType::Ptr, y.clone()),
                        (QbeType::I64, QbeValue::Int(size as i64)),
                    ],
                );
                self.f.emit_call(
                    "memcpy",
                    None,
                    &[
                        (QbeType::Ptr, y),
                        (QbeType::Ptr, tmp),
                        (QbeType::I64, QbeValue::Int(size as i64)),
                    ],
                );
            }
            "write_bytes" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: write_bytes on {other:?}")),
                };
                let size = self.layout_of(pointee).size.bytes();
                let count = self.operand_scalar(&args[2]);
                let bytes = self
                    .f
                    .emit_bin("mul", QbeType::I64, count, QbeValue::Int(size as i64));
                let dst = self.operand_scalar(&args[0]);
                let val = self.operand_scalar(&args[1]);
                self.f.emit_call(
                    "memset",
                    None,
                    &[
                        (QbeType::Ptr, dst),
                        (QbeType::I32, val),
                        (QbeType::I64, bytes),
                    ],
                );
            }
            "volatile_load" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: volatile_load on {other:?}")),
                };
                let addr = self.operand_scalar(&args[0]);
                let value = self.load_typed(addr, self.qbe_type_of(pointee));
                write(self, value);
            }
            "volatile_store" => {
                let ptr_ty = self.operand_ty(&args[0]);
                let pointee = match ptr_ty.kind() {
                    ty::Ref(_, pointee, _) | ty::RawPtr(pointee, _) => *pointee,
                    other => self.fatal(format!("qbe-mbt: volatile_store on {other:?}")),
                };
                let addr = self.operand_scalar(&args[0]);
                let val = self.operand_scalar(&args[1]);
                self.store_typed(addr, self.qbe_type_of(pointee), val);
            }
            "abort" | "abort_immediate" => {
                self.f.emit_call("abort", None, &[]);
            }
            "unreachable" => {
                self.f.emit_void0("hlt");
            }
            "black_box" => {
                let ty = self.operand_ty(&args[0]);
                if common::layout_scalar(self.layout_of(ty)).is_some() {
                    let v = self.operand_scalar(&args[0]);
                    write(self, v);
                } else {
                    let place = match &args[0] {
                        Operand::Copy(place) | Operand::Move(place) => *place,
                        _ => self.fatal("qbe-mbt: black_box of a constant aggregate"),
                    };
                    let (src, ty) = self.place_addr(place);
                    let size = self.layout_of(ty).size.bytes();
                    let (dst_addr, _) = self.place_addr(destination);
                    self.copy_place(dst_addr, src, size);
                }
            }
            "cold_path" => {}
            "is_val_statically_known" => {
                write(self, QbeValue::Int(0));
            }
            "assume"
            | "assert_zero_valid"
            | "assert_mem_uninitialized_valid"
            | "assert_inhabited" => {}
            "va_arg" => {
                // va_arg(ap: &mut VaList) -> T: read the next value of T from the
                // platform va_list via QBE `vaarg`.
                let ap = self.operand_scalar(&args[0]);
                let ty = self.place_ty(destination);
                let qbe_ty = self.qbe_type_of(ty);
                let v = self.f.emit_un("vaarg", qbe_ty, ap);
                self.write_place(destination, v);
            }
            "va_copy" => {
                // va_copy(ap: &VaList) -> VaList: byte-copy the va_list cursor.
                let ap = self.operand_scalar(&args[0]);
                let (dst, ty) = self.place_addr(destination);
                let size = self.layout_of(ty).size.bytes();
                self.copy_place(dst, ap, size);
            }
            "va_end" => {
                // va_end is a no-op for Miri's benefit; nothing to emit.
            }
            _ => self.tcx.sess.dcx().span_fatal(
                span,
                format!("qbe-mbt: intrinsic {name} is not lowered yet"),
            ),
        }
        match target {
            Some(t) => {
                let b = self.blocks[t.index()];
                self.f.jmp(b);
            }
            None => self.f.emit_void0("hlt"),
        }
    }

    fn codegen_virtual_call(
        &mut self,
        fn_abi: &'tcx FnAbi<'tcx, Ty<'tcx>>,
        instance: Instance<'tcx>,
        args: &[Operand<'tcx>],
        destination: Place<'tcx>,
        target: Option<BasicBlock>,
        span: Span,
    ) {
        let ty::InstanceKind::Virtual(_def_id, idx) = instance.def else {
            unreachable!()
        };
        let rust_call_shape = args.len() == 2
            && matches!(self.operand_ty(&args[1]).kind(), ty::Tuple(_))
            && match self.operand_ty(&args[1]).kind() {
                ty::Tuple(tys) => fn_abi.args.len() == 1 + tys.len(),
                _ => false,
            };
        if args.is_empty() || (fn_abi.args.len() != args.len() && !rust_call_shape) {
            self.tcx.sess.dcx().span_fatal(
                span,
                format!(
                    "qbe-mbt: unsupported virtual call argument shape for {:?}: abi_args={} mir_args={} arg_tys={:?} abi_tys={:?}",
                    instance.def,
                    fn_abi.args.len(),
                    args.len(),
                    args.iter().map(|op| self.operand_ty(op).to_string()).collect::<Vec<_>>(),
                    fn_abi.args.iter().map(|a| a.layout.ty.to_string()).collect::<Vec<_>>()
                ),
            );
        }
        let recv_place = match &args[0] {
            Operand::Copy(place) | Operand::Move(place) => *place,
            _ => self.fatal("qbe-mbt: virtual call receiver is not a place"),
        };
        let (recv_addr, recv_ty, recv_meta) = self.place_parts(recv_place);
        let recv_layout = self.layout_of(recv_ty);
        let (data, vtable) = if let Some(meta) = recv_meta {
            // The receiver place is already an unsized value (for example a
            // dereferenced boxed dyn value); place_parts recovered the
            // data and metadata.
            (recv_addr, meta)
        } else if common::layout_scalar_pair(recv_layout).is_some() {
            let data = self.load_typed(recv_addr.clone(), QbeType::Ptr);
            let meta_addr = self.add_off(recv_addr, 8);
            let vtable = self.load_typed(meta_addr, QbeType::Ptr);
            (data, vtable)
        } else {
            self.fatal(format!(
                "qbe-mbt: virtual call receiver of type {recv_ty} is not a fat pointer (M4): {:?}",
                recv_layout.backend_repr
            ));
        };
        let entry = self.add_off(vtable, idx as u64 * 8);
        let method = self.load_typed(entry, QbeType::Ptr);

        let ret = abi::ret_mode(self.tcx, fn_abi);
        let sret = abi::ret_is_indirect(fn_abi);
        let mut call_args: Vec<(QbeType, QbeValue)> = Vec::new();
        if sret {
            let (dest_addr, _ty) = self.place_addr(destination);
            call_args.push((QbeType::Ptr, dest_addr));
        }
        call_args.push((QbeType::Ptr, data));
        let rust_call_flat =
            args.len() == 2 && matches!(self.operand_ty(&args[1]).kind(), ty::Tuple(_)) && {
                let tys = match self.operand_ty(&args[1]).kind() {
                    ty::Tuple(tys) => *tys,
                    _ => unreachable!(),
                };
                fn_abi.args.len() == 1 + tys.len()
            };
        if rust_call_flat {
            let tys = match self.operand_ty(&args[1]).kind() {
                ty::Tuple(tys) => *tys,
                _ => unreachable!(),
            };
            let tuple_ty = self.operand_ty(&args[1]);
            if !self.layout_of(tuple_ty).is_zst() {
                let (tuple_addr, tuple_ty) = match &args[1] {
                    Operand::Copy(place) | Operand::Move(place) => self.place_addr(*place),
                    // A constant tuple (for example `f(41)` on a `Box<dyn Fn>`,
                    // which lowers to `Fn::call(&f, (41,))`) has no place of
                    // its own: spill it to a stack temp so the fields can be
                    // loaded one by one.
                    Operand::Constant(c) => {
                        let layout = self.layout_of(tuple_ty);
                        let tmp = self
                            .f
                            .emit_alloc(layout.size.bytes().max(1), layout.align.bytes().max(1));
                        let typing_env = ty::TypingEnv::fully_monomorphized();
                        let konst = self.monomorphize(c.const_);
                        let cv = konst
                            .eval(self.tcx, typing_env, c.span)
                            .unwrap_or_else(|err| {
                                self.tcx.sess.dcx().span_fatal(
                                    c.span,
                                    format!("qbe-mbt: constant evaluation failed: {err:?}"),
                                )
                            });
                        match cv {
                            ConstValue::Indirect { alloc_id, offset } => {
                                let base = QbeValue::Global(self.consts.add_alloc(alloc_id));
                                let src = if offset.bytes() == 0 {
                                    base
                                } else {
                                    self.f.emit_bin(
                                        "add",
                                        QbeType::Ptr,
                                        base,
                                        QbeValue::Int(offset.bytes() as i64),
                                    )
                                };
                                self.copy_place(tmp.clone(), src, layout.size.bytes());
                            }
                            // A one-field tuple is a plain scalar constant.
                            ConstValue::Scalar(_) => {
                                let v = self.const_value(cv, tuple_ty);
                                self.store_typed(tmp.clone(), self.qbe_type_of(tuple_ty), v);
                            }
                            ConstValue::ZeroSized => {}
                            other => self.fatal(format!(
                                "qbe-mbt: unsupported constant tuple for a virtual call: {other:?}"
                            )),
                        }
                        (tmp, tuple_ty)
                    }
                    _ => self
                        .fatal("qbe-mbt: virtual RustCall argument is not a place or a constant"),
                };
                let tuple_layout = self.layout_of(tuple_ty);
                for (j, _field_ty) in tys.iter().enumerate() {
                    let f_addr =
                        self.add_off(tuple_addr.clone(), tuple_layout.fields.offset(j).bytes());
                    match crate::abi::arg_mode(
                        self.tcx,
                        &fn_abi.args[1 + j],
                        crate::abi::is_c_abi(fn_abi.conv),
                    ) {
                        QbeArgMode::Ignore => {}
                        QbeArgMode::Direct(t) => {
                            let v = self.load_typed(f_addr, t);
                            call_args.push((t, v));
                        }
                        QbeArgMode::Pair(a, b, off) => {
                            let va = self.load_typed(f_addr.clone(), a);
                            let addr_b = self.add_off(f_addr, off.bytes());
                            let vb = self.load_typed(addr_b, b);
                            call_args.push((a, va));
                            call_args.push((b, vb));
                        }
                        QbeArgMode::Indirect => call_args.push((QbeType::Ptr, f_addr)),
                        QbeArgMode::Aggregate { name } => {
                            self.note_agg_type(&name);
                            self.note_agg_type(&name);
                            self.agg_arg_names.push_back(name);
                            call_args.push((QbeType::I128, f_addr));
                        }
                        QbeArgMode::Cast {
                            unit,
                            unit_size,
                            count,
                            base_offset,
                        } => {
                            for i in 0..count {
                                let addr = self
                                    .add_off(f_addr.clone(), base_offset + i as u64 * unit_size);
                                let v = self.load_cast_reg(addr, unit, unit_size);
                                call_args.push((unit, v));
                            }
                        }
                    }
                }
            }
        }
        if !rust_call_flat {
            for (arg_abi, op) in fn_abi.args.iter().skip(1).zip(args.iter().skip(1)) {
                // A by-value extern "C" aggregate larger than 16 bytes must be
                // passed as an aggregate (AAPCS64: on the stack), never as a
                // pointer: an LLVM-compiled callee would read the pointer as the
                // value. Force the aggregate mode here so the call site cannot
                // disagree with the callee (proc_macro bridge Buffer).
                let forced_agg = crate::abi::is_c_abi(fn_abi.conv)
                    && arg_abi.layout.size.bytes() > 16
                    && matches!(
                        arg_abi.mode,
                        rustc_target::callconv::PassMode::Indirect { .. }
                    );
                let am = if forced_agg {
                    crate::abi::QbeArgMode::Aggregate {
                        name: format!("qa{}", arg_abi.layout.size.bytes()),
                    }
                } else {
                    crate::abi::arg_mode(self.tcx, arg_abi, crate::abi::is_c_abi(fn_abi.conv))
                };
                match am {
                    QbeArgMode::Ignore => {}
                    QbeArgMode::Direct(t) => {
                        let v = self.operand_scalar(op);
                        call_args.push((t, v));
                    }
                    QbeArgMode::Pair(a, b, off) => {
                        let (va, vb) = self.operand_pair(op, a, b, off);
                        call_args.push((a, va));
                        call_args.push((b, vb));
                    }
                    QbeArgMode::Indirect => {
                        let place = match op {
                            Operand::Move(place) => *place,
                            Operand::Copy(place) => {
                                let (src, src_ty) = self.place_addr(*place);
                                let layout = self.layout_of(src_ty);
                                let tmp = self.f.emit_alloc(
                                    layout.size.bytes().max(1),
                                    layout.align.bytes().max(1),
                                );
                                self.copy_place(tmp.clone(), src, layout.size.bytes());
                                call_args.push((QbeType::Ptr, tmp));
                                continue;
                            }
                            _ => self.fatal(
                                "qbe-mbt: virtual call indirect argument from a constant (M4)",
                            ),
                        };
                        let (addr, _ty) = self.place_addr(place);
                        call_args.push((QbeType::Ptr, addr));
                    }
                    QbeArgMode::Aggregate { name } => {
                        let addr = match op {
                            Operand::Copy(place) | Operand::Move(place) => {
                                self.place_addr(*place).0
                            }
                            _ => self
                                .fatal("qbe-mbt: virtual call aggregate argument from a constant"),
                        };
                        self.note_agg_type(&name);
                        self.note_agg_type(&name);
                        self.agg_arg_names.push_back(name);
                        call_args.push((QbeType::I128, addr));
                    }
                    QbeArgMode::Cast {
                        unit,
                        unit_size,
                        count,
                        base_offset,
                    } => {
                        let base = match op {
                            Operand::Copy(place) | Operand::Move(place) => {
                                self.place_addr(*place).0
                            }
                            _ => self.fatal("qbe-mbt: virtual call cast argument from a constant"),
                        };
                        for i in 0..count {
                            let off = base_offset + i as u64 * unit_size;
                            let addr = self.add_off(base.clone(), off);
                            let v = self.load_cast_reg(addr, unit, unit_size);
                            call_args.push((unit, v));
                        }
                    }
                }
            }
        }
        let ret_agg_info = abi::ret_agg_info(fn_abi);
        let result = {
            let mut arg_cls: Vec<(String, QbeValue)> = Vec::with_capacity(call_args.len());
            for (t, v) in call_args.iter() {
                let cls = if *t == QbeType::I128 {
                    match self.agg_arg_names.pop_front() {
                        Some(name) => {
                            self.note_agg_type(&name);
                            format!(":{name}")
                        }
                        None => self.qbe_class_token(*t),
                    }
                } else {
                    self.qbe_class_token(*t)
                };
                arg_cls.push((cls, v.clone()));
            }
            let ret_tok = if let Some((name, _s, body)) = &ret_agg_info {
                self.pending_types
                    .borrow_mut()
                    .push((name.clone(), body.clone()));
                Some((QbeType::I64, format!(":{name}")))
            } else {
                ret.map(|t| (t, t.class().to_string()))
            };
            self.f
                .emit_call_indirect_agg(method, ret_tok, &arg_cls, None)
        };
        if let Some((_name, size, _body)) = &ret_agg_info {
            if let Some(ptr) = result {
                let (dest_addr, _ty) = self.place_addr(destination);
                self.copy_place(dest_addr, ptr, *size);
            }
        } else if !sret {
            if let Some(result) = result {
                let dest_ty = self.place_ty(destination);
                if !self.layout_of(dest_ty).is_zst() {
                    if let Some((unit, unit_size, offset)) = abi::cast_return_info(self.tcx, fn_abi)
                    {
                        let (addr, _ty) = self.place_addr(destination);
                        let addr = self.add_off(addr, offset);
                        self.store_cast_reg(addr, unit, unit_size, result);
                    } else {
                        self.write_place(destination, result);
                    }
                }
            }
        }
        match target {
            Some(t) => {
                let b = self.blocks[t.index()];
                self.f.jmp(b);
            }
            None => self.f.emit_void0("hlt"),
        }
    }

    /// Types of MIR call arguments beyond the callee signature inputs. These
    /// are closure environments, passed as extra ABI arguments (RustCall).
    fn call_extra_args(&self, args: &[Operand<'tcx>], inputs: usize) -> &'tcx ty::List<Ty<'tcx>> {
        let tys: Vec<Ty<'tcx>> = args
            .iter()
            .skip(inputs)
            .map(|op| self.monomorphize(self.operand_ty(op)))
            .collect();
        self.tcx.mk_type_list_from_iter(tys.into_iter())
    }

    fn hfa_count(&self, fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> Option<usize> {
        let rustc_target::callconv::PassMode::Cast { cast, .. } = &fn_abi.ret.mode else {
            return None;
        };
        if !matches!(
            fn_abi.conv,
            rustc_abi::CanonAbi::Rust | rustc_abi::CanonAbi::RustCold
        ) && cast.rest.unit.kind == rustc_abi::RegKind::Float
        {
            let n = (cast.rest.total.bytes() / cast.rest.unit.size.bytes()) as usize;
            if n >= 2 {
                return Some(n);
            }
        }
        None
    }

    /// A by-value C aggregate larger than 16 bytes cannot be expressed in QBE
    /// IL: QBE's arm64 ABI passes it as a pointer, while the platform C ABI
    /// (and every LLVM-compiled callee, such as the proc_macro bridge) passes
    /// it by value on the stack. Route such calls through a C trampoline that
    /// clang compiles: it receives the callee pointer, a result buffer and the
    /// addresses of the aggregates, and performs the call with the C ABI.
    fn codegen_call_tramp(
        &mut self,
        fn_abi: &'tcx FnAbi<'tcx, Ty<'tcx>>,
        direct_name: Option<String>,
        callee_value: Option<QbeValue>,
        args: &[Operand<'tcx>],
        destination: Place<'tcx>,
        target: Option<mir::BasicBlock>,
    ) {
        let n = self.tramp_counter;
        self.tramp_counter += 1;
        let mut defs = String::from("#include <stdint.h>\n#include <string.h>\n");
        let mut params: Vec<String> = vec!["void *f".to_string(), "void *ret".to_string()];
        let mut body = String::new();
        let mut call_list: Vec<String> = Vec::new();
        let mut il_args: Vec<(QbeType, QbeValue)> = Vec::new();
        let mut fn_ptr_ty: Vec<String> = Vec::new();
        let mut agg_i = 0usize;
        let mut sc_i = 0usize;
        let callee = match (&direct_name, &callee_value) {
            (Some(name), _) => QbeValue::Global(name.clone()),
            (None, Some(v)) => v.clone(),
            (None, None) => self.fatal("qbe-mbt: trampoline call without a callee"),
        };
        il_args.push((QbeType::Ptr, callee));
        let ret_layout = fn_abi.ret.layout;
        let ret_size = ret_layout.size.bytes();
        let ret_void = ret_size == 0;
        let ret_ty = if ret_void {
            String::from("void")
        } else {
            self.c_type_for(ret_layout, &mut defs, n * 16)
        };
        let ret_buf = if ret_void {
            QbeValue::Int(0)
        } else {
            self.f
                .emit_alloc(ret_size.max(1), ret_layout.align.bytes().max(1))
        };
        il_args.push((QbeType::Ptr, ret_buf.clone()));
        for (arg_abi, op) in fn_abi.args.iter().skip(1).zip(args.iter().skip(1)) {
            match crate::abi::arg_mode(self.tcx, arg_abi, true) {
                QbeArgMode::Ignore => continue,
                QbeArgMode::Aggregate { .. } => {
                    let addr = match op {
                        Operand::Copy(p) | Operand::Move(p) => self.place_addr(*p).0,
                        _ => self.fatal("qbe-mbt: trampoline aggregate argument from a constant"),
                    };
                    let cname = self.c_type_for(arg_abi.layout, &mut defs, n * 16 + 1 + agg_i);
                    let pname = format!("a{agg_i}");
                    params.push(format!("void *{pname}"));
                    body.push_str(&format!(
                        "    {cname} v{agg_i}; memcpy(&v{agg_i}, {pname}, sizeof v{agg_i});\n"
                    ));
                    fn_ptr_ty.push(cname);
                    call_list.push(format!("v{agg_i}"));
                    il_args.push((QbeType::Ptr, addr));
                    agg_i += 1;
                }
                QbeArgMode::Direct(t) => {
                    let v = self.operand_scalar(op);
                    let v = cast::canon_to_l(self.f, v, t, false);
                    let pname = format!("s{sc_i}");
                    params.push(format!("unsigned long {pname}"));
                    fn_ptr_ty.push(String::from("unsigned long"));
                    call_list.push(pname);
                    il_args.push((QbeType::I64, v));
                    sc_i += 1;
                }
                other => self.fatal(format!(
                    "qbe-mbt: trampoline does not support argument mode {other:?}"
                )),
            }
        }
        let call_expr = format!("((FN{n})f)({})", call_list.join(", "));
        if ret_void {
            body.push_str(format!("    {call_expr};\n").as_str());
        } else {
            body.push_str(
                &format!("    {ret_ty} r = {call_expr};\n    memcpy(ret, &r, sizeof r);\n")
                    .as_str(),
            );
        }
        let name = format!("__qbe_c_tramp_{n}");
        defs.push_str(format!("typedef {ret_ty} (*FN{n})({});\n", fn_ptr_ty.join(", ")).as_str());
        defs.push_str(format!("void {name}({}) {{\n{body}}}\n", params.join(", ")).as_str());
        self.c_wrappers.borrow_mut().push(defs);
        self.f.emit_call(&name, None, &il_args);
        if !ret_void {
            let (dest_addr, _) = self.place_addr(destination);
            self.copy_place(dest_addr, ret_buf, ret_size);
        }
        match target {
            Some(t) => {
                let b = self.blocks[t.index()];
                self.f.jmp(b);
            }
            None => self.f.emit_void0("hlt"),
        }
    }
    fn c_type_for(&mut self, layout: TyAndLayout<'tcx>, defs: &mut String, tag: usize) -> String {
        let name = format!("__qbe_hfa_t{tag}");
        defs.push_str(&format!("typedef struct {{ "));
        let cx = common::FullyMonomorphizedLayoutCx(self.tcx);
        for i in 0..layout.fields.count() {
            let f = layout.field(&cx, i);
            match f.ty.kind() {
                ty::Float(ty::FloatTy::F32) => defs.push_str("float f"),
                ty::Float(ty::FloatTy::F64) => defs.push_str("double f"),
                ty::Int(_) => defs.push_str(match f.layout.size.bytes() {
                    1 => "int8_t f",
                    2 => "int16_t f",
                    4 => "int32_t f",
                    8 => "int64_t f",
                    _ => "struct { uint64_t lo, hi; } f",
                }),
                ty::Uint(_) => defs.push_str(match f.layout.size.bytes() {
                    1 => "uint8_t f",
                    2 => "uint16_t f",
                    4 => "uint32_t f",
                    _ => "uint64_t f",
                }),
                ty::RawPtr(..) | ty::Ref(..) | ty::FnPtr(..) => defs.push_str("void *f"),
                other => self.fatal(format!("qbe-mbt: HFA C field type {other:?}")),
            }
            defs.push_str(&format!("{i}; "));
        }
        defs.push_str(&format!("}} {name};\n"));
        name
    }

    fn codegen_hfa_call(
        &mut self,
        symbol: &str,
        fn_abi: &'tcx FnAbi<'tcx, Ty<'tcx>>,
        args: &[Operand<'tcx>],
        destination: Place<'tcx>,
        target: Option<mir::BasicBlock>,
    ) {
        let n = self.hfa_count(fn_abi).unwrap();
        let tag = self.hfa_counter;
        self.hfa_counter += 1;
        let mut defs = String::from("#include <stdint.h>\n");
        let ret_ty = self.c_type_for(fn_abi.ret.layout, &mut defs, tag * 8);
        let mut arg_types = Vec::new();
        for (i, arg) in fn_abi.args.iter().enumerate() {
            match crate::abi::arg_mode(self.tcx, arg, crate::abi::is_c_abi(fn_abi.conv)) {
                QbeArgMode::Ignore => {}
                QbeArgMode::Cast { unit, count, .. } if unit.is_float() => {
                    let t = self.c_type_for(arg.layout, &mut defs, tag * 8 + 1 + i);
                    arg_types.push(t);
                    let _ = count;
                }
                QbeArgMode::Direct(t) => {
                    let c = match t {
                        QbeType::F32 => "float",
                        QbeType::F64 => "double",
                        QbeType::I8 => "int8_t",
                        QbeType::I16 => "int16_t",
                        QbeType::I32 => "int32_t",
                        QbeType::I64 => "int64_t",
                        _ => "void *",
                    };
                    arg_types.push(c.to_string());
                }
                QbeArgMode::Indirect | QbeArgMode::Aggregate { .. } => {
                    arg_types.push("void *".into())
                }
                QbeArgMode::Pair(..) => self.fatal("qbe-mbt: HFA wrapper with pair argument"),
                QbeArgMode::Cast { .. } => self.fatal("qbe-mbt: HFA wrapper with non-float cast"),
            }
        }
        let wrap = format!("__qbe_hfa_{}_{}", tag, n);
        defs.push_str(&format!("extern {ret_ty} {symbol}("));
        for (i, t) in arg_types.iter().enumerate() {
            if i > 0 {
                defs.push_str(", ");
            }
            defs.push_str(t);
        }
        defs.push_str(");\n");
        defs.push_str(&format!("void {wrap}({ret_ty} *out"));
        for (i, t) in arg_types.iter().enumerate() {
            defs.push_str(&format!(", {t} a{i}"));
        }
        defs.push_str(&format!(") {{ *out = {symbol}("));
        for i in 0..arg_types.len() {
            if i > 0 {
                defs.push_str(", ");
            }
            defs.push_str(&format!("a{i}"));
        }
        defs.push_str("); }\n");
        self.c_wrappers.borrow_mut().push(defs);
        let (out, _) = self.place_addr(destination);
        let mut call_args: Vec<(QbeType, QbeValue)> = vec![(QbeType::Ptr, out)];
        for (i, arg) in fn_abi.args.iter().enumerate() {
            match crate::abi::arg_mode(self.tcx, arg, crate::abi::is_c_abi(fn_abi.conv)) {
                QbeArgMode::Ignore => {}
                QbeArgMode::Cast {
                    unit,
                    count,
                    base_offset,
                    ..
                } if unit.is_float() => {
                    let op = &args[i];
                    let (addr, _) = match op {
                        Operand::Copy(p) | Operand::Move(p) => self.place_addr(*p),
                        _ => self.fatal("qbe-mbt: HFA constant argument"),
                    };
                    for j in 0..count {
                        let off = arg.layout.fields.offset(j).bytes();
                        let a = self.add_off(addr.clone(), off + base_offset);
                        let v = self.load_typed(a, unit);
                        call_args.push((unit, v));
                    }
                }
                QbeArgMode::Direct(t) => call_args.push((t, self.operand_scalar(&args[i]))),
                QbeArgMode::Indirect | QbeArgMode::Aggregate { .. } => {
                    let (addr, _) = match &args[i] {
                        Operand::Copy(p) | Operand::Move(p) => self.place_addr(*p),
                        _ => self.fatal("qbe-mbt: HFA indirect constant argument"),
                    };
                    call_args.push((QbeType::Ptr, addr));
                }
                QbeArgMode::Pair(..) => {}
                QbeArgMode::Cast { .. } => self.fatal("qbe-mbt: HFA wrapper with non-float cast"),
            }
        }
        self.f.emit_call(&wrap, None, &call_args);
        if let Some(t) = target {
            let b = self.blocks[t.index()];
            self.f.jmp(b);
        } else {
            self.f.emit_void0("hlt");
        }
    }

    fn codegen_call(
        &mut self,
        func: &Operand<'tcx>,
        args: &[Operand<'tcx>],
        destination: Place<'tcx>,
        target: Option<BasicBlock>,
        span: Span,
        unwind: mir::UnwindAction,
    ) {
        let callee_ty = self.operand_ty(func);
        let (fn_abi, direct_name, callee_value, instance_opt) = match callee_ty.kind() {
            ty::FnDef(def_id, fn_args) => {
                let instance = ty::Instance::expect_resolve(
                    self.tcx,
                    ty::TypingEnv::fully_monomorphized(),
                    *def_id,
                    fn_args
                        .no_bound_vars()
                        .unwrap_or_else(|| bug!("qbe-mbt: bound FnDef args in monomorphic MIR")),
                    span,
                );
                if let ty::InstanceKind::LlvmIntrinsic(def_id) = instance.def {
                    let name = self.tcx.item_name(def_id).to_string();
                    match name.as_str() {
                        // FIXME(qbe-mbt): isb/dsb/dmb are instruction/barrier
                        // hints; QBE has no inline asm, so they lower to a
                        // compiler barrier for now (no self-modifying code).
                        "isb" | "dsb" | "dmb" | "nop" => {}
                        "trap" | "breakpoint" => {
                            self.f.emit_void0("hlt");
                            return;
                        }
                        other => {
                            // FIXME(qbe-mbt): unsupported LLVM vector/NEON
                            // intrinsic. Emit a trapping definition so the
                            // crate still links; the call itself is
                            // unreachable at runtime.
                            self.f.emit_void0("hlt");
                            let after = self.f.new_block();
                            self.f.switch_to_block(after);
                            let dest_ty = self.place_ty(destination);
                            let layout = self.layout_of(dest_ty);
                            if !layout.is_zst() {
                                let (addr, _) = self.place_addr(destination);
                                let mut off = 0;
                                while off + 8 <= layout.size.bytes() {
                                    let a = self.add_off(addr.clone(), off);
                                    self.store_typed(a, QbeType::I64, QbeValue::Int(0));
                                    off += 8;
                                }
                                while off < layout.size.bytes() {
                                    let a = self.add_off(addr.clone(), off);
                                    self.store_typed(a, QbeType::I8, QbeValue::Int(0));
                                    off += 1;
                                }
                            }
                            let _ = other;
                            match target {
                                Some(t) => {
                                    let b = self.blocks[t.index()];
                                    self.f.jmp(b);
                                }
                                None => self.f.emit_void0("hlt"),
                            }
                            return;
                        }
                    }
                    match target {
                        Some(t) => {
                            let b = self.blocks[t.index()];
                            self.f.jmp(b);
                        }
                        None => self.f.emit_void0("hlt"),
                    }
                    return;
                }
                if let ty::InstanceKind::Intrinsic(def_id) = instance.def {
                    let name = self.tcx.item_name(def_id).to_string();
                    self.codegen_intrinsic(&name, args, destination, target, span);
                    return;
                }
                let sig = callee_ty.fn_sig(self.tcx).skip_binder();
                let extra = self.call_extra_args(args, sig.inputs().len());
                let abi = common::FullyMonomorphizedLayoutCx(self.tcx)
                    .fn_abi_of_instance(instance, extra);
                (
                    abi,
                    Some(self.tcx.symbol_name(instance).name.to_string()),
                    None,
                    Some(instance),
                )
            }
            ty::FnPtr(..) => {
                let poly = callee_ty.fn_sig(self.tcx);
                let sig = poly.skip_binder();
                let extra = self.call_extra_args(args, sig.inputs().len());
                let abi =
                    common::FullyMonomorphizedLayoutCx(self.tcx).fn_abi_of_fn_ptr(poly, extra);
                let value = self.operand_scalar(func);
                (abi, None, Some(value), None)
            }
            other => self.tcx.sess.dcx().span_fatal(
                span,
                format!("qbe-mbt: unsupported call target type {other:?}"),
            ),
        };
        let needs_tramp = crate::abi::is_c_abi(fn_abi.conv)
            && fn_abi.args.iter().skip(1).any(|a| {
                matches!(a.mode, rustc_target::callconv::PassMode::Indirect { .. })
                    && a.layout.size.bytes() > 16
            });
        if needs_tramp {
            self.codegen_call_tramp(
                fn_abi,
                direct_name.clone(),
                callee_value.clone(),
                args,
                destination,
                target,
            );
            return;
        }
        if let Some(instance) = instance_opt {
            self.pending_drop_glue.borrow_mut().push(instance);
        }
        if let Some(instance) = instance_opt
            && matches!(
                instance.def,
                ty::InstanceKind::Shim(ty::ShimKind::DropGlue(_, None))
            )
        {
            // A call to the drop glue of a type without drop glue is a no-op.
            match target {
                Some(t) => {
                    let b = self.blocks[t.index()];
                    self.f.jmp(b);
                }
                None => self.f.emit_void0("hlt"),
            }
            return;
        }
        if let Some(instance) = instance_opt
            && matches!(instance.def, ty::InstanceKind::Virtual(..))
        {
            self.codegen_virtual_call(fn_abi, instance, args, destination, target, span);
            return;
        }
        if self.hfa_count(fn_abi).is_some() && abi::ret_agg_info(fn_abi).is_none() {
            if let Some(name) = direct_name.as_deref() {
                self.codegen_hfa_call(name, fn_abi, args, destination, target);
                return;
            }
        }
        let callee_sig = callee_ty.fn_sig(self.tcx);
        let rust_call = callee_sig.skip_binder().abi() == rustc_abi::ExternAbi::RustCall;

        // A RustCall (closure) call has MIR arguments [env, packed_args_tuple];
        // the ABI signature describes the unpacked tuple fields, with the
        // environment as the first argument.
        let mut flat_len = args.len();
        let mut pack_place = None;
        if rust_call {
            if args.len() != 2 {
                self.fatal("qbe-mbt: rust-call ABI requires exactly two MIR arguments");
            }
            let tuple_ty = self.monomorphize(self.operand_ty(&args[1]));
            let tuple_len = match tuple_ty.kind() {
                ty::Tuple(tys) => tys.len(),
                _ => self.fatal("qbe-mbt: rust-call packed argument is not a tuple"),
            };
            flat_len = 1 + tuple_len;
            match &args[1] {
                Operand::Copy(place) | Operand::Move(place) => {
                    if tuple_len != 0 {
                        pack_place = Some(*place);
                    }
                }
                Operand::Constant(_) => {
                    if tuple_len != 0 {
                        self.fatal(
                            "qbe-mbt: rust-call packed constant tuple is not implemented yet (M3)",
                        );
                    }
                }
                Operand::RuntimeChecks(_) => {
                    self.fatal("qbe-mbt: rust-call packed argument from RuntimeChecks")
                }
            }
        }
        let extra_caller_location = fn_abi.args.len() == flat_len + 1;
        if fn_abi.args.len() != flat_len && !extra_caller_location {
            self.tcx.sess.dcx().span_fatal(
                span,
                format!(
                    "qbe-mbt: argument count mismatch: FnAbi has {}, flattened MIR has {}; callee type {:?}, callee {:?}, caller {:?}, span {:?}",
                    fn_abi.args.len(),
                    flat_len,
                    callee_ty,
                    direct_name,
                    self.tcx.def_path_str(self.instance.def_id()),
                    span
                ),
            );
        }
        let mut call_args: Vec<(QbeType, QbeValue)> = Vec::new();
        let sig = abi::signature(self.tcx, fn_abi);
        if sig.sret {
            let (addr, _ty) = self.place_addr(destination);
            call_args.push((QbeType::Ptr, addr));
        }
        let (pack_addr, pack_layout, pack_tys) = match pack_place {
            Some(place) => {
                let (addr, _ty) = self.place_addr(place);
                let tuple_ty = self.place_ty(place);
                let layout = self.layout_of(tuple_ty);
                let tys = match tuple_ty.kind() {
                    ty::Tuple(tys) => *tys,
                    _ => self.fatal("qbe-mbt: rust-call packed argument is not a tuple"),
                };
                (Some(addr), Some(layout), Some(tys))
            }
            None => (None, None, None),
        };
        let variadic_fixed = if fn_abi.c_variadic && !rust_call {
            Some(callee_ty.fn_sig(self.tcx).skip_binder().inputs().len())
        } else {
            None
        };
        let mut var_boundary: Option<usize> = None;
        for idx in 0..flat_len {
            if variadic_fixed == Some(idx) {
                var_boundary = Some(call_args.len());
            }
            let arg_abi = &fn_abi.args[idx];
            let operand_src = if rust_call && idx > 0 {
                None
            } else {
                Some(&args[idx])
            };
            let field = if rust_call && idx > 0 {
                Some(idx - 1)
            } else {
                None
            };
            let field_info = field.map(|i| {
                let layout = pack_layout.unwrap();
                let addr =
                    self.add_off(pack_addr.clone().unwrap(), layout.fields.offset(i).bytes());
                let ty = pack_tys.unwrap()[i];
                (addr, ty)
            });
            match crate::abi::arg_mode(self.tcx, arg_abi, crate::abi::is_c_abi(fn_abi.conv)) {
                QbeArgMode::Ignore => {}
                QbeArgMode::Direct(t) => {
                    let src_ty = match operand_src {
                        Some(op) => self.operand_ty(op),
                        None => field_info.as_ref().unwrap().1,
                    };
                    if common::ty_scalar_qbe_type(self.tcx, src_ty).is_none() {
                        self.fatal(format!(
                            "qbe-mbt: Direct arg {} mode {:?} abi_layout={} source type {} in call to {:?} from {}; inst={:?} conv={:?}; rust_call={}, flat_len={}, abi_args={}, callee_ty={:?}, arg_tys={:?}",
                            idx,
                            arg_abi.mode,
                            arg_abi.layout.ty,
                            src_ty,
                            direct_name,
                            self.tcx.def_path_str(self.instance.def_id()),
                            instance_opt.map(|i| i.def),
                            fn_abi.conv,
                            rust_call,
                            flat_len,
                            fn_abi.args.len(),
                            callee_ty,
                            args.iter().map(|op| self.operand_ty(op).to_string()).collect::<Vec<_>>()
                        ));
                    }
                    let v = match operand_src {
                        Some(op) => self.operand_scalar(op),
                        None => {
                            let addr = field_info.unwrap().0;
                            self.load_typed(addr, t)
                        }
                    };
                    call_args.push((t, v));
                }
                QbeArgMode::Pair(a, b, off) => match operand_src {
                    Some(op) => {
                        let (va, vb) = self.operand_pair(op, a, b, off);
                        call_args.push((a, va));
                        call_args.push((b, vb));
                    }
                    None => {
                        let addr = field_info.unwrap().0;
                        let va = self.load_typed(addr.clone(), a);
                        let addr_b = self.add_off(addr, off.bytes());
                        let vb = self.load_typed(addr_b, b);
                        call_args.push((a, va));
                        call_args.push((b, vb));
                    }
                },
                QbeArgMode::Cast {
                    unit,
                    unit_size,
                    count,
                    base_offset,
                } => {
                    let base = match operand_src {
                        Some(op) => match op {
                            Operand::Copy(place) | Operand::Move(place) => self.place_addr(*place).0,
                            _ => self.fatal(
                                "qbe-mbt: cast ABI argument from a constant is not implemented yet (M4)",
                            ),
                        },
                        None => field_info.unwrap().0,
                    };
                    for i in 0..count {
                        let off = base_offset + i as u64 * unit_size;
                        let addr = self.add_off(base.clone(), off);
                        let v = self.load_cast_reg(addr, unit, unit_size);
                        call_args.push((unit, v));
                    }
                }
                QbeArgMode::Aggregate { name } => {
                    // Passed by value in integer registers (e.g. i128) or through
                    // the stack copy QBE makes for larger aggregates. Either way
                    // the caller passes the address of the value annotated with
                    // the aggregate class.
                    self.note_agg_type(&name);
                    self.agg_arg_names.push_back(name);
                    let addr = match operand_src {
                        Some(op) => match op {
                            Operand::Copy(p) | Operand::Move(p) => self.place_addr(*p).0,
                            Operand::Constant(_) => {
                                let ty = self.operand_ty(op);
                                if self.is_i128_ty(ty) {
                                    self.operand_i128(op)
                                } else {
                                    self.fatal(
                                        "qbe-mbt: aggregate argument from a non-i128 constant",
                                    )
                                }
                            }
                            _ => self.fatal("qbe-mbt: aggregate argument from unsupported operand"),
                        },
                        None => field_info.unwrap().0,
                    };
                    call_args.push((QbeType::I128, addr));
                }
                QbeArgMode::Indirect => {
                    match operand_src {
                        Some(op) => {
                            let place = match op {
                                Operand::Move(place) => *place,
                                Operand::Copy(place) => {
                                    // A by-reference (Indirect) argument transfers
                                    // a value the callee owns. For Copy operands
                                    // the caller must pass a temporary so callee
                                    // writes cannot be observed through the
                                    // original place.
                                    let (src, src_ty) = self.place_addr(*place);
                                    let layout = self.layout_of(src_ty);
                                    let tmp = self.f.emit_alloc(
                                        layout.size.bytes().max(1),
                                        layout.align.bytes().max(1),
                                    );
                                    self.copy_place(tmp.clone(), src, layout.size.bytes());
                                    call_args.push((QbeType::Ptr, tmp));
                                    continue;
                                }
                                Operand::Constant(c) => {
                                    let ty = self.operand_ty(op);
                                    if self.is_i128_ty(ty) {
                                        let addr = self.operand_i128(op);
                                        call_args.push((QbeType::Ptr, addr));
                                        continue;
                                    }
                                    let typing_env = ty::TypingEnv::fully_monomorphized();
                                    let konst = self.monomorphize(c.const_);
                                    let cv = konst
                                        .eval(self.tcx, typing_env, c.span)
                                        .unwrap_or_else(|err| {
                                            self.tcx.sess.dcx().span_fatal(
                                                c.span,
                                                format!(
                                                    "qbe-mbt: constant evaluation failed: {err:?}"
                                                ),
                                            )
                                        });
                                    let addr = match cv {
                                        ConstValue::Indirect { alloc_id, offset } => {
                                            let base = QbeValue::Global(
                                                self.consts.add_alloc(alloc_id),
                                            );
                                            if offset.bytes() == 0 {
                                                base
                                            } else {
                                                self.f.emit_bin(
                                                    "add",
                                                    QbeType::Ptr,
                                                    base,
                                                    QbeValue::Int(offset.bytes() as i64),
                                                )
                                            }
                                        }
                                        ConstValue::ZeroSized => QbeValue::Int(0),
                                        ConstValue::Scalar(_) => {
                                            let layout = self.layout_of(ty);
                                            let tmp = self.f.emit_alloc(
                                                layout.size.bytes().max(1),
                                                layout.align.bytes().max(1),
                                            );
                                            let v = self.const_value(cv, ty);
                                            self.store_typed(
                                                tmp.clone(),
                                                self.qbe_type_of(ty),
                                                v,
                                            );
                                            tmp
                                        }
                                        other => self.fatal(format!(
                                            "qbe-mbt: indirect call argument constant {other:?} is not supported"
                                        )),
                                    };
                                    call_args.push((QbeType::Ptr, addr));
                                    continue;
                                }
                                Operand::RuntimeChecks(_) => {
                                    self.fatal("qbe-mbt: indirect call argument from RuntimeChecks")
                                }
                            };
                            let (addr, _ty) = self.place_addr(place);
                            call_args.push((QbeType::Ptr, addr));
                        }
                        None => {
                            let (addr, ty) = field_info.unwrap();
                            let is_move = matches!(&args[1], Operand::Move(_));
                            if is_move {
                                call_args.push((QbeType::Ptr, addr));
                            } else {
                                let layout = self.layout_of(ty);
                                let tmp = self.f.emit_alloc(
                                    layout.size.bytes().max(1),
                                    layout.align.bytes().max(1),
                                );
                                self.copy_place(tmp.clone(), addr, layout.size.bytes());
                                call_args.push((QbeType::Ptr, tmp));
                            }
                        }
                    }
                }
            }
        }
        if extra_caller_location {
            let loc = match self.caller_location.clone() {
                Some(v) => v,
                None => {
                    let cv = self.tcx.span_as_caller_location(span);
                    self.const_value(cv, self.tcx.caller_location_ty())
                }
            };
            call_args.push((QbeType::Ptr, loc));
        }
        if variadic_fixed.is_some() && var_boundary.is_none() {
            var_boundary = Some(call_args.len());
        }
        let ret_agg_info = abi::ret_agg_info(fn_abi);
        // For panic=unwind, a call with a cleanup unwind target becomes an
        // invoke: the emitter records the call-site -> landing-pad mapping.
        let unwind_lbl = if self.unwinds() {
            match unwind {
                mir::UnwindAction::Cleanup(bb) => Some(format!("b{}", self.blocks[bb.index()].0)),
                _ => None,
            }
        } else {
            None
        };
        let result = {
            let mut arg_cls: Vec<(String, QbeValue)> = Vec::with_capacity(call_args.len() + 1);
            for (i, (t, v)) in call_args.iter().enumerate() {
                if Some(i) == var_boundary {
                    arg_cls.push(("...".to_string(), QbeValue::None));
                }
                let cls = if *t == QbeType::I128 {
                    match self.agg_arg_names.pop_front() {
                        Some(name) => {
                            self.note_agg_type(&name);
                            format!(":{name}")
                        }
                        None => self.qbe_class_token(*t),
                    }
                } else {
                    self.qbe_class_token(*t)
                };
                arg_cls.push((cls, v.clone()));
            }
            if Some(call_args.len()) == var_boundary {
                arg_cls.push(("...".to_string(), QbeValue::None));
            }
            let ret = if let Some((name, _size, body)) = &ret_agg_info {
                self.pending_types
                    .borrow_mut()
                    .push((name.clone(), body.clone()));
                Some((QbeType::I64, format!(":{name}")))
            } else {
                sig.ret.map(|t| (t, t.class().to_string()))
            };
            match (&direct_name, &callee_value) {
                (Some(n), _) => self.f.emit_call_agg(n, ret, &arg_cls, unwind_lbl.clone()),
                (None, Some(c)) => {
                    self.f
                        .emit_call_indirect_agg(c.clone(), ret, &arg_cls, unwind_lbl.clone())
                }
                (None, None) => unreachable!(),
            }
        };
        if let Some((_name, size, _body)) = &ret_agg_info {
            if let Some(ptr) = result {
                let (dest_addr, _ty) = self.place_addr(destination);
                self.copy_place(dest_addr, ptr, *size);
            }
        } else if !sig.sret {
            if let Some(result) = result {
                let dest_ty = self.place_ty(destination);
                if !self.layout_of(dest_ty).is_zst() {
                    if let Some((unit, unit_size, offset)) = abi::cast_return_info(self.tcx, fn_abi)
                    {
                        let (addr, _ty) = self.place_addr(destination);
                        let addr = self.add_off(addr, offset);
                        self.store_cast_reg(addr, unit, unit_size, result);
                    } else {
                        self.write_place(destination, result);
                    }
                }
            }
        }
        match target {
            Some(t) => {
                let b = self.blocks[t.index()];
                self.f.jmp(b);
            }
            None => {
                self.f.emit_void0("hlt");
            }
        }
    }
}

fn align_up(value: u64, align: u64) -> u64 {
    if align <= 1 {
        value
    } else {
        (value + align - 1) & !(align - 1)
    }
}

/// Codegen one monomorphized function into the module.
pub fn codegen_entry_wrapper<'tcx>(
    tcx: TyCtxt<'tcx>,
    cx: &mut CodegenCx<'tcx>,
    cgu: &rustc_middle::mono::CodegenUnit<'tcx>,
) {
    let Some((main_def_id, entry_ty)) = tcx.entry_fn(()) else {
        return;
    };
    let rustc_session::config::EntryFnType::Main { sigpipe } = entry_ty;
    let main_instance = Instance::mono(tcx, main_def_id);
    if main_def_id.is_local()
        && !cgu.contains_item(&rustc_middle::mono::MonoItem::Fn(main_instance))
    {
        return;
    }
    if !main_def_id.is_local() && !cgu.is_primary() {
        return;
    }
    let main_ret_ty = tcx
        .fn_sig(main_def_id)
        .skip_binder()
        .output()
        .no_bound_vars()
        .expect("qbe-mbt: late-bound main return type");
    let main_ret_ty = tcx.normalize_erasing_regions(
        ty::TypingEnv::fully_monomorphized(),
        rustc_middle::ty::Unnormalized::new_wip(main_ret_ty),
    );
    let start_def_id = tcx
        .lang_items()
        .start_fn()
        .unwrap_or_else(|| tcx.sess.dcx().fatal("qbe-mbt: missing start lang item"));
    let start_instance = Instance::expect_resolve(
        tcx,
        ty::TypingEnv::fully_monomorphized(),
        start_def_id,
        tcx.mk_args(&[main_ret_ty.into()]),
        rustc_span::DUMMY_SP,
    );
    let start_abi = crate::common::fn_abi_of_instance(tcx, start_instance);
    let start_sig = crate::abi::signature(tcx, start_abi);
    if start_sig.sret || start_sig.params.len() != 4 {
        tcx.sess
            .dcx()
            .fatal("qbe-mbt: unexpected lang_start signature");
    }
    let entry_name = tcx.sess.target.options.entry_name.to_string();
    if cx.module.contains_function(&entry_name) {
        return;
    }
    let id = cx.module.declare_function(
        &entry_name,
        vec![
            ("p0".to_owned(), QbeType::I32),
            ("p1".to_owned(), QbeType::Ptr),
        ],
        Some(QbeType::I32),
        true,
    );
    let f = cx.module.function_mut(id);
    let b = f.new_block();
    f.switch_to_block(b);
    let argc = QbeValue::Param(0);
    let argv = QbeValue::Param(1);
    let argc_ty = start_sig.params[1].1;
    let argv_ty = start_sig.params[2].1;
    let sigpipe_ty = start_sig.params[3].1;
    let main_ptr = QbeValue::Global(tcx.symbol_name(main_instance).name.to_string());
    let args = vec![
        (start_sig.params[0].1, main_ptr),
        (
            argc_ty,
            cast::int_to_int(f, argc, QbeType::I32, argc_ty, false),
        ),
        (
            argv_ty,
            cast::int_to_int(f, argv, QbeType::Ptr, argv_ty, false),
        ),
        (sigpipe_ty, QbeValue::Int(sigpipe as i64)),
    ];
    let ret = f
        .emit_call(
            &tcx.symbol_name(start_instance).name.to_string(),
            start_sig.ret,
            &args,
        )
        .unwrap_or(QbeValue::Int(0));
    let ret_ty = start_sig.ret.unwrap_or(QbeType::I32);
    let ret = cast::int_to_int(f, ret, ret_ty, QbeType::I32, true);
    f.ret(Some(ret));
}

pub fn codegen_fn<'tcx>(cx: &mut CodegenCx<'tcx>, instance: Instance<'tcx>) {
    codegen_fn_with_linkage(cx, instance, None);
}

pub fn codegen_fn_with_linkage<'tcx>(
    cx: &mut CodegenCx<'tcx>,
    instance: Instance<'tcx>,
    linkage_override: Option<(bool, bool)>,
) {
    let tcx = cx.tcx;
    let name = tcx.symbol_name(instance).name.to_string();
    let mir = tcx.instance_mir(instance.def);
    codegen_fn_with_mir(cx, instance, mir, linkage_override);
}

/// Instances that `mir` calls directly. Used by the driver to follow the
/// callees of instances it adds on top of rustc's mono-item list: those
/// instances' bodies were never seen by the collector, so their callees would
/// otherwise stay undefined at link time.
pub fn callees_of<'tcx>(
    tcx: TyCtxt<'tcx>,
    caller: Instance<'tcx>,
    mir: &mir::Body<'tcx>,
) -> Vec<Instance<'tcx>> {
    let mut out = Vec::new();
    let typing_env = ty::TypingEnv::fully_monomorphized();
    for bb in mir.basic_blocks.iter() {
        let mir::TerminatorKind::Call { func, .. } = &bb.terminator().kind else {
            continue;
        };
        let mir::Operand::Constant(c) = func else {
            continue;
        };
        // When the caller comes from another crate this is its generic body, so
        // the callee's type still mentions the caller's parameters and has to be
        // instantiated first.
        let callee_ty = monomorphize_ty(tcx, caller, c.const_.ty());
        let ty::FnDef(def_id, args) = callee_ty.kind() else {
            continue;
        };
        let Some(args) = args.no_bound_vars() else {
            continue;
        };
        let Ok(Some(instance)) = ty::Instance::try_resolve(tcx, typing_env, *def_id, args) else {
            continue;
        };
        // Intrinsics have no MIR to lower: they are expanded at their call
        // sites, never emitted as functions.
        if matches!(
            instance.def,
            ty::InstanceKind::Intrinsic(_) | ty::InstanceKind::LlvmIntrinsic(_)
        ) {
            continue;
        }
        // A partially substituted instance cannot be codegen'd (mangling it is
        // an ICE), so any leftover parameter rejects the callee.
        let unresolved = instance.args.types().any(|ty| {
            ty.walk().any(|arg| {
                matches!(
                    arg.kind(),
                    ty::GenericArgKind::Type(inner) if matches!(inner.kind(), ty::Param(_))
                )
            })
        });
        if unresolved {
            continue;
        }
        out.push(instance);
    }
    out
}

/// Lower a function that rustc did not put in the mono-item list using the
/// unoptimized MIR. Used for vtable/data references whose optimized_mir query
/// is not available in this instance context.
pub fn codegen_fn_unoptimized<'tcx>(cx: &mut CodegenCx<'tcx>, instance: Instance<'tcx>) {
    let tcx = cx.tcx;
    let def_id = instance.def_id().expect_local();
    let body = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tcx.mir_drops_elaborated_and_const_checked(def_id)
            .borrow()
            .clone()
    }));
    let mir: &'tcx mir::Body<'tcx> = match body {
        Ok(body) => Box::leak(Box::new(body)),
        // The body was already stolen by optimized_mir; the cached query
        // result is still usable.
        Err(_) => tcx.optimized_mir(def_id),
    };
    codegen_fn_with_mir(cx, instance, mir, None);
}

pub fn codegen_fn_with_mir<'tcx>(
    cx: &mut CodegenCx<'tcx>,
    instance: Instance<'tcx>,
    mir: &'tcx mir::Body<'tcx>,
    linkage_override: Option<(bool, bool)>,
) {
    let tcx = cx.tcx;
    match instance.def {
        ty::InstanceKind::Item(_) => {}
        // Compiler-generated shims (drop glue, closure shims, fn-pointer
        // reification, ...) have synthesized MIR, so the normal lowering path
        // handles them. Intrinsics and virtual instances have no MIR.
        ty::InstanceKind::Shim(_) => {}
        other => tcx
            .sess
            .dcx()
            .fatal(format!("qbe-mbt: unsupported instance kind {other:?} (M3)")),
    }
    let symbol = tcx.symbol_name(instance).name.to_string();
    let fn_abi = common::fn_abi_of_instance(tcx, instance);
    // Generic instantiations have linkonce/ODR semantics. Emit them as weak
    // definitions so several crates (core/std/user) may instantiate the same
    // symbol without duplicate-symbol link errors.
    if !instance.args.is_empty() {
        cx.module.mark_weak(&symbol);
    }
    let sig = abi::signature(tcx, fn_abi);
    let attrs = tcx.codegen_instance_attrs(instance.def);
    // rustc_attr_ir is only shipped as rmeta, so match its Linkage by its
    // stable Debug name instead of depending on the crate.
    let linkage = attrs
        .linkage
        .map(|l| format!("{l:?}"))
        .unwrap_or_else(|| "External".to_owned());
    let (export, weak) = linkage_override.unwrap_or_else(|| {
        (
            linkage != "Internal",
            matches!(
                linkage.as_str(),
                "LinkOnceAny" | "LinkOnceODR" | "WeakAny" | "WeakODR"
            ),
        )
    });
    let ret_agg_info = abi::ret_agg_info(fn_abi);
    let fn_id = cx
        .module
        .declare_function(&symbol, sig.params.clone(), sig.ret, export);
    if weak {
        cx.module.mark_weak(&symbol);
    }
    if let Some((name, _size, body)) = &ret_agg_info {
        cx.module.add_type(name, body);
        cx.module.function_mut(fn_id).ret_agg = Some(name.clone());
    }
    // Every aggregate class a parameter mentions needs its `type` declaration.
    for name in sig.param_aggs.iter().flatten() {
        let size: u64 = name.trim_start_matches("qa").parse().unwrap_or(16);
        cx.module.add_type(name, &crate::abi::int_agg_body(size));
    }
    cx.module.function_mut(fn_id).param_aggs = sig.param_aggs.clone();
    if fn_abi.c_variadic {
        cx.module.function_mut(fn_id).vararg = true;
    }
    let pending_drop_glue = cx.pending_drop_glue.clone();
    let f = cx.module.function_mut(fn_id);
    f.set_section(attrs.link_section.map(|s| s.to_string()));
    let mut fx = FunctionCx::new(
        tcx,
        instance,
        mir,
        fn_abi,
        f,
        &mut cx.consts,
        pending_drop_glue,
        cx.c_wrappers.clone(),
        cx.cpp_wrappers.clone(),
        cx.pending_types.clone(),
        sig.sret,
        sig.ret,
        ret_agg_info.as_ref().map(|(n, s, _b)| (n.clone(), *s)),
    );
    fx.codegen_body();
}
