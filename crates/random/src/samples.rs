//! Bytes that compress in different ways.

use crate::{Random, next as next_random};

/// So many bytes, which are mostly numbers.
pub fn numbers(len: usize) -> Vec<Vec<u8>> {
    let mut state = Random(1);
    let mut of_numbers = |next: &mut dyn FnMut(u64, u64) -> u64| -> Vec<u8> {
        (0..len as u64 / 8 + 1).flat_map(|i| next(i, state.below(1 << 31) as u64).to_le_bytes()).take(len).collect()
    };
    let mut same_for = 0;
    let mut last = 0;
    vec![
        of_numbers(&mut |_, _| 0),
        // Doesn't compress at all.
        of_numbers(&mut |_, r| r << 33 ^ r << 11 ^ r),
        of_numbers(&mut |_, r| r % 10_000_000),
        of_numbers(&mut |i, r| i * 3 + r % 3),
        // Repeated for up to 40 rows.
        of_numbers(&mut |_, r| {
            if same_for == 0 {
                (same_for, last) = (r % 40, r);
            }
            same_for = same_for.saturating_sub(1);
            last
        }),
        // Compresses well, apart from some long stretches.
        of_numbers(&mut |i, r| if i / 1000 % 7 == 0 { r << 33 ^ r << 11 ^ r } else { i / 5 }),
        (0..).flat_map(|i: u64| format!("https://example.com/{}/page?id={}", i * i % 91, i * 7919 % 1009).into_bytes()).take(len).collect(),
    ]
}

/// Bytes of all kinds: few or many different ones, with copies near and far away, and lines of a file.
pub fn bytes() -> Vec<Vec<u8>> {
    let mut state = 5;
    let mut next = |below: usize| (next_random(&mut state) % below.max(1) as u64) as usize;
    let mut all: Vec<Vec<u8>> = vec![vec![], vec![7], vec![7; 2], vec![7; 100_000], (0..=255).collect(), (0..=255).cycle().take(100_000).collect(), b"abc".to_vec()];
    for round in 0..400 {
        let size = next([20, 300, 5000, 200_000][round % 4]);
        let (different, skew, longest) = (1 + next(256), next(8), [10, 100, 5000][next(3)]);
        let mut bytes: Vec<u8> = vec![];
        while bytes.len() < size {
            let len = 1 + next(longest);
            match next(4) {
                0 | 1 if !bytes.is_empty() => {
                    let start = if next(2) == 0 { next(bytes.len()) } else { bytes.len() - 1 - next(bytes.len().min(100)) };
                    (start..start + len).for_each(|at| bytes.push(bytes[at]));
                }
                // Some are much more frequent than others.
                _ => bytes.extend((0..len).map(|_| (next(different) >> next(skew + 1)) as u8)),
            }
        }
        all.push(bytes);
    }
    for rows in [50, 3000, 60_000] {
        all.push((0..rows).flat_map(|row| format!("{row},{},2024-01-{:02},{}.{:02},some text {}\n", next(1000), 1 + next(28), next(10_000), next(100), next(50)).into_bytes()).collect());
    }
    // Copies from further away than the window of zstd, and more than one block that can't be compressed.
    let noise: Vec<u8> = (0..300_000).map(|_| next(256) as u8).collect();
    all.push([&noise[..], &vec![0; 3 << 20], &noise, b"the end"].concat());
    all
}

/// Strings that often only differ in a single place. Some are the same as an earlier one.
pub fn strings(random: &mut Random) -> Vec<Vec<u8>> {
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
