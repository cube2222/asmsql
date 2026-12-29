//! Compresses the bytes of files with zstd and gzip.

mod bits;
pub mod deflate;
mod fse;
mod lengths;
mod literals;
pub mod zstd;

#[cfg(test)]
pub mod tests {
    use super::{deflate::{self, Checksum}, zstd};

    /// Bytes of all kinds: few or many different ones, with copies near and far away, and lines of a file.
    pub fn samples() -> Vec<Vec<u8>> {
        let mut state = 5;
        let mut next = |below: usize| (random::next(&mut state) % below.max(1) as u64) as usize;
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

    /// A whole file with gzip.
    pub fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut all = deflate::START.to_vec();
        deflate::compress(bytes, &mut all);
        let Checksum { value, size } = Checksum::of(bytes);
        all.extend(deflate::end(value, size));
        all
    }

    #[test]
    fn zstd_comes_back() {
        for (number, sample) in samples().iter().enumerate() {
            let mut compressed = vec![1, 2, 3];
            zstd::compress(sample, &mut compressed);
            // Apart from headers, it never gets larger.
            assert!(compressed.len() <= sample.len() + 3 * (sample.len() / (128 << 10) + 1) + 20);
            let mut page = compressed[3..].to_vec();
            let len = page.len();
            page.extend([0; 64]);
            let mut out = vec![0; sample.len() + crate::zstd::SLACK];
            unsafe { crate::zstd::decompress(crate::zstd::Around { data: &page[..len], before: 0, after: 0 }, out.as_mut_ptr(), sample.len()) };
            assert!(out[..sample.len()] == sample[..], "sample {number} with {} bytes", sample.len());
        }
    }

    /// Reads bits, the lowest ones first.
    struct Bits<'a> {
        bytes: &'a [u8],
        at: usize,
    }

    impl Bits<'_> {
        fn take(&mut self, count: usize) -> usize {
            let bits = (0..count).map(|bit| (self.bytes[(self.at + bit) / 8] as usize >> ((self.at + bit) % 8) & 1) << bit).sum();
            self.at += count;
            bits
        }

        /// The symbol of the next code.
        fn symbol(&mut self, lengths: &[usize]) -> usize {
            let (mut code, mut first) = (0, 0);
            for length in 1..16 {
                code = code << 1 | self.take(1);
                first <<= 1;
                let count = lengths.iter().filter(|other| **other == length).count();
                if code < first + count {
                    return lengths.iter().enumerate().filter(|(_, other)| **other == length).nth(code - first).unwrap().0;
                }
                first += count;
            }
            panic!("no symbol has this code");
        }
    }

    /// A simple decompressor, which only knows what the format says.
    fn inflate(bytes: &[u8]) -> Vec<u8> {
        let (mut bits, mut out) = (Bits { bytes, at: 0 }, vec![]);
        loop {
            let is_last = bits.take(1) == 1;
            let (symbols, distances): (Vec<usize>, Vec<usize>) = match bits.take(2) {
                0 => {
                    let start = bits.at.div_ceil(8);
                    let len = u16::from_le_bytes([bytes[start], bytes[start + 1]]);
                    assert_eq!(u16::from_le_bytes([bytes[start + 2], bytes[start + 3]]), !len);
                    out.extend_from_slice(&bytes[start + 4..start + 4 + len as usize]);
                    bits.at = 8 * (start + 4 + len as usize);
                    if is_last { return out } else { continue }
                }
                1 => ((0..288).map(|symbol| match symbol { ..144 => 8, 144..256 => 9, 256..280 => 7, _ => 8 }).collect(), vec![5; 30]),
                _ => {
                    let [symbols, distances, codes] = [(5, 257), (5, 1), (4, 4)].map(|(count, more)| bits.take(count) + more);
                    let mut of_lengths = [0; 19];
                    [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15].iter().take(codes).for_each(|symbol| of_lengths[*symbol] = bits.take(3));
                    let mut lengths: Vec<usize> = vec![];
                    while lengths.len() < symbols + distances {
                        let (length, count) = match bits.symbol(&of_lengths) {
                            16 => (*lengths.last().unwrap(), 3 + bits.take(2)),
                            17 => (0, 3 + bits.take(3)),
                            18 => (0, 11 + bits.take(7)),
                            length => (length, 1),
                        };
                        lengths.extend(vec![length; count]);
                    }
                    assert_eq!(lengths.len(), symbols + distances);
                    // Both codes use all of their room, as some decoders want it.
                    for lengths in [&lengths[..symbols], &lengths[symbols..]] {
                        assert_eq!(lengths.iter().filter(|length| **length > 0).map(|length| 1 << (15 - length)).sum::<usize>(), 1 << 15);
                    }
                    (lengths[..symbols].to_vec(), lengths[symbols..].to_vec())
                }
            };
            loop {
                match bits.symbol(&symbols) {
                    256 => break,
                    byte @ ..256 => out.push(byte as u8),
                    code => {
                        let code = code - 257;
                        let len = match code { ..8 => code + 3, 28 => 258, _ => ((4 + code % 4) << (code / 4 - 1)) + 3 + bits.take(code / 4 - 1) };
                        let code = bits.symbol(&distances);
                        let distance = if code < 4 { code + 1 } else { ((2 + code % 2) << (code / 2 - 1)) + 1 + bits.take(code / 2 - 1) };
                        (0..len).for_each(|_| out.push(out[out.len() - distance]));
                    }
                }
            }
            if is_last {
                return out;
            }
        }
    }

    #[test]
    fn gzip_comes_back() {
        let samples: Vec<Vec<u8>> = samples().into_iter().filter(|sample| sample.len() < 50_000).collect();
        // Several parts are one stream.
        for (number, parts) in samples.chunks(3).enumerate() {
            let (mut file, mut checksum) = (deflate::START.to_vec(), Checksum::default());
            for part in parts {
                deflate::compress(part, &mut file);
                checksum = checksum.then(Checksum::of(part));
            }
            let all = parts.concat();
            assert_eq!(checksum, Checksum::of(&all));
            file.extend(deflate::end(checksum.value, checksum.size));
            assert!(inflate(&file[10..file.len() - 8]) == all, "samples from {} on", 3 * number);
        }
        assert_eq!(Checksum::of(b"123456789").value, 0xcbf4_3926);
    }
}
