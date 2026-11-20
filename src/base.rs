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
use rustc_middle::ty::layout::HasTypingEnv;
use rustc_target::callconv::FnAbi;

use crate::abi::{self, QbeArgMode};
use crate::cast;
use crate::common;
use crate::module::{QbeFunction, QbeModule, QbeType, QbeValue};
use crate::prelude::*;

/// Per-codegen-unit context.
pub struct CodegenCx<'tcx> {
    pub tcx: TyCtxt<'tcx>,
    pub module: QbeModule,
}

impl<'tcx> CodegenCx<'tcx> {
    pub fn new(tcx: TyCtxt<'tcx>, module: QbeModule) -> Self {
        CodegenCx { tcx, module }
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
    pub data: Vec<String>,
    pub next_data: u32,
    pub local_offsets: Vec<u64>,
    pub frame: QbeValue,
    pub blocks: Vec<QbeBlock>,
    pub sret_param: Option<u32>,
    pub indirect_params: Vec<(Local, QbeValue)>,
    pub return_type: Option<QbeType>,
}

impl<'a, 'tcx> FunctionCx<'a, 'tcx> {
    fn layout_of(&self, ty: Ty<'tcx>) -> TyAndLayout<'tcx> {
        common::layout_of(self.tcx, ty)
    }

    fn qbe_type_of(&self, ty: Ty<'tcx>) -> QbeType {
        match common::ty_scalar_qbe_type(self.tcx, ty) {
            Some(t) => t,
            None => self
                .tcx
                .sess
                .dcx()
                .fatal(format!("qbe-mbt: type {ty} is not a supported scalar")),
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
        let mut ty = self.mir.local_decls[place.local].ty;
        for proj in place.projection.iter() {
            match proj {
                mir::ProjectionElem::Deref => {
                    addr = self.load_scalar(addr, ty);
                    ty = match ty.kind() {
                        ty::Ref(_, inner, _) | ty::RawPtr(inner, _) => *inner,
                        other => self.fatal(format!(
                            "qbe-mbt: Deref projection on non-pointer {other:?}"
                        )),
                    };
                }
                mir::ProjectionElem::Field(field, field_ty) => {
                    let layout = self.layout_of(ty);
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
                mir::ProjectionElem::Subslice { .. }
                | mir::ProjectionElem::Downcast(_, _)
                | mir::ProjectionElem::OpaqueCast(_)
                | mir::ProjectionElem::UnwrapUnsafeBinder(_)
                | mir::ProjectionElem::PhantomDeref => {
                    // FIXME(qbe-mbt): DST/slice/enum projections (M2/M3).
                    self.fatal("qbe-mbt: this place projection is not implemented yet (M2)");
                }
            }
        }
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
            Operand::Constant(c) => c.const_.ty(),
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
                let cv = match c.const_.eval(self.tcx, typing_env, c.span) {
                    Ok(cv) => cv,
                    Err(err) => self.tcx.sess.dcx().span_fatal(
                        c.span,
                        format!("qbe-mbt: constant evaluation failed: {err:?}"),
                    ),
                };
                self.const_value(cv, c.const_.ty())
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
                rustc_middle::mir::interpret::Scalar::Ptr(_, _) => {
                    // FIXME(qbe-mbt): pointer constants (function pointers,
                    // references to statics) need data symbol emission (M2).
                    self.fatal("qbe-mbt: pointer constants are not implemented yet (M2)")
                }
            },
            ConstValue::ZeroSized => QbeValue::Int(0),
            // FIXME(qbe-mbt): ByRef / Indirect / Slice constants (aggregates,
            // strings) require data allocation (M2/M3).
            _ => self.fatal("qbe-mbt: aggregate constants are not implemented yet (M2)"),
        }
    }

    /// Emit a float constant through a module data item so its exact bits are
    /// preserved (QBE float literals are decimal and would lose NaN payloads).
    fn float_const(&mut self, qbe_ty: QbeType, bits: u128) -> QbeValue {
        let id = self.next_data;
        self.next_data += 1;
        let name = format!(
            "__qbe_mbt_c{}_{}",
            self.instance.def_id().index.as_usize(),
            id
        );
        let data = match qbe_ty {
            QbeType::F32 => format!(
                "data {}{} = {{ s {} }}\n",
                String::from("$"),
                name,
                bits as u32 as i32
            ),
            QbeType::F64 => format!(
                "data {}{} = {{ d {} }}\n",
                String::from("$"),
                name,
                bits as u64 as i64
            ),
            _ => unreachable!(),
        };
        self.data.push(data);
        let addr = self.f.emit_un("copy", QbeType::Ptr, QbeValue::Global(name));
        self.f.emit_un("load", qbe_ty, addr)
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
            Operand::Constant(_) => {
                self.fatal("qbe-mbt: ScalarPair constants are not implemented yet (M2)")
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
        sret: bool,
        return_type: Option<QbeType>,
    ) -> Self {
        let mut local_offsets = Vec::with_capacity(mir.local_decls.len());
        let mut off = 0u64;
        let mut max_align = 8u64;
        for decl in &mir.local_decls {
            let layout = common::layout_of(tcx, decl.ty);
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
            data: Vec::new(),
            next_data: 0,
            local_offsets,
            frame,
            blocks,
            sret_param: if sret { Some(0) } else { None },
            indirect_params: Vec::new(),
            return_type,
        };

        // Store the incoming parameter values into their MIR argument locals so
        // the rest of the MIR can treat every local uniformly as memory.
        let mut cursor = if sret { 1 } else { 0 };
        for (i, arg) in fn_abi.args.iter().enumerate() {
            let local = Local::new(1 + i);
            match crate::abi::arg_mode(tcx, arg) {
                QbeArgMode::Ignore => {}
                QbeArgMode::Direct(_t) => {
                    let v = QbeValue::Param(cursor);
                    cursor += 1;
                    let local_ty = mir.local_decls[local].ty;
                    let addr = fx.local_addr(local);
                    fx.store_scalar(addr, local_ty, v);
                }
                QbeArgMode::Pair(a, b, b_off) => {
                    let va = QbeValue::Param(cursor);
                    let vb = QbeValue::Param(cursor + 1);
                    cursor += 2;
                    let local_ty = mir.local_decls[local].ty;
                    let addr = fx.local_addr(local);
                    fx.store_scalar(addr.clone(), local_ty, va);
                    let addr_b = fx.add_off(addr, b_off.bytes());
                    fx.store_typed(addr_b, b, vb);
                    let _ = (a, b);
                }
                QbeArgMode::Indirect => {
                    let v = QbeValue::Param(cursor);
                    cursor += 1;
                    fx.indirect_params.push((local, v));
                }
            }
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
        let mut ty = self.mir.local_decls[place.local].ty;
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
                mir::ProjectionElem::Subslice { .. }
                | mir::ProjectionElem::Downcast(_, _)
                | mir::ProjectionElem::OpaqueCast(_)
                | mir::ProjectionElem::UnwrapUnsafeBinder(_)
                | mir::ProjectionElem::PhantomDeref => {
                    self.fatal("qbe-mbt: unsupported projection in place_ty (M2)")
                }
            }
        }
        ty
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
            mir::StatementKind::SetDiscriminant { .. } => {
                // FIXME(qbe-mbt): enum discriminant writes (M2).
                self.fatal("qbe-mbt: SetDiscriminant is not implemented yet (M2)");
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
        match rvalue {
            mir::Rvalue::Use(op, _) => match op {
                Operand::Copy(src) | Operand::Move(src) => {
                    let (src_addr, src_ty) = self.place_addr(*src);
                    let size = self.layout_of(src_ty).size.bytes();
                    self.copy_place(dst, src_addr, size);
                }
                Operand::Constant(_) => {
                    // FIXME(qbe-mbt): aggregate constants (allocations,
                    // strings, promoted values) require data emission (M2/M3).
                    self.tcx.sess.dcx().span_fatal(
                        span,
                        "qbe-mbt: aggregate constants are not implemented yet (M2)",
                    );
                }
                Operand::RuntimeChecks(_) => {
                    self.fatal("qbe-mbt: RuntimeChecks aggregate operand");
                }
            },
            mir::Rvalue::Aggregate(kind, ops) => {
                match &**kind {
                    mir::AggregateKind::Array(..)
                    | mir::AggregateKind::Tuple
                    | mir::AggregateKind::Closure(_, _) => {}
                    mir::AggregateKind::Adt(_, variant, _args, _user_ty, _field) => {
                        if variant.index() != 0 {
                            // FIXME(qbe-mbt): enum variant construction and
                            // SetDiscriminant (M2).
                            self.tcx.sess.dcx().span_fatal(
                                span,
                                "qbe-mbt: non-zero enum variants are not implemented yet (M2)",
                            );
                        }
                    }
                    other => {
                        self.tcx.sess.dcx().span_fatal(
                            span,
                            format!(
                                "qbe-mbt: aggregate kind {other:?} is not implemented yet (M3)"
                            ),
                        );
                    }
                }
                let array_elem_size = match ty.kind() {
                    ty::Array(elem, _) => Some(self.layout_of(*elem).size.bytes()),
                    _ => None,
                };
                for (i, op) in ops.iter().enumerate() {
                    let off = match array_elem_size {
                        Some(elem_size) => i as u64 * elem_size,
                        None => layout.fields.offset(i).bytes(),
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
                            Operand::Constant(_) => {
                                // FIXME(qbe-mbt): nested aggregate constants.
                                self.tcx.sess.dcx().span_fatal(
                                    span,
                                    "qbe-mbt: aggregate constants are not implemented yet (M2)",
                                );
                            }
                            Operand::RuntimeChecks(_) => {
                                self.fatal("qbe-mbt: RuntimeChecks aggregate operand");
                            }
                        }
                    }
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
            mir::Rvalue::Aggregate(..) => {
                // FIXME(qbe-mbt): aggregate construction (tuples, structs,
                // arrays, enum variants); needs memory lowering (M2).
                self.fatal("qbe-mbt: Rvalue::Aggregate is not implemented yet (M2)");
            }
            mir::Rvalue::ThreadLocalRef(_) => {
                // FIXME(qbe-mbt): thread-local statics need QBE thread data (M4).
                self.fatal("qbe-mbt: thread-local references are not implemented yet (M4)");
            }
            mir::Rvalue::Discriminant(place) => {
                // FIXME(qbe-mbt): enum discriminant read (M2).
                let _ = place;
                self.fatal("qbe-mbt: Rvalue::Discriminant is not implemented yet (M2)");
            }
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
            mir::UnOp::PtrMetadata => {
                // FIXME(qbe-mbt): slice/vtable metadata extraction (M3).
                self.fatal("qbe-mbt: UnOp::PtrMetadata is not implemented yet (M3)");
            }
        }
    }

    fn codegen_cast(
        &mut self,
        kind: mir::CastKind,
        op: &Operand<'tcx>,
        to_ty: Ty<'tcx>,
        span: Span,
    ) -> QbeValue {
        let from_ty = self.operand_ty(op);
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
                } else {
                    match self.return_type {
                        Some(qbe_ty) => {
                            let place = mir::Place::from(mir::RETURN_PLACE);
                            let (addr, ty) = self.place_addr(place);
                            let v = self.load_scalar(addr, ty);
                            let _ = qbe_ty;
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
                // FIXME(qbe-mbt): drop glue calls (M2/M3). Skipping the drop
                // is only correct for types without a destructor.
                let ty = self.place_ty(*place);
                if ty.needs_drop(self.tcx, ty::TypingEnv::fully_monomorphized()) {
                    self.fatal(format!(
                        "qbe-mbt: dropping a place of type {ty} is not implemented yet (M2)"
                    ));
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
                let abi = common::fn_abi_of_instance(self.tcx, instance);
                (
                    abi,
                    Some(self.tcx.symbol_name(instance).name.to_string()),
                    None,
                )
            }
            ty::FnPtr(..) => {
                let poly = callee_ty.fn_sig(self.tcx);
                let abi = common::fn_abi_of_fn_ptr(self.tcx, poly);
                let value = self.operand_scalar(func);
                (abi, None, Some(value))
            }
            other => self.tcx.sess.dcx().span_fatal(
                span,
                format!("qbe-mbt: unsupported call target type {other:?}"),
            ),
        };
        if fn_abi.args.len() != args.len() {
            self.tcx.sess.dcx().span_fatal(
                span,
                format!(
                    "qbe-mbt: argument count mismatch: FnAbi has {}, MIR has {}",
                    fn_abi.args.len(),
                    args.len()
                ),
            );
        }
        let mut call_args: Vec<(QbeType, QbeValue)> = Vec::new();
        let sig = abi::signature(self.tcx, fn_abi);
        if sig.sret {
            let (addr, _ty) = self.place_addr(destination);
            call_args.push((QbeType::Ptr, addr));
        }
        for (arg_abi, op) in fn_abi.args.iter().zip(args.iter()) {
            match crate::abi::arg_mode(self.tcx, arg_abi) {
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
                            // A by-reference (Indirect) argument transfers a value
                            // the callee owns. For Copy operands the caller must
                            // pass a temporary so callee writes cannot be
                            // observed through the original place.
                            let (src, src_ty) = self.place_addr(*place);
                            let layout = self.layout_of(src_ty);
                            let tmp = self
                                .f
                                .emit_alloc(layout.size.bytes().max(1), layout.align.bytes().max(1));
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
            }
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
                    self.write_place(destination, result);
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
pub fn codegen_fn<'tcx>(tcx: TyCtxt<'tcx>, module: &mut QbeModule, instance: Instance<'tcx>) {
    if !matches!(instance.def, ty::InstanceKind::Item(_)) {
        // FIXME(qbe-mbt): shims/intrinsics/virtual instances need their own
        // lowering paths (M2/M3).
        tcx.sess.dcx().fatal(format!(
            "qbe-mbt: unsupported instance kind {:?} (M2)",
            instance.def
        ));
    }
    let mir = tcx.instance_mir(instance.def);
    let symbol = tcx.symbol_name(instance).name.to_string();
    let fn_abi = common::fn_abi_of_instance(tcx, instance);
    let sig = abi::signature(tcx, fn_abi);
    // FIXME(qbe-mbt): weak/linkonce/visibility-aware linkage and local vs
    // exported symbol decisions (M4). Exporting everything links correctly for
    // single-crate programs but can produce duplicate strong symbols when
    // several crates instantiate the same generic.
    let fn_id = module.declare_function(&symbol, sig.params.clone(), sig.ret, true);
    let mut data = Vec::new();
    {
        let f = module.function_mut(fn_id);
        let mut fx = FunctionCx::new(tcx, instance, mir, fn_abi, f, sig.sret, sig.ret);
        fx.codegen_body();
        data = std::mem::take(&mut fx.data);
    }
    for d in data {
        module.add_data(&d);
    }
}
