//! Thin, safe Rust FFI over the qbe.mbt C ABI.
//!
//! The MoonBit side (qbe.mbt, vendored under vendor/qbe.mbt) exposes two entry
//! points that this crate wraps:
//!
//! * qbe_compile_asm(il, gas) -> aarch64 assembly text ("m" Mach-O, "e" ELF)
//! * qbe_compile_object(il)   -> a self-contained Mach-O arm64 object
//!
//! Both return MoonBit Bytes values (garbage-collected MoonBit objects) and
//! report failures through qbe_last_error(). The MoonBit pipeline uses
//! process-global state and is not reentrant, so every call is serialized by a
//! process-wide mutex. The runtime is initialized exactly once.
//!
//! The C shim (src/shim.c, adapted from the qopple crate) bridges MoonBit Bytes
//! objects and plain pointers and performs the one-time runtime init.

#![allow(non_camel_case_types)]

use std::sync::{Mutex, Once};

pub type MbBytes = *mut u8;

extern "C" {
    // src/shim.c
    fn qbe_glue_init();
    fn qbe_glue_bytes(ptr: *const u8, len: usize) -> MbBytes;
    fn qbe_glue_len(b: MbBytes) -> usize;
    fn qbe_glue_free(b: MbBytes);
    fn qbe_glue_error_copy(out: *mut u8, cap: usize) -> usize;

    // include/qbe_builder.h
    fn qbe_compile_asm(il: MbBytes, gas: MbBytes) -> MbBytes;
    fn qbe_compile_asm_debug(il: MbBytes, flags: MbBytes) -> MbBytes;
    fn qbe_compile_object(il: MbBytes) -> MbBytes;
}

static INIT: Once = Once::new();
static LOCK: Mutex<()> = Mutex::new(());

fn ensure_init() {
    INIT.call_once(|| unsafe { qbe_glue_init() });
}

/// Run f with a temporary MoonBit Bytes copy of data.
fn with_bytes<R>(data: &[u8], f: impl FnOnce(MbBytes) -> R) -> R {
    let b = unsafe { qbe_glue_bytes(data.as_ptr(), data.len()) };
    let r = f(b);
    unsafe { qbe_glue_free(b) };
    r
}

/// Copy a MoonBit Bytes value into a Rust vector and release it.
fn take_bytes(b: MbBytes) -> Vec<u8> {
    if b.is_null() {
        return Vec::new();
    }
    let n = unsafe { qbe_glue_len(b) };
    let v = unsafe { std::slice::from_raw_parts(b, n).to_vec() };
    unsafe { qbe_glue_free(b) };
    v
}

/// The most recent qbe error message (may be empty).
pub fn last_error() -> String {
    let mut cap = 1024usize;
    loop {
        let mut buf = vec![0u8; cap];
        let n = unsafe { qbe_glue_error_copy(buf.as_mut_ptr(), cap) };
        if n <= cap {
            buf.truncate(n);
            return String::from_utf8_lossy(&buf).into_owned();
        }
        cap = n;
    }
}

/// Compile QBE IL text to aarch64 assembly text. gas is "m" (Mach-O) or "e"
/// (ELF).
pub fn compile_asm(il: &str, gas: &str) -> Result<String, String> {
    ensure_init();
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = with_bytes(il.as_bytes(), |il_b| {
        with_bytes(gas.as_bytes(), |gas_b| unsafe {
            qbe_compile_asm(il_b, gas_b)
        })
    });
    let bytes = take_bytes(out);
    if bytes.is_empty() {
        Err(last_error())
    } else {
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Compile QBE IL text and return the per-pass IL dump selected by QBE's -d
/// flags (for example "p", "a", "i", "r"). Diagnostic only.
pub fn compile_asm_debug(il: &str, flags: &str) -> Result<String, String> {
    ensure_init();
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = with_bytes(il.as_bytes(), |il_b| {
        with_bytes(flags.as_bytes(), |flags_b| unsafe {
            qbe_compile_asm_debug(il_b, flags_b)
        })
    });
    let bytes = take_bytes(out);
    if bytes.is_empty() {
        Err(last_error())
    } else {
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Compile QBE IL text to a self-contained Mach-O arm64 object file.
pub fn compile_object(il: &str) -> Result<Vec<u8>, String> {
    ensure_init();
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = with_bytes(il.as_bytes(), |il_b| unsafe { qbe_compile_object(il_b) });
    let bytes = take_bytes(out);
    if bytes.is_empty() {
        Err(last_error())
    } else {
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    const ADD: &str =
        "export function w $add(w %a, w %b) {\n@start\n\t%r =w add %a, %b\n\tret %r\n}\n";

    #[test]
    fn asm_contains_function() {
        let asm = super::compile_asm(ADD, "m").expect("compile_asm failed");
        assert!(asm.contains("_add:"), "unexpected assembly:\n{asm}");
        assert!(asm.contains("\tret\n"), "unexpected assembly:\n{asm}");
    }

    #[test]
    fn object_is_nonempty() {
        let obj = super::compile_object(ADD).expect("compile_object failed");
        assert!(obj.len() > 64, "object too small: {}", obj.len());
        let magic = u32::from_le_bytes([obj[0], obj[1], obj[2], obj[3]]);
        assert!(
            magic == 0xfeedfacf || magic == 0xcafebabe,
            "bad magic {magic:#x}"
        );
    }

    #[test]
    fn broken_il_reports_error() {
        let err = super::compile_asm("function $x() { @start", "m").unwrap_err();
        assert!(!err.is_empty(), "expected a diagnostic");
        let obj_err = super::compile_object("not il at all").unwrap_err();
        assert!(!obj_err.is_empty(), "expected a diagnostic");
    }

    #[test]
    fn concurrent_calls_are_serialized() {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..25 {
                        let asm = super::compile_asm(ADD, "m").unwrap();
                        assert!(asm.contains("_add:"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }
}

extern "C" {
    fn qbe_dump_cfg(il: MbBytes) -> MbBytes;
}

/// Diagnostic: describe the parsed control-flow graph of every function.
pub fn dump_cfg(il: &str) -> String {
    ensure_init();
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = with_bytes(il.as_bytes(), |il_b| unsafe { qbe_dump_cfg(il_b) });
    String::from_utf8_lossy(&take_bytes(out)).into_owned()
}

extern "C" {
    fn qbe_set_ssa_dbg(on: i32);
}

/// Diagnostic: enable per-stage tracing of the QBE pipeline.
pub fn set_ssa_dbg(on: bool) {
    ensure_init();
    unsafe { qbe_set_ssa_dbg(if on { 1 } else { 0 }) };
}
