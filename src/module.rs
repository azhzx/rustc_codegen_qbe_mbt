//! QBE module and function builder.
//!
//! A QbeModule accumulates QBE IL text for one codegen unit: function
//! definitions, data definitions and the symbol declarations they reference.
//! Function bodies are built with QbeFunction, whose instruction methods emit
//! QBE IL lines directly (SSA temporaries are named %t<N> as they are
//! created). This mirrors the role of cranelift_module::Module +
//! cranelift_codegen::ir::Function in cg_clif, with text as the IR.

use std::fmt::Write as _;

/// QBE value classes plus the byte widths Rust needs for memory accesses.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum QbeType {
    I8,
    I16,
    I32,
    I64,
    I128,
    F32,
    F64,
    /// Any pointer (thin or fat data pointer); handled as QBE l.
    Ptr,
}

impl QbeType {
    /// The QBE class letter used on the left of an instruction.
    pub fn class(self) -> &'static str {
        match self {
            QbeType::I32 | QbeType::I8 | QbeType::I16 => "w",
            QbeType::I64 | QbeType::I128 | QbeType::Ptr => "l",
            QbeType::F32 => "s",
            QbeType::F64 => "d",
        }
    }

    pub fn is_float(self) -> bool {
        matches!(self, QbeType::F32 | QbeType::F64)
    }

    pub fn is_int(self) -> bool {
        matches!(
            self,
            QbeType::I8 | QbeType::I16 | QbeType::I32 | QbeType::I64 | QbeType::I128
        )
    }

    /// Size in bytes, or None for fat pointers/i128 (handled as pairs).
    pub fn size(self) -> Option<u64> {
        match self {
            QbeType::I8 => Some(1),
            QbeType::I16 => Some(2),
            QbeType::I32 | QbeType::F32 => Some(4),
            QbeType::I64 | QbeType::F64 | QbeType::Ptr => Some(8),
            QbeType::I128 => Some(16),
        }
    }
}

/// A value in the current function.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum QbeValue {
    Temp(u32),
    Int(i64),
    /// A global symbol reference, written as $name in the IL.
    Global(String),
    /// A thread-local symbol reference, written as "thread $name".
    ThreadGlobal(String),
    /// A function parameter; rendered as %p<i>.
    Param(u32),
    /// An untyped "none" reference (QBE R).
    None,
}

/// A basic block id in the current function.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct QbeBlock(pub u32);

struct Line {
    block: QbeBlock,
    text: String,
}

/// A QBE function under construction.
pub struct QbeFunction {
    pub name: String,
    pub export: bool,
    pub section: Option<String>,
    pub ret_ty: Option<QbeType>,
    /// If Some, the return is an aggregate passed via QBE `:type` (the value
    /// name, without the leading colon). The IL result is still an `l` pointer.
    pub ret_agg: Option<String>,
    pub params: Vec<(String, QbeType)>,
    /// Per-parameter aggregate class override: Some(name) renders the param as
    /// `:name %p` in the signature (still an `l` pointer value).
    pub param_aggs: Vec<Option<String>>,
    /// Whether this is a C-variadic function (signature ends with `...`).
    pub vararg: bool,
    /// Source file for this function's `dbgloc` (emitted as a top-level
    /// `dbgfile` before the function when debug info is on).
    pub dbg_file: Option<String>,
    last_dbg: Option<(u32, u32)>,
    values: Vec<QbeType>,
    blocks: Vec<QbeBlock>,
    lines: Vec<Line>,
    current_block: QbeBlock,
    pub locals_base: Option<QbeValue>,
    pub locals_size: u64,
    pub locals_align: u64,
    next_label: u32,
}

impl QbeFunction {
    fn new(
        name: String,
        params: Vec<(String, QbeType)>,
        ret_ty: Option<QbeType>,
        export: bool,
    ) -> Self {
        QbeFunction {
            name,
            export,
            section: None,
            ret_ty,
            ret_agg: None,
            param_aggs: vec![None; params.len()],
            vararg: false,
            dbg_file: None,
            last_dbg: None,
            params,
            values: Vec::new(),
            blocks: Vec::new(),
            lines: Vec::new(),
            current_block: QbeBlock(0),
            locals_base: None,
            locals_size: 0,
            locals_align: 8,
            next_label: 0,
        }
    }

    pub fn new_temp(&mut self, ty: QbeType) -> QbeValue {
        let id = self.values.len() as u32;
        self.values.push(ty);
        QbeValue::Temp(id)
    }

    pub fn value_type(&self, v: QbeValue) -> QbeType {
        match v {
            QbeValue::Temp(id) => self.values[id as usize],
            QbeValue::Int(_) => QbeType::I64,
            QbeValue::Global(_) | QbeValue::ThreadGlobal(_) => QbeType::Ptr,
            QbeValue::Param(i) => self.params[i as usize].1,
            QbeValue::None => panic!("qbe-mbt: value_type(None)"),
        }
    }

    pub fn new_block(&mut self) -> QbeBlock {
        let b = QbeBlock(self.blocks.len() as u32);
        self.blocks.push(b);
        b
    }

    pub fn switch_to_block(&mut self, b: QbeBlock) {
        assert!(self.blocks.contains(&b));
        self.current_block = b;
    }

    pub fn current_block(&self) -> QbeBlock {
        self.current_block
    }

    pub fn fresh_label(&mut self) -> u32 {
        let id = self.next_label;
        self.next_label += 1;
        id
    }

    fn op_name(&self, v: &QbeValue) -> String {
        match v {
            QbeValue::Temp(id) => format!("%t{id}"),
            QbeValue::Int(i) => format!("{i}"),
            QbeValue::Global(name) => String::from("$") + &name,
            QbeValue::ThreadGlobal(name) => String::from("thread $") + &name,
            QbeValue::Param(i) => format!("%p{i}"),
            QbeValue::None => String::new(),
        }
    }

    /// Insert an assembly label at the start of a block. Used by asm labels:
    /// the asm text branches to the local label, and the block itself keeps its
    /// normal CFG predecessors so QBE does not drop it as unreachable.
    pub fn prepend_asm_label(&mut self, block: QbeBlock, label: &str) {
        let text = format!("\tasm \"{label}:\"");
        let pos = self
            .lines
            .iter()
            .position(|line| line.block == block)
            .unwrap_or(self.lines.len());
        self.lines.insert(pos, Line { block, text });
    }

    pub fn emit_raw(&mut self, text: String) {
        self.lines.push(Line {
            block: self.current_block,
            text,
        });
    }

    /// Emit a `dbgloc LINE, COL` instruction (1-based line, 0=unknown col) in the
    /// current block, deduplicating consecutive identical locations. Runs
    /// through the SSA passes as a no-result instruction and feeds the GAS
    /// `.loc` directive.
    pub fn emit_dbgloc(&mut self, line: u32, col: u32) {
        if self.last_dbg == Some((line, col)) {
            return;
        }
        self.last_dbg = Some((line, col));
        self.emit_raw(format!("	dbgloc {line}, {col}"));
    }

    /// Emit "to =cls op a1, a2".
    pub fn emit_bin(&mut self, op: &str, ty: QbeType, a1: QbeValue, a2: QbeValue) -> QbeValue {
        if std::env::var_os("QBE_MBT_DBG_BADCMP").is_some()
            && (op == "ceql" || op == "cnel" || op == "csltl" || op == "cultl")
        {
            let wa = matches!(
                self.value_type(a1.clone()),
                QbeType::I8 | QbeType::I16 | QbeType::I32
            );
            let wb = matches!(
                self.value_type(a2.clone()),
                QbeType::I8 | QbeType::I16 | QbeType::I32
            );
            if wa || wb {
                eprintln!(
                    "DBG badcmp {op} operand widths wa={wa} wb={wb}\n{}",
                    std::backtrace::Backtrace::force_capture()
                );
            }
        }
        let to = self.new_temp(ty);
        let tos = self.op_name(&to);
        let a1s = self.op_name(&a1);
        let a2s = self.op_name(&a2);
        let line = format!("\t{tos} ={} {op} {a1s}, {a2s}", ty.class());
        self.emit_raw(line);
        to
    }

    /// Emit "to =cls op a1".
    pub fn emit_un(&mut self, op: &str, ty: QbeType, a1: QbeValue) -> QbeValue {
        let to = self.new_temp(ty);
        let tos = self.op_name(&to);
        let a1s = self.op_name(&a1);
        let line = format!("\t{tos} ={} {op} {a1s}", ty.class());
        self.emit_raw(line);
        to
    }

    /// Emit a void instruction with one or two operands (no class prefix).
    pub fn emit_void(&mut self, op: &str, a1: QbeValue, a2: QbeValue) {
        let a1s = self.op_name(&a1);
        let a2s = self.op_name(&a2);
        let line = if a2s.is_empty() {
            format!("\t{op} {a1s}")
        } else {
            format!("\t{op} {a1s}, {a2s}")
        };
        self.emit_raw(line);
    }

    pub fn emit_void0(&mut self, op: &str) {
        self.emit_raw(String::from("\t") + op);
    }

    /// Emit a blit (memory copy) of size bytes. QBE's blit takes the source
    /// first, then the destination, then the constant byte count (see
    /// doc/il.txt and test/load2.ssa).
    pub fn emit_blit(&mut self, dst: QbeValue, src: QbeValue, size: u64) {
        let d = self.op_name(&dst);
        let s = self.op_name(&src);
        self.emit_raw(format!("\tblit {s}, {d}, {size}"));
    }

    pub fn ret(&mut self, v: Option<QbeValue>) {
        match v {
            Some(v) => {
                let s = self.op_name(&v);
                self.emit_raw(String::from("\tret ") + &s);
            }
            None => self.emit_raw(String::from("\tret")),
        }
    }

    /// Emit an SSA phi. Each predecessor must name a block and a value defined
    /// in that predecessor.
    pub fn emit_phi(&mut self, ty: QbeType, incoming: &[(QbeBlock, QbeValue)]) -> QbeValue {
        let to = self.new_temp(ty);
        let tos = self.op_name(&to);
        let args = incoming
            .iter()
            .map(|(b, v)| format!("@b{} {}", b.0, self.op_name(v)))
            .collect::<Vec<_>>()
            .join(", ");
        self.emit_raw(format!("\t{tos} ={} phi {args}", ty.class()));
        to
    }

    pub fn jmp(&mut self, b: QbeBlock) {
        self.emit_raw(format!("\tjmp @b{}", b.0));
    }

    pub fn jnz(&mut self, cond: QbeValue, then_b: QbeBlock, else_b: QbeBlock) {
        let c = self.op_name(&cond);
        self.emit_raw(format!("\tjnz {c}, @b{}, @b{}", then_b.0, else_b.0));
    }

    /// Emit a stack allocation. QBE's allocN argument is a byte count and N
    /// is the guaranteed alignment.
    /// Emit a stack allocation. QBE's allocN argument is the byte count; N is
    /// the guaranteed alignment (the backend rounds the size up to N).
    pub fn emit_alloc(&mut self, bytes: u64, align: u64) -> QbeValue {
        let op = if align > 8 {
            "alloc16"
        } else if align > 4 {
            "alloc8"
        } else {
            "alloc4"
        };
        let to = self.new_temp(QbeType::Ptr);
        let tos = self.op_name(&to);
        self.emit_raw(format!("\t{tos} =l {op} {bytes}"));
        to
    }

    /// Emit a direct call. The callee is a global symbol name without the
    /// leading `$`.
    pub fn emit_call(
        &mut self,
        callee: &str,
        ret_ty: Option<QbeType>,
        args: &[(QbeType, QbeValue)],
    ) -> Option<QbeValue> {
        self.emit_call_eh(callee, ret_ty, args, None)
    }

    /// `emit_call` with an optional landing-pad label: the call becomes an
    /// invoke (`call ...() unwind @bN`) so the emitter records it in the
    /// function's LSDA (panic=unwind only).
    pub fn emit_call_eh(
        &mut self,
        callee: &str,
        ret_ty: Option<QbeType>,
        args: &[(QbeType, QbeValue)],
        unwind: Option<String>,
    ) -> Option<QbeValue> {
        let arg_str = args
            .iter()
            .map(|(t, v)| format!("{} {}", t.class(), self.op_name(v)))
            .collect::<Vec<_>>()
            .join(", ");
        let sym = String::from("$") + callee;
        let uh = unwind.map_or_else(String::new, |u| format!(" unwind @{u}"));
        match ret_ty {
            Some(t) => {
                let to = self.new_temp(t);
                let tos = self.op_name(&to);
                self.emit_raw(format!("\t{tos} ={} call {sym}({arg_str}){uh}", t.class()));
                Some(to)
            }
            None => {
                self.emit_raw(format!("\tcall {sym}({arg_str}){uh}"));
                None
            }
        }
    }

    /// Emit `%t =l landingpad`: the entry of an unwind landing pad, yielding
    /// the exception object the platform unwinder left in the first return
    /// register. Must be the first instruction of the block (it reads x0).
    pub fn emit_landingpad(&mut self) -> QbeValue {
        let to = self.new_temp(QbeType::Ptr);
        let tos = self.op_name(&to);
        self.emit_raw(format!("\t{tos} =l landingpad"));
        to
    }

    /// Emit `resume %v`: keep unwinding with the exception object `v`.
    pub fn emit_resume(&mut self, v: QbeValue) {
        let s = self.op_name(&v);
        self.emit_raw(format!("\tresume {s}"));
    }

    /// Emit a native atomic read-modify-write op.
    pub fn emit_atomic_rmw(
        &mut self,
        op: &str,
        sub: &str,
        ty: QbeType,
        ptr: QbeValue,
        val: QbeValue,
    ) -> QbeValue {
        let to = self.new_temp(ty);
        let tos = self.op_name(&to);
        let p = self.op_name(&ptr);
        let v = self.op_name(&val);
        self.emit_raw(format!("\t{tos} ={} {op} {sub} {p}, {v}", ty.class()));
        to
    }

    /// Emit a three-operand instruction.
    pub fn emit_ternop(
        &mut self,
        op: &str,
        ty: QbeType,
        a: QbeValue,
        b: QbeValue,
        c: QbeValue,
    ) -> QbeValue {
        let to = self.new_temp(ty);
        let tos = self.op_name(&to);
        let a1 = self.op_name(&a);
        let b1 = self.op_name(&b);
        let c1 = self.op_name(&c);
        self.emit_raw(format!("\t{tos} ={} {op} {a1}, {b1}, {c1}", ty.class()));
        to
    }

    /// Emit an inline-assembly instruction. Operand 0 is the result and the
    /// remaining operands are arguments (qbe.mbt InlineAsm extension).
    pub fn emit_asm(
        &mut self,
        ret_ty: Option<QbeType>,
        text: &str,
        args: &[QbeValue],
    ) -> Option<QbeValue> {
        let arg_str = args
            .iter()
            .map(|v| self.op_name(v))
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if arg_str.is_empty() {
            String::new()
        } else {
            format!(" ({arg_str})")
        };
        match ret_ty {
            Some(t) => {
                let to = self.new_temp(t);
                let tos = self.op_name(&to);
                self.emit_raw(format!("\t{tos} ={} asm \"{text}\"{suffix}", t.class()));
                Some(to)
            }
            None => {
                self.emit_raw(format!("\tasm \"{text}\"{suffix}"));
                None
            }
        }
    }

    /// Emit a multi-output inline-asm instruction.
    pub fn emit_asm_multi(
        &mut self,
        outputs: &[QbeType],
        text: &str,
        args: &[QbeValue],
    ) -> Vec<QbeValue> {
        if outputs.is_empty() {
            self.emit_asm(None, text, args);
            return Vec::new();
        }
        let mut outs = Vec::new();
        let mut out_names = Vec::new();
        let mut classes = Vec::new();
        for ty in outputs {
            let v = self.new_temp(*ty);
            out_names.push(self.op_name(&v));
            classes.push(ty.class());
            outs.push(v);
        }
        let arg_str = args
            .iter()
            .map(|v| self.op_name(v))
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if arg_str.is_empty() {
            String::new()
        } else {
            format!(" ({arg_str})")
        };
        let out_str = out_names.join(", ");
        let cls_str = classes.join(",");
        self.emit_raw(format!("\t{out_str} ={cls_str} asm \"{text}\"{suffix}"));
        outs
    }

    /// Emit inline asm with a pre-existing destination temp (used by CAS,
    /// which writes the old value into the expected-value register).
    pub fn emit_asm_into(&mut self, to: QbeValue, text: &str, args: &[QbeValue]) {
        let arg_str = args
            .iter()
            .map(|v| self.op_name(v))
            .collect::<Vec<_>>()
            .join(", ");
        let tos = self.op_name(&to);
        let class = match &to {
            QbeValue::Temp(id) => self.values[*id as usize].class(),
            _ => "w",
        };
        self.emit_raw(format!("\t{tos} ={class} asm \"{text}\" ({arg_str})"));
    }

    /// Emit an indirect call through a function pointer value.
    pub fn emit_call_indirect(
        &mut self,
        callee: QbeValue,
        ret_ty: Option<QbeType>,
        args: &[(QbeType, QbeValue)],
    ) -> Option<QbeValue> {
        let arg_str = args
            .iter()
            .map(|(t, v)| format!("{} {}", t.class(), self.op_name(v)))
            .collect::<Vec<_>>()
            .join(", ");
        let callee_s = self.op_name(&callee);
        match ret_ty {
            Some(t) => {
                let to = self.new_temp(t);
                let tos = self.op_name(&to);
                self.emit_raw(format!("\t{tos} ={} call {callee_s}({arg_str})", t.class()));
                Some(to)
            }
            None => {
                self.emit_raw(format!("\tcall {callee_s}({arg_str})"));
                None
            }
        }
    }

    /// Emit a direct call where each argument carries an explicit QBE class
    /// token that may be an aggregate `:name`. The result class is a plain
    /// scalar (an aggregate result is an `l` pointer, so pass `Some(I64/Ptr)`).
    /// Emit a direct call where the result class and each argument carry an
    /// explicit QBE class token. `ret` is `(il_value_type, class_token)`; for an
    /// aggregate return the IL value is an `l` pointer and the class token is
    /// `:tN` (the aggregate type name), so QBE materializes the return
    /// registers into a temporary whose address is the value.
    pub fn emit_call_agg(
        &mut self,
        callee: &str,
        ret: Option<(QbeType, String)>,
        args: &[(String, QbeValue)],
        unwind: Option<String>,
    ) -> Option<QbeValue> {
        let arg_str = args
            .iter()
            .map(|(cls, v)| {
                if cls == "..." {
                    String::from("...")
                } else {
                    format!("{cls} {}", self.op_name(v))
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let sym = String::from("$") + callee;
        let uh = unwind.map_or_else(String::new, |u| format!(" unwind @{u}"));
        match ret {
            Some((t, cls)) => {
                let to = self.new_temp(t);
                let tos = self.op_name(&to);
                self.emit_raw(format!("	{tos} ={cls} call {sym}({arg_str}){uh}"));
                Some(to)
            }
            None => {
                self.emit_raw(format!("	call {sym}({arg_str}){uh}"));
                None
            }
        }
    }

    /// Indirect variant of `emit_call_agg`.
    pub fn emit_call_indirect_agg(
        &mut self,
        callee: QbeValue,
        ret: Option<(QbeType, String)>,
        args: &[(String, QbeValue)],
        unwind: Option<String>,
    ) -> Option<QbeValue> {
        let arg_str = args
            .iter()
            .map(|(cls, v)| {
                if cls == "..." {
                    String::from("...")
                } else {
                    format!("{cls} {}", self.op_name(v))
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let callee_s = self.op_name(&callee);
        let uh = unwind.map_or_else(String::new, |u| format!(" unwind @{u}"));
        match ret {
            Some((t, cls)) => {
                let to = self.new_temp(t);
                let tos = self.op_name(&to);
                self.emit_raw(format!("	{tos} ={cls} call {callee_s}({arg_str}){uh}"));
                Some(to)
            }
            None => {
                self.emit_raw(format!("	call {callee_s}({arg_str}){uh}"));
                None
            }
        }
    }

    pub fn set_section(&mut self, section: Option<String>) {
        self.section = section;
    }

    /// Drop blocks that have no emitted instructions (unreachable MIR blocks).
    pub fn prune_empty_blocks(&mut self) {
        let first = self.blocks.first().copied();
        self.blocks
            .retain(|b| Some(*b) == first || self.lines.iter().any(|l| l.block == *b));
    }

    /// Blocks reachable from the entry block, following every `@bN` mention in
    /// the instruction text (jumps, branches, phi inputs and unwind labels).
    fn reachable_blocks(&self) -> std::collections::HashSet<u32> {
        use std::collections::HashSet;
        let mut live: HashSet<u32> = HashSet::new();
        let first = match self.blocks.first() {
            Some(b) => b.0,
            None => return live,
        };
        live.insert(first);
        loop {
            let mut added = false;
            for line in &self.lines {
                if !live.contains(&line.block.0) {
                    continue;
                }
                for cap in line.text.match_indices("@b") {
                    let rest = &line.text[cap.0 + 2..];
                    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if let Ok(n) = digits.parse::<u32>() {
                        if live.insert(n) {
                            added = true;
                        }
                    }
                }
            }
            if !added {
                return live;
            }
        }
    }
    pub fn render(&self, out: &mut String) {
        if let Some(section) = &self.section {
            out.push_str(&format!("section \"{section}\"\n"));
        }
        if self.export {
            out.push_str("export ");
        }
        let ret = if let Some(agg) = &self.ret_agg {
            format!(":{agg} ")
        } else {
            self.ret_ty
                .map_or(String::new(), |t| String::from(t.class()) + " ")
        };
        let mut params = self
            .params
            .iter()
            .enumerate()
            .map(|(i, (n, t))| {
                let cls = self
                    .param_aggs
                    .get(i)
                    .and_then(|a| a.as_ref())
                    .map_or_else(|| String::from(t.class()), |a| format!(":{a}"));
                format!("{cls} %{n}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        if self.vararg {
            if params.is_empty() {
                params.push_str("...");
            } else {
                params.push_str(", ...");
            }
        }
        let dollar = String::from("$");
        let head = format!("function {ret}{dollar}{}({params}) {{", self.name);
        out.push_str(&head);
        out.push('\n');
        let empty = self.lines.is_empty();
        // Skip unreachable blocks: QBE's SSA construction only renames temps in
        // blocks its RPO walk reaches, so a use left in a dead block keeps the
        // pre-renaming name and fails ssacheck ("used but never defined").
        // Dead blocks come from helper control flow whose branches all diverge.
        let live = self.reachable_blocks();
        for b in &self.blocks {
            if !live.contains(&b.0) {
                continue;
            }
            let _ = writeln!(out, "@b{}", b.0);
            if empty && *b == self.blocks[0] {
                // QBE rejects a function with no instructions. This happens
                // for deliberately empty/trapping shims.
                out.push_str("\thlt\n");
            }
            for line in self.lines.iter().filter(|l| l.block == *b) {
                out.push_str(&line.text);
                out.push('\n');
            }
        }
        out.push_str("}\n\n");
    }
}

/// A QBE module (one codegen unit).
pub struct QbeModule {
    pub name: String,
    functions: Vec<QbeFunction>,
    /// Aggregate type declarations `type :name = { ... }` (name without colon).
    types: Vec<(String, String)>,
    data: String,
    /// Symbols that need a weak definition in the emitted object.
    pub weak_symbols: Vec<String>,
    /// Raw assembly from global_asm! emitted by the primary CGU.
    pub global_asm: String,
    /// C wrapper sources needed for extern-C HFA returns.
    pub c_wrappers: Vec<String>,
    /// C++ wrapper sources (compiled with clang++ so clang emits correct EH
    /// tables). Used for the generated `__rust_try` shim under panic=unwind.
    pub cpp_wrappers: Vec<String>,
}

impl QbeModule {
    pub fn new(name: &str) -> Self {
        QbeModule {
            name: name.to_owned(),
            functions: Vec::new(),
            types: Vec::new(),
            data: String::new(),
            weak_symbols: Vec::new(),
            global_asm: String::new(),
            c_wrappers: Vec::new(),
            cpp_wrappers: Vec::new(),
        }
    }

    pub fn declare_function(
        &mut self,
        name: &str,
        params: Vec<(String, QbeType)>,
        ret_ty: Option<QbeType>,
        export: bool,
    ) -> usize {
        let id = self.functions.len();
        self.functions
            .push(QbeFunction::new(name.to_owned(), params, ret_ty, export));
        id
    }

    pub fn function_mut(&mut self, id: usize) -> &mut QbeFunction {
        &mut self.functions[id]
    }

    pub fn contains_function(&self, name: &str) -> bool {
        self.functions.iter().any(|f| f.name == name)
    }

    pub fn mark_weak(&mut self, symbol: &str) {
        if !self.weak_symbols.iter().any(|s| s == symbol) {
            self.weak_symbols.push(symbol.to_owned());
        }
    }

    pub fn add_global_asm(&mut self, text: &str) {
        self.global_asm.push_str(text);
        if !text.ends_with('\n') {
            self.global_asm.push('\n');
        }
    }

    pub fn add_data(&mut self, text: &str) {
        self.data.push_str(text);
        if !text.ends_with('\n') {
            self.data.push('\n');
        }
    }

    /// Register an aggregate type declaration `type :<name> = <body>` (name
    /// without the leading colon, body like "{ l, l }"). Deduplicated by name.
    pub fn add_type(&mut self, name: &str, body: &str) {
        if !self.types.iter().any(|(n, _)| n == name) {
            self.types.push((name.to_owned(), body.to_owned()));
        }
    }

    pub fn emit_il(&self) -> String {
        let mut out = String::new();
        for (name, body) in &self.types {
            out.push_str(&format!("type :{name} = {body}\n"));
        }
        if !self.types.is_empty() {
            out.push('\n');
        }
        out.push_str(&self.data);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        for f in &self.functions {
            if let Some(file) = &f.dbg_file {
                out.push_str(&format!("dbgfile \"{file}\"\n"));
            }
            f.render(&mut out);
        }
        out
    }
}
