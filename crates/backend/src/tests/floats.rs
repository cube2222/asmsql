//! Runs the instructions for floats on many more numbers than random programs do.

use super::Random;
use crate::{allocate::Pool, func::Builder, jit::Kernel, operand::{D2, P, S4}};

/// Each one that has special cases for some numbers.
const RESULTS: usize = 16;

#[test]
fn many_floats() {
    let mut f = Builder::new();
    let (from, to) = (f.parameter::<P>(), f.parameter::<P>());
    let [n, m, a] = [0, 16, 32].map(|at| f.ldr_q(from, at).cast::<D2>());
    let (narrow_n, narrow_m) = (n.cast::<S4>(), m.cast::<S4>());
    let results: [_; RESULTS] = [
        f.remainder_2d(n, m),
        f.fmls_2d(a, n, m),
        f.fmla_2d(a, n, m),
        f.fmin_2d(n, m),
        f.fmax_2d(n, m),
        f.fadd_2d(n, m),
        f.fmul_2d(n, m),
        f.fdiv_2d(n, m),
        f.fdiv_4s(narrow_n, narrow_m).cast(),
        f.fsub_4s(narrow_n, narrow_m).cast(),
        f.fmla_4s(a.cast::<S4>(), narrow_n, narrow_m).cast(),
        f.frintn_2d(n),
        f.frinta_2d(n),
        f.fcvtzs_2d(n),
        f.fcvtl_2d(narrow_n),
        f.fcvtn_2s(n).cast(),
    ];
    results.iter().enumerate().for_each(|(i, result)| f.str_q(*result, to, i * 16));
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    let function = f.finish();
    let kernel = Kernel::new(&function.allocate(Pool::ALL));
    let run: extern "C" fn(*const u64, *mut u128) -> u64 = unsafe { kernel.function() };

    let mut random = Random(5);
    let mut repeated = 0;
    for _ in 0..100_000 {
        let mut inputs = [0; 6].map(|_| random.vector() as u64);
        if random.chance(50) {
            // Similar sizes, so that the remainder isn't one of the two, or only by a few powers of two.
            let exponent = random.below(2047) as u64;
            let mut near = |distance| (exponent.saturating_sub(random.below(distance) as u64)) << 52 | random.next() & !(0x7ff << 52);
            inputs = [near(80), near(80), near(300), near(2000), near(80), near(80)];
        }
        repeated += (0..2).filter(|i| (f64::from_bits(inputs[*i]) / f64::from_bits(inputs[i + 2])).abs() > 1e16).count();
        let [mut expected, mut actual] = [[0u128; RESULTS]; 2];
        let ranges = [inputs.as_ptr_range(), expected.as_ptr_range().start.cast()..expected.as_ptr_range().end.cast()];
        unsafe { function.interpret(&[inputs.as_ptr() as u64, expected.as_mut_ptr() as u64], &ranges.map(|r| r.start as usize..r.end as usize)) };
        run(inputs.as_ptr(), actual.as_mut_ptr());
        assert_eq!(actual, expected, "{inputs:x?}");
    }
    assert!(repeated > 10_000);
}
