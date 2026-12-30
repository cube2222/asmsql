//! Compares the kernels that split rows into their bytes with simple versions.

mod kernels;

use backend::{Function, Kernel, Pool};
use compiler::planes::{DifferencesFn, PLANE_ROWS, PLANES, PlaneKernel, Planes, PlanesFn, differences};
use kernels::{Random, range};

fn compiled(function: &Function) -> Kernel {
    Kernel::new(&function.allocate(Pool::ALL))
}

/// Rows of random numbers that have some bytes in common, and which ones these are for the number at each place.
fn rows(random: &mut Random, count: usize, words: usize) -> (Vec<u64>, Vec<u64>) {
    let same: Vec<(u64, u64)> = (0..words).map(|_| (random.next(), (0..PLANES).fold(0, |mask, _| mask << 8 | [0, 0xff][random.below(2)]))).collect();
    let rows = (0..count * words).map(|at| same[at % words].0 & same[at % words].1 | random.next() & !same[at % words].1).collect();
    (rows, same.into_iter().map(|(_, mask)| mask).collect())
}

#[test]
fn splitting_and_joining() {
    let mut random = Random(1);
    let [split, join] = [PlaneKernel::Split, PlaneKernel::Join].map(PlaneKernel::generate);
    let kernels = [&split, &join].map(compiled);
    for round in 0..300 {
        let (count, words) = (1 + random.below(5), 1 + random.below(6));
        let (rows, same) = rows(&mut random, count * PLANE_ROWS, words);
        let place = random.below(words);
        // Those that are the same everywhere all go to the same place, and come from there.
        let steps: [usize; PLANES] = std::array::from_fn(|plane| if same[place] >> (8 * plane) & 0xff == 0xff { 0 } else { PLANE_ROWS });
        for is_interpreted in [false, true] {
            let run = |number: usize, planes: &Planes, memory: &[&[u8]]| {
                if is_interpreted {
                    let state = unsafe { std::slice::from_raw_parts((planes as *const Planes).cast::<u8>(), size_of::<Planes>()) };
                    let ranges: Vec<_> = memory.iter().map(|bytes| range(bytes)).chain([range(state)]).collect();
                    unsafe { [&split, &join][number].interpret(&[planes as *const Planes as u64], &ranges) };
                } else {
                    unsafe { kernels[number].function::<PlanesFn>()(planes) };
                }
            };
            let bytes = |numbers: &[u64]| unsafe { std::slice::from_raw_parts(numbers.as_ptr().cast::<u8>(), numbers.len() * 8) }.to_vec();
            let mut all = vec![vec![0x55u8; count * PLANE_ROWS + 1]; PLANES];
            let mut own = bytes(&rows);
            let state = |own: &mut Vec<u8>, all: &mut Vec<Vec<u8>>| Planes {
                rows: own[place * 8..].as_mut_ptr(),
                step: words * 8,
                count,
                planes: std::array::from_fn(|plane| all[plane].as_mut_ptr()),
                steps,
            };
            let planes = state(&mut own, &mut all);
            run(0, &planes, &all.iter().map(|plane| &plane[..]).chain([&own[..]]).collect::<Vec<_>>());
            for (plane, bytes) in all.iter().enumerate() {
                let expected: Vec<u8> = rows.iter().skip(place).step_by(words).map(|number| (number >> (8 * plane)) as u8).collect();
                let len = if steps[plane] == 0 { PLANE_ROWS } else { expected.len() };
                assert_eq!((&bytes[..len], bytes[len]), (&expected[..len], 0x55), "round {round}, plane {plane}");
            }
            // Back to rows, where only this number is replaced.
            let mut others = vec![0xaau8; own.len()];
            let planes = state(&mut others, &mut all);
            run(1, &planes, &all.iter().map(|plane| &plane[..]).chain([&others[..]]).collect::<Vec<_>>());
            for (at, number) in others.chunks(8).enumerate() {
                assert_eq!(u64::from_le_bytes(number.try_into().unwrap()), if at % words == place { rows[at] } else { 0xaaaa_aaaa_aaaa_aaaa }, "round {round}");
            }
        }
    }
}

#[test]
fn different_bits() {
    let mut random = Random(2);
    let function = differences();
    let kernel = compiled(&function);
    for _ in 0..300 {
        let (count, words) = (1 + random.below(40), 1 + random.below(6));
        let (rows, _) = rows(&mut random, count, words);
        for place in 0..words {
            let expected = rows[place..].iter().step_by(words).fold(0, |all, number| all | (number ^ rows[place]));
            assert_eq!(unsafe { kernel.function::<DifferencesFn>()(&rows[place], words * 8, count) }, expected);
            let memory = rows.as_ptr_range();
            assert_eq!(unsafe { function.interpret(&[&raw const rows[place] as u64, words as u64 * 8, count as u64], &[memory.start as usize..memory.end as usize]) }, expected);
        }
    }
}
