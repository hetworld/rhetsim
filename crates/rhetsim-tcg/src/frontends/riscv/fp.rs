//! RISC-V floating-point semantics shared by the interpreter and the JIT
//! helpers: NaN boxing, canonical-NaN generation, exception flags, rounding
//! modes and the integer conversions.
//!
//! Host IEEE exceptions and rounding modes come from the C `fenv` interface.
//! `fe*` is thread-local; each operation brackets itself with `begin`/`end`
//! and always restores round-to-nearest on exit.

/// Canonical quiet NaN bit patterns mandated by the F/D extension.
pub const CANONICAL_F32: u32 = 0x7FC0_0000;
pub const CANONICAL_F64: u64 = 0x7FF8_0000_0000_0000;
const NAN_BOX_MASK: u64 = 0xFFFF_FFFF_0000_0000;

/// `fcsr.fflags` bits.
pub const FFLAG_NX: u32 = 1 << 0;
pub const FFLAG_UF: u32 = 1 << 1;
pub const FFLAG_OF: u32 = 1 << 2;
pub const FFLAG_DZ: u32 = 1 << 3;
pub const FFLAG_NV: u32 = 1 << 4;

/// Resolve an instruction rounding field: 7 means "use frm".
pub fn effective_rm(rm: u8, frm: u8) -> u8 {
    if rm == 7 {
        frm & 0x7
    } else {
        rm
    }
}

#[cfg(target_os = "linux")]
mod host {
    // glibc x86_64 fenv values.
    pub const FE_INVALID: i32 = 0x01;
    pub const FE_DIVBYZERO: i32 = 0x04;
    pub const FE_OVERFLOW: i32 = 0x08;
    pub const FE_UNDERFLOW: i32 = 0x10;
    pub const FE_INEXACT: i32 = 0x20;
    pub const FE_ALL: i32 = FE_INVALID | FE_DIVBYZERO | FE_OVERFLOW | FE_UNDERFLOW | FE_INEXACT;
    pub const FE_TONEAREST: i32 = 0x000;
    pub const FE_DOWNWARD: i32 = 0x400;
    pub const FE_UPWARD: i32 = 0x800;
    pub const FE_TOWARDZERO: i32 = 0xC00;

    extern "C" {
        pub fn feclearexcept(excepts: i32) -> i32;
        pub fn fetestexcept(excepts: i32) -> i32;
        pub fn fesetround(round: i32) -> i32;
    }
}

/// Set the host rounding mode and clear pending exceptions.
///
/// RMM (rm=4) has no host equivalent and is approximated by round-to-nearest;
/// no selected riscv-tests case depends on it.
pub fn begin(rm: u8, frm: u8) {
    #[cfg(target_os = "linux")]
    unsafe {
        let mode = match effective_rm(rm, frm) {
            1 => host::FE_TOWARDZERO,
            2 => host::FE_DOWNWARD,
            3 => host::FE_UPWARD,
            _ => host::FE_TONEAREST,
        };
        host::fesetround(mode);
        host::feclearexcept(host::FE_ALL);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (rm, frm);
    }
}

/// Read the host exceptions raised since [`begin`], clear them and restore
/// round-to-nearest.
pub fn end() -> u32 {
    #[cfg(target_os = "linux")]
    unsafe {
        let host_flags = host::fetestexcept(host::FE_ALL);
        host::feclearexcept(host::FE_ALL);
        host::fesetround(host::FE_TONEAREST);
        let mut flags = 0;
        if host_flags & host::FE_INVALID != 0 {
            flags |= FFLAG_NV;
        }
        if host_flags & host::FE_DIVBYZERO != 0 {
            flags |= FFLAG_DZ;
        }
        if host_flags & host::FE_OVERFLOW != 0 {
            flags |= FFLAG_OF;
        }
        if host_flags & host::FE_UNDERFLOW != 0 {
            flags |= FFLAG_UF;
        }
        if host_flags & host::FE_INEXACT != 0 {
            flags |= FFLAG_NX;
        }
        flags
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Restore round-to-nearest and clear pending exceptions without reporting.
pub fn reset_host() {
    #[cfg(target_os = "linux")]
    unsafe {
        host::feclearexcept(host::FE_ALL);
        host::fesetround(host::FE_TONEAREST);
    }
}

pub fn is_nan_f32(bits: u32) -> bool {
    bits & 0x7F80_0000 == 0x7F80_0000 && bits & 0x007F_FFFF != 0
}

pub fn is_nan_f64(bits: u64) -> bool {
    bits & 0x7FF0_0000_0000_0000 == 0x7FF0_0000_0000_0000 && bits & 0x000F_FFFF_FFFF_FFFF != 0
}

pub fn is_snan_f32(bits: u32) -> bool {
    is_nan_f32(bits) && bits & (1 << 22) == 0
}

pub fn is_snan_f64(bits: u64) -> bool {
    is_nan_f64(bits) && bits & (1 << 51) == 0
}

pub fn canonical_f32(value: f32) -> f32 {
    if value.is_nan() {
        f32::from_bits(CANONICAL_F32)
    } else {
        value
    }
}

pub fn canonical_f64(value: f64) -> f64 {
    if value.is_nan() {
        f64::from_bits(CANONICAL_F64)
    } else {
        value
    }
}

/// NaN-box a single-precision bit pattern for storage in an f-register.
pub fn nan_box(bits: u32) -> u64 {
    NAN_BOX_MASK | bits as u64
}

/// Effective single-precision bits: a register whose upper 32 bits are not
/// all ones is treated as the canonical NaN by single-precision operations.
pub fn single_bits(bits: u64) -> u32 {
    if bits & NAN_BOX_MASK == NAN_BOX_MASK {
        bits as u32
    } else {
        CANONICAL_F32
    }
}

pub fn single_value(bits: u64) -> f32 {
    f32::from_bits(single_bits(bits))
}

/// FMA shared by the interpreter and the JIT libcall. The caller sets the
/// rounding mode with [`begin`] and collects flags with [`end`].
pub fn fma_f32(a: f32, b: f32, c: f32) -> f32 {
    a.mul_add(b, c)
}

pub fn fma_f64(a: f64, b: f64, c: f64) -> f64 {
    a.mul_add(b, c)
}

fn round_to_integer(value: f64, rm: u8) -> f64 {
    match rm {
        1 => value.trunc(),
        2 => value.floor(),
        3 => value.ceil(),
        4 => value.round(), // RMM: ties away from zero
        _ => value.round_ties_even(),
    }
}

/// FP -> integer conversion with RISC-V saturation and flag rules.
/// `kind` is the rs2 field: 0=W, 1=WU, 2=L, 3=LU.
pub fn fcvt_to_int(value: f64, kind: u8, rm: u8, frm: u8) -> (u64, u32) {
    if value.is_nan() {
        // NaN converts to the largest positive value of the destination.
        let result = match kind {
            0 => (i32::MAX as i64) as u64,
            1 => ((u32::MAX as i32) as i64) as u64,
            2 => i64::MAX as u64,
            _ => u64::MAX,
        };
        return (result, FFLAG_NV);
    }
    let rm = effective_rm(rm, frm);
    let rounded = round_to_integer(value, rm);
    let inexact = if rounded != value { FFLAG_NX } else { 0 };

    match kind {
        0 => {
            if rounded >= 2_147_483_648.0 {
                return ((i32::MAX as i64) as u64, FFLAG_NV);
            }
            if rounded < -2_147_483_648.0 {
                return ((i32::MIN as i64) as u64, FFLAG_NV);
            }
            ((rounded as i32 as i64) as u64, inexact)
        }
        1 => {
            if rounded < 0.0 {
                return (0, FFLAG_NV);
            }
            if rounded >= 4_294_967_296.0 {
                // RV64 sign-extends the 32-bit unsigned result.
                return (((u32::MAX as i32) as i64) as u64, FFLAG_NV);
            }
            ((((rounded as u32) as i32) as i64) as u64, inexact)
        }
        2 => {
            if rounded >= 9_223_372_036_854_775_808.0 {
                return (i64::MAX as u64, FFLAG_NV);
            }
            if rounded < -9_223_372_036_854_775_808.0 {
                return (i64::MIN as u64, FFLAG_NV);
            }
            ((rounded as i64) as u64, inexact)
        }
        3 => {
            if rounded < 0.0 {
                return (0, FFLAG_NV);
            }
            if rounded >= 18_446_744_073_709_551_616.0 {
                return (u64::MAX, FFLAG_NV);
            }
            (rounded as u64, inexact)
        }
        _ => (0, FFLAG_NV),
    }
}

/// Integer -> FP conversion. Returns the f-register bits (NaN-boxed for a
/// single-precision result) and the exception flags.
///
/// The source is widened to `i128` so every RV64 integer source, including the
/// full unsigned 64-bit range, is represented exactly. Inexactness is judged
/// against the final destination width: converting 4294967294 to f32 is
/// inexact even though the intermediate f64 value is exact.
pub fn fcvt_from_int(value: u64, kind: u8, is_double: bool, rm: u8, frm: u8) -> (u64, u32) {
    begin(rm, frm);
    let integer: i128 = match kind {
        0 => value as i32 as i128,
        1 => value as u32 as i128,
        2 => value as i64 as i128,
        _ => value as u128 as i128,
    };
    let (bits, flags) = if is_double {
        let converted = integer as f64;
        let flags = if converted as i128 != integer {
            FFLAG_NX
        } else {
            0
        };
        (converted.to_bits(), flags)
    } else {
        let converted = integer as f32;
        let flags = if converted as i128 != integer {
            FFLAG_NX
        } else {
            0
        };
        (nan_box(converted.to_bits()), flags)
    };
    // RMM and non-RNE int->FP rounding remain approximated by the host cast;
    // `end` restores round-to-nearest and clears the host exception state.
    let _ = end();
    (bits, flags)
}

/// FCVT.S.D / FCVT.D.S conversion with canonical NaN and sNaN flags.
pub fn fcvt_fmt(bits: u64, from_double: bool, to_double: bool, rm: u8, frm: u8) -> (u64, u32) {
    if from_double {
        let value = f64::from_bits(bits);
        if value.is_nan() {
            let flags = if is_snan_f64(bits) { FFLAG_NV } else { 0 };
            let out = if to_double {
                CANONICAL_F64
            } else {
                nan_box(CANONICAL_F32)
            };
            return (out, flags);
        }
        begin(rm, frm);
        let single = value as f32;
        let flags = end();
        let single = canonical_f32(single);
        if to_double {
            ((single as f64).to_bits(), flags)
        } else {
            (nan_box(single.to_bits()), flags)
        }
    } else {
        let source_bits = single_bits(bits);
        let value = f32::from_bits(source_bits);
        if value.is_nan() {
            let flags = if is_snan_f32(source_bits) {
                FFLAG_NV
            } else {
                0
            };
            let out = if to_double {
                CANONICAL_F64
            } else {
                nan_box(CANONICAL_F32)
            };
            return (out, flags);
        }
        begin(rm, frm);
        let double = value as f64;
        let flags = end();
        (double.to_bits(), flags)
    }
}

/// Whether a discarded remainder rounds the kept significand up, for the
/// integer-significand conversions below. `rm` 5 is round-to-odd, which jams
/// the low bit instead of incrementing and is handled by the caller.
fn increment_for(rm: u8, rem: u64, shift: u32, kept: u64, negative: bool) -> bool {
    if shift == 0 {
        return false;
    }
    let half = 1u64 << (shift - 1);
    match rm {
        1 => false,                                        // RTZ
        2 => negative,                                     // RDN
        3 => !negative,                                    // RUP
        4 => rem >= half,                                  // RMM
        _ => rem > half || (rem == half && kept & 1 == 1), // RNE
    }
}

/// Convert an integer of `width` bits (32 or 64) to f32 or f64 with the
/// IEEE rounding mode `rm` (7 means use `frm`). Implemented over the integer
/// significand because Rust casts ignore the host rounding mode.
pub fn fcvt_from_int_width(
    value: u64,
    width: u32,
    signed: bool,
    to_double: bool,
    rm: u8,
    frm: u8,
) -> (u64, u32) {
    let rm = effective_rm(rm, frm);
    let (magnitude, negative) = if signed {
        let v = if width >= 64 {
            value as i64
        } else {
            i64::from((((value as u32) << (32 - width)) as i32) >> (32 - width))
        };
        (u128::from(v.unsigned_abs()), v < 0)
    } else {
        let v = if width >= 64 {
            value
        } else {
            value & ((1u64 << width) - 1)
        };
        (v as u128, false)
    };
    if magnitude == 0 {
        return (0, 0);
    }
    let precision: u32 = if to_double { 53 } else { 24 };
    let msb = 127 - magnitude.leading_zeros();
    let mut kept;
    let mut exponent = i64::from(msb);
    let mut flags = 0;
    if msb < precision {
        kept = magnitude << (precision - 1 - msb);
    } else {
        let shift = msb + 1 - precision;
        kept = magnitude >> shift;
        let rem = magnitude & ((1u128 << shift) - 1);
        if rem != 0 {
            flags |= FFLAG_NX;
            let increment = match rm {
                1 => false,
                2 => negative,
                3 => !negative,
                4 => rem >= (1u128 << (shift - 1)),
                _ => {
                    let half = 1u128 << (shift - 1);
                    rem > half || (rem == half && kept & 1 == 1)
                }
            };
            if increment {
                kept += 1;
                if kept == 1u128 << precision {
                    kept >>= 1;
                    exponent += 1;
                }
            }
        }
    }
    let frac_bits = precision - 1;
    let bias = if to_double { 1023 } else { 127 };
    let sign_shift = if to_double { 63 } else { 31 };
    let fraction = (kept as u64) & ((1u64 << frac_bits) - 1);
    let sign = if negative { 1u64 << sign_shift } else { 0 };
    let bits = sign | (((exponent + i64::from(bias)) as u64) << frac_bits) | fraction;
    (bits, flags)
}

/// Convert an f64 to an integer of `width` bits with RISC-V saturation and
/// flag rules. `rm` 7 means use `frm`; NaN and out-of-range saturate with
/// invalid and no inexact.
pub fn fcvt_to_int_width(value: f64, width: u32, signed: bool, rm: u8, frm: u8) -> (u64, u32) {
    if value.is_nan() {
        let saturated = if signed {
            if width >= 64 {
                i64::MAX as u64
            } else {
                (1u64 << (width - 1)) - 1
            }
        } else if width >= 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        return (saturated, FFLAG_NV);
    }
    let rm = effective_rm(rm, frm);
    let rounded = round_to_integer(value, rm);
    let inexact = if rounded != value { FFLAG_NX } else { 0 };
    if signed {
        let limit = 1i128 << (width - 1);
        if rounded >= limit as f64 {
            return (((limit - 1) as i64) as u64, FFLAG_NV);
        }
        if rounded < (-limit) as f64 {
            return (((-limit) as i64) as u64, FFLAG_NV);
        }
        let v = rounded as i64;
        if width >= 64 {
            (v as u64, inexact)
        } else {
            let low_mask = (1u64 << width) - 1;
            let extended = (v as u64) & low_mask;
            let bits = if v < 0 {
                extended | !low_mask
            } else {
                extended
            };
            (bits, inexact)
        }
    } else {
        if rounded < 0.0 {
            return (0, FFLAG_NV);
        }
        let limit = 1u128 << width;
        if rounded >= limit as f64 {
            return (
                if width >= 64 {
                    u64::MAX
                } else {
                    (1u64 << width) - 1
                },
                FFLAG_NV,
            );
        }
        (rounded as u64, inexact)
    }
}

/// Widen an f32 to f64: exact, with RISC-V canonical-NaN handling.
pub fn f32_to_f64_bits(bits: u32) -> (u64, u32) {
    if is_nan_f32(bits) {
        let flags = if is_snan_f32(bits) { FFLAG_NV } else { 0 };
        return (CANONICAL_F64, flags);
    }
    ((f32::from_bits(bits) as f64).to_bits(), 0)
}

/// Round a finite f64 value to f32 under `rm` (0=RNE, 1=RTZ, 2=RDN, 3=RUP,
/// 4=RMM, 5=round-to-odd). Returns the f32 bits and raised flags.
///
/// Implemented over integer significands because Rust's narrowing casts
/// always round to nearest-even regardless of the host rounding mode.
pub fn f64_to_f32_round(bits: u64, rm: u8) -> (u32, u32) {
    let sign = ((bits >> 63) as u32) & 1;
    let exp = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    if exp == 0x7FF {
        if frac == 0 {
            return ((sign << 31) | 0x7F80_0000, 0);
        }
        let flags = if frac & (1u64 << 51) == 0 {
            FFLAG_NV
        } else {
            0
        };
        return (CANONICAL_F32, flags);
    }
    if exp == 0 && frac == 0 {
        return (sign << 31, 0);
    }
    let (mantissa, exponent) = if exp == 0 {
        (frac, -1074i32)
    } else {
        (frac | (1u64 << 52), exp - 1075)
    };
    let msb = 63 - mantissa.leading_zeros() as i32;
    let e_top = exponent + msb;
    let negative = sign == 1;
    let overflow_infinity = (sign << 31) | 0x7F80_0000;
    let overflow_max = (sign << 31) | 0x7F7F_FFFF;
    if e_top > 127 {
        let result = match rm {
            1 | 5 => overflow_max, // RTZ, ROD
            2 => {
                if negative {
                    overflow_infinity
                } else {
                    overflow_max
                }
            } // RDN
            3 => {
                if negative {
                    overflow_max
                } else {
                    overflow_infinity
                }
            } // RUP
            _ => overflow_infinity, // RNE, RMM
        };
        return (result, FFLAG_OF | FFLAG_NX);
    }
    let precision = 24u32;
    if e_top >= -126 {
        let shift = msb - (precision as i32 - 1);
        let (mut kept, rem) = if shift <= 0 {
            (mantissa << (-shift) as u32, 0u64)
        } else {
            let s = shift as u32;
            (mantissa >> s, mantissa & ((1u64 << s) - 1))
        };
        let mut exp_field = e_top + 127;
        let mut flags = 0;
        if rem != 0 {
            flags |= FFLAG_NX;
            if rm == 5 {
                kept |= 1;
            } else if increment_for(rm, rem, shift as u32, kept, negative) {
                kept += 1;
                if kept == 1u64 << precision {
                    kept >>= 1;
                    exp_field += 1;
                }
            }
        }
        if exp_field >= 255 {
            let result = match rm {
                1 | 5 => overflow_max,
                2 => {
                    if negative {
                        overflow_infinity
                    } else {
                        overflow_max
                    }
                }
                3 => {
                    if negative {
                        overflow_max
                    } else {
                        overflow_infinity
                    }
                }
                _ => overflow_infinity,
            };
            return (result, FFLAG_OF | FFLAG_NX);
        }
        let fraction = (kept as u32) & 0x7F_FFFF;
        ((sign << 31) | ((exp_field as u32) << 23) | fraction, flags)
    } else {
        let shift = -149 - exponent;
        let (mut kept, rem) = if shift <= 0 {
            ((mantissa << (-shift) as u32) as u32, 0u64)
        } else if shift >= 64 {
            (0u32, mantissa)
        } else {
            let s = shift as u32;
            ((mantissa >> s) as u32, mantissa & ((1u64 << s) - 1))
        };
        let mut flags = 0;
        if rem != 0 {
            flags |= FFLAG_NX;
            if rm == 5 {
                kept |= 1;
            } else if increment_for(rm, rem, shift.max(0) as u32, u64::from(kept), negative) {
                kept += 1;
            }
            if kept < 0x0080_0000 {
                flags |= FFLAG_UF;
            }
        }
        ((sign << 31) | kept, flags)
    }
}

// ── Reciprocal and reciprocal-square-root estimates (Zve) ────────────

fn extract64(value: u64, pos: u32, len: u32) -> u64 {
    (value >> pos) & ((1u64 << len) - 1)
}

/// Software implementation of the 7-bit reciprocal estimate table and its
/// special-case rules, ported from Spike's `softfloat/fall_reciprocal.c`.
pub fn recip7_f32(bits: u32, rm: u8) -> (u32, u32) {
    let sign = bits >> 31;
    let exp = (bits >> 23) & 0xFF;
    let frac = bits & 0x007F_FFFF;
    if exp == 0xFF {
        if frac == 0 {
            return (sign << 31, 0); // +/-inf -> +/-0
        }
        let flags = if frac & (1 << 22) == 0 { FFLAG_NV } else { 0 };
        return (CANONICAL_F32, flags);
    }
    if exp == 0 && frac == 0 {
        return ((sign << 31) | 0x7F80_0000, FFLAG_DZ);
    }
    let (raw, abnormal) = recip7_raw(u64::from(bits), 8, 23, rm, exp == 0);
    let mut flags = 0;
    if abnormal {
        flags |= FFLAG_NX | FFLAG_OF;
    }
    (raw as u32, flags)
}

pub fn recip7_f64(bits: u64, rm: u8) -> (u64, u32) {
    let sign = bits >> 63;
    let exp = (bits >> 52) & 0x7FF;
    let frac = bits & ((1u64 << 52) - 1);
    if exp == 0x7FF {
        if frac == 0 {
            return (sign << 63, 0);
        }
        let flags = if frac & (1u64 << 51) == 0 {
            FFLAG_NV
        } else {
            0
        };
        return (CANONICAL_F64, flags);
    }
    if exp == 0 && frac == 0 {
        return ((sign << 63) | 0x7FF0_0000_0000_0000, FFLAG_DZ);
    }
    let (raw, abnormal) = recip7_raw(bits, 11, 52, rm, exp == 0);
    let mut flags = 0;
    if abnormal {
        flags |= FFLAG_NX | FFLAG_OF;
    }
    (raw, flags)
}

pub fn rsqrt7_f32(bits: u32, _rm: u8) -> (u32, u32) {
    let sign = bits >> 31;
    let exp = (bits >> 23) & 0xFF;
    let frac = bits & 0x007F_FFFF;
    if exp == 0xFF {
        if frac == 0 {
            if sign == 1 {
                return (CANONICAL_F32, FFLAG_NV);
            }
            return (0, 0);
        }
        let flags = if frac & (1 << 22) == 0 { FFLAG_NV } else { 0 };
        return (CANONICAL_F32, flags);
    }
    if exp == 0 && frac == 0 {
        return ((sign << 31) | 0x7F80_0000, FFLAG_DZ);
    }
    if sign == 1 {
        return (CANONICAL_F32, FFLAG_NV);
    }
    (rsqrte7_raw(u64::from(bits), 8, 23, exp == 0) as u32, 0)
}

pub fn rsqrt7_f64(bits: u64, _rm: u8) -> (u64, u32) {
    let sign = bits >> 63;
    let exp = (bits >> 52) & 0x7FF;
    let frac = bits & ((1u64 << 52) - 1);
    if exp == 0x7FF {
        if frac == 0 {
            if sign == 1 {
                return (CANONICAL_F64, FFLAG_NV);
            }
            return (0, 0);
        }
        let flags = if frac & (1u64 << 51) == 0 {
            FFLAG_NV
        } else {
            0
        };
        return (CANONICAL_F64, flags);
    }
    if exp == 0 && frac == 0 {
        return ((sign << 63) | 0x7FF0_0000_0000_0000, FFLAG_DZ);
    }
    if sign == 1 {
        return (CANONICAL_F64, FFLAG_NV);
    }
    (rsqrte7_raw(bits, 11, 52, exp == 0), 0)
}

fn recip7_raw(val: u64, e: u32, s: u32, rm: u8, sub: bool) -> (u64, bool) {
    const TABLE: [u8; 128] = [
        127, 125, 123, 121, 119, 117, 116, 114, 112, 110, 109, 107, 105, 104, 102, 100, 99, 97, 96,
        94, 93, 91, 90, 88, 87, 85, 84, 83, 81, 80, 79, 77, 76, 75, 74, 72, 71, 70, 69, 68, 66, 65,
        64, 63, 62, 61, 60, 59, 58, 57, 56, 55, 54, 53, 52, 51, 50, 49, 48, 47, 46, 45, 44, 43, 42,
        41, 40, 40, 39, 38, 37, 36, 35, 35, 34, 33, 32, 31, 31, 30, 29, 28, 28, 27, 26, 25, 25, 24,
        23, 23, 22, 21, 21, 20, 19, 19, 18, 17, 17, 16, 15, 15, 14, 14, 13, 12, 12, 11, 11, 10, 9,
        9, 8, 8, 7, 7, 6, 5, 5, 4, 4, 3, 3, 2, 2, 1, 1, 0,
    ];
    const P: u32 = 7;
    let mut exp = extract64(val, s, e);
    let mut sig = extract64(val, 0, s);
    let sign = extract64(val, s + e, 1);
    if sub {
        while extract64(sig, s - 1, 1) == 0 {
            exp = exp.wrapping_sub(1);
            sig <<= 1;
        }
        sig = (sig << 1) & ((1u64 << s) - 1);
        if exp != 0 && exp != u64::MAX {
            if rm == 1 || (rm == 2 && sign == 0) || (rm == 3 && sign == 1) {
                return (((sign << (s + e)) | ((1u64 << e) - 1) << s) - 1, true);
            }
            return (((sign << (s + e)) | ((1u64 << e) - 1) << s), true);
        }
    }
    let idx = (sig >> (s - P)) as usize;
    let mut out_sig = u64::from(TABLE[idx]) << (s - P);
    let mut out_exp = (2 * ((1u64 << (e - 1)) - 1)).wrapping_add(!exp);
    if out_exp == 0 || out_exp == u64::MAX {
        out_sig = (out_sig >> 1) | (1u64 << (s - 1));
        if out_exp == u64::MAX {
            out_sig >>= 1;
            out_exp = 0;
        }
    }
    let bits = (sign << (s + e)) | (out_exp << s) | out_sig;
    (bits, false)
}

fn rsqrte7_raw(val: u64, e: u32, s: u32, sub: bool) -> u64 {
    const TABLE: [u8; 128] = [
        52, 51, 50, 48, 47, 46, 44, 43, 42, 41, 40, 39, 38, 36, 35, 34, 33, 32, 31, 30, 30, 29, 28,
        27, 26, 25, 24, 23, 23, 22, 21, 20, 19, 19, 18, 17, 16, 16, 15, 14, 14, 13, 12, 12, 11, 10,
        10, 9, 9, 8, 7, 7, 6, 6, 5, 4, 4, 3, 3, 2, 2, 1, 1, 0, 127, 125, 123, 121, 119, 118, 116,
        114, 113, 111, 109, 108, 106, 105, 103, 102, 100, 99, 97, 96, 95, 93, 92, 91, 90, 88, 87,
        86, 85, 84, 83, 82, 80, 79, 78, 77, 76, 75, 74, 73, 72, 71, 70, 70, 69, 68, 67, 66, 65, 64,
        63, 63, 62, 61, 60, 59, 59, 58, 57, 56, 56, 55, 54, 53,
    ];
    const P: u32 = 7;
    let mut exp = extract64(val, s, e);
    let mut sig = extract64(val, 0, s);
    let sign = extract64(val, s + e, 1);
    if sub {
        while extract64(sig, s - 1, 1) == 0 {
            exp = exp.wrapping_sub(1);
            sig <<= 1;
        }
        sig = (sig << 1) & ((1u64 << s) - 1);
    }
    let idx = (((exp & 1) << (P - 1)) | (sig >> (s - P + 1))) as usize;
    let out_sig = u64::from(TABLE[idx]) << (s - P);
    let out_exp = (3 * ((1u64 << (e - 1)) - 1))
        .wrapping_add(!exp)
        .wrapping_div(2);
    (sign << (s + e)) | (out_exp << s) | out_sig
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nan_boxing() {
        assert_eq!(single_bits(0xFFFF_FFFF_7FC0_0000), 0x7FC0_0000);
        assert_eq!(single_bits(0x7FFF_FFFF_1234_5678), CANONICAL_F32);
    }

    #[test]
    fn fcvt_to_int_rounding_and_flags() {
        assert_eq!(fcvt_to_int(-1.1, 0, 1, 0), ((-1i64) as u64, FFLAG_NX));
        assert_eq!(fcvt_to_int(-1.0, 0, 1, 0), ((-1i64) as u64, 0));
        assert_eq!(fcvt_to_int(-0.9, 1, 1, 0), (0, FFLAG_NX));
        assert_eq!(fcvt_to_int(3.0e9, 0, 1, 0), (i32::MAX as u64, FFLAG_NV));
        assert_eq!(
            fcvt_to_int(5.0e9, 1, 1, 0),
            (((u32::MAX as i32) as i64) as u64, FFLAG_NV)
        );
        assert_eq!(
            fcvt_to_int(f64::NAN, 0, 1, 0),
            ((i32::MAX as i64) as u64, FFLAG_NV)
        );
        assert_eq!(
            fcvt_to_int(f64::INFINITY, 2, 1, 0),
            (i64::MAX as u64, FFLAG_NV)
        );
    }

    #[test]
    fn fcvt_wu_mid_range() {
        let value = 3.0e9f32 as f64;
        let (bits, flags) = fcvt_to_int(value, 1, 1, 0);
        assert_eq!(bits, 0xFFFF_FFFF_B2D0_5E00);
        assert_eq!(flags, 0);
    }

    #[test]
    fn fcvt_from_int_width_rounding() {
        // 2^24 + 1 is the first 32-bit integer not representable in f32.
        assert_eq!(
            fcvt_from_int_width(16_777_217, 32, false, false, 0, 0),
            (0x4B80_0000, FFLAG_NX)
        );
        assert_eq!(
            fcvt_from_int_width(16_777_217, 32, false, false, 1, 0),
            (0x4B80_0000, FFLAG_NX)
        );
        assert_eq!(
            fcvt_from_int_width(16_777_217, 32, false, false, 3, 0),
            (0x4B80_0001, FFLAG_NX)
        );
        assert_eq!(
            fcvt_from_int_width(16_777_217, 32, false, false, 4, 0),
            (0x4B80_0001, FFLAG_NX)
        );
        // Signed source with the same magnitude.
        assert_eq!(
            fcvt_from_int_width((-16_777_217i64) as u64, 32, true, false, 0, 0),
            (0xCB80_0000, FFLAG_NX)
        );
        // Unsigned 64-bit max: RNE and RUP round to 2^64, RTZ stays below.
        assert_eq!(
            fcvt_from_int_width(u64::MAX, 64, false, true, 0, 0),
            (0x43F0_0000_0000_0000, FFLAG_NX)
        );
        assert_eq!(
            fcvt_from_int_width(u64::MAX, 64, false, true, 1, 0),
            (0x43EF_FFFF_FFFF_FFFF, FFLAG_NX)
        );
        assert_eq!(
            fcvt_from_int_width(u64::MAX, 64, false, true, 3, 0),
            (0x43F0_0000_0000_0000, FFLAG_NX)
        );
        // Exact conversions.
        assert_eq!(
            fcvt_from_int_width(1u64 << 63, 64, false, true, 0, 0),
            (0x43E0_0000_0000_0000, 0)
        );
        assert_eq!(
            fcvt_from_int_width(i64::MIN as u64, 64, true, true, 0, 0),
            (0xC3E0_0000_0000_0000, 0)
        );
        assert_eq!(
            fcvt_from_int_width(u64::MAX, 64, false, false, 0, 0),
            (0x5F80_0000, FFLAG_NX)
        );
    }

    #[test]
    fn fcvt_to_int_width_rounding() {
        assert_eq!(fcvt_to_int_width(2.5, 32, true, 0, 0), (2, FFLAG_NX));
        assert_eq!(fcvt_to_int_width(2.5, 32, true, 1, 0), (2, FFLAG_NX));
        assert_eq!(fcvt_to_int_width(2.5, 32, true, 3, 0), (3, FFLAG_NX));
        assert_eq!(fcvt_to_int_width(2.5, 32, true, 4, 0), (3, FFLAG_NX));
        assert_eq!(
            fcvt_to_int_width(-2.5, 32, true, 0, 0),
            ((-2i64) as u64, FFLAG_NX)
        );
        assert_eq!(
            fcvt_to_int_width(-2.5, 32, true, 2, 0),
            ((-3i64) as u64, FFLAG_NX)
        );
        // Saturation and NaN.
        assert_eq!(
            fcvt_to_int_width(2_147_483_648.0, 32, true, 0, 0),
            (i32::MAX as u64, FFLAG_NV)
        );
        assert_eq!(
            fcvt_to_int_width(-2_147_483_649.0, 32, true, 0, 0),
            (((i32::MIN as i64) as u64), FFLAG_NV)
        );
        assert_eq!(
            fcvt_to_int_width(4_294_967_296.0, 32, false, 0, 0),
            (u32::MAX as u64, FFLAG_NV)
        );
        assert_eq!(
            fcvt_to_int_width(f64::NAN, 32, true, 0, 0),
            (i32::MAX as u64, FFLAG_NV)
        );
        assert_eq!(
            fcvt_to_int_width(f64::INFINITY, 64, false, 0, 0),
            (u64::MAX, FFLAG_NV)
        );
        // Negative values that truncate to zero are inexact, not invalid.
        assert_eq!(fcvt_to_int_width(-0.9, 32, false, 1, 0), (0, FFLAG_NX));
        assert_eq!(fcvt_to_int_width(-0.9, 32, false, 0, 0), (0, FFLAG_NV));
    }

    #[test]
    fn f64_to_f32_round_modes() {
        let inexact = 0x3FF0_0000_3000_0000u64; // 1 + 3*2^-24
        assert_eq!(f64_to_f32_round(inexact, 0), (0x3F80_0002, FFLAG_NX));
        assert_eq!(f64_to_f32_round(inexact, 1), (0x3F80_0001, FFLAG_NX));
        assert_eq!(f64_to_f32_round(inexact, 2), (0x3F80_0001, FFLAG_NX));
        assert_eq!(f64_to_f32_round(inexact, 3), (0x3F80_0002, FFLAG_NX));
        assert_eq!(f64_to_f32_round(inexact, 4), (0x3F80_0002, FFLAG_NX));
        assert_eq!(f64_to_f32_round(inexact, 5), (0x3F80_0001, FFLAG_NX));
        // Exact, subnormal exact, and subnormal rounding.
        assert_eq!(f64_to_f32_round(0x3FF0_0000_0000_0000, 0), (0x3F80_0000, 0));
        assert_eq!(f64_to_f32_round(0x36A0_0000_0000_0000, 0), (0x0000_0001, 0));
        let half_subnormal = 0x36A8_0000_0000_0000u64; // 1.5 * 2^-149
        assert_eq!(
            f64_to_f32_round(half_subnormal, 0),
            (0x0000_0002, FFLAG_NX | FFLAG_UF)
        );
        assert_eq!(
            f64_to_f32_round(half_subnormal, 1),
            (0x0000_0001, FFLAG_NX | FFLAG_UF)
        );
        assert_eq!(
            f64_to_f32_round(half_subnormal, 5),
            (0x0000_0001, FFLAG_NX | FFLAG_UF)
        );
        // Overflow: infinity or the maximum finite value by mode.
        let big = 0x47F0_74F8_C4D3_CD7Bu64; // 3.5e38
        assert_eq!(f64_to_f32_round(big, 0), (0x7F80_0000, FFLAG_OF | FFLAG_NX));
        assert_eq!(f64_to_f32_round(big, 1), (0x7F7F_FFFF, FFLAG_OF | FFLAG_NX));
        assert_eq!(f64_to_f32_round(big, 2), (0x7F7F_FFFF, FFLAG_OF | FFLAG_NX));
        assert_eq!(f64_to_f32_round(big, 5), (0x7F7F_FFFF, FFLAG_OF | FFLAG_NX));
        let very_negative = 0xC7F0_74F8_C4D3_CD7Bu64;
        assert_eq!(
            f64_to_f32_round(very_negative, 2),
            (0xFF80_0000, FFLAG_OF | FFLAG_NX)
        );
        // NaNs canonicalize; only a signaling NaN raises invalid.
        assert_eq!(
            f64_to_f32_round(0x7FF8_0000_0000_0000, 0),
            (CANONICAL_F32, 0)
        );
        assert_eq!(
            f64_to_f32_round(0x7FF0_0000_0000_0001, 0),
            (CANONICAL_F32, FFLAG_NV)
        );
    }

    #[test]
    fn f32_to_f64_widening() {
        assert_eq!(f32_to_f64_bits(0x3F80_0000), (0x3FF0_0000_0000_0000, 0));
        assert_eq!(f32_to_f64_bits(CANONICAL_F32), (CANONICAL_F64, 0));
        assert_eq!(f32_to_f64_bits(0x7F80_0001), (CANONICAL_F64, FFLAG_NV));
    }

    #[test]
    fn reciprocal_estimates() {
        // f32: 1/x and 1/sqrt(x) with the 7-bit table.
        assert_eq!(recip7_f32(0x3F80_0000, 0), (0x3F7F_0000, 0)); // 1.0 -> ~1.0
        assert_eq!(recip7_f32(0x4000_0000, 0), (0x3EFF_0000, 0)); // 2.0 -> ~0.5
        assert_eq!(recip7_f32(0x4040_0000, 0), (0x3EAA_0000, 0)); // 3.0
        assert_eq!(recip7_f32(0xC000_0000, 0), (0xBEFF_0000, 0)); // -2.0
        assert_eq!(recip7_f32(0x7F80_0000, 0), (0, 0)); // +inf -> +0
        assert_eq!(recip7_f32(0xFF80_0000, 0), (0x8000_0000, 0)); // -inf -> -0
        assert_eq!(recip7_f32(0x0000_0000, 0), (0x7F80_0000, FFLAG_DZ));
        assert_eq!(recip7_f32(0x8000_0000, 0), (0xFF80_0000, FFLAG_DZ));
        assert_eq!(recip7_f32(0x7FC0_0000, 0), (CANONICAL_F32, 0));
        assert_eq!(recip7_f32(0x7F80_0001, 0), (CANONICAL_F32, FFLAG_NV));
        assert_eq!(
            recip7_f32(0x0000_0001, 0),
            (0x7F80_0000, FFLAG_NX | FFLAG_OF)
        );

        assert_eq!(rsqrt7_f32(0x3F80_0000, 0), (0x3F7F_0000, 0)); // 1.0 -> ~1.0
        assert_eq!(rsqrt7_f32(0x4080_0000, 0), (0x3EFF_0000, 0)); // 4.0 -> ~0.5
        assert_eq!(rsqrt7_f32(0x4000_0000, 0), (0x3F34_0000, 0)); // 2.0
        assert_eq!(rsqrt7_f32(0x7F80_0000, 0), (0, 0)); // +inf -> +0
        assert_eq!(rsqrt7_f32(0xFF80_0000, 0), (CANONICAL_F32, FFLAG_NV));
        assert_eq!(rsqrt7_f32(0xBF80_0000, 0), (CANONICAL_F32, FFLAG_NV));
        assert_eq!(rsqrt7_f32(0x0000_0000, 0), (0x7F80_0000, FFLAG_DZ));
        assert_eq!(rsqrt7_f32(0x8000_0000, 0), (0xFF80_0000, FFLAG_DZ));
        assert_eq!(rsqrt7_f32(0x7F80_0001, 0), (CANONICAL_F32, FFLAG_NV));

        // f64 variants share the table and special-case rules.
        assert_eq!(
            recip7_f64(0x3FF0_0000_0000_0000, 0),
            (0x3FEF_E000_0000_0000, 0)
        );
        assert_eq!(
            recip7_f64(0xC010_0000_0000_0000, 0),
            (0xBFCF_E000_0000_0000, 0)
        );
        assert_eq!(
            rsqrt7_f64(0x4010_0000_0000_0000, 0),
            (0x3FDF_E000_0000_0000, 0)
        );
        assert_eq!(recip7_f64(0x7FF0_0000_0000_0000, 0), (0, 0));
    }

    #[test]
    fn canonical_nan_conversions() {
        // 0x7ffcffffffff8004 is a quiet NaN: canonicalized without NV.
        let (bits, flags) = fcvt_fmt(0x7FFC_FFFF_FFFF_8004, true, false, 0, 0);
        assert_eq!(bits, nan_box(CANONICAL_F32));
        assert_eq!(flags, 0);
        // A signaling NaN reports invalid while converting to canonical.
        let (bits, flags) = fcvt_fmt(0x7FF0_0000_0000_0001, true, false, 0, 0);
        assert_eq!(bits, nan_box(CANONICAL_F32));
        assert_eq!(flags, FFLAG_NV);
        let (bits, flags) = fcvt_fmt(nan_box(CANONICAL_F32), false, true, 0, 0);
        assert_eq!(bits, CANONICAL_F64);
        assert_eq!(flags, 0);
    }
}
