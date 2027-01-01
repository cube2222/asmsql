//! Files from the usual tools, in steps of all sizes, and broken ones.

use super::{apart::{Checker, Decoder, Group, Joiner, Prepared, Splitter}, *};
use crate::compress::{deflate::{self, Checksum}, zstd};
use extension::{Error, ReadMemory, Unlimited, reading};
use random::{Folder, guard::{Side, protect_here}, samples::bytes as samples};
use std::{fs, process::Command};

/// Decompresses a file that comes in parts of this size, with about `most` bytes for each step.
fn decompress(decompressor: &mut Decompressor, file: &[u8], part: usize, most: usize) -> Vec<u8> {
    let (mut all, memory) = (vec![], ReadMemory::new(&Unlimited));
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
        decompressor.count(&memory);
    }
    assert!(decompressor.next(most).is_empty());
    all
}

/// The same in separate steps, where groups are only put together once there are this many of them.
fn in_groups(file: &[u8], part: usize, at_once: usize) -> Vec<u8> {
    let (mut splitter, mut joiner, mut checker, mut decoder) = (Splitter::default(), Joiner::default(), Checker::default(), Decoder::new());
    let (mut all, mut waiting) = (vec![], vec![]);
    let mut parts = file.chunks(part).peekable();
    // The first steps can also be the usual ones.
    if at_once.is_multiple_of(2) {
        let mut decompressor = Decompressor::default();
        decompressor.start();
        while let Some(part) = parts.next() {
            decompressor.add(part, parts.peek().is_none());
            all.extend(decompressor.next(300_000));
            if let Some(apart) = decompressor.take_apart() {
                (splitter, joiner, checker) = apart;
                break;
            }
            while let output @ [_, ..] = decompressor.next(300_000) {
                all.extend(output);
            }
        }
    }
    let mut join = |waiting: &mut Vec<Group>| {
        // From back to front, because their order doesn't matter.
        let mut prepared: Vec<Prepared> = waiting.iter().map(|_| Prepared::default()).collect();
        waiting.iter().zip(&mut prepared).rev().for_each(|(group, prepared)| group.prepare(&mut decoder, prepared));
        for (group, prepared) in waiting.drain(..).zip(prepared) {
            let output = joiner.add(&group, &prepared);
            checker.add(&group, output);
            all.extend_from_slice(output);
        }
    };
    loop {
        while let Some(group) = splitter.next() {
            waiting.push(group);
            if waiting.len() == at_once {
                join(&mut waiting);
            }
        }
        let Some(part) = parts.next() else { break };
        splitter.add(part, parts.peek().is_none());
    }
    join(&mut waiting);
    all
}

/// The same with memory that can't be accessed right after the input and all other buffers, or right before them. Whoever goes too far crashes.
fn decompress_guarded(side: Side, file: &[u8], part: usize, most: usize) -> Vec<u8> {
    protect_here(side, 0xa5, || decompress(&mut Decompressor::default(), file, part, most))
}

/// How much more than what it should be a step can have.
const LONGEST_STEP: usize = 512 << 10;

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
        if Kind::of(&file) == Kind::Zstd {
            for (part, at_once) in [(usize::MAX, 1), (1000, 3), (1000, 2), (1 << 20, 10)].into_iter().filter(|(part, _)| file.len() / part < 20_000) {
                assert!(in_groups(&file, part, at_once) == *sample, "{name}, in parts of {part} bytes, with {at_once} groups at once");
            }
        }
        // Without compression, it's the file itself.
        assert!(decompress(&mut decompressor, &[&[7], &file[..]].concat(), 777, 1000)[1..] == file);
    }
}

/// How much of a file was used says how much comes out of the rest of it, and files are split according to that.
#[test]
fn what_is_left() {
    let rows: Vec<u8> = (0..60_000).flat_map(|row| format!("{row},{},some text,{}\n", row * 7919 % 10_007, row % 13).into_bytes()).collect();
    let mut zstd = vec![];
    zstd::compress(&rows, &mut zstd);
    for (name, file) in [("gzip", deflate::file(&rows)), ("zstd", zstd)] {
        let mut decompressor = Decompressor::default();
        decompressor.start();
        decompressor.add(&file, true);
        let mut done = 0;
        while let len @ 1.. = decompressor.next(20_000).len() {
            done += len;
            let (used, done) = (1.0 - decompressor.left() as f64 / file.len() as f64, done as f64 / rows.len() as f64);
            // zstd uses a whole block at once.
            assert!((used - done).abs() < 0.15, "{name}: {used} of the file for {done} of the output");
        }
        assert_eq!((done, decompressor.left()), (rows.len(), 0));
    }
}

/// Writes a file with gzip bit by bit.
struct Writer {
    file: Vec<u8>,
    bits: u64,
    count: u32,
}

impl Writer {
    fn new() -> Writer {
        Writer { file: vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255], bits: 0, count: 0 }
    }

    fn number(&mut self, value: usize, len: u32) {
        self.bits |= (value as u64) << self.count;
        self.count += len;
        while self.count >= 8 {
            self.file.push(self.bits as u8);
            self.bits >>= 8;
            self.count -= 8;
        }
    }

    /// The highest bit of a code comes first. For all other numbers, it's the other way around.
    fn code(&mut self, (value, len): (usize, u32)) {
        self.number(((value as u64).reverse_bits() >> (64 - len)) as usize, len);
    }

    fn end(mut self, output: &[u8]) -> Vec<u8> {
        self.number(0, 7);
        let Checksum { value, size } = Checksum::of(output);
        self.file.extend([value.to_le_bytes(), (size as u32).to_le_bytes()].concat());
        self.file
    }
}

/// A single block with the usual codes, of literals and copies that are made up. Also returns what it stands for.
fn one_block(random: &mut u64, len: usize, most_literals: usize, farthest: usize) -> (Vec<u8>, Vec<u8>) {
    let mut next = |below: usize| (random::next(random) % below as u64) as usize;
    let mut to = Writer::new();
    to.number(1, 1);
    to.number(1, 2);
    let mut output: Vec<u8> = vec![];
    while output.len() < len {
        for _ in 0..1 + next(most_literals) {
            let byte = [b'0' + next(10) as u8, next(256) as u8][(next(20) == 0) as usize];
            to.code(if byte < 144 { (0x30 + byte as usize, 8) } else { (0x190 + byte as usize - 144, 9) });
            output.push(byte);
        }
        // 3 to 10 bytes have codes without additional bits. The code of a distance is twice the number of its bits after the first one, and whether the second one is set.
        let (length, distance) = (3 + next(8), 1 + next(output.len().min(farthest)));
        to.code((length - 2, 7));
        if distance <= 4 {
            to.code((distance - 1, 5));
        } else {
            let more = (distance - 1).ilog2() - 1;
            to.code((2 * more as usize + 2 + ((distance - 1) >> more & 1), 5));
            to.number((distance - 1) & ((1 << more) - 1), more);
        }
        (0..length).for_each(|_| output.push(output[output.len() - distance]));
    }
    to.code((0, 7));
    (to.end(&output), output)
}

/// The codes for symbols with these lengths, as everybody assigns them.
fn codes(lengths: &[u32]) -> Vec<(usize, u32)> {
    let mut code = 0;
    let mut codes = vec![(0, 0); lengths.len()];
    for len in 1..=15 {
        for symbol in (0..lengths.len()).filter(|symbol| lengths[*symbol] == len) {
            codes[symbol] = (code, len);
            code += 1;
        }
        code <<= 1;
    }
    codes
}

/// One block with letters of one bit, and then the same copy again and again, with 48 bits. These bits are special: whoever starts in the middle of them gets to a letter or a much shorter
/// copy, and nearly always goes on with 8 tokens for each 48 bits, without ever getting to where the long ones start. Also returns what it stands for, and how many bytes there are up to the
/// last copy. After that come more letters.
fn uneven_block(before: usize, copies: usize, after: usize) -> (Vec<u8>, Vec<u8>, usize) {
    // Each code is some ones and a zero, apart from the last one. A search has found which symbols need which of them.
    let mut symbols = [0; 286];
    (1..=14).zip(b'a'..).for_each(|(len, letter)| symbols[letter as usize] = len);
    (symbols[b'm' as usize], symbols[256], symbols[284], symbols[285]) = (0, 13, 15, 15);
    let mut distances = [0; 30];
    (1..=14).zip([3, 17, 23, 11, 22, 16, 19, 8, 7, 18, 13, 5, 14, 15]).for_each(|(len, symbol)| distances[symbol as usize] = len);
    (distances[28], distances[29]) = (15, 15);
    let of_lengths: Vec<u32> = (0..19).map(|number| if number < 13 { 4 } else { 5 }).collect();
    let mut to = Writer::new();
    to.number(1, 1);
    to.number(2, 2);
    to.number(286 - 257, 5);
    to.number(30 - 1, 5);
    to.number(19 - 4, 4);
    [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15].iter().for_each(|number| to.number(of_lengths[*number] as usize, 3));
    let of_lengths = codes(&of_lengths);
    symbols.iter().chain(&distances).for_each(|len| to.code(of_lengths[*len as usize]));
    let (symbols, distances) = (codes(&symbols), codes(&distances));
    let mut output = vec![b'a'; before];
    (0..before).for_each(|_| to.code(symbols[b'a' as usize]));
    for _ in 0..copies {
        to.code(symbols[284]);
        to.number(16, 5);
        to.code(distances[28]);
        to.number(4384, 13);
        (0..227 + 16).for_each(|_| output.push(output[output.len() - (16_385 + 4384)]));
    }
    let there = to.file.len();
    (0..after).for_each(|_| to.code(symbols[b'a' as usize]));
    output.resize(output.len() + after, b'a');
    to.code(symbols[256]);
    (to.end(&output), output, there)
}

/// All parts of a round decode the same number of tokens. If one of them has longer ones than all others, it's at the end of the input long before them.
#[test]
fn parts_that_overtake_others() {
    // The first letters are one round, and the copies start in one of the parts of the next one. That part only has long tokens if it starts exactly at one of them.
    for (part, letters) in (0..4).flat_map(|part| [32_000, 64_000].map(|letters| (part, letters))) {
        let size = letters / 6;
        for offset in 0..48 {
            // At the end of the file, or only of what's there of it so far.
            for after in [1, 50_000] {
                let (file, expected, there) = uneven_block(letters + part * size + offset, (5 - part) * size / 48, after);
                let step = if after == 1 { file.len() } else { there };
                assert!(decompress_guarded(Side::After, &file, step, 1 << 20) == expected, "part {part}, after {letters} letters and {offset}");
            }
        }
    }
}

#[test]
fn one_huge_block() {
    let mut random = 17;
    let mut decompressor = Decompressor::default();
    for (len, most_literals, farthest) in [(100, 5, 100), (4000, 30, 5000), (3_000_000, 3, WINDOW), (3_000_000, 1, 8), (3_000_000, 200, WINDOW), (300_000, 20_000, 300)] {
        let (file, expected) = one_block(&mut random, len, most_literals, farthest);
        for part in [file.len(), 100_000, 777] {
            assert!(decompress(&mut decompressor, &file, part, 1 << 20) == expected, "{len} bytes, at most {most_literals} literals and {farthest} bytes back, in parts of {part}");
        }
    }
}

/// The usual codes also have some that don't stand for anything.
#[test]
fn codes_without_a_meaning() {
    let file = |symbol: usize, distance: usize| {
        let mut to = Writer::new();
        to.number(1, 1);
        to.number(1, 2);
        b"abc".iter().for_each(|byte| to.code((0x30 + *byte as usize, 8)));
        // Lengths from 256 to 279 have 7 bits, and the others 8.
        to.code(if symbol < 280 { (symbol - 256, 7) } else { (0xc0 + symbol - 280, 8) });
        if symbol > 256 {
            to.code((distance, 5));
            to.code((0, 7));
        }
        to.end(if symbol == 256 { b"abc" } else { b"abcabc" })
    };
    let run = |file: Vec<u8>| reading(|| "x".into(), || Ok(decompress(&mut Decompressor::default(), &file, 1000, 1000))).map_err(|error| error.to_string());
    assert_eq!(run(file(256, 0)), Ok(b"abc".to_vec()));
    // 3 bytes from 3 bytes before.
    assert_eq!(run(file(257, 2)), Ok(b"abcabc".to_vec()));
    for (symbol, distance) in [(286, 2), (287, 2), (257, 30), (257, 31)] {
        assert_eq!(run(file(symbol, distance)), Err("x: the data in gzip is broken".into()), "{symbol} with {distance}");
    }
    // If one of these was the end, the file would be fine.
    for symbol in [286, 287] {
        let mut to = Writer::new();
        to.number(1, 1);
        to.number(1, 2);
        to.code((0xc0 + symbol - 280, 8));
        assert_eq!(run(to.end(b"")), Err("x: the data in gzip is broken".into()), "{symbol}");
    }
}

/// Data that's not like what people store in tables, compressed in unusual ways.
#[test]
fn unusual_files() {
    let folder = Folder::new("decompress-unusual");
    let script = r#"
import sys, zlib, base64, random
random.seed(5)
folder = sys.argv[1]
noise = random.randbytes(500_000)
lines = b"".join(b"%d,%d.%02d,some text,%d\n" % (i, random.randrange(1000), random.randrange(100), random.randrange(30)) for i in range(30_000))
near = b"".join(random.choice([b"a", b"b,", b"xyz", b"1234567"]) * random.randrange(1, 60) for i in range(10_000))
datas = {"noise": noise, "letters": base64.b64encode(noise), "digits": noise.hex().encode(), "zeros": bytes(5_000_000), "same line": b"0123456789,abc\n" * 50_000, "lines": lines, "near": near}
for name, data in datas.items():
    open(f"{folder}/{name}", "wb").write(data)
    # The strategies are the usual one, only codes, only repeated bytes, and the usual codes. With little memory, blocks are tiny.
    for way, (level, memory, strategy, flushes) in enumerate([(6, 9, 0, 0), (1, 1, 0, 0), (9, 5, 2, 0), (6, 9, 3, 0), (6, 9, 4, 0), (6, 8, 0, 100), (0, 9, 0, 0)]):
        c = zlib.compressobj(level, zlib.DEFLATED, 31, memory, strategy)
        step = len(data) // flushes if flushes else len(data)
        out = [c.compress(data[at:at + step]) + (c.flush(zlib.Z_SYNC_FLUSH) if flushes else b"") for at in range(0, len(data), step)]
        # Blocks with a few bytes.
        if flushes:
            out += [c.compress(data[at:at + 9]) + c.flush(zlib.Z_SYNC_FLUSH) for at in range(0, 20_000, 9)]
        open(f"{folder}/{name}.{way}.gz", "wb").write(b"".join(out) + c.flush())
"#;
    assert!(Command::new("python3").args(["-c", script]).arg(&folder.0).status().unwrap().success());
    let mut decompressor = Decompressor::default();
    let mut count = 0;
    for file in fs::read_dir(&folder.0).unwrap().map(|file| file.unwrap().path()).filter(|path| path.extension().is_some()) {
        let expected = fs::read(folder.0.join(file.file_name().unwrap().to_str().unwrap().split('.').next().unwrap())).unwrap();
        let compressed = fs::read(&file).unwrap();
        for (part, most) in [(compressed.len(), 1 << 20), (30_000, 100_000), (1 << 20, 3000)] {
            let output = decompress(&mut decompressor, &compressed, part, most);
            for side in [Side::After, Side::Before] {
                assert!(decompress_guarded(side, &compressed, part, most) == output, "{file:?}");
            }
            // With flushes, the first bytes come once more.
            assert!(output[..expected.len()] == expected && output[expected.len()..].iter().zip(expected.iter()).all(|(a, b)| a == b), "{file:?} in parts of {part}");
        }
        count += 1;
    }
    assert_eq!(count, 7 * 7);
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
            zstd::compress(sample, &mut file);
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
        let mut round = 0;
        let mut run = |file: &[u8], part: usize, most: usize| match reading(|| name.clone(), || {
            round += 1;
            // Whoever reads or writes outside of a buffer crashes in two of three rounds. In the others, the memory is used again.
            Ok(match round % 3 {
                0 => decompress(&mut decompressor, file, part, most),
                1 => decompress_guarded(Side::After, file, part, most),
                _ => decompress_guarded(Side::Before, file, part, most),
            })
        }) {
            Ok(output) => Some(output),
            Err(Error::Unreadable(_)) => None,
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
            let part = 1 + next(5000);
            let output = run(&broken, part, [100, 1 << 20][next(2)]);
            if Kind::of(&broken) == Kind::Zstd {
                let side = [Side::After, Side::Before][next(2)];
                let other = reading(|| name.clone(), || Ok(protect_here(side, 0xa5, || in_groups(&broken, part, 1 + next(4))))).ok();
                assert!(other == output, "{name} in groups: {:?} instead of {:?}", other.map(|output| output.len()), output.map(|output| output.len()));
            }
            match output {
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
