//! Compares the kernels for large decimals with plain Rust.

mod kernels;

use backend::{Kernel, Pool};
use compiler::{Arithmetic, Bytes, RowFunction, TextFn, TextFunction, TextWork, large::{LARGEST, LONGEST, LargeFunction, LargeKind, is_short, to_bytes}};
use kernels::{Random, Row, Views, applied, check_rows};
use std::ptr::null_mut;

const CALCULATIONS: [Arithmetic; 3] = [Arithmetic::Add, Arithmetic::Subtract, Arithmetic::Multiply];
const DIVISIONS: [Arithmetic; 4] = [Arithmetic::Divide, Arithmetic::Remainder, Arithmetic::Floor, Arithmetic::Modulo];

/// Any number of digits, and those around the limits of 32, 64, 96 and 128 bits.
fn number(random: &mut Random) -> i128 {
    let bits = random.below(127);
    let any = (random.next() as i128) << 64 | random.next() as i128;
    let number = match random.below(4) {
        0 => any >> (127 - bits),
        1 => (1 << bits) + random.below(5) as i128 - 2,
        2 => 10i128.pow(random.below(38) as u32) + random.below(5) as i128 - 2,
        _ => [0, 1, LARGEST, LARGEST - 1, (1 << 95) - (1 << 88), (1 << 95) - (1 << 88) - 1, i64::MAX as i128, i64::MIN as i128][random.below(8)],
    };
    let number = number.clamp(-LARGEST, LARGEST);
    if random.below(2) == 0 { -number } else { number }
}

/// Mostly with 12 bytes, as in most queries.
fn short(random: &mut Random) -> i128 {
    loop {
        let number = number(random);
        if is_short(number) || random.below(50) == 0 {
            return number;
        }
    }
}

fn small(random: &mut Random) -> i64 {
    let number = random.next() as i64 >> random.below(64);
    if random.below(5) == 0 { [i64::MIN, i64::MAX, 0, 1, -1][random.below(5)] } else { number }
}

/// Rows for a function, of which some have a null.
fn check(function: LargeFunction, count: usize, interpreted: bool, random: &mut Random, value: &mut dyn FnMut(&mut Random) -> (Vec<i128>, Vec<i64>)) {
    let rows: Vec<Row> = (0..count).map(|_| {
        let (large, numbers) = value(random);
        let is_there = random.below(20) > 0;
        Row { texts: large.into_iter().map(|number| if is_there { to_bytes(number) } else { vec![] }).collect(), numbers, present: vec![] }
    }).collect();
    let function = RowFunction::Large(function);
    // Nobody looks at the result for null.
    check_rows(function, &rows, interpreted, random, &|row| row.texts.iter().all(|text| !text.is_empty()).then(|| applied(function, row)));
}

#[test]
fn calculations() {
    let random = &mut Random(1);
    for round in 0..300 {
        let interpreted = round % 10 == 0;
        for op in CALCULATIONS {
            for (large, small_ones, is_swapped) in [(2, 0, false), (1, 1, false), (1, 1, true)] {
                let kind = LargeKind::Calculated { op, scale: 0, is_swapped };
                check(LargeFunction { kind, large, small: small_ones }, 100, interpreted, random, &mut |random| {
                    let of = if round % 2 == 0 { number } else { short };
                    ((0..large).map(|_| of(random)).collect(), (0..small_ones).map(|_| small(random)).collect())
                });
            }
        }
        for kind in [LargeKind::Abs { scale: 0 }, LargeKind::Whole, LargeKind::Text { scale: 0 }, LargeKind::Text { scale: random.below(39) as u8 }].into_iter().chain((0..4).map(|number| LargeKind::Piece { number })) {
            check(LargeFunction { kind, large: 1, small: 0 }, 50, interpreted, random, &mut |random| (vec![number(random)], vec![]));
        }
        check(LargeFunction { kind: LargeKind::Same { scale: 0 }, large: 0, small: 1 }, 50, interpreted, random, &mut |random| (vec![], vec![small(random)]));
    }
}

#[test]
fn dividing_by_constants() {
    let random = &mut Random(2);
    for round in 0..1000 {
        let divisor = match random.below(3) {
            0 => 10i64.pow(random.below(19) as u32),
            1 => 1 << random.below(63),
            _ => small(random),
        };
        for op in DIVISIONS {
            let kind = LargeKind::DividedBy { op, scale: 0, divisor: if divisor == 0 { 7 } else { divisor } };
            check(LargeFunction { kind, large: 1, small: 0 }, 60, round % 20 == 0, random, &mut |random| {
                let near = number(random) / divisor.max(1) as i128 * divisor.max(1) as i128 + random.below(3) as i128 - 1;
                (vec![if random.below(2) == 0 { near.clamp(-LARGEST, LARGEST) } else { number(random) }], vec![])
            });
        }
        let kind = LargeKind::Rounded { scale: 0, divisor: 10i64.pow(1 + random.below(18) as u32) };
        check(LargeFunction { kind, large: 1, small: 0 }, 60, round % 20 == 0, random, &mut |random| (vec![number(random)], vec![]));
        // By a value of the row, which can also be 0.
        let kind = LargeKind::Calculated { op: DIVISIONS[random.below(4)], scale: 0, is_swapped: random.below(2) == 0 };
        check(LargeFunction { kind, large: 1, small: 1 }, 20, false, random, &mut |random| (vec![number(random)], vec![small(random)]));
    }
}

#[test]
fn floats() {
    let random = &mut Random(3);
    for round in 0..400 {
        for scale in 0..=38 {
            check(LargeFunction { kind: LargeKind::Float { scale }, large: 1, small: 0 }, 60, round % 50 == 0, random, &mut |random| {
                // Exactly in the middle of two floats, or next to that.
                let middle = (1i128 << 53 | random.next() as i128 >> 12) * 2 + 1;
                let middle = (middle << random.below(60)) + random.below(3) as i128 - 1;
                (vec![if random.below(3) == 0 { middle.min(LARGEST) } else { number(random) }], vec![])
            });
        }
    }
}

#[test]
fn from_floats() {
    let random = &mut Random(5);
    for round in 0..2000 {
        let digits = 19 + random.below(20) as u8;
        let kind = LargeKind::OfFloat { digits, scale: random.below(digits as usize + 1) as u8 };
        check(LargeFunction { kind, large: 0, small: 1 }, 60, round % 50 == 0, random, &mut |random| {
            let float = match random.below(5) {
                0 => f64::from_bits(random.next()),
                1 => number(random) as f64,
                // In the middle of two whole numbers, and next to that.
                2 => f64::from_bits(((small(random) >> 12) as f64 / 2.0).to_bits() + random.below(3) as u64),
                3 => small(random) as f64 / 10f64.powi(random.below(20) as i32),
                _ => [0.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 2f64.powi(63), -(2f64.powi(63)), 2f64.powi(127), 1e38, 0.5, -0.5][random.below(11)],
            };
            (vec![], vec![float.to_bits() as i64])
        });
    }
}

/// With a sign, a point, and more or fewer digits than there can be. Some aren't numbers.
fn written(random: &mut Random) -> Vec<u8> {
    let most = [5, 17, 20, 38, 50][random.below(5)];
    let mut text: Vec<u8> = (0..random.below(most + 1)).map(|_| b'0' + random.below(10) as u8).collect();
    let mut insert = |random: &mut Random, byte: u8| text.insert(random.below(text.len() + 1), byte);
    if random.below(3) > 0 {
        insert(random, b'.');
    }
    if random.below(20) == 0 {
        let byte = b".-+e /:\xff"[random.below(8)];
        insert(random, byte);
    }
    let sign = [&b""[..], b"", b"-", b"-", b"+", b" "][random.below(6)];
    let after = [&b""[..], b"", b"", b"", b" ", b"e5", b"e-7", b"x"][if random.below(5) > 0 { 0 } else { random.below(8) }];
    [sign, &text, after].concat()
}

#[test]
fn from_texts() {
    let random = &mut Random(6);
    for round in 0..500 {
        let digits = 19 + random.below(20) as u8;
        let function = TextFunction::LargeDecimal { digits, scale: random.below(digits as usize + 1) as u8 };
        let texts: Vec<Vec<u8>> = (0..200).map(|_| written(random)).collect();
        let views = Views::new(&texts, random);
        kernels::check(&function, &texts, &views, round % 10 == 0, |_| true);
    }
}

/// Plain Rust would be much slower.
#[test]
fn usual_texts_have_a_kernel() {
    let random = &mut Random(7);
    let kernel = Kernel::new(&TextFunction::LargeDecimal { digits: 38, scale: 8 }.generate().allocate(Pool::ALL));
    for _ in 0..5000 {
        let (whole, after) = (1 + random.below(30), random.below(10));
        let mut digits = |count: usize| (0..count).map(|_| b'0' + random.below(10) as u8).collect::<Vec<_>>();
        // With 10 digits after the point, two of them are only for rounding.
        let whole = if after > 8 { whole.min(8) } else { whole };
        let text = [&b"-"[..], &digits(whole), if after > 0 { b"." } else { b"" }, &digits(after)].concat();
        let views = Views::new(&[text.clone()], &mut Random(1));
        let (mut result, mut memory) = (Bytes::default(), [0u8; LONGEST]);
        let mut work = TextWork { strings: memory.as_mut_ptr(), stack: null_mut(), bitmap: null_mut() };
        let left = unsafe { kernel.function::<TextFn>()(views.views.as_ptr(), 1, (&raw mut result).cast(), &mut work) };
        assert_eq!(left, 0, "{}", String::from_utf8_lossy(&text));
    }
}

/// What pieces of many numbers add up to. If there are more than 2^31 negative ones, the last piece needs more than 32 bits.
#[test]
fn sums_of_pieces() {
    let random = &mut Random(4);
    for round in 0..1000 {
        check(LargeFunction { kind: LargeKind::Pieces { scale: 0 }, large: 0, small: 4 }, 50, round % 20 == 0, random, &mut |random| {
            let (of, times) = (number(random), 1 + random.next() as i128 % (1 << random.below(31)));
            let piece = |number: u8| LargeFunction { kind: LargeKind::Piece { number }, large: 1, small: 0 }.apply(&[of]);
            let mut pieces: Vec<i64> = (0..4).map(|number| (piece(number) as i128 * times) as i64).collect();
            if random.below(4) == 0 {
                pieces[random.below(4)] = small(random);
            }
            (vec![], pieces)
        });
    }
}
