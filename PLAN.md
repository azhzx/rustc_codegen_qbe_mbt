# rustc_codegen_qbe_mbt — 实施计划

目标: 模仿 rust-lang/rustc_codegen_cranelift (cg_clif) 的架构, 实现一个基于 QBE 的
rustc codegen backend. QBE 使用本机 ~/Desktop/qbe.mbt (MoonBit 重实现, 带 C ABI /
Rust FFI), 通过**进程内 FFI** 调用, 不用 subprocess.

项目目录: ~/Desktop/rustc_codegen_qbe_mbt (目前只有本计划文件)
状态: PLAN ONLY -- 等待确认后再开工.

======================================================================
0. 结论先行: 推荐架构
======================================================================

  rustc (nightly-2026-11-20, rustc-dev)
        |  加载
        v
  librustc_codegen_qbe_mbt.dylib (crate-type=dylib)
        |
  +-----+--------------------------------------+
  | rustc_codegen_ssa 框架                     |  MIR / mono / CGU / link 由 rustc 驱动
  |   + 我们的 Builder trait 实现              |
  +-----+--------------------------------------+
        | 生成 QBE IL 文本 (SSA)
        v
  qbe-mbt-ffi (Rust, FFI 薄封装)
        | extern "C" 进程内调用, 全局 Mutex 串行化
        v
  qbe.mbt 原生静态库 (MoonBit -> C ABI)
  qbe_compile_asm / qbe_compile_object
        |
  aarch64 assembly 文本 / Mach-O arm64 object
        |
        v
  rustc 默认 linker (cc) 链接 std / libc

核心决策 (建议):

| 决策点 | 选择 | 理由 |
|---|---|---|
| MIR->QBE 表达 | 生成 QBE IL 文本 (不用 qopple builder API) | MIR lowering 需要 data 重定位、间接调用、任意 op、thread data、blit 等; 文本能表达全部 QBE 语义, 也最好调试 |
| QBE 调用方式 | qbe.mbt 的 ir_builder_capi 新增 2 个 C 导出, Rust 薄 FFI | 现有 C ABI 只有 builder 接口; 文本编译入口只需 ~100 行 MoonBit |
| 链接 qbe.mbt | 复用 qopple crate 的 build.rs 链接机制 (从源码构建 MoonBit 静态库), 新项目内建 qbe-mbt-ffi crate | 已验证可把 MoonBit 原生库链进 Rust cdylib |
| 首个目标 | aarch64-apple-darwin (本机) | qbe.mbt C ABI 目前只发 arm64; x86_64/Linux 放 M5+ |
| ABI 策略 | 移植 cg_clif 的 rustc_abi::FnAbi -> QBE 签名映射; Rust ABI 多寄存器返回值用隐藏 sret 约定 (自建 sysroot 内统一); extern "C" 多寄存器后续用 QBE :type 聚合 | QBE 只有单返回值 |
| panic | 只支持 panic=abort | QBE 无 unwind/landing pad, cg_clif 默认也是 abort |
| 优化 | MIR local -> 栈槽, 由 QBE promote/loadopt/gvn 做 mem2reg | QBE 前端的标准模型; 正确性优先 |
| 构建系统 | 移植 cg_clif 的 y.sh + build_system crate | 需要 build backend / build sysroot / test / driver wrapper |

======================================================================
1. 与 cg_clif 的模块对应
======================================================================

cg_clif src/ 共 ~17.3k 行; 我们按里程碑裁剪, 先做核心 ~5-7k 行.

  cg_clif                          -> 我们的对应物
  src/lib.rs (CodegenBackend)      -> src/lib.rs (一一对应 + __rustc_codegen_backend)
  src/driver/aot.rs (392 行)       -> src/driver/aot.rs (ExtraBackendMethods +
                                       WriteBackendMethods; CGU codegen 后调 FFI 出 object)
  src/driver/mod.rs                -> src/driver/mod.rs
  src/base.rs (1143 行)            -> src/base.rs (Builder trait 核心: MIR -> IR)
  src/value_and_place.rs (974)     -> src/value_and_place.rs (CValue/CPlace, projection 地址)
  src/abi/ (1500+)                 -> src/abi/ (FnAbi/PassMode -> QBE 签名; 先 pass_mode/returning)
  src/cast.rs num.rs common.rs     -> 同名
  src/constant.rs (616)            -> src/constant.rs (静态数据 + 重定位)
  src/discriminant.rs unsize.rs vtable.rs pointer.rs -> 同名
  src/intrinsics/ (~5k, 大头 SIMD) -> 先 intrinsics/mod.rs 子集; SIMD 推迟
  src/allocator.rs main_shim.rs    -> 同名 (__rust_alloc*, main/lang_start)
  src/debuginfo/ (~1.5k)           -> 推迟 (qbe.mbt 有 dbg_loc/dbg_var + DWARF)
  src/inline_asm.rs global_asm.rs  -> 推迟
  build_system/ (~1.4k)            -> build_system/ (prepare/build/test/sysroot)
  y.sh scripts/rustc-clif.rs       -> y.sh scripts/rustc-qbe.rs
  scripts/cargo-clif.rs            -> scripts/cargo-qbe.rs
  example/ build_system/tests.rs   -> tests/run-pass tests/abi + 测试 harness

======================================================================
2. 项目骨架
======================================================================

  rustc_codegen_qbe_mbt/
    Cargo.toml                  backend crate: [lib] crate-type=["dylib"]
    rust-toolchain.toml         nightly-2026-11-20 + rust-src,rustc-dev,llvm-tools,rustfmt
    y.sh / y.cmd                build system 前端
    build_system/               prepare / build / build-sysroot / test
    qbe-mbt-ffi/                Rust FFI wrapper (workspace member)
      build.rs                  改编自 qopple/build.rs (Apache-2.0 署名)
      src/lib.rs                extern "C" 声明 + bytes 拷贝 + 全局 Mutex
    src/                        见上表
    scripts/                    rustc-qbe.rs / cargo-qbe.rs / build-sysroot
    vendor/qbe.mbt/             git submodule: qbe.mbt (含新增 C 导出的提交)
    tests/                      run-pass / abi / codegen 单测
    example/                    hello、struct、u128、vtable 等手写例子
    docs/                       usage.md / architecture.md / limitations.md
    THIRD_PARTY_NOTICES.md      cg_clif (MIT/Apache)、QBE (MIT)、qbe.mbt (Apache)
    .github/workflows/ci.yml    macOS arm64: toolchain + moon + build + tests

许可证: 建议 Apache-2.0 OR MIT 双许可 (与 cg_clif 一致, 便于移植其代码并保留署名).

======================================================================
3. QBE 侧改动 (qbe.mbt 仓库, 约 100-150 行)
======================================================================

现有 include/qbe_builder.h 只有 builder 路径; 在 ir_builder_capi/capi.mbt 新增
文本直编入口 (复用 root 的 @qbe.compile_arm64 / compile_arm64_object):

  /* 新增: QBE IL 文本 -> aarch64 assembly (gas: "m" Mach-O / "e" ELF) */
  moonbit_bytes_t qbe_compile_asm(moonbit_bytes_t il, moonbit_bytes_t gas);
  /* 新增: QBE IL 文本 -> 自包含 Mach-O arm64 object */
  moonbit_bytes_t qbe_compile_object(moonbit_bytes_t il);
  /* 复用: moonbit_bytes_t qbe_last_error(void); */

要点:
- 失败返回空 bytes + qbe_last_error(); Rust 侧立即拷贝后丢弃 MoonBit bytes.
- 入口使用 MoonBit 全局状态, 不可重入; Rust 侧全局 Mutex 串行化 (同 qopple module lock).
- qopple 的 build.rs 从源码构建 ir_builder_capi 时自动带上新导出.
- 推进方式二选一 (待确认):
  1) 在 qbe.mbt 仓库提交这 2 个导出 (推荐; 本机就是该仓库), 本项目 submodule 指向该提交;
  2) 本项目 vendor 一份带补丁的 qbe.mbt 副本 (更自包含但体积大、升级麻烦).

======================================================================
4. MIR -> QBE 降级设计
======================================================================

4.1 模块与 SSA
- 每个 CGU = 一个 QBE 模块; 每个 mono item (fn/static) -> QBE 函数/数据.
- 每个 MIR BasicBlock -> QBE block; CFG 直接映射.
- MIR local 全部 alloc8 1 / alloc4/8/16 (按类型 + 对齐), load/store 照 MIR; 依赖 QBE
  promote + loadopt + coalesce 做 mem2reg.
- 每条指令产生新临时量 (SSA); phi 用 QBE block parameter:
  %x =w phi @a %v1, @b %v2 (前驱顺序 = 块定义序, 生成时排序).
- 临时量命名 %t0, %t1, ... (每函数重新编号, 避免名字转义问题).

4.2 表达式与内存
- Place (local + projections): 地址 = base + 常量偏移 (rustc TyAndLayout) + 索引*元素大小;
  指针一律 l.
- Rvalue: 算术/比较/转换 -> QBE op; bool 用 w; i8/i16/i32 用 w + extsb/extub/extsh/extuh
  或掩码; i64/指针 l; f32/f64 s/d.
- 转换: cast/bitcast/extend/trunc/float<->int (QBE stosi/dtosi/sltof/ultof/...).
- 聚合拷贝: 已知大小 -> blit %dst, %src, N; 动态大小 -> 调 memcpy.
- switchInt -> 链式 jnz (QBE 无 switch); Select -> 分支 + block param (QBE 无 select).
- Unreachable/Abort -> hlt / 调 abort.

4.3 ABI (最难点, 先做实验再定稿)
- 用 rustc 的 FnAbi (fn_abi_of_instance/fn_abi_of_fn_ptr), 不自己重新分类.
- PassMode -> QBE 只含 w/l/s/d 的签名:
    Ignore: 无参;
    Direct: 单个 scalar -> w/l/s/d;
    Indirect/Cast 多 scalar: 先按 cg_clif 方式拆成多个标量参数;
    返回值: Direct 单标量 -> QBE ret; Indirect -> 隐藏首参 sret 指针;
    多寄存器返回 (u128 / 16 字节 struct / PassMode::Cast): Rust ABI 采用我们自己的
    隐藏 sret 约定 (自建 sysroot 内所有 crate 一致); extern "C" 多寄存器后续用
    QBE :type 聚合或拆解, 先干净报 unsupported.
- 闭包 env 参数: 按 FnAbi 作为额外普通参数传递 (不依赖 QBE 的 env 语法).
- 对齐/填充遵循 rustc AbiAndPrefAlign; QBE function :type 仅用于后续 C ABI 聚合.

4.4 数据 / 符号
- static/const: QBE data $sym = align N { b ..., l $fn+off, z ... }; 文本天然支持指针重定位.
- linkage: export function; weak/linkonce 先通过 asm 后处理 (Mach-O .weak_definition) 或
  强制 -Ccodegen-units=1 规避, M4 完整实现.
- TLS: QBE 有 thread data 语法, 文本可直接输出; 真 std 时再启用.
- 名称: rustc mangling 后以 _ 开头可用; 特殊字符用 $"..." quoted symbol.

4.5 对象文件与链接
- 首选 (M1-M2): FFI 返回 assembly 文本 -> 临时 .s -> 系统 cc -c -> .o (rustc 本就用 cc
  链接), 可在文本里做 weak/linkage 后处理, Linux/macOS 通用.
- 优化 (M5+): FFI qbe_compile_object 直接返回 Mach-O arm64 object 字节, 写进 rustc
  CompiledModule::object, 不再依赖系统汇编器 (qbe.mbt object writer 已自包含 arm64
  Mach-O; 需补 weak/visibility).
- 链接完全交给 rustc 默认 linker (cc), backend 不自己调 ld.

======================================================================
5. 里程碑 (每个都有可运行验收)
======================================================================

M0 -- 骨架 + FFI 打通 (0.5-1 天)
  [ ] 安装固定工具链 nightly-2026-11-20 + rustc-dev,rust-src,llvm-tools,rustfmt
      (已验证该 nightly 的 aarch64-apple-darwin rustc-dev 可用)
  [ ] 仓库骨架 + rust-toolchain.toml + Cargo.toml (crate-type dylib) + 双许可
  [ ] 最小 CodegenBackend (name/init/codegen_crate 空实现) + __rustc_codegen_backend;
      cargo build --release 得到 dylib; rustc -Zcodegen-backend=... --emit=metadata 能加载
  [ ] qbe.mbt 新增 qbe_compile_asm/qbe_compile_object; qbe-mbt-ffi crate 构建 + 单测:
      手写 IL -> asm 非空; 错误走 qbe_last_error; 10 万次调用无泄漏 (粗查)
  [ ] 并发验证: 两线程各 1000 次 compile (Mutex 串行), 结果一致、无崩溃
  验收: y.sh build 产出 dist/lib/librustc_codegen_qbe_mbt.dylib

M1 -- no_std hello (3-5 天)
  [ ] Builder trait 最小子集: 参数/返回、local alloc+load/store、整数算术/比较、
      goto/if/switchInt、直接调用、ret
  [ ] 接 rustc_codegen_ssa 驱动 (base::codegen_crate + compile_codegen_unit),
      codegen 出 assembly -> cc -> object -> rustc link
  [ ] 测试: #![no_std] #![no_main] #[no_mangle] extern "C" fn main() -> i32 { 42 }
      在 aarch64-apple-darwin 编译、链接、执行返回 42; fib/loop/recursion 等 10+ 用例
  验收: tests/run-pass 的 no_std 子集 100% 通过 (对比 LLVM 编译结果)

M2 -- core 语义 (1-2 周)
  [ ] 全部标量 BinOp/UnOp、cast、i128/u128 (sret 约定)、float 运算与比较、
      memcpy/memset、struct/array/tuple load/store、drop glue、bounds check + panic 调用、
      select/switch、间接调用 (函数指针)、extern "C" 基本调用
  [ ] abi 模块: PassMode 全分支 + sret/参数拆分; 与 C 库互调 (printf/strlen/qsort)
  [ ] 错误路径: 未支持特性干净报 unsupported, 不 ICE
  验收: core 子集 (core::mem/Option/切片/迭代器手写版) 在 no_std 下运行; ABI 用例通过

M3 -- 自建 sysroot + 真 std hello world (2-4 周)
  [ ] build-sysroot: -Zbuild-std 用我们的 backend 编 std/core/alloc/panic_abort
      (cg_clif 同款流程); allocator shim (__rust_alloc*)、panic=abort、main/lang_start
  [ ] vtable/dyn Trait、slice/str、DST、基本 core::fmt (println!)
  [ ] driver: dist/bin/rustc-qbe、cargo-qbe (-Zcodegen-backend + --sysroot)
  验收: cargo-qbe run 跑通 fn main() { println!("hello {}", 1+2); };
      15 个 cg_clif 风格 example 子集 (struct/enum/vec/string/closure) 通过

M4 -- 健壮性 / ABI 完整 (2-4 周)
  [ ] weak/linkonce/visibility/#[link_section]、TLS、atomics (需 qbe.mbt 扩展 CAS/RMW 或
      libatomic 路线)、u128 全操作、f32/f64 边界/NaN、#[global_allocator]、
      #[panic_handler]、--emit=asm/obj、-Copt-level 映射
  [ ] 测试矩阵: 多 crate、proc-macro、cargo 依赖、abi-cafe 集成、差分测试
  验收: cg_clif 核心测试思路 (run-pass + rustc 代码生成测试子集) 达标

M5 -- 工具链 / CI / 文档 / 可选 JIT (1-2 周)
  [ ] y.sh prepare/build/test 全套; GitHub Actions (macos-15-arm64):
      Rust nightly + MoonBit + submodule + build + sysroot + run-pass
  [ ] cargo-qbe 体验; --emit asm 输出 QBE 汇编; 文档
  [ ] 可选: JIT 模式 (qbe.mbt 有 arm64 JIT + 符号 fixup)、debuginfo、
      x86_64/Linux 目标 (需扩展 qbe.mbt C ABI 的 target 参数与 ELF 路径)

======================================================================
6. 测试与 CI 策略
======================================================================

1. 单元测试: MIR->IL 文本快照 (断言关键 IL 片段).
2. run-pass: tests/run-pass/*.rs, rustc-qbe 编成 exe 运行, 断言输出/exit code;
   同一文件用 LLVM 编一份做行为差分.
3. ABI: Rust <-> C 互调 (结构体传参/返回、HFA、u128、变参), 尽量用 abi-cafe 规则.
4. compile-fail: 未支持特性必须干净报错.
5. QBE/FFI: IL->asm/object round-trip、错误路径、并发/内存.
6. CI: macos-15-arm64; 缓存 cargo/moon; y.sh build && y.sh test; nightly 与 moonc
   (>= 0.10.21) 都固定.

======================================================================
7. 风险清单
======================================================================

| 风险 | 影响 | 缓解 |
|---|---|---|
| QBE 单返回值 vs Rust 多寄存器返回 (u128/小聚合) | 无法与 LLVM 预编译 std 互调 | 自建 sysroot 统一 sret; C ABI 用 QBE :type; 先限制/报错 |
| weak/linkonce linkage | 跨 crate 泛型实例化重复符号 | asm 后处理 + 强制单 CGU; 后续 object writer 加 weak |
| QBE 无 atomics CAS/RMW、无 SIMD、无 unwinding | std 部分功能不可用 | 明确 limitations; atomics 走 qbe.mbt 扩展或 libcalls; panic=abort |
| rustc_private API 频繁变动 | 编译不过 | 固定 nightly (同 cg_clif); 驱动层隔离在 lib.rs/driver |
| MoonBit FFI 线程安全 / GC | 崩溃/内存错误 | 全局 Mutex; 立即拷贝 bytes; 不持有 MoonBit 句柄 |
| QBE 后端本身边界 bug (demo 之外) | 生成错误代码 | 先在 qbe.mbt 修 (自有仓库, 可加测试) |
| 性能 (alloca+mem2reg) | 慢 | 正确性优先; 后续 MIR 级 SSA 或更强 pass |
| 构建复杂度 (nightly+rustc-dev+MoonBit) | CI 慢/脆 | y.sh 完整脚本 + 缓存; 文档化环境 |
| 许可证 | 法律风险 | 双许可 + THIRD_PARTY_NOTICES |

======================================================================
8. v0 明确不做
======================================================================

- SIMD / std::arch intrinsics
- asm! / global_asm! (后续可用系统 clang)
- unwinding / panic=unwind / EH / catch_unwind
- f16/f128、部分 128-bit 原子
- LTO、coverage、增量编译优化
- Windows / x86_64 / Linux 目标 (M5+, 需 qbe.mbt C ABI 扩展 target)
- debuginfo (后续接 qbe.mbt DWARF)

======================================================================
9. 开工前需要确认
======================================================================

1. 目标平台: 先只做 aarch64-apple-darwin (本机) 是否 OK? (qbe.mbt C ABI 目前只发 arm64;
   x86_64/Linux 放 M5+.)
2. 允许修改 qbe.mbt: 新增 2 个 C 导出并提交到 qbe.mbt 仓库 (本机 ~/Desktop/qbe.mbt),
   本项目以 submodule 固定该提交 -- 可以吗? 替代: vendor 一份带补丁的 qbe.mbt.
3. 许可证: Apache-2.0 OR MIT 双许可 (移植 cg_clif 代码) 是否可以?
4. 工具链: 固定 nightly-2026-11-20 (rustc 1.102 nightly, rustc-dev 已验证可用) 是否 OK?
5. 进度期望: 本轮先做 M0 (骨架+FFI 打通) 并汇报, 再继续 M1, 可以吗?

确认后我会:
1. 创建 ~/Desktop/rustc_codegen_qbe_mbt 骨架与工具链;
2. 在 qbe.mbt 加文本编译 C 导出并写 FFI crate, 先跑通 IL -> asm/object;
3. 再接 rustc backend, 做出第一个可执行程序.
