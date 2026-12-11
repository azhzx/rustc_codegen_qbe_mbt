//! rustc driver that loads the QBE codegen backend.
//!
//! This mirrors cg_clif's scripts/rustc-clif.rs. The real rustc is taken from
//! QBE_REAL_RUSTC (set by cargo-qbe) so the wrapper cannot recurse when a build
//! system points RUSTC at it.
//!
//! cargo-qbe forces a normal host/target artifact split (cargo --target with the
//! host triple). Build scripts, proc macros and every crate they depend on are
//! then compiled without --target, and those host artifacts use the host std:
//! they are loaded into rustc, so they must not link the self-hosted sysroot.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

fn locate_backend() -> PathBuf {
    if let Some(path) = env::var_os("QBE_MBT_BACKEND") {
        return PathBuf::from(path);
    }
    let exe = env::current_exe().unwrap_or_default();
    let base = exe
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    for profile in ["release", "debug"] {
        let candidate = base
            .join("target")
            .join(profile)
            .join("librustc_codegen_qbe_mbt.dylib");
        if candidate.exists() {
            return candidate;
        }
    }
    panic!(
        "rustc-qbe: cannot find librustc_codegen_qbe_mbt.dylib; set QBE_MBT_BACKEND"
    );
}

fn main() -> ExitCode {
    let real = env::var_os("QBE_REAL_RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let backend = locate_backend();
    let mut args: Vec<OsString> = env::args_os().skip(1).collect();

    let host_split = env::var_os("QBE_MBT_HOST_SPLIT").is_some();
    let has_target = args.iter().any(|a| {
        let a = a.to_string_lossy();
        a == "--target" || a.starts_with("--target=")
    });
    let mut crate_name = String::new();
    let mut is_host_tool = false;
    let mut is_proc_macro = false;
    let mut is_dep = false;
    let mut is_sysroot_crate = false;
    let dep_denylist = [
        "libc",
        "memchr",
        "object",
        "rustc-demangle",
        "adler2",
        "cfg-if",
        "rustc-literal-escaper",
        "rustc-std-workspace-core",
        "rustc-std-workspace-alloc",
        "rustc-std-workspace-std",
        "hashbrown",
        "std_detect",
        "gimli",
        "miniz_oxide",
        "addr2line",
        "proc_macro",
    ];
    for window in args.windows(2) {
        if window[0] == "--crate-name" {
            crate_name = window[1].to_string_lossy().into_owned();
            if crate_name == "build_script_build"
                || crate_name == "build_script_main"
                || crate_name == "compiler_builtins"
            {
                is_host_tool = true;
            }
            if dep_denylist.contains(&crate_name.as_str()) {
                is_dep = true;
            }
            if matches!(crate_name.as_str(), "core" | "alloc" | "std" | "compiler_builtins") {
                is_sysroot_crate = true;
            }
        }
        if window[0] == "--crate-type" && window[1].to_string_lossy().contains("proc-macro") {
            is_host_tool = true;
            is_proc_macro = true;
        }
    }
    // A cargo build with the host/target split compiles host tools without
    // --target. Those are build scripts, proc macros and their dependencies,
    // and they run inside rustc: use the host std for them. compiler_builtins
    // is special: it is part of the target sysroot even though the old
    // build-std path also builds it with the host compiler.
    let host_artifact = host_split && !has_target && crate_name != "compiler_builtins";
    let host_std = is_proc_macro || host_artifact;
    if host_std && !is_sysroot_crate {
        // The macro dylib is loaded into rustc, and rustc's own unwinder cannot
        // catch an exception produced by a different panic_unwind copy. Drop
        // the self-hosted sysroot and panic flags so host artifacts link the
        // rustup std instead.
        strip_self_hosted_flags(&mut args);
    }
    let mut dep_skip = false;
    if is_dep && env::var_os("QBE_MBT_SKIP_DEPS").is_some() {
        // FIXME(qbe-mbt): third-party sysroot dependencies (libc, memchr, ...)
        // are currently built by LLVM because they use SIMD / inline assembly
        // or trigger rustc bugs under this backend. std itself still uses the
        // QBE backend. See docs/m3-progress.md.
        is_host_tool = true;
        dep_skip = true;
    }
    if dep_skip {
        // LLVM-built dependencies must instantiate their own shared generics;
        // otherwise they leave drop glue for std to define, and the QBE std
        // build does not necessarily collect those shims.
        args.push(OsString::from("-Zshare-generics=off"));
    }
    let force_llvm = is_proc_macro || host_artifact;
    if !force_llvm && !(is_host_tool && env::var_os("QBE_MBT_SKIP_HOST_TOOLS").is_some()) {
        args.push(OsString::from(format!(
            "-Zcodegen-backend={}",
            backend.display()
        )));
    }
    if env::var_os("QBE_MBT_DEBUG_ARGS").is_some() {
        eprintln!("rustc-qbe real={:?} args={:?}", real, args);
    }
    match Command::new(real).args(&args).status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(err) => {
            eprintln!("rustc-qbe: failed to spawn rustc: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Drop the flags that select the self-hosted sysroot and its panic strategy.
/// Cargo's RUSTFLAGS applies to build scripts and proc macros too; without this
/// they would link the QBE-built panicking std into a host dylib.
fn strip_self_hosted_flags(args: &mut Vec<OsString>) {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let a = args[i].to_string_lossy();
        if a.starts_with("--sysroot=") {
            i += 1;
            continue;
        }
        if a == "--sysroot" {
            i += 2;
            continue;
        }
        let stripped = [
            "-Cpanic=",
            "-Cdebug-assertions=",
            "-Coverflow-checks=",
            "-Ccodegen-units=",
            "-Clink-arg=-lc++abi",
        ]
        .iter()
        .any(|p| a.starts_with(p));
        if stripped {
            i += 1;
            continue;
        }
        if a == "-C" && i + 1 < args.len() {
            let b = args[i + 1].to_string_lossy();
            if b.starts_with("panic=")
                || b.starts_with("debug-assertions=")
                || b.starts_with("overflow-checks=")
                || b.starts_with("codegen-units=")
                || b.starts_with("link-arg=-lc++abi")
            {
                i += 2;
                continue;
            }
        }
        out.push(args[i].clone());
        i += 1;
    }
    *args = out;
}
