//! Compares the kernels for the levels of nested columns with simple versions.

mod kernels;

use backend::{Function, Kernel, Pool};
use compiler::levels::{LEVELS_AT_ONCE, MOST_LEVEL_BITS, PACKED_SLACK, POSITIONS_SLACK, ReachedFn, RowsFn, StartsFn, UnpackFn, reached, rows, starts, unpack};
use kernels::{Random, range};
use std::ops::Range;

fn ints<T>(numbers: &[T]) -> Range<usize> {
    let numbers = numbers.as_ptr_range();
    numbers.start as usize..numbers.end as usize
}

fn compiled(function: &Function) -> Kernel {
    Kernel::new(&function.allocate(Pool::ALL))
}

#[test]
fn unpacking() {
    let mut random = Random(1);
    for width in 1..=MOST_LEVEL_BITS {
        let function = unpack(width);
        let kernel = compiled(&function);
        for groups in [1, 2, 3, 10] {
            let mut packed: Vec<u8> = (0..groups * width).map(|_| random.next() as u8).collect();
            let bit = |i: usize| packed[i / 8] >> (i % 8) & 1;
            let expected: Vec<u8> = (0..groups * 8).map(|level| (0..width).fold(0, |all, i| all | bit(level * width + i) << i)).collect();
            // What comes after it must not matter.
            packed.extend((0..PACKED_SLACK).map(|_| random.next() as u8));
            let mut out = vec![0x55; groups * 8 + 8];
            unsafe { kernel.function::<UnpackFn>()(packed.as_ptr(), groups, out.as_mut_ptr()) };
            assert_eq!((&out[..groups * 8], &out[groups * 8..]), (&expected[..], &[0x55; 8][..]), "{width} bits");
            out.fill(0);
            let memory = [range(&packed), range(&out[..groups * 8])];
            unsafe { function.interpret(&[packed.as_ptr() as u64, groups as u64, out.as_mut_ptr() as u64], &memory) };
            assert_eq!(out[..groups * 8], expected, "{width} bits, interpreted");
        }
    }
}

/// Mostly a small one.
fn below_either(random: &mut Random) -> usize {
    let most = [3, 255][random.below(2)];
    random.below(most)
}

/// Mostly the same few levels, and others after them, up to the next 64.
fn levels(count: usize, after: u8, random: &mut Random) -> Vec<u8> {
    let most = [1, 2, 4, 256][random.below(4)];
    let mut levels: Vec<u8> = (0..count).map(|_| random.below(most) as u8).collect();
    if random.below(4) == 0 {
        levels.fill(random.below(4) as u8);
    }
    levels.resize(count.next_multiple_of(LEVELS_AT_ONCE), after);
    levels
}

#[test]
fn levels_that_are_large_enough() {
    let mut random = Random(2);
    let function = reached();
    let kernel = compiled(&function);
    for _ in 0..300 {
        let count = 1 + random.below(300);
        let levels = levels(count, 0, &mut random);
        let least = 1 + below_either(&mut random);
        let expected: Vec<bool> = levels.iter().map(|level| *level as usize >= least).collect();
        for interpreted in [false, true] {
            let mut bits = vec![0x5555u64; levels.len() / 64];
            let arguments = [levels.as_ptr() as u64, count as u64, least as u64, bits.as_mut_ptr() as u64];
            let found = if interpreted {
                unsafe { function.interpret(&arguments, &[range(&levels), ints(&bits)]) as usize }
            } else {
                unsafe { kernel.function::<ReachedFn>()(levels.as_ptr(), count, least, bits.as_mut_ptr()) }
            };
            assert_eq!(found, expected.iter().filter(|is_set| **is_set).count());
            assert_eq!((0..levels.len()).map(|i| bits[i / 64] >> (i % 64) & 1 == 1).collect::<Vec<_>>(), expected, "at least {least}");
        }
    }
}

#[test]
fn where_lists_start() {
    let mut random = Random(3);
    let function = starts();
    let kernel = compiled(&function);
    for _ in 0..300 {
        let count = 1 + random.below(300);
        let levels = levels(count, 0xff, &mut random);
        let limit = 1 + below_either(&mut random);
        let expected: Vec<u32> = (0..count as u32).filter(|i| (levels[*i as usize] as usize) < limit).collect();
        for interpreted in [false, true] {
            let mut positions = vec![7; expected.len() + POSITIONS_SLACK];
            let arguments = [levels.as_ptr() as u64, count as u64, limit as u64, positions.as_mut_ptr() as u64];
            let found = if interpreted {
                unsafe { function.interpret(&arguments, &[range(&levels), ints(&positions)]) as usize }
            } else {
                unsafe { kernel.function::<StartsFn>()(levels.as_ptr(), count, limit, positions.as_mut_ptr()) }
            };
            assert_eq!(positions[..found], expected, "below {limit}");
        }
    }
}

#[test]
fn rows_of_values() {
    let mut random = Random(4);
    let function = rows();
    let kernel = compiled(&function);
    for _ in 0..300 {
        let count = 1 + random.below(300);
        let (repetition, definition) = (levels(count, 0xff, &mut random), levels(count, 0, &mut random));
        let (least, first) = (1 + random.below(3), random.below(100));
        let mut row = first as u32;
        let expected: Vec<(u32, u32)> = (0..count).filter_map(|at| {
            row += (repetition[at] == 0) as u32;
            (definition[at] as usize >= least).then_some((row, at as u32))
        }).collect();
        for interpreted in [false, true] {
            let (mut rows, mut positions) = (vec![7u32; expected.len() + 1], vec![7u32; expected.len() + 1]);
            let found = if interpreted {
                let arguments = [repetition.as_ptr() as u64, definition.as_ptr() as u64, count as u64, least as u64, first as u64, rows.as_mut_ptr() as u64, positions.as_mut_ptr() as u64];
                unsafe { function.interpret(&arguments, &[range(&repetition), range(&definition), ints(&rows), ints(&positions)]) as usize }
            } else {
                unsafe { kernel.function::<RowsFn>()(repetition.as_ptr(), definition.as_ptr(), count, least, first, rows.as_mut_ptr(), positions.as_mut_ptr()) }
            };
            assert_eq!(rows.into_iter().zip(positions).take(found).collect::<Vec<_>>(), expected);
        }
    }
}
