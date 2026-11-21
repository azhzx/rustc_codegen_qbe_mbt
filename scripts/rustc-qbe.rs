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
    for window in args.windows(2) {
        if window[0] == "--crate-name"
            && (window[1] == "build_script_build"
                || window[1] == "build_script_main"
                || window[1] == "compiler_builtins")
        {
            is_host_tool = true;
        }
        if window[0] == "--crate-type" && window[1].to_string_lossy().contains("proc-macro") {
            is_host_tool = true;
        }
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
