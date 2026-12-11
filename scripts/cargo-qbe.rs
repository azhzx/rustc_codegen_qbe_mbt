//! cargo driver that makes every rustc invocation use the QBE backend.
//!
//! Mirrors cg_clif's scripts/cargo-clif.rs: it points RUSTC at the rustc-qbe
//! wrapper and records the real rustc in QBE_REAL_RUSTC.
//!
//! It also forces cargo's host/target artifact split so build scripts and proc
//! macros are compiled by the host compiler against the host std, while the
//! target code uses the self-hosted sysroot and the QBE backend.

use std::env;
use std::ffi::OsString;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let exe = env::current_exe().unwrap_or_default();
    let wrapper = exe
        .parent()
        .map(|dir| dir.join("rustc-qbe"))
        .unwrap_or_else(|| OsString::from("rustc-qbe").into());

    if !wrapper.exists() {
        eprintln!(
            "cargo-qbe: missing rustc-qbe next to this executable ({}); run ./y.sh dist",
            wrapper.display()
        );
        return ExitCode::FAILURE;
    }

    let real = env::var_os("QBE_REAL_RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let mut cmd = Command::new(env::var_os("CARGO_REAL").unwrap_or_else(|| OsString::from("cargo")));
    cmd.env("RUSTC", &wrapper);
    cmd.env("QBE_REAL_RUSTC", &real);

    // Force cargo's host/target artifact split even though the target is the
    // host triple. Host tools (build scripts, proc macros and their deps) are
    // then compiled without --target and rustc-qbe gives them the host std;
    // target code keeps the self-hosted sysroot and the QBE backend.
    if env::var_os("CARGO_BUILD_TARGET").is_none() {
        if let Ok(out) = Command::new(&real).arg("-vV").output() {
            if let Some(host) = String::from_utf8_lossy(&out.stdout)
                .lines()
                .find_map(|l| l.strip_prefix("host: "))
            {
                cmd.env("CARGO_BUILD_TARGET", host.trim());
            }
        }
    }
    cmd.env("QBE_MBT_HOST_SPLIT", "1");
    // If y.sh sysroot installed one next to this binary, compile against it.
    if let Some(dir) = exe.parent() {
        let sysroot = dir.join("sysroot");
        if sysroot.is_dir() {
            let mut flags = env::var("RUSTFLAGS").unwrap_or_default();
            if !flags.contains("--sysroot") {
                flags.push_str(&format!(" --sysroot={}", sysroot.display()));
            }
            // compiler_builtins is not automatically pulled from the custom
            // sysroot by rustc's link step; add it explicitly.
            let libdir = sysroot.join("lib/rustlib/aarch64-apple-darwin/lib");
            if let Ok(entries) = std::fs::read_dir(&libdir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with("libcompiler_builtins-") && name.ends_with(".rlib") {
                        flags.push_str(&format!(" -C link-arg={}", entry.path().display()));
                        break;
                    }
                }
            }
            cmd.env("RUSTFLAGS", flags);
        }
    }
    if let Some(backend) = env::var_os("QBE_MBT_BACKEND") {
        cmd.env("QBE_MBT_BACKEND", backend);
    }
    cmd.args(env::args_os().skip(1));
    match cmd.status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(err) => {
            eprintln!("cargo-qbe: failed to spawn cargo: {err}");
            ExitCode::FAILURE
        }
    }
}
