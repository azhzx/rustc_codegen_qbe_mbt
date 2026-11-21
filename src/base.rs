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

/// Per-codegen-unit context.
pub struct CodegenCx<'tcx> {
    pub tcx: TyCtxt<'tcx>,
    pub module: QbeModule,
    pub consts: crate::constant::ConstantCx,
}

impl<'tcx> CodegenCx<'tcx> {
    pub fn new(tcx: TyCtxt<'tcx>, module: QbeModule) -> Self {
        CodegenCx {
            tcx,
            module,
            consts: crate::constant::ConstantCx::new(),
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
    pub local_offsets: Vec<u64>,
    pub local_types: Vec<Ty<'tcx>>,
    pub frame: QbeValue,
    pub blocks: Vec<QbeBlock>,
    pub sret_param: Option<u32>,
    pub indirect_params: Vec<(Local, QbeValue)>,
    pub return_type: Option<QbeType>,
    pub caller_location: Option<QbeValue>,
    pub ret_cast: Option<(QbeType, u64, u64)>,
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

    fn place_addr(&mut self, place: Place<'tcx>) -> (QbeValue, Ty<'tcx>) {
        let mut addr = self.local_addr(place.local);
        let mut ty = self.local_types[place.local.index()];
        let mut variant_idx: Option<VariantIdx> = None;
        for proj in place.projection.iter() {
            match proj {
                mir::ProjectionElem::Deref => {
                    let pointee = match ty.kind() {
                        ty::Ref(_, inner, _) | ty::RawPtr(inner, _) => *inner,
                        other => self.fatal(format!(
                            "qbe-mbt: Deref projection on non-pointer {other:?}"
                        )),
                    };
                    if self.layout_of(pointee).is_sized() {
                        addr = self.load_scalar(addr, ty);
                    } else {
                        // Fat pointer: the data pointer is the first word; the
                        // metadata (length or vtable) is accessed separately.
                        addr = self.f.emit_un("loadl", QbeType::Ptr, addr);
                    }
                    ty = pointee;
                }
                mir::ProjectionElem::Field(field, field_ty) => {
                    let layout = self.layout_of(ty);
                    let layout = match variant_idx {
                        Some(variant) => layout.for_variant(
                            &crate::common::FullyMonomorphizedLayoutCx(self.tcx),
                            variant,
                        ),
                        None => layout,
                    };
                    let off = layout.fields.offset(field.index()).bytes();
                    addr = self.add_off(addr, off);
                    ty = field_ty;
                }
                mir::ProjectionElem::Index(index_local) => {
                    let elem_ty = match ty.builtin_index() {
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
                }
                mir::ProjectionElem::ConstantIndex {
                    offset,
                    min_length,
                    from_end,
                } => {
                    let elem_ty = match ty.builtin_index() {
                        Some(t) => t,
                        None => self.fatal("qbe-mbt: ConstantIndex on a non-array type"),
                    };
                    let elem_size = self.layout_of(elem_ty).size.bytes();
                    let index = if from_end {
                        min_length - offset
                    } else {
                        offset
                    };
                    addr = self.add_off(addr, index * elem_size);
                    ty = elem_ty;
                }
                mir::ProjectionElem::Downcast(_, variant) => {
                    variant_idx = Some(variant);
                }
                mir::ProjectionElem::Subslice { .. }
                | mir::ProjectionElem::OpaqueCast(_)
                | mir::ProjectionElem::UnwrapUnsafeBinder(_)
                | mir::ProjectionElem::PhantomDeref => {
                    // FIXME(qbe-mbt): DST/slice projections (M3).
                    self.fatal("qbe-mbt: this place projection is not implemented yet (M3)");
                }
            }
        }
        (addr, self.monomorphize(ty))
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
            QbeType::I128 => self.fatal("qbe-mbt: i128 loads are not implemented yet (M2)"),
        }
    }

    fn load_scalar(&mut self, addr: QbeValue, ty: Ty<'tcx>) -> QbeValue {
        if self.layout_of(ty).is_zst() {
            return QbeValue::Int(0);
        }
        let qbe_ty = self.qbe_type_of(ty);
        let op = self.load_op(qbe_ty, common::ty_is_signed(ty));
        self.f.emit_un(op, qbe_ty, addr)
    }

    fn store_scalar(&mut self, addr: QbeValue, ty: Ty<'tcx>, val: QbeValue) {
        if self.layout_of(ty).is_zst() {
            return;
        }
        let op = match self.qbe_type_of(ty) {
            QbeType::I8 => "storeb",
            QbeType::I16 => "storeh",
            QbeType::I32 => "storew",
            QbeType::I64 | QbeType::Ptr => "storel",
            QbeType::F32 => "stores",
            QbeType::F64 => "stored",
            QbeType::I128 => self.fatal("qbe-mbt: i128 stores are not implemented yet (M2)"),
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
                        self.fatal(
                            "qbe-mbt: 128-bit scalar constants are not implemented yet (M2)",
                        );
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
                        rustc_abi::Primitive::Pointer(_) => self.fatal(
                            "qbe-mbt: pointer-valued scalar constants are not implemented yet (M2)",
                        ),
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
                            QbeValue::Global(self.tcx.symbol_name(instance).name.to_string())
                        }
                        GlobalAlloc::Static(def_id) => {
                            QbeValue::Global(self.consts.add_static(self.tcx, def_id))
                        }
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
            QbeType::I128 => unreachable!(),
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
        sret: bool,
        return_type: Option<QbeType>,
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
        // Allocate at least 16 bytes so the frame base is valid and 8-aligned.
        let total = align_up(off.max(16), max_align.max(8));

        let blocks: Vec<QbeBlock> = (0..mir.basic_blocks.len()).map(|_| f.new_block()).collect();
        f.switch_to_block(blocks[0]);
        let frame = f.emit_alloc(total, max_align.max(8));

        let mut fx = FunctionCx {
            tcx,
            instance,
            mir,
            fn_abi,
            f,
            consts,
            local_offsets,
            local_types,
            frame,
            blocks,
            sret_param: if sret { Some(0) } else { None },
            indirect_params: Vec::new(),
            return_type,
            caller_location: None,
            ret_cast: abi::cast_return_info(tcx, fn_abi),
        };

        // Store the incoming parameter values into their MIR argument locals so
        // the rest of the MIR can treat every local uniformly as memory.
        let mut cursor = if sret { 1 } else { 0 };
        let requires_caller_location = instance.def.requires_caller_location(tcx);
        let regular_args = fn_abi.args.len() - usize::from(requires_caller_location);
        for (i, arg) in fn_abi.args.iter().take(regular_args).enumerate() {
            let local = Local::new(1 + i);
            match crate::abi::arg_mode(tcx, arg) {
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
                QbeArgMode::Indirect => {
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
            QbeType::I128 => self.fatal("qbe-mbt: i128 stores are not implemented yet (M2)"),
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
                mir::ProjectionElem::Subslice { .. }
                | mir::ProjectionElem::OpaqueCast(_)
                | mir::ProjectionElem::UnwrapUnsafeBinder(_)
                | mir::ProjectionElem::PhantomDeref => {
                    self.fatal("qbe-mbt: unsupported projection in place_ty (M3)")
                }
            }
        }
        self.monomorphize(ty)
    }

    fn codegen_body(&mut self) {
        for (bb, data) in self.mir.basic_blocks.iter_enumerated() {
            self.f.switch_to_block(self.blocks[bb.index()]);
            for stmt in &data.statements {
                self.codegen_statement(stmt);
            }
            let term = data.terminator();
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
                if common::ty_scalar_qbe_type(self.tcx, ty).is_some() {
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
            mir::StatementKind::Intrinsic(_) => {
                // FIXME(qbe-mbt): intrinsics (M2/M3).
                self.fatal("qbe-mbt: intrinsic statements are not implemented yet (M2)");
            }
            other => {
                self.fatal(format!("qbe-mbt: unsupported MIR statement {other:?} (M2)"));
            }
        }
    }

    fn copy_place(&mut self, dst: QbeValue, src: QbeValue, size: u64) {
        if size == 0 {
            return;
        }
        self.f.emit_blit(dst, src, size);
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
        let (addr, _ty) = self.place_addr(place);
        self.store_typed(dst.clone(), a_qbe, addr);
        let is_deref = place
            .projection
            .last()
            .is_some_and(|p| matches!(p, mir::ProjectionElem::Deref));
        if !is_deref || place.projection.len() != 1 {
            self.fatal(
                "qbe-mbt: unsized reference metadata from a projected place is not implemented yet (M3)",
            );
        }
        let base = self.local_addr(place.local);
        let meta_addr = self.add_off(base, b_off.bytes());
        let meta = self.load_typed(meta_addr, b_qbe);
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
                self.codegen_with_overflow(*op, a, b, dst, layout);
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
                    mir::CastKind::PointerCoercion(
                        rustc_middle::ty::adjustment::PointerCoercion::Unsize,
                        _
                    )
                ) {
                    // Unsizing to a slice or trait object: data pointer plus
                    // length/vtable metadata.
                    let from_ty = self.operand_ty(op);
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
                    let ptr = self.operand_scalar(op);
                    self.store_typed(dst.clone(), a_ty, ptr);
                    let meta = match dst_pointee.kind() {
                        ty::Slice(_) => {
                            let len = match src_pointee.kind() {
                                ty::Array(_, len) => {
                                    (*len).try_to_target_usize(self.tcx).unwrap_or_else(|| {
                                        self.fatal("qbe-mbt: array length is not a usize")
                                    })
                                }
                                other => {
                                    self.fatal(format!("qbe-mbt: unsizing slice from {other:?}"))
                                }
                            };
                            QbeValue::Int(len as i64)
                        }
                        ty::Dynamic(predicates, _) => {
                            let trait_ref =
                                predicates.iter().find_map(|pred| match pred.skip_binder() {
                                    ty::ExistentialPredicate::Trait(trait_ref) => Some(trait_ref),
                                    _ => None,
                                });
                            let alloc_id = self.tcx.vtable_allocation((src_pointee, trait_ref));
                            let symbol = self.consts.add_alloc(alloc_id);
                            QbeValue::Global(symbol)
                        }
                        other => self.fatal(format!(
                            "qbe-mbt: unsizing cast to unsupported pointee {other:?}"
                        )),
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
                    _ => self.tcx.sess.dcx().span_fatal(
                        span,
                        "qbe-mbt: aggregate reinterpret cast of a constant is not implemented yet (M2)",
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
                            _ => self.fatal(
                                "qbe-mbt: array repeat of a constant aggregate is not implemented yet (M3)",
                            ),
                        }
                    }
                }
            }
            mir::Rvalue::Aggregate(kind, ops) => {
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
                    if common::ty_scalar_qbe_type(self.tcx, operand_ty).is_some() {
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
                // An aggregate whose ABI representation is a single scalar
                // (newtype structs, single-field variants, niche-encoded
                // enums) is represented by that scalar.
                if common::ty_scalar_qbe_type(self.tcx, target_ty).is_some() {
                    if ops.len() == 1 {
                        return self.operand_scalar(ops.iter().next().unwrap());
                    }
                    let layout = self.layout_of(target_ty);
                    let variant = match &**kind {
                        mir::AggregateKind::Adt(_, variant, _, _, _) => Some(*variant),
                        _ => None,
                    };
                    return match &layout.variants {
                        rustc_abi::Variants::Single { .. } => QbeValue::Int(0),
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
            mir::Rvalue::ThreadLocalRef(_) => {
                // FIXME(qbe-mbt): thread-local statics need QBE thread data (M4).
                self.fatal("qbe-mbt: thread-local references are not implemented yet (M4)");
            }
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
            let (addr, ty) = self.place_addr(place);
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
            mir::UnOp::Not => self.f.emit_bin("xor", qbe_ty, v, QbeValue::Int(-1)),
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
                    let name = if matches!(op, mir::BinOp::Div) {
                        "div"
                    } else {
                        "rem"
                    };
                    self.f.emit_bin(name, qbe_ty, va, vb)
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
                let b_w = if self.wide_ty(qbe_ty) == QbeType::I64 {
                    cast::truncate_int(
                        self.f,
                        vb,
                        self.qbe_type_of(self.operand_ty(b)),
                        QbeType::I32,
                    )
                } else {
                    cast::canon_to_w(self.f, vb, self.qbe_type_of(self.operand_ty(b)), false)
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

    fn codegen_terminator(&mut self, kind: &mir::TerminatorKind<'tcx>, span: Span) {
        match kind {
            mir::TerminatorKind::Goto { target, .. } => {
                let b = self.blocks[target.index()];
                self.f.jmp(b);
            }
            mir::TerminatorKind::Return => {
                if self.sret_param.is_some() {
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
            mir::TerminatorKind::UnwindResume | mir::TerminatorKind::UnwindTerminate(_) => {
                // FIXME(qbe-mbt): unwinding is not supported (panic=abort only).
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
            mir::TerminatorKind::SwitchInt { discr, targets } => {
                self.codegen_switchint(discr, targets);
            }
            mir::TerminatorKind::Call {
                func,
                args,
                destination,
                target,
                ..
            } => {
                let args: Vec<Operand<'tcx>> = args.iter().map(|arg| arg.node.clone()).collect();
                self.codegen_call(func, &args, *destination, *target, span);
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
                let expected_val = QbeValue::Int(i64::from(*expected));
                let eq = self.f.emit_bin("ceqw", QbeType::I32, v, expected_val);
                let panic_blk = self.f.new_block();
                let target_blk = self.blocks[target.index()];
                self.f.jnz(eq, target_blk, panic_blk);
                self.f.switch_to_block(panic_blk);
                // FIXME(qbe-mbt): on failure rustc calls the panic machinery
                // (panic_bounds_check / panic / panic_const). The M1 backend
                // traps instead; the message and unwinding differ (M2).
                let _ = msg;
                self.f.emit_void0("hlt");
            }
            mir::TerminatorKind::Drop {
                place,
                target,
                replace: _,
                ..
            } => {
                let ty = self.place_ty(*place);
                let drop_instance = ty::Instance::resolve_drop_glue(self.tcx, ty);
                if let ty::InstanceKind::Shim(ty::ShimKind::DropGlue(_, None)) = drop_instance.def {
                    // A type without drop glue needs no code.
                } else {
                    let fn_abi = common::fn_abi_of_instance(self.tcx, drop_instance);
                    let sig = abi::signature(self.tcx, fn_abi);
                    let name = self.tcx.symbol_name(drop_instance).name.to_string();
                    let (addr, _) = self.place_addr(*place);
                    if sig.sret || sig.params.len() != 1 {
                        self.fatal(format!(
                            "qbe-mbt: unexpected drop glue signature for {ty}: {fn_abi:?}"
                        ));
                    }
                    let arg_ty = sig.params[0].1;
                    self.f.emit_call(&name, sig.ret, &[(arg_ty, addr)]);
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

    fn codegen_call(
        &mut self,
        func: &Operand<'tcx>,
        args: &[Operand<'tcx>],
        destination: Place<'tcx>,
        target: Option<BasicBlock>,
        span: Span,
    ) {
        let callee_ty = self.operand_ty(func);
        let (fn_abi, direct_name, callee_value) = match callee_ty.kind() {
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
                let sig = callee_ty.fn_sig(self.tcx).skip_binder();
                let extra = self.call_extra_args(args, sig.inputs().len());
                let abi = common::FullyMonomorphizedLayoutCx(self.tcx)
                    .fn_abi_of_instance(instance, extra);
                (
                    abi,
                    Some(self.tcx.symbol_name(instance).name.to_string()),
                    None,
                )
            }
            ty::FnPtr(..) => {
                let poly = callee_ty.fn_sig(self.tcx);
                let sig = poly.skip_binder();
                let extra = self.call_extra_args(args, sig.inputs().len());
                let abi =
                    common::FullyMonomorphizedLayoutCx(self.tcx).fn_abi_of_fn_ptr(poly, extra);
                let value = self.operand_scalar(func);
                (abi, None, Some(value))
            }
            other => self.tcx.sess.dcx().span_fatal(
                span,
                format!("qbe-mbt: unsupported call target type {other:?}"),
            ),
        };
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
        for idx in 0..flat_len {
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
            match crate::abi::arg_mode(self.tcx, arg_abi) {
                QbeArgMode::Ignore => {}
                QbeArgMode::Direct(t) => {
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
                                Operand::Constant(_) => self.fatal(
                                    "qbe-mbt: indirect call argument from a constant is not implemented yet (M2)",
                                ),
                                Operand::RuntimeChecks(_) => self.fatal(
                                    "qbe-mbt: indirect call argument from RuntimeChecks",
                                ),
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
        let result = match (&direct_name, &callee_value) {
            (Some(name), _) => self.f.emit_call(name, sig.ret, &call_args),
            (None, Some(callee)) => self
                .f
                .emit_call_indirect(callee.clone(), sig.ret, &call_args),
            (None, None) => unreachable!(),
        };
        if !sig.sret {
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
pub fn codegen_fn<'tcx>(cx: &mut CodegenCx<'tcx>, instance: Instance<'tcx>) {
    let tcx = cx.tcx;
    match instance.def {
        ty::InstanceKind::Item(_) => {}
        // Drop glue has compiler-generated MIR (calls to the Drop impl and to
        // the drop glue of the fields), so the normal lowering path works.
        ty::InstanceKind::Shim(ty::ShimKind::DropGlue(_, Some(_))) => {}
        // FIXME(qbe-mbt): other shims (closures, vtable shims, generator
        // shims) and intrinsics need dedicated lowering (M3).
        other => tcx
            .sess
            .dcx()
            .fatal(format!("qbe-mbt: unsupported instance kind {other:?} (M3)")),
    }
    let mir = tcx.instance_mir(instance.def);
    let symbol = tcx.symbol_name(instance).name.to_string();
    let fn_abi = common::fn_abi_of_instance(tcx, instance);
    let sig = abi::signature(tcx, fn_abi);
    // FIXME(qbe-mbt): weak/linkonce/visibility-aware linkage and local vs
    // exported symbol decisions (M4). Exporting everything links correctly for
    // single-crate programs but can produce duplicate strong symbols when
    // several crates instantiate the same generic.
    let fn_id = cx
        .module
        .declare_function(&symbol, sig.params.clone(), sig.ret, true);
    let f = cx.module.function_mut(fn_id);
    let mut fx = FunctionCx::new(
        tcx,
        instance,
        mir,
        fn_abi,
        f,
        &mut cx.consts,
        sig.sret,
        sig.ret,
    );
    fx.codegen_body();
}
