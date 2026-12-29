//! Files from the usual tools, in steps of all sizes, and broken ones.

use super::*;
use crate::{Error, broken::reading, compress::tests::samples, limit::unlimited};
use std::{fs, path::PathBuf, process::Command};

/// Decompresses a file that comes in parts of this size, with about `most` bytes for each step.
fn decompress(decompressor: &mut Decompressor, file: &[u8], part: usize, most: usize) -> Vec<u8> {
    let mut all = vec![];
    decompressor.start();
    let mut parts = file.chunks(part).peekable();
    if file.is_empty() {
        decompressor.add(&[], true);
        all.extend(decompressor.next(most));
    }
    while let Some(part) = parts.next() {
        decompressor.add(part, parts.peek().is_none());
        loop {
            let output = decompressor.next(most);
            assert!(output.len() <= most + LONGEST_STEP);
            if output.is_empty() {
                break;
            }
            all.extend(output);
        }
        decompressor.count(unlimited());
    }
    assert!(decompressor.next(most).is_empty());
    all
}

/// How much more than what it should be a step can have.
const LONGEST_STEP: usize = 512 << 10;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let folder = std::env::temp_dir().join(format!("sqlasm-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        Folder(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(&self.0);
    }
}

/// All samples, compressed in many ways by others. Returns the number of the sample and the file.
fn compressed(folder: &Folder, samples: &[Vec<u8>]) -> Vec<(usize, String, Vec<u8>)> {
    let path = |number: usize| folder.0.join(format!("{number}"));
    samples.iter().enumerate().for_each(|(number, sample)| fs::write(path(number), sample).unwrap());
    // Python knows all strategies of zlib: blocks without codes, with the usual codes, and with their own.
    let script = r#"
import sys, zlib, gzip, os
folder = sys.argv[1]
for number in range(int(sys.argv[2])):
    data = open(f"{folder}/{number}", "rb").read()
    ways = [(0, 0), (1, 0), (6, 0), (9, 0), (6, 1), (6, 2), (6, 3), (6, 4)]
    level, strategy = ways[number % len(ways)]
    for name, level, strategy in [("usual", 6, 0), ("other", level, strategy)]:
        c = zlib.compressobj(level, zlib.DEFLATED, 31, 9, strategy)
        half = len(data) // 2
        # A flush in the middle adds an empty block.
        out = c.compress(data[:half]) + (c.flush(zlib.Z_FULL_FLUSH) if number % 3 == 0 else b"") + c.compress(data[half:]) + c.flush()
        open(f"{folder}/{number}.{name}.gz", "wb").write(out)
    with open(f"{folder}/{number}.names.gz", "wb") as f:
        with gzip.GzipFile("a name", "wb", fileobj=f) as g: g.write(data[:half])
        with gzip.GzipFile("another name", "wb", fileobj=f) as g: g.write(data[half:])
        f.write(b"\0" * (number % 5 * 100))
"#;
    let run = |command: &mut Command| assert!(command.status().unwrap().success());
    run(Command::new("python3").args(["-c", script]).arg(&folder.0).arg(samples.len().to_string()));
    let mut files = vec![];
    for number in 0..samples.len() {
        let name = |ending: &str| folder.0.join(format!("{number}.{ending}"));
        let level = ["-1", "-3", "-7", "-19", "--fast=5"][number % 5];
        run(Command::new("zstd").args(["-q", level, if number % 2 == 0 { "--check" } else { "--no-check" }, "-o"]).arg(name("one.zst")).arg(path(number)));
        run(Command::new("sh").args(["-c", "zstd -q -c < \"$0\" > \"$1\""]).arg(path(number)).arg(name("stream.zst")));
        run(Command::new("pzstd").args(["-q", "-p", "3", "-1", "-o"]).arg(name("many.zst")).arg(path(number)));
        for ending in ["usual.gz", "other.gz", "names.gz", "one.zst", "stream.zst", "many.zst"] {
            files.push((number, format!("{number}.{ending} with {level}"), fs::read(name(ending)).unwrap()));
        }
    }
    files
}

#[test]
fn files_of_other_tools() {
    let folder = Folder::new("decompress");
    let samples: Vec<Vec<u8>> = samples().into_iter().rev().take(150).collect();
    // The same one for all files.
    let mut decompressor = Decompressor::default();
    for (round, (number, name, file)) in compressed(&folder, &samples).into_iter().enumerate() {
        let sample = &samples[number];
        for (part, most) in [(usize::MAX, 1 << 20), (1000, 1 << 20), (60_000, 5000), (1 + round % 100, 100), (1 << 20, 1)] {
            if file.len() / part > 20_000 || sample.len() / most > 20_000 {
                continue;
            }
            assert!(decompress(&mut decompressor, &file, part.min(file.len().max(1)), most) == *sample, "{name}, in parts of {part} bytes, for {most}");
        }
        // Without compression, it's the file itself.
        assert!(decompress(&mut decompressor, &[&[7], &file[..]].concat(), 777, 1000)[1..] == file);
    }
}

/// The frames of a file with several of them, and what each of them has.
#[test]
fn single_frames() {
    let mut random = 7;
    let mut next = |below: u64| (random::next(&mut random) % below) as usize;
    let samples: Vec<Vec<u8>> = samples().into_iter().filter(|sample| sample.len() < 300_000).collect();
    for all in samples.chunks(7) {
        let (mut file, mut starts) = (vec![], vec![]);
        for sample in all {
            if next(3) == 0 {
                file.extend([0x5a, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3]);
                starts.push(file.len() as u64);
            }
            crate::compress::zstd::compress(sample, &mut file);
            starts.push(file.len() as u64);
        }
        let step = 1 + next(5000);
        let (mut frames, mut found, mut start, mut there) = (Frames::default(), vec![], 0, 0);
        while start < file.len() as u64 {
            match frames.next_end(&file[start as usize..there], start, start + 1) {
                Some(end) => {
                    found.push(end);
                    start = end;
                    there = there.max(end as usize);
                }
                None => there = file.len().min(there + step),
            }
        }
        assert_eq!(found, starts);
        let mut decompressor = Decompressor::default();
        let ends = [0].into_iter().chain(starts.iter().copied()).zip(&starts);
        let parts: Vec<Vec<u8>> = ends.map(|(start, end)| decompress(&mut decompressor, &file[start as usize..*end as usize], usize::MAX, 1 << 20)).collect();
        assert!(parts.concat() == all.concat());
    }
}

/// They have to end with an error, or return anything.
#[test]
fn broken_files() {
    let folder = Folder::new("decompress-broken");
    let samples: Vec<Vec<u8>> = samples().into_iter().filter(|sample| sample.len() < 30_000).take(60).collect();
    let mut state = 11;
    let mut next = |below: usize| (random::next(&mut state) % below.max(1) as u64) as usize;
    let mut decompressor = Decompressor::default();
    let (mut errors, mut same) = (0, 0);
    for (number, name, file) in compressed(&folder, &samples) {
        let mut run = |file: &[u8], part: usize, most: usize| match reading(|| name.clone(), || Ok(decompress(&mut decompressor, file, part, most))) {
            Ok(output) => Some(output),
            Err(Error::File(_)) => None,
            Err(error) => panic!("{name}: {error}"),
        };
        for _ in 0..30 {
            let mut broken = file.clone();
            for _ in 0..1 + next(3) {
                let at = next(broken.len());
                match next(4) {
                    0 => broken.truncate(at),
                    1 => broken[at..].iter_mut().take(8).for_each(|byte| *byte = 255),
                    2 => broken[at] = next(256) as u8,
                    _ => broken[at] ^= 1 << next(8),
                }
                if broken.is_empty() {
                    break;
                }
            }
            match run(&broken, 1 + next(5000), [100, 1 << 20][next(2)]) {
                Some(output) => same += (output == samples[number]) as usize,
                None => errors += 1,
            }
        }
        // Every end that's too early is noticed.
        let end = next(file.len());
        if end >= 4 && !name.contains("many") && !name.contains("names") {
            assert!(run(&file[..end], 1000, 1000).is_none(), "{name}, up to {end} of {}", file.len());
        }
    }
    assert!(errors > 1000, "{errors} errors, {same} the same");
}
