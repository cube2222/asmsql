//! The query of the first slice as a kernel, through the public API:
//!
//! ```sql
//! SELECT sum(v), count(*) FROM ints WHERE a < :limit
//! ```

use backend::{Builder, Cond, D2, Function, Kernel, P, Pool, S4, X};

/// `v` is summed in halves, so that no sum can overflow.
#[repr(C)]
#[derive(Default, Debug, PartialEq)]
struct State {
    low: u64,
    high: i64,
    count: u64,
}

impl State {
    fn sum(&self) -> i128 {
        ((self.high as i128) << 32) + self.low as i128
    }
}

/// Takes the columns `a` (32 bits) and `v` (64 bits), a multiple of 8 rows, and the state.
fn filter(limit: i32) -> Function {
    let mut f = Builder::new();
    let (a, v, rows, state) = (f.parameter::<P>(), f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let limit = f.constant::<S4>([limit as u32; 4]);
    let zero = f.constant::<D2>([0; 2]);
    let first = f.mov_x_imm(0);
    let row = f.variable(first);
    let mut sums = vec![];
    for _ in 0..2 {
        sums.push([(); 3].map(|_| f.variable(zero)));
    }

    let start = f.place_here();
    let (a_at, v_at) = (f.lsl_x(row, 2), f.lsl_x(row, 3));
    let (a_at, v_at) = (f.add_p(a, a_at), f.add_p(v, v_at));
    let (a0, a1) = f.ldp_q(a_at, 0);
    for (i, a) in [a0, a1].into_iter().enumerate() {
        let [low, high, count] = sums[i];
        let mask = f.cmgt_4s(limit, a.cast());
        let (v0, v1) = f.ldp_q(v_at, i * 32);
        let lows = f.uzp1_4s(v0.cast(), v1.cast());
        let highs = f.uzp2_4s(v0.cast(), v1.cast());
        let (lows, highs) = (f.and(lows, mask), f.and(highs, mask));
        let new = f.uadalp_2d(low, lows);
        f.set(low, new);
        let new = f.sadalp_2d(high, highs);
        f.set(high, new);
        // The mask is -1 where a row passes.
        let new = f.sadalp_2d(count, mask);
        f.set(count, new);
    }
    let next = f.add_x_imm(row, 8);
    f.set(row, next);
    f.branch_x(row, Cond::Lt, rows, start);

    for (i, (&one, &other)) in sums[0].iter().zip(&sums[1]).enumerate() {
        let total = f.add_2d(one, other);
        let total = f.addp_d(total);
        let total = f.fmov_x_d(total);
        let before = f.ldr_x(state, i * 8);
        let after = if i == 2 { f.sub_x(before, total) } else { f.add_x(before, total) };
        f.str_x(after, state, i * 8);
    }
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    f.finish()
}

#[test]
fn filters_and_sums() {
    let n = 2048;
    let a: Vec<i32> = (0..n).map(|i| (i * 7919) % 1000 - 500).collect();
    let v: Vec<i64> = (0..n as i64).map(|i| if i % 3 == 0 { i64::MIN + i } else { i64::MAX - i }).collect();
    for limit in [i32::MIN, -500, -3, 0, 250, 499, 500, i32::MAX] {
        let passing = || (0..n as usize).filter(|&i| a[i] < limit);
        let expected = (passing().map(|i| v[i] as i128).sum::<i128>(), passing().count() as u64);

        let function = filter(limit);
        for pool in [Pool::ALL, Pool::first(6)] {
            let kernel = Kernel::new(&function.allocate(pool));
            let run: extern "C" fn(*const i32, *const i64, u64, *mut State) -> u64 = unsafe { kernel.function() };
            let mut state = State::default();
            assert_eq!(run(a.as_ptr(), v.as_ptr(), n as u64, &mut state), 0);
            assert_eq!((state.sum(), state.count), expected, "a < {limit}");
        }
    }
}

/// The loop should contain what one would write by hand, without copies or loads of constants.
#[test]
fn loop_has_no_extra_instructions() {
    let text = filter(5).allocate(Pool::ALL).to_string();
    let start = text.find("L1:").unwrap();
    let body = &text[start..start + text[start..].find("b.lt").unwrap()];
    let count = |name: &str| body.lines().filter(|l| l.trim_start().starts_with(name)).count();
    assert_eq!([count("mov"), count("ldr"), count("str"), count("ldp")], [0, 0, 0, 3], "{text}");
}
