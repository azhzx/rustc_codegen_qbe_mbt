//! AOT driver: codegen each codegen unit to a QBE module, ask qbe.mbt to
//! compile it to a Mach-O arm64 object, and hand the object path to rustc's
//! default linker driver.
//!
//! Ported from cg_clif src/driver/aot.rs. The cranelift_object module is
//! replaced by qbe-mbt-ffi; module construction and function codegen are the
//! same rustc_codegen_ssa callbacks.

use std::convert::Infallible;
use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rustc_ast::expand::allocator::AllocatorMethod;
use rustc_codegen_ssa::back::lto::ThinModule;
use rustc_codegen_ssa::back::write::{
    CodegenContext, FatLtoInput, ModuleConfig, SharedEmitter, TargetMachineFactoryFn, ThinLtoInput,
};
use rustc_codegen_ssa::traits::{ExtraBackendMethods, WriteBackendMethods};
use rustc_codegen_ssa::{CompiledModule, ModuleCodegen, ModuleKind};
use rustc_data_structures::profiling::SelfProfilerRef;
use rustc_errors::{DiagCtxt, DiagCtxtHandle};
use rustc_middle::dep_graph::WorkProduct;
use rustc_middle::mono::MonoItem;
use rustc_session::config::{OutputFilenames, OutputType};
use rustc_session::{BorrowedIncrCompSession, Session};
use rustc_span::Symbol;

use crate::prelude::*;

pub(crate) struct AotModule {
    producer: String,
    module: crate::module::QbeModule,
}

fn make_module(tcx: TyCtxt<'_>, cgu_name: &str) -> AotModule {
    // FIXME(qbe-mbt): reject non-aarch64-apple-darwin targets here (the qbe.mbt
    // C ABI only emits arm64 Mach-O objects today). Kept permissive until the
    // target check lands with the sysroot milestone.
    let _ = tcx;
    AotModule {
        producer: format!("rustc_codegen_qbe_mbt {}", env!("CARGO_PKG_VERSION")),
        module: crate::module::QbeModule::new(cgu_name),
    }
}

/// Mach-O thread-local address helper.
///
/// A thread symbol names the variable's TLV descriptor in __thread_vars; the
/// descriptor's first word is the bootstrap routine, which maps the descriptor
/// to the calling thread's copy. Keeping that in an assembly helper makes the
/// call visible to QBE's register allocation (an inline sequence in the
/// emitter would clobber caller-saved registers behind its back).
const TLS_ADDR_SHIM_ASM: &str = r#"
.section __TEXT,__text,regular,pure_instructions
.align 2
.weak_definition __qbe_mbt_tls_addr
__qbe_mbt_tls_addr:
	ldr	x8, [x0]
	br	x8
"#;

fn emit_module(
    output_filenames: &OutputFilenames,
    module: crate::module::QbeModule,
    kind: ModuleKind,
    name: String,
) -> Result<CompiledModule, String> {
    let weak_symbols = module.weak_symbols.clone();
    let global_asm = module.global_asm.clone();
    let c_wrappers = module.c_wrappers.clone();
    let cpp_wrappers = module.cpp_wrappers.clone();
    let mut il = module.emit_il();
    if il.trim().is_empty() {
        // A codegen unit can legitimately contain no functions (empty crate,
        // metadata-only build). QBE needs a data item to produce a valid object.
        il.push_str("data $__qbe_mbt_empty_cgu = { b 0 }\n");
    }
    if std::env::var_os("QBE_MBT_DUMP_IL").is_some() {
        eprintln!("===== QBE IL for {name} =====\n{il}");
    }
    if let Some(path) = std::env::var_os("QBE_MBT_SAVE_IL") {
        let path = std::path::PathBuf::from(path);
        let path = if path.is_dir() {
            path.join(format!("{name}.il"))
        } else {
            path
        };
        let _ = std::fs::write(&path, &il);
    }
    let tmp_file = output_filenames.temp_path_for_cgu(OutputType::Object, &name);
    if let Some(parent) = tmp_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut assembly_path = None;
    if output_filenames.outputs.contains_key(&OutputType::Assembly) {
        let asm = qbe_mbt_ffi::compile_asm(&il, "m")
            .map_err(|e| format!("qbe.mbt assembly emission failed:\n{e}\n--- IL ---\n{il}"))?;
        let path = output_filenames.temp_path_for_cgu(OutputType::Assembly, &name);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, asm)
            .map_err(|err| format!("error writing assembly file {}: {err}", path.display()))?;
        assembly_path = Some(path);
    }

    // The direct object writer does not implement Mach-O TLS sections yet.
    // Modules that reference thread-local data go through QBE's assembly
    // emitter and the system assembler instead.
    let needs_atomic_lock = il.contains("__qbe_mbt_atomic_lock");
    // Modules with unwindable calls need an LSDA, which only the GAS emitter
    // writes (the direct object writer has no `__gcc_except_tab` support).
    if let Some(flags) = std::env::var_os("QBE_MBT_DUMP_PASS") {
        let flags = flags.to_string_lossy().into_owned();
        match qbe_mbt_ffi::compile_asm_debug(&il, &flags) {
            Ok(text) => {
                let path = std::env::var_os("QBE_MBT_DUMP_PASS_OUT")
                    .map(|p| std::path::PathBuf::from(p))
                    .unwrap_or_else(|| std::env::temp_dir().join("qbe_passes.txt"));
                use std::io::Write as _;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                {
                    let _ = f.write_all(text.as_bytes());
                }
                eprintln!("qbe-mbt: per-pass IL written to {}", path.display());
            }
            Err(e) => eprintln!("qbe-mbt: per-pass dump failed: {e}"),
        }
    }
    if il.contains("thread ")
        || il.contains("section \"")
        || il.contains("dbgloc")
        || il.contains("unwind @")
        || needs_atomic_lock
        || !global_asm.is_empty()
        || !weak_symbols.is_empty()
    {
        let asm = qbe_mbt_ffi::compile_asm(&il, "m")
            .map_err(|e| format!("qbe.mbt assembly emission failed:\n{e}\n--- IL ---\n{il}"))?;
        // QBE quotes section names; the Mach-O assembler wants them bare.
        let mut asm = asm
            .lines()
            .map(|line| {
                if line.starts_with(".section \"") && line.ends_with('"') {
                    format!(".section {}", &line[10..line.len() - 1])
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        asm.push('\n');
        asm.push_str(&global_asm);
        if il.contains("$__rust_try") {
            asm.push('\n');
            asm.push_str(crate::eh_shim::RUST_TRY_SHIM_ASM);
            asm.push('\n');
        }
        if il.contains("$_qbe_mbt_tls_addr") {
            asm.push('\n');
            asm.push_str(TLS_ADDR_SHIM_ASM);
            asm.push('\n');
        }
        let mut weak_directives = String::new();
        for symbol in &weak_symbols {
            weak_directives.push_str(&format!(".weak_definition _{symbol}\n"));
        }
        let lock_comm = if needs_atomic_lock {
            ".comm ___qbe_mbt_atomic_lock,4,2\n"
        } else {
            ""
        };
        let asm = format!("{weak_directives}{lock_comm}{asm}");
        if let Some(p) = std::env::var_os("QBE_MBT_SAVE_ASM") {
            let _ = std::fs::write(&p, &asm);
        }
        let asm_path = tmp_file.with_extension("s");
        std::fs::write(&asm_path, &asm)
            .map_err(|err| format!("error writing assembly file {}: {err}", asm_path.display()))?;
        let cc = std::env::var_os("CC").unwrap_or_else(|| "/usr/bin/cc".into());
        let output = std::process::Command::new(&cc)
            .arg("-c")
            .arg(&asm_path)
            .arg("-o")
            .arg(&tmp_file)
            .output()
            .map_err(|err| format!("failed to run assembler {:?}: {err}", cc))?;
        if !output.status.success() {
            return Err(format!(
                "assembler failed for {name}:\n{}\n--- assembly ---\n{asm}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    } else {
        let object_bytes = qbe_mbt_ffi::compile_object(&il)
            .map_err(|e| format!("qbe.mbt object emission failed:\n{e}\n--- IL ---\n{il}"))?;
        let file = File::create(&tmp_file)
            .map_err(|err| format!("error creating object file {}: {err}", tmp_file.display()))?;
        let mut file = BufWriter::new(file);
        use std::io::Write;
        file.write_all(&object_bytes)
            .map_err(|err| format!("error writing object file: {err}"))?;
        file.flush()
            .map_err(|err| format!("error writing object file: {err}"))?;
    }

    if !c_wrappers.is_empty() {
        let c_path = tmp_file.with_extension("wrap.c");
        let o_path = tmp_file.with_extension("wrap.o");
        let merged = tmp_file.with_extension("merged.o");
        let mut src = String::new();
        for wrapper in &c_wrappers {
            src.push_str(wrapper);
            src.push('\n');
        }
        std::fs::write(&c_path, &src).map_err(|e| format!("write C wrapper: {e}"))?;
        let cc = std::env::var_os("CC").unwrap_or_else(|| "/usr/bin/cc".into());
        let output = std::process::Command::new(&cc)
            .args(["-c", "-O2", "-o"])
            .arg(&o_path)
            .arg(&c_path)
            .output()
            .map_err(|e| format!("run C compiler for wrappers: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "C wrapper compile failed:\n{}\n--- source ---\n{src}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let ld = std::env::var_os("LD").unwrap_or_else(|| "/usr/bin/ld".into());
        let output = std::process::Command::new(&ld)
            .arg("-r")
            .arg("-o")
            .arg(&merged)
            .arg(&tmp_file)
            .arg(&o_path)
            .output()
            .map_err(|e| format!("run ld -r for wrappers: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "ld -r failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        std::fs::rename(&merged, &tmp_file)
            .map_err(|e| format!("replace object with merged object: {e}"))?;
    }

    if !cpp_wrappers.is_empty() {
        let cpp_path = tmp_file.with_extension("wrap.cpp");
        let o_path = tmp_file.with_extension("wrapcpp.o");
        let merged = tmp_file.with_extension("mergedcpp.o");
        let mut src = String::new();
        for wrapper in &cpp_wrappers {
            src.push_str(wrapper);
            src.push('\n');
        }
        std::fs::write(&cpp_path, &src).map_err(|e| format!("write C++ wrapper: {e}"))?;
        let cxx = std::env::var_os("CXX").unwrap_or_else(|| "/usr/bin/clang++".into());
        let output = std::process::Command::new(&cxx)
            .args(["-c", "-O2", "-fexceptions", "-o"])
            .arg(&o_path)
            .arg(&cpp_path)
            .output()
            .map_err(|e| format!("run C++ compiler for wrappers: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "C++ wrapper compile failed:\n{}\n--- source ---\n{src}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let ld = std::env::var_os("LD").unwrap_or_else(|| "/usr/bin/ld".into());
        let output = std::process::Command::new(&ld)
            .arg("-r")
            .arg("-o")
            .arg(&merged)
            .arg(&tmp_file)
            .arg(&o_path)
            .output()
            .map_err(|e| format!("ld -r for cpp wrappers: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "ld -r (cpp) failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        std::fs::rename(&merged, &tmp_file)
            .map_err(|e| format!("replace object with cpp merged object: {e}"))?;
    }

    Ok(CompiledModule {
        name,
        kind,
        object: Some(tmp_file),
        global_asm_object: None,
        dwarf_object: None,
        bytecode: None,
        assembly: assembly_path,
        llvm_ir: None,
    })
}

fn codegen_cgu(tcx: TyCtxt<'_>, cgu_name: Symbol) -> AotModule {
    let _timer = tcx
        .prof
        .generic_activity_with_arg("codegen cgu", cgu_name.as_str());

    let cgu = tcx.codegen_unit(cgu_name);
    let mono_items = cgu.items_in_deterministic_order(tcx);

    let mut cx = crate::base::CodegenCx::new(tcx, crate::module::QbeModule::new(cgu_name.as_str()));
    super::predefine_mono_items(tcx, &mut cx.module, &mono_items);
    for (mono_item, item_data) in mono_items {
        match mono_item {
            MonoItem::Fn(instance) => {
                let export = format!("{:?}", item_data.linkage) != "Internal";
                let weak = item_data.visibility == rustc_middle::mono::Visibility::Hidden;
                crate::base::codegen_fn_with_linkage(&mut cx, instance, Some((export, weak)));
            }
            MonoItem::Static(def_id) => {
                if item_data.visibility == rustc_middle::mono::Visibility::Hidden {
                    cx.consts.mark_static_weak(def_id);
                }
                crate::constant::codegen_static(&mut cx, def_id);
            }
            MonoItem::GlobalAsm(item_id) => {
                if cgu.is_primary() {
                    let item = tcx.hir_item(item_id);
                    if let rustc_hir::ItemKind::GlobalAsm { asm, .. } = item.kind {
                        let mut text = String::new();
                        for piece in asm.template {
                            match piece {
                                rustc_ast::InlineAsmTemplatePiece::String(s) => {
                                    text.push_str(s);
                                }
                                rustc_ast::InlineAsmTemplatePiece::Placeholder { .. } => {
                                    tcx.sess.dcx().fatal(
                                        "qbe-mbt: global_asm! placeholders are not supported yet",
                                    )
                                }
                            }
                        }
                        cx.module.add_global_asm(&text);
                    }
                }
            }
        }
    }

    crate::base::codegen_entry_wrapper(tcx, &mut cx, &cgu);

    cx.consts.finalize(tcx);
    for line in cx.consts.take_data() {
        cx.module.add_data(&line);
    }
    for symbol in cx.consts.take_weak_statics() {
        cx.module.mark_weak(&symbol);
    }

    // Vtable constants reference drop glue shims that are not always in the
    // mono-item list. Emit any missing local drop glue until the data set stops
    // growing.
    // Instances reached from the bodies of the extra instances below. Their
    // callees are not in the mono-item list either, so they are followed the
    // same way until nothing new shows up.
    let mut pending_callees: Vec<ty::Instance<'_>> = Vec::new();
    loop {
        let mut added = false;
        let pending: Vec<_> = cx.pending_drop_glue.borrow_mut().drain(..).collect();
        let data_refs = cx.consts.referenced_functions(tcx);
        let local_crate = tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE).to_string();
        let user_crate = std::env::var_os("QBE_MBT_SYSROOT_BUILD").is_none()
            && !matches!(local_crate.as_str(), "core" | "alloc" | "std");
        // Direct calls from bodies: shims, closures, and (in user crates)
        // missing drop items. The latter are drop-elaboration outputs that the
        // mono-item collector does not always include.
        for instance in pending {
            let symbol = tcx.symbol_name(instance).name.to_string();
            let symbol_lc = symbol.to_lowercase();
            let codegen_missing = match instance.def {
                ty::InstanceKind::Shim(ty::ShimKind::DropGlue(_, None)) => false,
                ty::InstanceKind::Shim(_) => true,
                ty::InstanceKind::Item(def_id) => {
                    tcx.def_kind(def_id) == rustc_hir::def::DefKind::Closure
                        || (user_crate && symbol_lc.contains("drop"))
                }
                _ => false,
            };
            // Only lower instances whose body this crate can actually see. A
            // foreign, non-#[inline], non-generic *item* has no MIR in its rmeta
            // (asking for it is an ICE); its symbol already comes from that
            // crate's rlib. Shim bodies are synthesized on demand, so they are
            // always available.
            let mir_available = match instance.def {
                ty::InstanceKind::Item(def_id) => tcx.is_mir_available(def_id),
                ty::InstanceKind::Intrinsic(_) | ty::InstanceKind::LlvmIntrinsic(_) => false,
                _ => true,
            };
            if codegen_missing && mir_available && !cx.module.contains_function(&symbol) {
                pending_callees.extend(crate::base::callees_of(
                    tcx,
                    instance,
                    tcx.instance_mir(instance.def),
                ));
                crate::base::codegen_fn(&mut cx, instance);
                added = true;
            }
        }
        // Vtable/data references: shims and closures only.
        for instance in data_refs {
            let codegen_missing = match instance.def {
                ty::InstanceKind::Shim(ty::ShimKind::DropGlue(_, None)) => false,
                ty::InstanceKind::Shim(_) => true,
                ty::InstanceKind::Item(_) => true,
                _ => false,
            };
            let mir_available = match instance.def {
                ty::InstanceKind::Item(def_id) => tcx.is_mir_available(def_id),
                ty::InstanceKind::Intrinsic(_) | ty::InstanceKind::LlvmIntrinsic(_) => false,
                _ => true,
            };
            if codegen_missing && mir_available {
                let symbol = tcx.symbol_name(instance).name.to_string();
                if !cx.module.contains_function(&symbol) {
                    pending_callees.extend(crate::base::callees_of(
                        tcx,
                        instance,
                        tcx.instance_mir(instance.def),
                    ));
                    crate::base::codegen_fn(&mut cx, instance);
                    // A function reached only from data we synthesised (a vtable
                    // for an unsizing coercion, for example) may also be emitted
                    // by another rlib; weak linkage lets that definition win
                    // instead of reporting a duplicate symbol.
                    cx.module.mark_weak(&symbol);
                    added = true;
                }
            }
        }
        // Callees of the instances added above: anything still missing has to
        // be lowered here too, because no other CGU will provide it.
        for instance in std::mem::take(&mut pending_callees) {
            let mir_available = match instance.def {
                ty::InstanceKind::Item(def_id) => tcx.is_mir_available(def_id),
                ty::InstanceKind::Intrinsic(_) | ty::InstanceKind::LlvmIntrinsic(_) => false,
                _ => true,
            };
            if !mir_available {
                continue;
            }
            let symbol = tcx.symbol_name(instance).name.to_string();
            if cx.module.contains_function(&symbol) {
                continue;
            }
            pending_callees.extend(crate::base::callees_of(
                tcx,
                instance,
                tcx.instance_mir(instance.def),
            ));
            crate::base::codegen_fn(&mut cx, instance);
            added = true;
        }
        if !added {
            break;
        }
        cx.consts.finalize(tcx);
        for line in cx.consts.take_data() {
            cx.module.add_data(&line);
        }
        for symbol in cx.consts.take_weak_statics() {
            cx.module.mark_weak(&symbol);
        }
    }

    let wrappers = cx.c_wrappers.borrow().clone();
    cx.module.c_wrappers.extend(wrappers);
    let _ = &cx.module.cpp_wrappers;
    let types = std::mem::take(&mut *cx.pending_types.borrow_mut());
    for (name, body) in &types {
        cx.module.add_type(name, body);
    }
    AotModule {
        producer: make_module(tcx, "").producer,
        module: cx.module,
    }
}

fn compile_cgu(
    _prof: &SelfProfilerRef,
    dcx: DiagCtxtHandle<'_>,
    output_filenames: &OutputFilenames,
    _should_write_ir: bool,
    aot_module: AotModule,
    cgu_name: String,
    kind: ModuleKind,
) -> Result<CompiledModule, String> {
    let _ = dcx;
    emit_module(output_filenames, aot_module.module, kind, cgu_name)
}

#[derive(Copy, Clone)]
pub(crate) struct AotDriver;

impl ExtraBackendMethods for AotDriver {
    type Module = AotModule;

    fn codegen_allocator<'tcx>(
        &self,
        tcx: TyCtxt<'tcx>,
        module_name: &str,
        methods: &[AllocatorMethod],
    ) -> Self::Module {
        let mut module = crate::module::QbeModule::new(module_name);
        crate::allocator::codegen(tcx, &mut module, methods);
        AotModule {
            producer: format!("rustc_codegen_qbe_mbt {}", env!("CARGO_PKG_VERSION")),
            module,
        }
    }

    fn compile_codegen_unit(
        &self,
        tcx: TyCtxt<'_>,
        cgu_name: Symbol,
        _bitcode_needed: bool,
    ) -> (ModuleCodegen<Self::Module>, u64) {
        let start_time = Instant::now();

        let dep_node = tcx.codegen_unit(cgu_name).codegen_dep_node(tcx);
        let (module, _) = tcx.dep_graph.with_task(
            dep_node,
            tcx,
            || {
                let aot_module = codegen_cgu(tcx, cgu_name);
                ModuleCodegen::new_regular(cgu_name.as_str().to_owned(), aot_module)
            },
            Some(rustc_middle::dep_graph::hash_result),
        );

        let time_to_codegen = start_time.elapsed();
        let cost = time_to_codegen.as_nanos() as u64;
        (module, cost)
    }
}

impl WriteBackendMethods for AotDriver {
    type Module = AotModule;
    type ModuleBuffer = Infallible;
    type TargetMachine = ();
    type ThinData = Infallible;

    fn target_machine_factory(&self, _sess: &Session) -> TargetMachineFactoryFn<Self> {
        Arc::new(|_, _| ())
    }

    fn optimize_and_codegen_fat_lto(
        _sess: &Session,
        _cgcx: &CodegenContext,
        _shared_emitter: &SharedEmitter,
        _tm_factory: TargetMachineFactoryFn<Self>,
        _exported_symbols_for_lto: &[String],
        _each_linked_rlib_for_lto: &[PathBuf],
        _modules: Vec<FatLtoInput<Self>>,
    ) -> CompiledModule {
        unreachable!("LTO is rejected in CodegenBackend::init")
    }

    fn run_thin_lto(
        _cgcx: &CodegenContext,
        _prof: &SelfProfilerRef,
        _incr_comp_session: Option<&BorrowedIncrCompSession>,
        _dcx: rustc_errors::DiagCtxtHandle<'_>,
        _exported_symbols_for_lto: &[String],
        _each_linked_rlib_for_lto: &[PathBuf],
        _modules: Vec<ThinLtoInput<Self>>,
    ) -> (Vec<ThinModule<Self>>, Vec<WorkProduct>) {
        unreachable!("LTO is rejected in CodegenBackend::init")
    }

    fn optimize(
        _cgcx: &CodegenContext,
        _prof: &SelfProfilerRef,
        _shared_emitter: &SharedEmitter,
        _module: &mut ModuleCodegen<Self::Module>,
        _config: &ModuleConfig,
    ) {
        // QBE runs its own optimization pipeline; nothing to do here.
    }

    fn optimize_and_codegen_thin(
        _cgcx: &CodegenContext,
        _prof: &SelfProfilerRef,
        _shared_emitter: &SharedEmitter,
        _tm_factory: TargetMachineFactoryFn<Self>,
        _thin: ThinModule<Self>,
    ) -> CompiledModule {
        unreachable!("LTO is rejected in CodegenBackend::init")
    }

    fn codegen(
        cgcx: &CodegenContext,
        prof: &SelfProfilerRef,
        shared_emitter: &SharedEmitter,
        module: ModuleCodegen<Self::Module>,
        config: &ModuleConfig,
    ) -> CompiledModule {
        let dcx = DiagCtxt::new(Box::new(shared_emitter.clone()));
        compile_cgu(
            prof,
            dcx.handle(),
            &cgcx.output_filenames,
            config.emit_ir,
            module.module_llvm,
            module.name,
            module.kind,
        )
        .unwrap_or_else(|err| dcx.handle().fatal(err))
    }

    fn serialize_module(_module: Self::Module, _is_thin: bool) -> Self::ModuleBuffer {
        unreachable!("LTO is rejected in CodegenBackend::init")
    }
}
