//! What ARM's instructions return for floats, to the last bit, for interpreters. Only NaN needs any of this: there are
//! many of them, and each one stands for itself in calculations.

/// Set for all NaNs that don't ask for an exception. Results always have it.
const QUIET_64: u64 = 1 << 51;
const QUIET_32: u32 = 1 << 22;

/// The one that calculations make.
pub const NAN: u64 = 0x7ff8 << 48;

/// The result of a calculation. If that's NaN, it's the first one of the inputs, but those without the bit go first.
/// If there is none, it's a new one.
pub fn or_nan64(result: f64, inputs: &[u64]) -> u64 {
    if !result.is_nan() {
        return result.to_bits();
    }
    let mut nans = inputs.iter().copied().filter(|bits| f64::from_bits(*bits).is_nan());
    let first = nans.clone().find(|bits| bits & QUIET_64 == 0).or(nans.next());
    first.map_or(NAN, |bits| bits | QUIET_64)
}

/// The same for 32 bits.
pub fn or_nan32(result: f32, inputs: &[u32]) -> u32 {
    if !result.is_nan() {
        return result.to_bits();
    }
    let mut nans = inputs.iter().copied().filter(|bits| f32::from_bits(*bits).is_nan());
    let first = nans.clone().find(|bits| bits & QUIET_32 == 0).or(nans.next());
    first.map_or(0x7fc0 << 16, |bits| bits | QUIET_32)
}

/// The same float with 64 bits.
pub fn widened(bits: u32) -> u64 {
    let float = f32::from_bits(bits);
    let nan = (bits as u64 & 1 << 31) << 32 | 0x7ff << 52 | QUIET_64 | (bits as u64 & (1 << 23) - 1) << 29;
    if float.is_nan() { nan } else { (float as f64).to_bits() }
}

/// The closest float with 32 bits.
pub fn narrowed(bits: u64) -> u32 {
    let float = f64::from_bits(bits);
    let nan = (bits >> 32) as u32 & 1 << 31 | 0xff << 23 | QUIET_32 | (bits >> 29) as u32 & ((1 << 23) - 1);
    if float.is_nan() { nan } else { (float as f32).to_bits() }
}

/// `a + n * m`, only rounded at the end.
pub fn multiply_add(a: u64, n: u64, m: u64) -> u64 {
    let [a_, n_, m_] = [a, n, m].map(f64::from_bits);
    // The only case where a NaN among the inputs isn't the result.
    let is_new = a_.is_nan() && a & QUIET_64 != 0 && !n_.is_nan() && !m_.is_nan() && (n_ * m_).is_nan();
    let inputs = [a, n, m];
    or_nan64(n_.mul_add(m_, a_), if is_new { &[] } else { &inputs })
}

/// The same for 32 bits.
pub fn multiply_add32(a: u32, n: u32, m: u32) -> u32 {
    let [a_, n_, m_] = [a, n, m].map(f32::from_bits);
    let is_new = a_.is_nan() && a & QUIET_32 != 0 && !n_.is_nan() && !m_.is_nan() && (n_ * m_).is_nan();
    let inputs = [a, n, m];
    or_nan32(n_.mul_add(m_, a_), if is_new { &[] } else { &inputs })
}

/// `a - n * m`. If `n` is NaN, its sign is changed as well.
pub fn multiply_subtract(a: u64, n: u64, m: u64) -> u64 {
    multiply_add(a, n ^ 1 << 63, m)
}

/// The smaller one of two floats. NaN if one of them is.
pub fn smaller(n: u64, m: u64) -> u64 {
    let [n_, m_] = [n, m].map(f64::from_bits);
    // Of 0 and -0, it's the one with the sign.
    let result = if n_ < m_ || n_ == m_ && n_.is_sign_negative() { n_ } else { m_ };
    or_nan64(if n_.is_nan() { n_ } else { result }, &[n, m])
}

pub fn larger(n: u64, m: u64) -> u64 {
    let [n_, m_] = [n, m].map(f64::from_bits);
    let result = if n_ > m_ || n_ == m_ && n_.is_sign_positive() { n_ } else { m_ };
    or_nan64(if n_.is_nan() { n_ } else { result }, &[n, m])
}

/// What's left when `n` is divided by `m`, with the sign of `n`, also if it's NaN.
pub fn remainder(n: u64, m: u64) -> u64 {
    const SIGN: u64 = 1 << 63;
    let [n_, m_] = [n, m].map(f64::from_bits);
    or_nan64(n_ % m_, &[if n_.is_nan() { n } else { m }]) & !SIGN | n & SIGN
}
