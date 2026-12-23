//! Our decompressor must give the same bytes as the `snap` crate.

use poc::{parquet::ParquetFile, snappy::{self, Job}};

fn check(streams: &[&[u8]]) {
    let expected: Vec<Vec<u8>> = streams.iter().map(|s| {
        let mut out = vec![0; snappy::header(s).0];
        snappy::rust(s, &mut out);
        out
    }).collect();
    fn run<const N: usize>(streams: &[&[u8]], expected: &[Vec<u8>]) {
        let mut outs: Vec<Vec<u8>> = expected.iter().map(|e| vec![0xAA; e.len() + snappy::SLACK]).collect();
        let jobs: Vec<Job> = streams.iter().zip(&mut outs).map(|(data, out)| Job { data, out: out.as_mut_ptr() }).collect();
        snappy::interleaved::<N>(&jobs);
        for (i, (out, expected)) in outs.iter().zip(expected).enumerate() {
            assert!(out[..expected.len()] == expected[..], "stream {i}, {N} at a time");
        }
    }
    run::<1>(streams, &expected);
    run::<2>(streams, &expected);
    run::<3>(streams, &expected);
    run::<4>(streams, &expected);
}

/// Data with matches at every short distance and length, and of very different sizes.
#[test]
fn synthetic() {
    let mut state = 1u64;
    let mut random = |n: usize| { state ^= state << 13; state ^= state >> 7; state ^= state << 17; (state >> 20) as usize % n };
    let streams: Vec<Vec<u8>> = (0..400).map(|i| {
        let target = random([1, 20, 300, 5_000, 200_000][i % 5]);
        let mut data: Vec<u8> = vec![];
        while data.len() < target {
            if data.is_empty() || random(3) == 0 {
                for _ in 0..random(90) + 1 { data.push(random(256) as u8); }
            } else {
                let far = if random(2) == 0 { 40 } else { 70_000 };
                let offset = random(data.len().min(far)) + 1;
                for _ in 0..random(90) + 1 { data.push(data[data.len() - offset]); }
            }
        }
        snap::raw::Encoder::new().compress_vec(&data).unwrap()
    }).collect();
    check(&streams.iter().map(|s| &s[..]).collect::<Vec<_>>());
}

/// Elements that today's compressors never write: 4-byte offsets, and matches across 64 KB blocks.
#[test]
fn unusual_elements() {
    let mut data = vec![];
    let total = 100_000 + 40 + 64;
    let mut n = total;
    while n >= 0x80 { data.push(n as u8 | 0x80); n >>= 7; }
    data.push(n as u8);
    data.push(62 << 2); // a literal with a 3-byte length
    data.extend_from_slice(&(100_000u32 - 1).to_le_bytes()[..3]);
    data.extend((0..100_000u32).map(|i| (i * i >> 7) as u8));
    data.push(39 << 2 | 3); // copy 40 bytes from 90,000 back
    data.extend_from_slice(&90_000u32.to_le_bytes());
    data.push(63 << 2 | 2); // copy 64 bytes from 3 back
    data.extend_from_slice(&3u16.to_le_bytes());
    check(&[&data, &data]);
}

#[test]
#[should_panic]
fn rejects_offsets_before_the_start() {
    let mut data = vec![100, 3 << 2, 1, 2, 3, 4, 63 << 2 | 2, 50, 0];
    data.extend([0; 200]);
    let mut out = vec![0; 100 + snappy::SLACK];
    snappy::interleaved::<1>(&[Job { data: &data, out: out.as_mut_ptr() }]);
}

/// Needs the ClickBench partitions in local/data/hits. See the README.
#[test]
fn clickbench_pages() {
    let file = ParquetFile::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../local/data/hits/hits_50.parquet"));
    for column in ["URL", "SearchPhrase", "UserID", "EventTime", "RegionID"] {
        let pages: Vec<&[u8]> = (0..file.row_groups.len()).flat_map(|rg| file.pages(rg, file.column(column))).take(40).map(|p| p.snappy_body()).collect();
        check(&pages);
    }
}
