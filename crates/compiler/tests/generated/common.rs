//! Runs the kernels for functions of strings, and compares them with simple versions.

#![allow(dead_code)] // Not every test needs all of it.

use backend::{Function, Kernel, Pool};
use compiler::{Bytes, RowFunction, TEXT_SLACK, TextFn, TextFunction, TextWork, WorkSize, run_rows, run_text};
use std::{ops::Range, ptr::null_mut};

pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        random::next(&mut self.0)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

pub fn range(bytes: &[u8]) -> Range<usize> {
    bytes.as_ptr() as usize..bytes.as_ptr() as usize + bytes.len()
}

/// Each string at the end of its own memory. What comes after it is different every time, and so is what comes after all
/// of them.
pub struct Views {
    pub memory: Vec<Vec<u8>>,
    pub views: Vec<Bytes>,
    count: usize,
}

impl Views {
    pub fn new(strings: &[Vec<u8>], random: &mut Random) -> Views {
        let memory: Vec<Vec<u8>> = strings.iter().map(|text| [&text[..], &[(); TEXT_SLACK].map(|()| random.next() as u8)].concat()).collect();
        let mut views: Vec<Bytes> = memory.iter().zip(strings).map(|(memory, text)| Bytes::new(&memory[..text.len()])).collect();
        views.extend((0..TEXT_SLACK / size_of::<Bytes>()).map(|_| Bytes { first: random.next(), rest: random.next() }));
        Views { memory, views, count: strings.len() }
    }

    pub fn all(&self) -> &[Bytes] {
        &self.views[..self.count]
    }

    pub fn ranges(&self) -> Vec<Range<usize>> {
        let views = self.views.as_ptr_range();
        self.memory.iter().map(|memory| range(memory)).chain([views.start as usize..views.end as usize]).collect()
    }
}

pub fn text(numbers: &[u8]) -> Bytes {
    let number = |at: usize| u64::from_le_bytes(numbers[at..][..8].try_into().unwrap());
    Bytes { first: number(0), rest: number(8) }
}

/// A kernel that leaves all strings to others.
unsafe extern "C" fn leaves_all(_: *const Bytes, count: usize, _: *mut u8, _: *mut TextWork) -> usize {
    count
}

/// Runs the kernel, and the interpreter as well if `interpreted`, and compares the results where `matters` is true.
pub fn check(function: &TextFunction, strings: &[Vec<u8>], views: &Views, interpreted: bool, matters: impl Fn(&[u8]) -> bool) {
    let width = function.stored().width();
    let (code, other) = (function.generate(), function.generate_other());
    let mut all = vec![];
    let mut results = vec![0x55; strings.len() * width];
    // Exactly as much as it says, with something in there from before.
    let WorkSize { strings: new, stack, bitmap } = function.work_size(strings.iter().map(Vec::len));
    let mut memory = [new, stack, bitmap].map(|size| vec![0xa5u8; size]);
    let [new, stack, bitmap] = memory.each_mut().map(|memory| memory.as_mut_ptr());
    let empty = [TextWork { strings: new, stack, bitmap }];
    let mut work = empty;
    let mut copies = vec![];
    if interpreted {
        let place = work.as_mut_ptr_range();
        let of_work = [place.start as usize..place.end as usize].into_iter().chain(memory.iter().map(|memory| range(memory)));
        let ranges = [views.ranges(), function.memory(), vec![range(&results)], of_work.collect()].concat();
        let to = results.as_mut_ptr();
        let run = |code: &Function, start: usize, count: usize| {
            let mut arguments = vec![views.views[start..].as_ptr() as u64, count as u64, to.wrapping_add(start * width) as u64];
            arguments.extend(function.needs_work().then_some(place.start as u64));
            unsafe { code.interpret(&arguments, &ranges) as usize }
        };
        // The first kernel does all that it can, and then the other one does a single string.
        let mut left = run(&code, 0, strings.len());
        while left > 0 {
            let start = strings.len() - left;
            match &other {
                Some(other) => assert_eq!(run(other, start, 1), 0),
                // That's plain Rust.
                None => unsafe { run_text(function, leaves_all, || unreachable!("there's no other kernel"), &views.views[start..][..1], to.add(start * width), &mut work[0]) },
            }
            left = run(&code, start + 1, left - 1);
        }
        if function.ty().is_text() {
            // The next one writes to the same place.
            copies = results.chunks(width).map(|result| unsafe { text(result).bytes().to_vec() }).collect();
        }
        all.push(("interpreted", results.clone()));
        results.fill(0x55);
    }
    let kernel = Kernel::new(&code.allocate(Pool::ALL));
    let other = other.map(|other| Kernel::new(&other.allocate(Pool::ALL)));
    work = empty;
    let texts = &views.views[..strings.len()];
    let other = || unsafe { other.as_ref().expect("the first one stopped").function::<TextFn>() };
    unsafe { run_text(function, kernel.function(), other, texts, results.as_mut_ptr(), &mut work[0]) };
    for (i, (string, copy)) in strings.iter().zip(&copies).enumerate() {
        let show = |text: &[u8]| String::from_utf8_lossy(text).to_string();
        let result = text(&results[i * width..][..width]);
        // Without that, the result can depend on what's around the bytes.
        let same = unsafe { result.bytes() } == copy || !matters(string);
        assert!(same, "{function:?} of {:?} is {:?} if interpreted", show(string), show(copy));
    }
    all.push(("compiled", results.clone()));
    // What's interpreted was compared with that already.
    all.drain(..if function.ty().is_text() { all.len() - 1 } else { 0 });
    all.iter().for_each(|(how, results)| check_results(function, strings, results, how, &matters));
    // The other kernel has to work for all strings.
    if function.generate_other().is_some() {
        work = empty;
        assert_eq!(unsafe { other()(texts.as_ptr(), texts.len(), results.as_mut_ptr(), &mut work[0]) }, 0);
        check_results(function, strings, &results, "with the other kernel", &matters);
    }
}

pub fn check_results(function: &TextFunction, strings: &[Vec<u8>], results: &[u8], how: &str, matters: &impl Fn(&[u8]) -> bool) {
    let width = function.stored().width();
    for (text, result) in strings.iter().zip(results.chunks(width)).filter(|(text, _)| matters(text)) {
        if function.ty().is_text() {
            let expected = function.apply_text(text);
            let result = self::text(result);
            let is_same = result.len() == expected.len() && unsafe { result.bytes() } == expected;
            let show = |text: &[u8]| String::from_utf8_lossy(text).to_string();
            let actual = || format!("{} bytes with {:?}", result.len(), result);
            assert!(is_same, "{function:?} of {:?} should be {:?}, but it's {}, {how}", show(text), show(&expected), actual());
            // Short ones have zeros after them.
            assert!(result.has_address() || result == Bytes::new(&expected));
            continue;
        }
        let expected = function.apply(text);
        assert!(function.bounds().contains(expected as i128));
        assert_eq!(result, &expected.to_le_bytes()[..width], "{function:?} of {:?} should be {expected}, {how}", String::from_utf8_lossy(text));
    }
}

/// The values of a row for a function of several. If a null among them doesn't make the result null, `present` says which ones aren't.
#[derive(Default)]
pub struct Row {
    pub texts: Vec<Vec<u8>>,
    pub numbers: Vec<i64>,
    pub present: Vec<bool>,
}

/// What the simple version makes of a row without nulls: the bytes of a string, or of a number.
pub fn applied(function: RowFunction, row: &Row) -> Vec<u8> {
    let texts: Vec<&[u8]> = row.texts.iter().map(|text| &text[..]).collect();
    if function.ty().is_text() { function.apply_text(&texts, &row.numbers) } else { function.apply(&texts, &row.numbers).to_le_bytes()[..function.stored().width()].to_vec() }
}

/// A kernel that leaves all rows to plain Rust.
unsafe extern "C" fn none(_: *const u64, rows: usize, _: *mut u8, _: *mut TextWork) -> usize {
    rows
}

/// Runs the kernel, and the interpreter as well if `interpreted`. `expected` can return `None` if the result doesn't matter. Returns how many rows the interpreted kernel left out.
pub fn check_rows(function: RowFunction, rows: &[Row], interpreted: bool, random: &mut Random, expected: &dyn Fn(&Row) -> Option<Vec<u8>>) -> usize {
    let mut left_out = 0;
    let views = Views::new(&rows.iter().flat_map(|row| row.texts.clone()).collect::<Vec<_>>(), random);
    let mut values: Vec<u64> = vec![];
    let mut texts = views.all().iter();
    for row in rows {
        let is_there = |value: usize| row.present.is_empty() || row.present[value];
        for (number, text) in texts.by_ref().take(row.texts.len()).enumerate() {
            values.extend(if is_there(number) { [text.first, text.rest] } else { [0; 2] });
        }
        values.extend(row.numbers.iter().enumerate().map(|(number, value)| if is_there(row.texts.len() + number) { *value as u64 } else { 0 }));
        values.extend(row.present.iter().map(|is_there| *is_there as u64));
    }
    assert_eq!(values.len(), rows.len() * function.width());
    let size = function.work_size(&values);
    values.extend([(); TEXT_SLACK / 8].map(|()| random.next()));
    let code = function.generate();
    let width = function.stored().width();
    for interpreted in [false, true].into_iter().filter(|other| interpreted || !other) {
        let (mut results, mut memory, mut stack) = (vec![0x55u8; rows.len() * width], vec![0xa5u8; size.strings], vec![0xa5u8; size.stack]);
        let mut work = [TextWork { strings: memory.as_mut_ptr(), stack: stack.as_mut_ptr(), bitmap: null_mut() }];
        if interpreted {
            let place = work.as_ptr_range();
            let numbers = values.as_ptr_range();
            let ranges = [views.ranges(), function.memory(), vec![range(&results), range(&memory), range(&stack), place.start as usize..place.end as usize, numbers.start as usize..numbers.end as usize]].concat();
            let mut left = rows.len();
            while left > 0 {
                let start = rows.len() - left;
                let arguments = [values[start * function.width()..].as_ptr() as u64, left as u64, results[start * width..].as_mut_ptr() as u64, work.as_ptr() as u64];
                left = unsafe { code.interpret(&arguments, &ranges) as usize };
                if left > 0 {
                    let start = rows.len() - left;
                    unsafe { run_rows(function, none, &values[start * function.width()..], 1, results[start * width..].as_mut_ptr(), &mut work[0]) };
                    (left, left_out) = (left - 1, left_out + 1);
                }
            }
        } else {
            let kernel = Kernel::new(&code.allocate(Pool::ALL));
            unsafe { run_rows(function, kernel.function(), &values, rows.len(), results.as_mut_ptr(), &mut work[0]) };
        }
        for (row, result) in rows.iter().zip(results.chunks(width)) {
            let Some(expected) = expected(row) else { continue };
            let is_right = if function.ty().is_text() {
                let result = text(result);
                unsafe { result.bytes() == expected && (result.has_address() || result == Bytes::new(&expected)) }
            } else {
                result == expected
            };
            let texts: Vec<_> = row.texts.iter().map(|text| String::from_utf8_lossy(text)).collect();
            let show = |bytes: &[u8]| if function.ty().is_text() { String::from_utf8_lossy(bytes).to_string() } else { format!("{bytes:?}") };
            let found = || if function.ty().is_text() { unsafe { text(result).bytes().to_vec() } } else { result.to_vec() };
            assert!(is_right, "{function:?} of {texts:?} and {:?}, {:?} is\n{} instead of\n{}, interpreted: {interpreted}", row.numbers, row.present, show(&found()), show(&expected));
        }
    }
    left_out
}

/// Only interprets the kernel, which finds out if it reads or writes anything else. Rows that it can't do are left out.
pub fn interpret_rows(function: RowFunction, rows: &[Row], random: &mut Random) {
    let views = Views::new(&rows.iter().flat_map(|row| row.texts.clone()).collect::<Vec<_>>(), random);
    let mut values: Vec<u64> = views.all()[..rows.len() * function.texts()].iter().flat_map(|text| [text.first, text.rest]).collect();
    let size = function.work_size(&values);
    values.extend([(); TEXT_SLACK / 8].map(|()| random.next()));
    let (code, width) = (function.generate(), function.stored().width());
    let (mut results, mut memory, mut stack) = (vec![0u8; rows.len() * width], vec![0xa5u8; size.strings], vec![0xa5u8; size.stack]);
    let work = [TextWork { strings: memory.as_mut_ptr(), stack: stack.as_mut_ptr(), bitmap: null_mut() }];
    let (place, numbers) = (work.as_ptr_range(), values.as_ptr_range());
    let ranges = [views.ranges(), function.memory(), vec![range(&results), range(&memory), range(&stack), place.start as usize..place.end as usize, numbers.start as usize..numbers.end as usize]].concat();
    let mut start = 0;
    while start < rows.len() {
        let arguments = [values[start * function.width()..].as_ptr() as u64, (rows.len() - start) as u64, results[start * width..].as_mut_ptr() as u64, work.as_ptr() as u64];
        start = rows.len() - unsafe { code.interpret(&arguments, &ranges) as usize } + 1;
    }
}
