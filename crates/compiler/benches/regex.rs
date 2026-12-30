//! Runs the kernel for a regular expression on one core, to compare it with RE2. `scripts/regex/compare.py` does that.
//!
//! ```sh
//! cargo bench -p compiler --bench regex -- <function> <pattern> <replacement> <file with a string in each line>
//! ```
//!
//! Prints how many nanoseconds a string takes in the best of several rounds, a number that depends on all results, and
//! whether there's a bitmap.

use backend::{Kernel, Pool};
use compiler::{Bytes, Regex, TEXT_SLACK, TextFn, TextFunction, TextWork, WorkSize, run_text};
use std::{sync::LazyLock, time::Instant};

/// As many as in the engine's batches.
const BATCH: usize = 2048;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).filter(|arg| arg != "--bench").collect();
    let [function, pattern, with, file] = &args[..] else { panic!("needs a function, a pattern, a replacement, and a file") };
    let mut bytes = std::fs::read(file).unwrap();
    let len = bytes.len();
    bytes.resize(len + TEXT_SLACK, 0);
    let mut texts: Vec<Bytes> = bytes[..len].split_inclusive(|byte| *byte == b'\n').map(|line| Bytes::new(&line[..line.len() - 1])).collect();
    let count = texts.len();
    texts.resize(count + TEXT_SLACK / size_of::<Bytes>(), Bytes::default());

    let regex = match &function[..] {
        "matches" => Regex::matches(pattern, ""),
        "extract" => Regex::extract(pattern, pattern.replace("\\(", "").replace("(?", "").contains('(') as usize, ""),
        "replace" => Regex::replace(pattern, with, ""),
        "replace_all" => Regex::replace(pattern, with, "g"),
        _ => panic!("there's no function {function}"),
    };
    let regex = regex.unwrap();
    let (has_bitmap, is_condition) = (regex.has_bitmap(), regex.is_condition());
    let function = TextFunction::Regex(regex.into());
    let kernel = Kernel::new(&function.generate().allocate(Pool::ALL));
    let kernel = unsafe { kernel.function::<TextFn>() };
    let other = LazyLock::new(|| Kernel::new(&function.generate_other().unwrap().allocate(Pool::ALL)));
    let mut memory = [vec![], vec![], vec![]];
    let mut results = vec![0u8; (BATCH + 8) * size_of::<Bytes>()];
    let (mut best, mut result) = (f64::INFINITY, 0);
    for _ in 0..9 {
        result = 0;
        let start = Instant::now();
        for batch in texts[..count].chunks(BATCH) {
            // The same as in the engine.
            let WorkSize { strings, stack, bitmap } = function.work_size(batch.iter().map(Bytes::len));
            memory.iter_mut().zip([strings, stack, bitmap]).for_each(|(memory, size): (&mut Vec<u8>, usize)| memory.reserve(size));
            let [strings, stack, bitmap] = memory.each_mut().map(|memory| memory.as_mut_ptr());
            unsafe { run_text(&function, kernel, || other.function(), batch, results.as_mut_ptr(), &mut TextWork { strings, stack, bitmap }) };
            result += if is_condition {
                results.as_chunks::<4>().0[..batch.len()].iter().map(|number| i32::from_le_bytes(*number) as usize).sum::<usize>()
            } else {
                results.as_chunks::<16>().0[..batch.len()].iter().map(|text| u32::from_le_bytes(*text.first_chunk().unwrap()) as usize).sum()
            };
        }
        best = best.min(start.elapsed().as_nanos() as f64 / count as f64);
    }
    println!("{best:.1} {result} {}", if has_bitmap { "bitmap" } else { "" });
}
