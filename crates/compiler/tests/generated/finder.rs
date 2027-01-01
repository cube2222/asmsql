//! Looks up random keys with the kernels for joins, and compares what they find with a simple map. The interpreter also checks
//! what memory they access.

use backend::{Allocated, Kernel, Pool};
use compiler::{BUCKET, Bytes, CopyFn, CopyState, KEYS_IN_BUCKET, KeyBucket, KeyFindFn, KeyFinder, KeyShape, KeyState, SHORT_TEXT, TEXT_SLACK, constants, copy_matches, filter_bits, hash_key};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    ptr::{null, null_mut},
};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        random::next(&mut self.0)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

fn range<T>(slice: &[T]) -> Range<usize> {
    let range = slice.as_ptr_range();
    range.start as usize..range.end as usize
}

const STATE: KeyState = KeyState {
    keys: null(),
    hashes: null_mut(),
    matches: null_mut(),
    found: null_mut(),
    min: 0,
    range: 0,
    words: null(),
    slots: null(),
    mask: 0,
    none: 0,
    stored: null(),
    passed: 0,
};

/// Runs the machine code, and in half of the cases the interpreter for instructions.
fn run(finder: &KeyFinder, state: &mut KeyState, count: usize, memory: &[Range<usize>], random: &mut Random) -> usize {
    let pool = if random.below(2) == 0 { Pool::ALL } else { Pool::first(10) };
    let function: Allocated = finder.generate().allocate(pool);
    let state = &raw mut *state;
    if random.below(2) == 0 {
        let all = [memory, &constants(), &[state as usize..state as usize + size_of::<KeyState>()]].concat();
        return unsafe { function.interpret(&[state as u64, count as u64], &all) } as usize;
    }
    let kernel = Kernel::new(&function);
    unsafe { kernel.function::<KeyFindFn>()(state, count) as usize }
}

/// What a kernel found: for each key, its number in the table.
fn found(state: &mut KeyState, finders: &[KeyFinder], count: usize, memory: &[Range<usize>], random: &mut Random) -> Vec<Option<u32>> {
    let (mut matches, mut numbers, mut hashes) = (vec![random.next() as u32; count + 8], vec![0u32; count + 8], vec![0u64; count]);
    (state.matches, state.found, state.hashes) = (matches.as_mut_ptr(), numbers.as_mut_ptr(), hashes.as_mut_ptr());
    let memory = [memory, &[range(&matches), range(&numbers), range(&hashes)]].concat();
    let len = finders.iter().map(|finder| run(finder, state, count, &memory, random)).last().unwrap();
    let numbers = &numbers[..len];
    assert!(numbers.is_sorted_by(|a, b| a < b) && numbers.iter().all(|number| (*number as usize) < count), "{numbers:?} of {count}");
    let mut found = vec![None; count];
    numbers.iter().for_each(|number| found[*number as usize] = Some(matches[*number as usize]));
    found
}

#[test]
fn numbers_close_together() {
    let mut random = Random(1);
    for _ in 0..600 {
        let numbers = random.pick(&[1, 2, 63, 64, 65, 500]);
        let min = random.pick(&[0, -5, 1 << 40, i64::MIN, i64::MAX - numbers as i64 + 1]);
        let has_all = random.below(3) == 0;
        let is_there = |i: usize, random: &mut Random| has_all || i == 0 || i == numbers - 1 || random.below(3) == 0;
        let exist: Vec<bool> = (0..numbers).map(|i| is_there(i, &mut random)).collect();
        let mut words = vec![[0, u64::MAX]; numbers.div_ceil(64) + 1];
        let mut expected = HashMap::new();
        for i in (0..numbers).filter(|i| exist[*i]) {
            words[i / 64][0] |= 1 << (i % 64);
            words[i / 64 + 1..].iter_mut().for_each(|word| word[1] = word[1].wrapping_add(1));
            expected.insert(min.wrapping_add(i as i64), expected.len() as u32);
        }
        let count = 1 + random.below(40);
        let key = |random: &mut Random| match random.below(8) {
            0 => random.next() as i64,
            1 => random.pick(&[i64::MIN, i64::MAX, 0, min.wrapping_sub(1), min.wrapping_add(numbers as i64)]),
            _ => min.wrapping_add(random.below(numbers) as i64),
        };
        let mut keys: Vec<i64> = (0..count).map(|_| key(&mut random)).collect();
        let expected: Vec<Option<u32>> = keys.iter().map(|key| expected.get(key).copied()).collect();
        keys.extend([min; 4]);
        let mut state = KeyState { keys: keys.as_ptr(), min, range: numbers as u64, words: words.as_ptr(), ..STATE };
        let memory = [range(&keys), range(&words)];
        let finder = if has_all && random.below(2) == 0 { KeyFinder::Range } else { KeyFinder::Bitmap };
        assert_eq!(found(&mut state, std::slice::from_ref(&finder), count, &memory, &mut random), expected, "{finder:?}, {numbers} from {min}");
    }
}

#[test]
fn matches_that_are_known() {
    let mut random = Random(2);
    for _ in 0..300 {
        let count = 1 + random.below(40);
        let share = random.pick(&[1, 2, 10, 1000]);
        let expected: Vec<Option<u32>> = (0..count).map(|_| (random.below(share) == 0).then(|| random.pick(&[0, 1, 77, u32::MAX - 1]))).collect();
        let known: Vec<u32> = expected.iter().map(|number| number.map_or(0, |number| number + 1)).chain([0; 3]).collect();
        let mut state = KeyState { stored: known.as_ptr().cast(), ..STATE };
        assert_eq!(found(&mut state, &[KeyFinder::Known], count, &[range(&known)], &mut random), expected);
    }
}

/// Calculates the hashes of keys with a kernel.
fn hashes(shape: &KeyShape, keys: &[i64], memory: &[Range<usize>], random: &mut Random) -> Vec<u64> {
    let count = keys.len() / shape.width;
    let mut hashes = vec![0; count];
    let slots = [0];
    let mut state = KeyState { keys: keys.as_ptr(), hashes: hashes.as_mut_ptr(), slots: slots.as_ptr(), ..STATE };
    run(&KeyFinder::Hash(shape.clone()), &mut state, count, &[memory, &[range(keys), range(&hashes)]].concat(), random);
    hashes
}

#[test]
fn hash_tables() {
    let mut random = Random(2);
    // Some of them only differ in the middle.
    let string = |i: usize, random: &mut Random| match i % 2 {
        0 => "a string that can be long "[..random.below(26)].to_string() + &i.to_string(),
        _ => format!("{}{i:03}{}", "a".repeat(17), "b".repeat(random.pick(&[16, 17, 50, 110]))),
    };
    let strings: Vec<String> = (0..200).map(|i| string(i, &mut random)).collect();
    // The same strings at two different addresses, with something after each one.
    let padded = [b'x', b'y'].map(|end| strings.iter().map(|string| [string.as_bytes(), &[end; TEXT_SLACK]].concat()).collect::<Vec<Vec<u8>>>());
    let text = |side: usize, i: usize| Bytes::new(&padded[side][i][..strings[i].len()]);
    let texts: Vec<Range<usize>> = padded.iter().flatten().map(|text| range(text)).collect();
    for _ in 0..800 {
        // The numbers of a key: either a string or a number.
        let parts: Vec<bool> = (0..random.pick(&[1, 1, 1, 2, 3, 5])).map(|_| random.below(3) == 0).collect();
        let mut shape = KeyShape { width: 0, texts: vec![], hash_mask: random.pick(&[u64::MAX, u64::MAX, 0x7000_0000_0000_0007, 1]) };
        for is_text in &parts {
            shape.texts.extend(is_text.then_some(shape.width));
            shape.width += 1 + *is_text as usize;
        }
        let different = random.pick(&[1, 5, 200]);
        let key = |random: &mut Random| parts.iter().map(|_| random.below(different)).collect::<Vec<usize>>();
        let numbers = |side: usize, key: &[usize]| -> Vec<i64> {
            let part = |(is_text, i): (&bool, &usize)| {
                let Bytes { first, rest } = text(side, *i);
                if *is_text { vec![first as i64, rest as i64] } else { vec![*i as i64 * 0x1_0000_0001] }
            };
            parts.iter().zip(key).flat_map(part).collect()
        };
        let stored: HashSet<Vec<usize>> = (0..random.below(100)).map(|_| key(&mut random)).collect();
        let stored: Vec<Vec<usize>> = stored.into_iter().collect();
        let keys: Vec<i64> = stored.iter().flat_map(|key| numbers(0, key)).collect();
        let slot_count = (stored.len() * 2).next_power_of_two().max(BUCKET);
        let mut slots = vec![0u64; slot_count];
        if !stored.is_empty() {
            for (i, hash) in hashes(&shape, &keys, &texts, &mut random).into_iter().enumerate() {
                let mut at = hash as usize & (slot_count - 1) & !(BUCKET - 1);
                while slots[at] != 0 {
                    at = (at + 1) % slot_count;
                }
                slots[at] = hash >> 32 << 32 | (i as u64 + 1);
            }
        }

        let count = 1 + random.below(60);
        let looked_up: Vec<Vec<usize>> = (0..count).map(|_| if stored.is_empty() || random.below(3) == 0 { key(&mut random) } else { stored[random.below(stored.len())].clone() }).collect();
        let expected: Vec<Option<u32>> = looked_up.iter().map(|key| stored.iter().position(|other| other == key).map(|number| number as u32)).collect();
        let probe: Vec<i64> = looked_up.iter().flat_map(|key| numbers(1, key)).collect();
        let mut state = KeyState { keys: probe.as_ptr(), slots: slots.as_ptr(), mask: slot_count as u64 - 1, stored: keys.as_ptr(), ..STATE };
        let memory = [&texts[..], &[range(&probe), range(&slots), range(&keys)]].concat();
        let finders = [KeyFinder::Hash(shape.clone()), KeyFinder::Slots(shape.clone())];
        assert_eq!(found(&mut state, &finders, count, &memory, &mut random), expected, "{shape:?} with {} of {different}", stored.len());

        // With a filter in front, which has to let all keys through that are in the table.
        let (mut matches, mut passed, mut hashes_of_all) = (vec![7u32; count + 8], vec![0u32; count + 8], hashes(&shape, &probe, &texts, &mut random));
        let mut filter = vec![0u64; random.pick(&[1, 2, 16])];
        let hashes = if stored.is_empty() { vec![] } else { hashes(&shape, &keys, &texts, &mut random) };
        let words = filter.len();
        hashes.iter().for_each(|hash| filter[*hash as usize % words] |= filter_bits(*hash));
        (state.matches, state.found, state.hashes) = (matches.as_mut_ptr(), passed.as_mut_ptr(), hashes_of_all.as_mut_ptr());
        let memory = [&memory[..], &[range(&matches), range(&passed), range(&hashes_of_all), range(&filter)]].concat();
        let mut filtering = KeyState { slots: filter.as_ptr(), mask: words as u64 - 1, ..state.clone() };
        let len = run(&KeyFinder::Filter, &mut filtering, count, &memory, &mut random);
        let is_in = |hash: &u64| filter[*hash as usize % words] & filter_bits(*hash) == filter_bits(*hash);
        assert_eq!(passed[..len], (0..count as u32).filter(|i| is_in(&hashes_of_all[*i as usize])).collect::<Vec<u32>>());
        state.passed = len as u64;
        let len = run(&KeyFinder::PassedSlots(shape.clone()), &mut state, count, &memory, &mut random);
        let mut found = vec![None; count];
        passed[..len].iter().for_each(|number| found[*number as usize] = Some(matches[*number as usize]));
        assert_eq!(found, expected, "{shape:?} with {} of {different} after a filter", stored.len());
    }
}

#[test]
fn hash_tables_with_numbers() {
    let mut random = Random(6);
    for _ in 0..800 {
        let shape = KeyShape { width: 1, texts: vec![], hash_mask: random.pick(&[u64::MAX, u64::MAX, 0x10, 0]) };
        let spread = random.pick(&[1, -1, i64::MAX / 100, 1 << 32]);
        let key = |random: &mut Random| (random.below(150) as i64).wrapping_mul(spread);
        let stored: HashSet<i64> = (0..random.below(100)).map(|_| key(&mut random)).collect();
        let stored: Vec<i64> = stored.into_iter().collect();
        let none = (0i64..).map(|i| i.wrapping_mul(spread).wrapping_mul(3)).find(|key| !stored.contains(key)).unwrap();
        let mut buckets = vec![KeyBucket::default(); (stored.len() / 3 + 1).next_power_of_two()];
        let hashes = if stored.is_empty() { vec![] } else { hashes(&shape, &stored, &[], &mut random) };
        let mask = buckets.len() * 8 - 1;
        for (i, (key, hash)) in stored.iter().zip(hashes).enumerate() {
            let mut at = (hash as usize & mask) / 8;
            while buckets[at].keys[KEYS_IN_BUCKET - 1] != 0 {
                at = (at + 1) % buckets.len();
            }
            let place = buckets[at].keys.iter().position(|key| *key == 0).unwrap();
            buckets[at].keys[place] = (key ^ none) as u64;
            let number = if place == KEYS_IN_BUCKET - 1 { &mut buckets[at].last } else { &mut buckets[at].first[place] };
            *number = i as u32 + 1;
        }
        let count = 1 + random.below(60);
        let keys: Vec<i64> = (0..count).map(|_| if random.below(10) == 0 { none } else { key(&mut random) }).collect();
        let expected: Vec<Option<u32>> = keys.iter().map(|key| stored.iter().position(|other| other == key).map(|number| number as u32)).collect();
        let mut state = KeyState { keys: keys.as_ptr(), slots: buckets.as_ptr().cast(), mask: mask as u64, none, ..STATE };
        let memory = [range(&keys), range(&buckets)];
        let finders = [KeyFinder::Hash(shape.clone()), KeyFinder::Keys];
        assert_eq!(found(&mut state, &finders, count, &memory, &mut random), expected, "{} keys with {spread} between them", stored.len());

        // Only some of them passed a filter.
        let (mut matches, mut passed, mut hashes) = (vec![7u32; count + 8], vec![0u32; count + 8], self::hashes(&shape, &keys, &[], &mut random));
        (state.matches, state.found, state.hashes) = (matches.as_mut_ptr(), passed.as_mut_ptr(), hashes.as_mut_ptr());
        let which: Vec<u32> = (0..count as u32).filter(|_| random.below(2) == 0).collect();
        passed[..which.len()].copy_from_slice(&which);
        state.passed = which.len() as u64;
        let memory = [&memory[..], &[range(&matches), range(&passed), range(&hashes)]].concat();
        let len = run(&KeyFinder::PassedKeys, &mut state, count, &memory, &mut random);
        let found: Vec<(u32, u32)> = passed[..len].iter().map(|number| (*number, matches[*number as usize])).collect();
        assert_eq!(found, which.iter().filter_map(|number| Some((*number, expected[*number as usize]?))).collect::<Vec<_>>());
    }
}

/// Buckets are chosen by the lowest bits, and keys are told apart by the high half.
#[test]
fn hashes_are_spread_evenly() {
    let count = 100_000i64;
    let float = |i: i64| (i as f64).to_bits() as i64;
    let mut kinds: Vec<(&str, Vec<Vec<i64>>)> = vec![
        ("numbers", (0..count).map(|i| vec![i]).collect()),
        ("negative numbers", (0..count).map(|i| vec![-i]).collect()),
        ("floats", (0..count).map(|i| vec![float(i)]).collect()),
        ("small fractions", (0..count).map(|i| vec![(i as f64 / 100.0).to_bits() as i64]).collect()),
        ("two numbers", (0..count).map(|i| vec![i % 300, i / 300]).collect()),
        ("two floats", (0..count).map(|i| vec![float(i % 300), float(i / 300)]).collect()),
        ("three numbers", (0..count).map(|i| vec![i % 40, i / 40 % 40, i / 1600]).collect()),
        ("the last of three", (0..count).map(|i| vec![7, 7, i]).collect()),
        ("the first of three", (0..count).map(|i| vec![i, 7, 7]).collect()),
    ];
    for by in [10, 1000, 4096, 86_400_000_000, 1 << 32, 1 << 40, 1 << 46] {
        kinds.push(("multiples", (0..count).map(|i| vec![i * by]).collect()));
        kinds.push(("multiples and a small number", (0..count).map(|i| vec![i / 10 * by, i % 10]).collect()));
    }
    let mut random = Random(3);
    for (name, keys) in kinds {
        let shape = KeyShape { width: keys[0].len(), texts: vec![], hash_mask: u64::MAX };
        let first = &keys[..50].concat();
        assert_eq!(hashes(&shape, first, &[], &mut random), keys[..50].iter().map(|key| hash_key(key)).collect::<Vec<u64>>());
        let hashes: Vec<u64> = keys.iter().map(|key| hash_key(key)).collect();
        let slots = (keys.len() * 2).next_power_of_two();
        let mut buckets = vec![0usize; slots / BUCKET];
        hashes.iter().for_each(|hash| buckets[*hash as usize % slots / BUCKET] += 1);
        // With random numbers, that's 1.7% of the keys.
        let too_many: usize = buckets.iter().map(|keys| keys.saturating_sub(BUCKET)).sum();
        assert!(too_many * 50 < keys.len(), "{name}: {too_many} of {} keys don't fit into their bucket", keys.len());
        let tags = hashes.iter().map(|hash| hash >> 32).collect::<HashSet<u64>>().len();
        assert!(keys.len() - tags < 20, "{name}: only {tags} of {} keys have a different half", keys.len());
    }
}

#[test]
fn texts_have_different_hashes() {
    let texts: Vec<String> = (0..50_000).map(|i| if i % 2 == 0 { i.to_string() } else { format!("some longer text with the number {i}") }).collect();
    assert!(texts.iter().any(|text| text.len() > SHORT_TEXT));
    let padded: Vec<Vec<u8>> = texts.iter().map(|text| [text.as_bytes(), &[0; TEXT_SLACK]].concat()).collect();
    let keys: Vec<i64> = padded.iter().zip(&texts).flat_map(|(bytes, text)| {
        let Bytes { first, rest } = Bytes::new(&bytes[..text.len()]);
        [first as i64, rest as i64]
    }).collect();
    let shape = KeyShape { width: 2, texts: vec![0], hash_mask: u64::MAX };
    let hashes = hashes(&shape, &keys, &padded.iter().map(|text| range(text)).collect::<Vec<_>>(), &mut Random(5));
    let different = |part: &dyn Fn(u64) -> u64| hashes.iter().map(|hash| part(*hash)).collect::<HashSet<u64>>().len();
    assert_eq!(different(&|hash| hash), texts.len());
    assert!(different(&|hash| hash >> 32) > texts.len() - 10 && different(&|hash| hash & 0xffff_ffff) > texts.len() - 10);
}

#[test]
fn copies_of_matches() {
    let mut random = Random(4);
    for _ in 0..500 {
        let different = 1 + random.below(20);
        let most = random.pick(&[1, 3, 9, 100]);
        let mut starts = vec![random.below(1000) as u32];
        (0..different).for_each(|key| starts.push(starts[key] + 1 + random.below(most) as u32));
        let count = 1 + random.below(30);
        let keys: Vec<u32> = (0..count).map(|_| random.below(different) as u32).collect();
        let expected = keys[..count].iter().enumerate().flat_map(|(i, key)| (starts[*key as usize]..starts[*key as usize + 1]).map(move |row| (i as u32, row)));
        let expected: Vec<(u32, u32)> = expected.collect();
        let room = 1 + random.below(50);
        let (mut copies, mut rows) = (vec![0u32; room + 8], vec![0u32; room + 8]);
        let mut state = CopyState {
            keys: keys.as_ptr(),
            count: count as u64,
            at: 0,
            row: starts[keys[0] as usize] as u64,
            starts: starts.as_ptr(),
            copies: copies.as_mut_ptr(),
            rows: rows.as_mut_ptr(),
            room: room as u64,
        };
        let function = copy_matches().allocate(if random.below(2) == 0 { Pool::ALL } else { Pool::first(10) });
        let kernel = Kernel::new(&function);
        let interprets = random.below(2) == 0;
        let mut found = vec![];
        while state.at < count as u64 {
            let pointer = &raw mut state;
            let memory = [range(&keys), range(&starts), range(&copies), range(&rows), pointer as usize..pointer as usize + size_of::<CopyState>()];
            let len = if interprets { unsafe { function.interpret(&[pointer as u64], &memory) } } else { unsafe { kernel.function::<CopyFn>()(pointer) } };
            assert!(len as usize == room || state.at == count as u64, "{len} of {room}");
            found.extend(copies[..len as usize].iter().copied().zip(rows[..len as usize].iter().copied()));
        }
        assert_eq!(found, expected, "{starts:?} {keys:?} {room}");
    }
}
