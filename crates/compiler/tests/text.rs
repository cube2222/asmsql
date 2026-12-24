//! Compares the kernels for functions of strings with simple versions.

use backend::{Builder, Kernel, P, Pool};
use compiler::{ColumnType, TEXT_SLACK, Text, TextFn, TextFunction, compare_texts};

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
        z ^ z >> 31
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Strings that often only differ in a single place. Some are the same as an earlier one.
fn strings(random: &mut Random) -> Vec<Vec<u8>> {
    let mut all: Vec<Vec<u8>> = vec![vec![], vec![0], vec![0, 0], b"abc".to_vec(), vec![0xff; 40]];
    for _ in 0..60 {
        let mut text = if random.below(2) == 0 {
            all[random.below(all.len())].clone()
        } else {
            let most = [8, 14, 40, 200][random.below(4)];
            let len = random.below(most);
            (0..len).map(|_| random.next() as u8).collect()
        };
        match random.below(4) {
            0 if !text.is_empty() => {
                let at = random.below(text.len());
                text[at] ^= 1 << random.below(8);
            }
            1 => text.push(random.below(3) as u8),
            2 => drop(text.pop()),
            _ => {}
        }
        all.push(text);
    }
    all
}

/// Each string at the end of its own memory. What comes after it is different every time.
fn views(strings: &[Vec<u8>], random: &mut Random) -> (Vec<Vec<u8>>, Vec<Text>) {
    let memory: Vec<Vec<u8>> = strings.iter().map(|text| [&text[..], &[(); TEXT_SLACK].map(|()| random.next() as u8)].concat()).collect();
    let views = memory.iter().zip(strings).map(|(memory, text)| Text::new(&memory[..text.len()])).collect();
    (memory, views)
}

#[test]
fn functions() {
    for seed in 0..50 {
        let mut random = Random(seed);
        let strings = strings(&mut random);
        let (memory, views) = views(&strings, &mut random);
        assert!(views.iter().zip(&strings).all(|(view, text)| unsafe { view.bytes() } == *text));
        let mut functions = vec![TextFunction::Length, TextFunction::Hash, TextFunction::Prefix];
        functions.extend(strings.iter().map(|text| TextFunction::Equals(text[..].into())));
        for function in functions {
            let width = function.stored().width();
            let expected: Vec<i64> = strings.iter().map(|text| function.apply(text)).collect();
            assert!(expected.iter().all(|result| function.bounds().contains(*result as i128)));
            let expected: Vec<u8> = expected.iter().flat_map(|result| result.to_le_bytes().into_iter().take(width)).collect();
            let code = function.generate();
            let mut results = [vec![0x55; expected.len()], vec![0x55; expected.len()]];

            let range = |bytes: &[u8]| bytes.as_ptr() as usize..bytes.as_ptr() as usize + bytes.len();
            let mut ranges: Vec<_> = memory.iter().map(|memory| range(memory)).collect();
            ranges.extend([views.as_ptr() as usize..views.as_ptr_range().end as usize, range(&results[0])]);
            if let TextFunction::Equals(text) = &function {
                ranges.push(range(text));
            }
            let arguments = [views.as_ptr() as u64, views.len() as u64, results[0].as_mut_ptr() as u64];
            unsafe { code.interpret(&arguments, &ranges) };
            assert_eq!(results[0], expected, "{function:?}, interpreted");
            let kernel = Kernel::new(&code.allocate(Pool::ALL));
            unsafe { kernel.function::<TextFn>()(views.as_ptr(), views.len(), results[1].as_mut_ptr()) };
            assert_eq!(results[1], expected, "{function:?}");
        }
    }
}

#[test]
fn comparing_two() {
    let mut f = Builder::new();
    let sides = [f.parameter::<P>(), f.parameter::<P>()];
    let [left, right] = sides.map(|side| {
        let (first, rest) = f.ldp_x(side, 0);
        [f.variable(first), f.variable(rest)]
    });
    let order = compare_texts(&mut f, left, right);
    f.ret(order);
    let code = f.finish();
    let kernel = Kernel::new(&code.allocate(Pool::ALL));
    let run = unsafe { kernel.function::<unsafe extern "C" fn(*const Text, *const Text) -> i64>() };
    for seed in 0..30 {
        let mut random = Random(seed);
        let mut strings = strings(&mut random);
        // Long ones that only differ close to the end, or in their length.
        for len in [13, 16, 20, 21, 28, 29, 50] {
            let text: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
            let at = 12 + random.below(len - 12);
            let mut other = text.clone();
            other[at] ^= 1 << random.below(8);
            strings.extend([text[..at].to_vec(), [&text[..], &[0]].concat(), other, text]);
        }
        let (memory, views) = views(&strings, &mut random);
        let ranges: Vec<_> = memory.iter().map(|m| m.as_ptr() as usize..m.as_ptr() as usize + m.len()).collect();
        let ranges = [ranges, vec![views.as_ptr() as usize..views.as_ptr_range().end as usize]].concat();
        for (a, left) in strings.iter().zip(&views) {
            for (b, right) in strings.iter().zip(&views) {
                let expected = a.cmp(b) as i64;
                let arguments = [left, right].map(|text| &raw const *text as u64);
                if seed < 2 {
                    assert_eq!(unsafe { code.interpret(&arguments, &ranges) } as i64, expected, "{a:?} and {b:?}, interpreted");
                }
                assert_eq!(unsafe { run(left, right) }, expected, "{a:?} and {b:?}");
            }
        }
    }
}

/// The order of the numbers is the one of the strings, unless the first 8 bytes are the same.
#[test]
fn prefixes() {
    let mut random = Random(1);
    assert_eq!(TextFunction::Prefix.stored(), ColumnType::Int64);
    let strings = strings(&mut random);
    for a in &strings {
        for b in &strings {
            let [first, second] = [a, b].map(|text| TextFunction::Prefix.apply(text));
            assert!(first == second || first.cmp(&second) == a.cmp(b), "{a:?} and {b:?}");
        }
    }
}
