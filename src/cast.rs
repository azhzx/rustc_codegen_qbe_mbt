//! Scalar casts, ported from cg_clif src/cast.rs and src/num.rs.
//!
//! MIR integer types narrower than 32 bits are kept in QBE w registers with
//! their low bits valid; every operation that needs the value's mathematical
//! value (division, shift-right, comparison, cast to a wider type) first
//! canonicalizes it with the QBE extension op that matches the Rust type's
//! signedness.

use crate::module::{QbeFunction, QbeType, QbeValue};
use crate::prelude::*;

/// Zero/sign-extend an i8 or i16 value to a w-class value, or pass an i32
/// through. The returned value has all 32 bits defined.
pub(crate) fn canon_to_w(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    signed: bool,
) -> QbeValue {
    match (from, signed) {
        (QbeType::I8, true) => f.emit_un("extsb", QbeType::I32, v),
        (QbeType::I8, false) => f.emit_un("extub", QbeType::I32, v),
        (QbeType::I16, true) => f.emit_un("extsh", QbeType::I32, v),
        (QbeType::I16, false) => f.emit_un("extuh", QbeType::I32, v),
        (QbeType::I32, _) => v,
        other => panic!("qbe-mbt: canon_to_w called for {other:?}"),
    }
}

/// Zero/sign-extend an integer value to a l-class value (64 bits defined).
pub(crate) fn canon_to_l(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    signed: bool,
) -> QbeValue {
    match from {
        QbeType::I64 | QbeType::Ptr => v,
        QbeType::I8 | QbeType::I16 | QbeType::I32 => {
            let w = canon_to_w(f, v, from, signed);
            if signed {
                f.emit_un("extsw", QbeType::I64, w)
            } else {
                f.emit_un("extuw", QbeType::I64, w)
            }
        }
        other => panic!("qbe-mbt: canon_to_l called for {other:?}"),
    }
}

/// Mask a value down to the low bits of the target integer type.
pub(crate) fn truncate_int(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    to: QbeType,
) -> QbeValue {
    let class_from = from.class();
    let mask = match to {
        QbeType::I8 => Some(0xFFi64),
        QbeType::I16 => Some(0xFFFFi64),
        QbeType::I32 => Some(0xFFFFFFFFi64),
        QbeType::I64 | QbeType::Ptr => None,
        other => panic!("qbe-mbt: truncate_int to {other:?}"),
    };
    match mask {
        Some(mask) if class_from == "w" => f.emit_bin("and", QbeType::I32, v, QbeValue::Int(mask)),
        Some(mask) => f.emit_bin("and", QbeType::I64, v, QbeValue::Int(mask)),
        None => v,
    }
}

pub(crate) fn int_to_int(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    to: QbeType,
    from_signed: bool,
) -> QbeValue {
    // Extend or truncate according to the byte widths.
    let from_bits = from.size().unwrap_or(8) * 8;
    let to_bits = to.size().unwrap_or(8) * 8;
    if from_bits < to_bits {
        if to_bits <= 32 {
            canon_to_w(f, v, from, from_signed)
        } else {
            canon_to_l(f, v, from, from_signed)
        }
    } else if from_bits > to_bits {
        truncate_int(f, v, from, to)
    } else {
        v
    }
}

pub(crate) fn int_to_float(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    to: QbeType,
    from_signed: bool,
) -> QbeValue {
    let op = if from == QbeType::I64 || from == QbeType::Ptr {
        if from_signed { "sltof" } else { "ultof" }
    } else {
        if from_signed { "swtof" } else { "uwtof" }
    };
    let v = if from == QbeType::I64 || from == QbeType::Ptr {
        v
    } else {
        canon_to_w(f, v, from, from_signed)
    };
    f.emit_un(op, to, v)
}

pub(crate) fn float_to_int(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    to: QbeType,
    from_signed: bool,
) -> QbeValue {
    let op = match (from, from_signed) {
        (QbeType::F32, true) => "stosi",
        (QbeType::F32, false) => "stoui",
        (QbeType::F64, true) => "dtosi",
        (QbeType::F64, false) => "dtoui",
        _ => panic!("qbe-mbt: float_to_int from {from:?}"),
    };
    let wide = if to == QbeType::I64 || to == QbeType::Ptr {
        QbeType::I64
    } else {
        QbeType::I32
    };
    let r = f.emit_un(op, wide, v);
    truncate_int(f, r, wide, to)
}

pub(crate) fn float_to_float(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    to: QbeType,
) -> QbeValue {
    match (from, to) {
        (QbeType::F32, QbeType::F64) => f.emit_un("exts", QbeType::F64, v),
        (QbeType::F64, QbeType::F32) => f.emit_un("truncd", QbeType::F32, v),
        (a, b) if a == b => v,
        _ => panic!("qbe-mbt: float_to_float {from:?} -> {to:?}"),
    }
}

pub(crate) fn copy_value(f: &mut QbeFunction, v: QbeValue, ty: QbeType) -> QbeValue {
    f.emit_un("copy", ty, v)
}

/// Reinterpret a float's bits as an integer (QBE cast op with an integer
/// result class).
pub(crate) fn bitcast_float_to_int(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    to: QbeType,
) -> QbeValue {
    match (from, to) {
        (QbeType::F32, QbeType::I32)
        | (QbeType::F32, QbeType::I8)
        | (QbeType::F32, QbeType::I16) => {
            let r = f.emit_un("cast", QbeType::I32, v);
            truncate_int(f, r, QbeType::I32, to)
        }
        (QbeType::F64, QbeType::I64) => f.emit_un("cast", QbeType::I64, v),
        _ => panic!("qbe-mbt: unsupported float bitcast {from:?} -> {to:?}"),
    }
}

/// Reinterpret an integer's bits as a float (QBE cast op with a float result
/// class).
pub(crate) fn bitcast_int_to_float(
    f: &mut QbeFunction,
    v: QbeValue,
    from: QbeType,
    to: QbeType,
) -> QbeValue {
    match (from, to) {
        (QbeType::I32, QbeType::F32)
        | (QbeType::I8, QbeType::F32)
        | (QbeType::I16, QbeType::F32) => {
            let i = if matches!(from, QbeType::I32) {
                v
            } else {
                canon_to_w(f, v, from, false)
            };
            f.emit_un("cast", QbeType::F32, i)
        }
        (QbeType::I64, QbeType::F64) => f.emit_un("cast", QbeType::F64, v),
        _ => panic!("qbe-mbt: unsupported int bitcast {from:?} -> {to:?}"),
    }
}
