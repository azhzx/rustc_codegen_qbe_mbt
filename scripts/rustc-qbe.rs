//! rustc driver that loads the QBE codegen backend.
//!
//! This mirrors cg_clif's scripts/rustc-clif.rs. The real rustc is taken from
//! QBE_REAL_RUSTC (set by cargo-qbe) so the wrapper cannot recurse when a build
//! system points RUSTC at it.
//!
//! FIXME(qbe-mbt): cg_clif also injects a custom sysroot and build-std flags
//! here. A self-hosted sysroot needs the M3 standard-library bring-up; until
//! then this driver only works for no_std crates that link against the
//! rustup-provided core/compiler_builtins.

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

    // Build scripts and proc macros run on the host and link the precompiled
    // standard library. They must not use this backend (there is no self-hosted
    // sysroot yet); cargo already builds them for the host.
    let mut is_host_tool = false;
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
            let name = window[1].to_string_lossy();
            if name == "build_script_build"
                || name == "build_script_main"
                || name == "compiler_builtins"
            {
                is_host_tool = true;
            }
            if dep_denylist.contains(&name.as_ref()) {
                is_dep = true;
            }
            if matches!(name.as_ref(), "core" | "alloc" | "std") {
                is_sysroot_crate = true;
            }
        }
        if window[0] == "--crate-type" && window[1].to_string_lossy().contains("proc-macro") {
            is_host_tool = true;
        }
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
    if is_sysroot_crate {
        // The self-hosted core/alloc/std must also instantiate their own
        // generics; otherwise vtable entries can reference functions that no
        // downstream crate defines (the binary link blocker).
        args.push(OsString::from("-Zshare-generics=off"));
    }
    if !(is_host_tool && env::var_os("QBE_MBT_SKIP_HOST_TOOLS").is_some()) {
        args.push(OsString::from(format!(
            "-Zcodegen-backend={}",
            backend.display()
        )));
    }
    match Command::new(real).args(&args).status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(err) => {
            eprintln!("rustc-qbe: failed to spawn rustc: {err}");
            ExitCode::FAILURE
        }
    }
}
