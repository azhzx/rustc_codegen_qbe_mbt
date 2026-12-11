# P5 (panic=unwind) 交接文档

## 1. 目标
让 rustc_codegen_qbe_mbt(基于 qbe.mbt 的 Rust 后端)支持 **真正的 panic=unwind**(跨帧 drop + catch_unwind)。最终目标是能用它编译 std/rustc。

## 2. 仓库与构建
- codegen 仓库:`/Users/Admin/Desktop/rustc_codegen_qbe_mbt`
  - 只改 `src/`、`tests/`、`docs/`;
  - `vendor/qbe.mbt` 是 pinned 的 qbe.mbt 副本(QBE 重实现),backend 通过 `qbe-mbt-ffi/build.rs` 用 `moon build` 从源码构建它;改它要遵守其 `AGENTS.md`(禁止手写 pinned 表、优先转写上游)。
- toolchain:`nightly-2026-11-20`(`rustc 1.102.0-nightly`)。
- 常规验证:`cargo build --lib`;run-pass 测试 `bash tests/run.sh`(当前 **27/27 全绿**);自托管 std:`./y.sh sysroot` / `./y.sh sysroot-test`。

## 3. 已完成的 P1–P4(都已验证,27/27 绿)
- P1 DWARF 行号表(dbgfile/dbgloc)。
- P2 完整原子(8/16/32/64/i128;OSAtomic CAS 版本可用)。
- P3 panic 消息(overflow/div0/null helper → 真实 `panic_const_*`)。
- P4 SIMD(add/sub/mul/splat/from_array/to_array/extract/insert/select/shuffle/reduce/bitmask/cast/**整型+浮点比较 mask 修复**/neg/fabs)。

## 4. P5 已实现的部分(全部 gate 在 panic=unwind;panic=abort 路径逐字节不变,27/27 不受影响)

### 4.1 qbe.mbt 的 EH IL 扩展(在 vendor/qbe.mbt,相对其 HEAD 的改动)
- `types/op.mbt`:新增 `Landingpad`、`Resume` 两个 op + `from_string` 关键字。
- `types/opinfo.mbt`:`optab` 元数据两项(landingpad 无操作数;resume 操作数0=l)+ 双向索引(Landingpad=163, Resume=164)。
- `types/ins.mbt`:`Ins` 新增 `mut unwind : Int32`(landing-pad 块 id,-1=无),5 个构造函数补 -1。
- `parser/func.mbt`:`parse_call` 支持可选 `unwind @L`(存 `ins.unwind`);TId 分支支持 `resume %e`。
- `target_arm64/emit/emit_arm64.mbt`:`landingpad → mov %e, x0`;`resume → mov x0,%e; bl _Unwind_Resume`。
- 验证:手写 IL `%e =l landingpad; resume %e` 能汇编出 `bl _Unwind_Resume`。

### 4.2 codegen(src/base.rs)
- `fn unwinds()` = `tcx.sess.panic_strategy()==PanicStrategy::Unwind`(rustc_target::spec)。
- `codegen_call` 新增 `unwind: mir::UnwindAction`;当 `unwinds()` 且 `Cleanup(bb)` → 计算 landing-pad 标签 `b{id}`,经 `emit_call_agg`/`emit_call_indirect_agg` 的 `unwind` 参数在 `)` 后追加 ` unwind @b{id}`。
- `TerminatorKind::UnwindResume`:`unwinds()` 时发 `bl _Unwind_Resume`。
- `codegen_intrinsic`:
  - `caller_location` → 返回已保存的 track_caller 位置;
  - `catch_unwind` → `call $__rust_try(try_fn, data, catch_fn)`(**注:__rust_try 不是 std 的函数,是后端必须生成的;见 4.3**)。

### 4.3 `__rust_try` 合成 shim(关键)
参考 `rustc_codegen_gcc::intrinsic::mod::get_rust_try_fn / codegen_gnu_try`:`__rust_try` 必须由**后端生成**(一个函数只能有一个 personality)。语义:
```
bool __rust_try(try_fn, data, catch_fn):
  invoke try_fn(data) normal %then unwind %catch
  then:  ret 0
  catch: ex = eh_pointer(0); catch_fn(data, ex); ret 1
```
实现方式(**用 C++ 让 clang 生成正确 EH 表**,而非手写 LSDA):
- `src/eh_shim.rs`:C++ shim 源码常量 `RUST_TRY_SHIM`(未使用)+ **`RUST_TRY_SHIM_ASM: &str = include_str!("eh_shim_asm.s")`**。
- `src/eh_shim_asm.s`:**用 `clang++ -target arm64-apple-macos11 -S -O2 -fexceptions` 生成一次并提交**的 aarch64 asm。含 `.cfi_personality 155, _rust_eh_personality`、`.cfi_lsda 16, Lexception0`、`.section __TEXT,__gcc_except_tab` 里的 LSDA。
- `src/driver/aot.rs`:GAS 路径中,当 `il.contains("$__rust_try")` 时把 `RUST_TRY_SHIM_ASM` 追加到模块 asm(一次)→ 系统 assembler 汇编 + 最终 ld 生成正确 `__eh_frame`/`__unwind_info`。
- **重要教训**:不要用 `ld -r` 把 clang++ 的 .o 合并进 CGU 对象——会丢 `__unwind_info`/`__eh_frame` EH 元数据(导致 unusable)。必须走 GAS 汇编文本 + 最终 ld。

### 4.4 qbe.mbt FFI 的 .cfi 修复(关键根因)
- 根因:qbe 的 `@util.debug_info()` 默认 false,只有 CLI `-g` 才置真;而 backend 通过 FFI `compile_asm` 调用,**从不**置真 → **所有函数都没有 `.cfi`/FDE**,unwinder 无法走栈(之前的 `_URC_END_OF_STACK` 就是它)。
- 修复:`vendor/qbe.mbt/ir_builder_capi/capi.mbt` 的 `qbe_compile_asm`:若 IL 含 `dbgloc` 则 `@util.set_debug_info(true)`,使 GAS 路径发 `.cfi`。

### 4.5 panic=unwind sysroot
- 用我们的 backend 构建 `dist/sysroot-unwind`(独立目录,不污染 panic=abort 的 `dist/sysroot`):
  ```
  RUSTFLAGS='-Cpanic=unwind -Zunstable-options -Cdebug-assertions=off -Coverflow-checks=off -Ccodegen-units=1'
  cargo +nightly-2026-11-20 build -Zbuild-std=std,panic_unwind --target aarch64-apple-darwin
  # 产物在 */out/lib*.{rlib,rmeta},复制到 dist/sysroot-unwind/lib/rustlib/aarch64-apple-darwin/lib/
  ```
  环境:QBE_MBT_SYSROOT_BUILD=1、QBE_MBT_BACKEND=target/debug/librustc_codegen_qbe_mbt.dylib、RUSTC=dist/rustc-qbe、QBE_REAL_RUSTC=rustup 的 rustc。**构建成功(EXIT=0)**。
- 注意:**改了 backend(尤其 4.4)后,必须重建此 sysroot**,否则 std 帧仍无 `.eh_frame`。

## 5. 复现当前状态(可运行 catch_unwind 测试)
测试 `uwc.rs`:
```rust
fn main() {
    eprintln!("before catch_unwind");
    let r = std::panic::catch_unwind(|| { panic!("boom"); });
    println!("OK caught={}", r.is_err());
}
```
构建+运行:
```
C=/Users/Admin/Desktop/rustc_codegen_qbe_mbt
cd C && cargo build --lib
# 先确保 dist/sysroot-unwind 是用当前 backend 构建的(见 4.5)
QBE_REAL_RUSTC=$(rustup which --toolchain nightly-2026-11-20 rustc) \
QBE_MBT_BACKEND="$C/target/debug/librustc_codegen_qbe_mbt.dylib" \
"$C/dist/rustc-qbe" uwc.rs --sysroot "$C/dist/sysroot-unwind" -Zunstable-options \
  -Cpanic=unwind -O -g -Cdebug-assertions=off -Coverflow-checks=off -Ccodegen-units=1 \
  -Clink-arg=-lc++abi -o /tmp/uwc
RUST_BACKTRACE=0 /tmp/uwc
```
必须用 `-O`:opt-0 下 `Global::deallocate`/`Layout::size` 两个单态实例会缺失(后端实例跟进只覆盖 data/fn-ptr 引用,不含普通 call 引用)→ 链接失败。注意:链接会有 2 个 `ld: duplicate symbol ...OS_FUNCTIONS`/`WHITESPACE_MAP` 的 warning(良性)。

## 6. 状态(2026-11-26 更新)

### 6.1 原 §6 的"最深一层 ABI"问题:**已修复(小 bug,非架构问题)**

原现象:展开走到 `__rust_try` 的 landing pad,在 catch_fn/cleanup 阶段崩
(EXC_BAD_ACCESS,地址每次不同)。

根因(已用 lldb 逐条证实):

1. 传给 `catch_fn(data, exc)` 的 `exc` 必须是 **landing pad 入口的原始 x0**
   (= `__builtin_eh_pointer(0)` = `_Unwind_Exception*`;Rust 的
   `panic_unwind::Exception` 的 `_uwe` 在 offset 0,所以它就是 `*mut Exception`)。
   实测:进入 landing pad 时 x0 = 0x101131910(堆上的 Exception 对象)。
2. 原 asm 用的是 `__cxa_begin_catch` 的返回值。对 **foreign(非 C++)异常**
   libc++abi 返回的是 `ex + sizeof(_Unwind_Exception)`(= ex+0x20,即
   `&Exception.cause`),于是 `__rust_panic_cleanup(ptr)` 把 `ptr` 当
   `*mut Exception` 读 `cause`,读到堆上的垃圾 `Box<dyn Any + Send>`
   → 虚调用跳到垃圾地址(gcc.rs:87/88 崩)。
3. `__cxa_begin_catch`/`__cxa_end_catch` 对 foreign 异常还会把
   `__cxa_exception` 头(handlerCount 等)写在 Rust 分配**之前**的内存里
   → 堆内存破坏。所以这两个调用必须**整体去掉**,而不是只改传参。
   (与 rustc 的 LLVM `Builder::codegen_gnu_try` / cg_gcc `codegen_gnu_try` 一致:
   只读异常指针、直接调 catch_fn。)

修复处:`src/eh_shim_asm.s` 的 catch 体(landing pad 入口 `mov x21, x0`
保存原始指针;删掉两个 cxa 调用;`x21` 进 prologue/epilogue 与 CFI;LSDA 的
call-site 表逐项保持不变)。`src/eh_shim.rs` 只剩文档 + 说明为什么不能手写
C++ `catch (...)`。

验证(用**重建后的** dist/sysroot-unwind):
- `catch_unwind(|| panic!())` → `Err`;payload 能正确 downcast(`String`)。
- 嵌套 `catch_unwind`、无 panic 路径、未捕获 panic(退出码 101)都正常。

### 6.2 顺带修掉的另一个 bug:`dyn Trait` 的虚 drop 是自递归(与 P5 无关,panic=abort 也会中)

`TerminatorKind::Drop` 对 unsized 的 place 之前直接调
`drop_glue::<dyn T>`,而那正是"当前函数自己"→ `bl 自己` → 无限递归 →
栈溢出。任何 `Box<dyn Any>` / `Box<dyn Error>` 的 drop 都会中招
(`catch_unwind` 的 payload 清理必踩)。

修复(`src/base.rs` 的 `TerminatorKind::Drop`):
- unsized place → 从 vtable slot 0 取 `drop_in_place::<Concrete>` 间接调用;
- rustc 对"无需 drop"的实参把 slot 0 留成 **NULL**(实测确认),所以要
  `ceql + jnz` 判空后再调(与 rustc 自己生成的 `cbz` 一致)。
新增回归测试 `tests/run-pass/28_dyn_drop.rs`(去掉修复即 SIGSEGV,已双向验证)。

### 6.3 跨帧 drop / cleanup landing pad:**已实现(2026-11-28)**

原现象:`panic` 展开时沿途帧的 `Drop` 一个都不跑。现在:

```
$ bash tests/unwind/run.sh
== uw_catch_unwind   PASS
== uw_drop_cleanup
drop level2
drop level1
drop level0
caught=true drops=3        PASS
```

落地过程中真正要补的东西(每一条都曾是独立的失败点,顺序即依赖顺序):

1. **emitter 从不消费 `Ins.unwind`**(原始根因):`target_arm64/emit/emit_arm64.mbt`
   现在对含 `unwind @L` 的函数发 `.cfi_personality 155, _rust_eh_personality`
   + `.cfi_lsda 16, qbeeh_lsdaN`,把每个可展开 call 用 `qbeeh_csN_k`/`qbeeh_ceN_k`
   包起来,函数后在 `__TEXT,__gcc_except_tab` 发 LSDA(LPStart/TType 都是 omit、
   call-site 编码 uleb128、action 全 0 = cleanup)。仅 Mach-O(`st.apple`);
   ELF 保持逐字节不变。
2. **LSDA 指针必须可重定位**:LSDA 标签**不能**用 `L` 前缀。用 `L` 标签时汇编器在
   目标文件里就地算出 pcrel 差值、不产生重定位,链接后段一搬就悬空
   (`_Unwind_GetLanguageSpecificData` 返回垃圾 → personality 认为 LSDA 非法)。
   改成 `qbeeh_lsdaN`(非 L 前缀)后对象里有 `SUB/UNSIGND` 重定位对,链接器会修。
3. **call-site 区间必须覆盖“返回地址”**:unwinder 交给 personality 的 PC 是 call
   之后那条指令的地址;若区间正好在 call 结束处收尾,PC 落在表外,而 Rust 的
   personality 对“PC 不在任何 call-site”的反应是 **Terminate**
   (`_URC_FATAL_PHASE1_ERROR`)。现在 `ce` 标签延迟到**下一条真正产生字节的
   指令之后**(`dbgloc`/`nop` 不算),块尾则落在 jump 之后。
4. **call-site 表必须覆盖整个函数**:`_Unwind_Resume` 会再次询问“它被调用的那一帧”
   (即 landing pad 自己),而 landing pad 的 PC 不在任何 call-site 里 → 又是
   Terminate。所以除每个 call 一条(lpad=landing pad)之外,每段空隙也发一条
   `lpad=0` 的条目(clang 生成的 `__rust_try` 表就是这么干的),函数尾用
   `qbeeh_feN` 标签收口。
5. **`landingpad` 必须是块的第一条指令**(`src/base.rs`):异常对象在 x0 里,
   之前任何指令都可能被寄存器分配器分到 x0。现在 cleanup 块入口先发
   `%e =l landingpad`,再把它存进 MIR 帧里的一个 8 字节槽位。
6. **异常对象走 MIR 帧、不要单独 `alloc`**:QBE 的 `promote` 会把 `alloc` 槽位
   提升成 SSA 变量;landing pad 因此被插进 phi,而 `fixphis` 没有 jump 边可依据
   → ICE。用 `add %frame, off` 访问的帧内槽位不会被 promote 碰。
7. **`UnwindResume` 要真的传异常指针**:原来发的是裸 `asm "bl _Unwind_Resume"`
   (x0 是垃圾)。现在是 `%v =l loadl %slot; resume %v`,emitter 把它译成
   `mov x0, %v; bl __Unwind_Resume`(Mach-O 下 C 名 `_Unwind_Resume` 的符号是
   **两个**下划线)。
8. **CFG**:landing pad 只有 unwind 前驱,必须
   - `cfg/fillrpo` 的 DFS 走 unwind 目标(否则被当不可达块删掉);
   - `cfg/fillpreds` 把 unwind 目标算作前驱(否则没有 idom,SSA 重命名不会进这块,
     `landingpad` 的 def 丢失 → ssacheck 报 “never defined”);
   - `ssa/phiins` 不往 landing pad 插 phi,`fixphis` 认 unwind 前驱的 phi 参数。
9. **其它两处丢注解/丢指令的 pass**:
   - `gvn/gcm` 的 `ins_copy` 是 C 语义的浅拷贝,必须带上 `unwind`(否则 gcm 一搬
     就丢);另外 `landingpad`/`resume` 加进 `op_pinned`(landing pad 不能搬;
     `resume` 是“无结果的 use”,gcm 的 `lateins` 会当成没人用 → 把 landing pad
     删掉)。
   - `target_arm64/abi` 的 `arm64_selcall` 会重建 `Call` 指令,现在恢复
     `unwind`。
10. **driver**:IL 里有 `unwind ``` 就强制走 GAS 文本路径(`src/driver/aot.rs`),
    直写 Mach-O 的 object 路径没有 EH 表。
11. **CFI 覆盖**:`ir_builder_capi` 里 IL 含 `dbgloc` **或** `unwind ``` 都打开
    debug_info,于是模块内所有函数都有 `.cfi_*`。否则没有 cleanup 的帧只能靠帧指针
    链,展开会中途丢栈。**结论:panic=unwind 不再需要 `-g`**。

回归保护:

- vendor 侧新增 `qbe_arm64_eh_test.mbt`(4 个测试:personality+LSDA、整函数覆盖的
  call-site 表、无 landing pad 时不发表、ELF 风味不含 Darwin EH 表)。
- codegen 侧新增 `tests/unwind/`(`run.sh` + 2 个程序),用 `// CHECK:` 行断言输出。
- `bash tests/run.sh` 仍然 28/28(panic=abort 逐字节不变:`eh` 只在 `unwinds()`
  且 Mach-O 时非空)。

仍未做(不要误以为已完成):

- 只有 GAS 文本路径有 LSDA;object 路径没有 EH。
- `Drop` 的 sized 分支现在带了 unwind 标注,但 landing pad 里再 panic(双重 panic)
  仍然 abort,符合 Rust 语义,没有专门测试。
- `panic!("{}", ..)` / `panic_any` 会在 panic hook / payload 处理处 abort
  (见 §6.4),与展开机制无关。

### 6.4 其它已知问题(与 P5 无关,先记下)

- **default panic hook 什么都不打印**:`fn main(){panic!("boom")}` 退出码 101 但
  stderr 为空(修复前也是,不是 shim 引入的)。
- 想用 `set_hook`/stderr 缩小范围时会撞到**编译期 ICE**:
  `DefId(...core::io::error::CustomOwner::drop) does not have "optimized_mir"`
  —— backend 对**外部 crate**的非 `#[inline]` `Drop` 实例也去查 `optimized_mir`。
  和 §5 那个"opt-0 下两个单态实例缺失、必须 `-O`"是同一类病:跨 crate 实例跟进
  / 该退回 `instance_mir`+`mir_for_ctfe` 的地方没退。
- `docs/limitations.md` 里"Unwinding is unsupported (panic=abort only)"是过期的,
  已按现状改写。

## 7. 关键不变量 / 注意事项(接手必读)
- **每步必须保持**:`cargo build --lib` 0 error + `bash tests/run.sh` **28/28** +
  `bash tests/unwind/run.sh` **2/2**;panic=abort 路径逐字节不变(gate 在 `unwinds()`,
  且 EH 表只在 `unwinds()` + Mach-O 时发)。vendor 侧动过 `cfg/ssa/gvn/target_arm64`
  时跑 `moon test -p azhzx/qbe -p azhzx/qbe/cfg -p azhzx/qbe/ssa -p azhzx/qbe/gvn
  -p azhzx/qbe/target_arm64/emit -p azhzx/qbe/target_arm64/abi`(当前 168/168)。
  注意本机 `moon test` 全量跑会卡在 `run_asm` 包:那里的 `clang -dynamiclib`
  在**本机环境**下就链接不了(与代码无关,空 .s 也一样),用上面按包的过滤。
- `dist/sysroot-unwind` 用 **`scripts/sysroot-unwind.sh`** 重建(2026-11-28 最新一次
  46 个 rlib/rmeta,耗时约 5–13 分钟)。改了 backend(尤其 capi 的 debug_info、
  emitter 的 LSDA/CFI)后**必须重建**,否则 std 帧还是旧表。
  注意:`target/sysroot-build-unwind/target` 会被 cargo 指纹缓存,backend 变了也要
  `rm -rf` 它才会真的重编 std。
- 改了 `vendor/qbe.mbt` 后 `cargo build` 会自动 `moon build`;改了 backend(尤其 capi 的 debug_info)后**必须重建 dist/sysroot-unwind**。
- qbe.mbt 遵守 `AGENTS.md`:不手写 pinned 表;新 op 属"无上游对应物"的 port 扩展,需自带测试。
- 不要用 `ld -r` 合并 C++ EH 对象(丢 `__unwind_info`)。
- `-O` 必需(规避 opt-0 的两个缺失实例;或另行修复实例跟进)。
- 现有 `QBE_MBT_SAVE_ASM` env 可保存 GAS 输出;aot.rs 的 `QBE_MBT_SAVE_JSON` 忽略。
- 工作树未提交;新增未跟踪文件:`src/eh_shim.rs`、`src/eh_shim_asm.s`、
  `tests/run-pass/28_dyn_drop.rs`、`tests/unwind/`(run.sh + 2 个程序)、
  `scripts/sysroot-unwind.sh`、`vendor/qbe.mbt/qbe_arm64_eh_test.mbt`。改动文件见 `git status`。

## 8. 当前 git 状态(未提交)
- codegen: `docs/limitations.md src/abi.rs src/base.rs src/driver/aot.rs src/lib.rs src/module.rs tests/harness.c` + 新文件 `src/eh_shim.rs src/eh_shim_asm.s`;子模块 `vendor/qbe.mbt` 改动。
- vendor/qbe.mbt: `cfg/cfg.mbt gvn/gcm.mbt gvn/gvn.mbt ir_builder_capi/capi.mbt
  parser/func.mbt ssa/ssa.mbt target_arm64/abi/abi_arm64.mbt
  target_arm64/emit/emit_arm64.mbt types/ins.mbt types/op.mbt types/opinfo.mbt`
  + 新文件 `qbe_arm64_eh_test.mbt`;两个 `pkg.generated.mbti` 随 `moon info` 更新。
