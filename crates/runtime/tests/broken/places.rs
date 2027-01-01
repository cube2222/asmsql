//! Files that are broken in exactly one place, where the reader could be led outside of its memory, run forever, or need far too much of it.

use crate::{
    common::Random,
    handmade::*,
    parquet_writer::{
        BOOLEAN, BYTE_ARRAY, BYTE_STREAM_SPLIT, DELTA_BINARY_PACKED, DELTA_BYTE_ARRAY, DELTA_LENGTH_BYTE_ARRAY, DOUBLE, FIXED_LEN_BYTE_ARRAY, INT32, INT64, INT96, PLAIN, RLE, RLE_DICTIONARY, Struct, varint, zigzag,
    },
};
use ::random::zstd::{sequence, with_any_matches};

/// A number that's only where a broken file could reach it by mistake. It's another one in the second run, so everything that it leads to is
/// different then.
pub const SECRET: i64 = i64::from_le_bytes([b'^'; 8]);

#[derive(Default)]
pub struct Place {
    /// The files of the tables `t`, `t1` and so on.
    pub files: Vec<Vec<u8>>,
    /// Queries that have to work, and make sure that there's something in our memory.
    pub before: Vec<String>,
    pub queries: Vec<String>,
    /// Whether files are mapped from a directory, and not read into buffers.
    pub is_mapped: bool,
}

/// What should happen.
#[derive(Clone, Copy, PartialEq)]
pub enum Expected {
    /// The query can return anything or fail.
    Safe,
    /// Everything that reads its columns has to fail.
    Error,
    /// The file is valid.
    Works,
}
use Expected::*;

/// All places, by their names.
pub const PLACES: &[(&str, Expected, fn() -> Place)] = &[
    // Writes outside of a buffer.
    ("snappy with more output than the header says", Error, || of(vec![Chunk { codec: SNAPPY, ..chunk(INT64, vec![too_long().claiming(800)]) }], 100)),
    ("text in snappy with more output than the header says", Error, || {
        let page = data_page(1, PLAIN, snappy(1 << 20, literals(&vec![b'a'; 1 << 20]))).claiming(100);
        of(vec![Chunk { codec: SNAPPY, ..chunk(BYTE_ARRAY, vec![page]) }], 1)
    }),
    ("negative size with snappy", Error, || of(vec![Chunk { codec: SNAPPY, ..chunk(INT64, vec![too_long().claiming(1000 - ROOM)]) }], 100)),
    ("negative size with zstd", Error, || {
        // The same byte many times.
        let page = data_page(100, PLAIN, zstd(&[(1, 100_000, vec![7])])).claiming(1000 - ROOM);
        of(vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![page]) }], 100)
    }),
    ("levels that are longer than the page", Error, || {
        let levels = [varint(100 << 1), vec![1], vec![0; 50_000]].concat();
        let len = levels.len() as i64;
        let page = data_page_v2(100, PLAIN, levels, snappy(100_000, literals(&vec![0; 100_000]))).claiming(len + 1000 - ROOM);
        of(vec![Chunk { codec: SNAPPY, optional: true, ..chunk(INT64, vec![page]) }], 100)
    }),
    ("shared lengths of more than 4 GB", Error, || {
        // Each of them is fine, but the sum doesn't fit in 32 bits.
        let len = (1 << 32) / 2047 + 1;
        let (shared, lengths) = ([vec![0], vec![len; 2047]].concat(), [vec![len], vec![0; 2047]].concat());
        of(vec![chunk(BYTE_ARRAY, vec![data_page(2048, DELTA_BYTE_ARRAY, [delta(&shared), delta(&lengths), vec![b'a'; len as usize]].concat())])], 2048)
    }),
    ("four zstd streams for one literal", Error, || {
        let (text, page) = coded_literals(100_000);
        let mut blocks = blocks(&page);
        // The same codes as before, four streams, one literal, 10 bytes, the lengths of three streams, a byte for each, and no sequences.
        let header = 3_u32 | 1 << 2 | 1 << 4 | 10 << 14;
        blocks.push((COMPRESSED, 14, [&header.to_le_bytes()[..3], &[1, 0, 1, 0, 1, 0, 1, 1, 1, 1, 0]].concat()));
        of(vec![Chunk { codec: ZSTD, ..chunk(BYTE_ARRAY, vec![data_page(1, PLAIN, zstd(&blocks)).claiming(text.len() as i64 + 1)]) }], 1)
    }),
    ("true and false that are 200 in a run", Safe, || {
        let runs = [varint(3000 << 1), vec![200]].concat();
        booleans(data_page(3000, RLE, [&(runs.len() as u32).to_le_bytes()[..], &runs].concat()))
    }),
    ("true and false as differences", Error, || booleans(data_page(3000, DELTA_BINARY_PACKED, delta(&[-1_000_000; 3000])))),
    ("dictionary with 2^61 values", Error, || {
        let pages = vec![dictionary((1 << 61) + 1000, numbers(0..1000)), data_page(8, RLE_DICTIONARY, codes(&[1; 8], 10))];
        of(vec![Chunk { type_len: 8, meaning: Some(5), digits: (18, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, pages) }], 8)
    }),
    ("codes for numbers with too many bits", Error, || {
        too_many_bits(33, INT64, |width| vec![dictionary(4, numbers([1 << 45, 1, 2, 3])), data_page(16, RLE_DICTIONARY, [vec![width], varint(2 << 1 | 1), vec![0; 2 * width as usize]].concat())])
    }),
    ("codes for text with too many bits", Error, || {
        let entry = || dictionary(1, texts([(5, &b"hello"[..])]));
        too_many_bits(33, BYTE_ARRAY, |width| vec![entry(), data_page(16, RLE_DICTIONARY, [vec![width], varint(2 << 1 | 1), vec![0; 2 * width as usize]].concat())])
    }),
    ("differences with too many bits", Error, || {
        too_many_bits(65, INT64, |width| vec![data_page(100, DELTA_BINARY_PACKED, [varint(128), varint(1), varint(100), zigzag(1 << 45), vec![0, width], vec![0; width as usize * 16]].concat())])
    }),
    ("miniblocks with 4 values", Error, || {
        let page = data_page(100, DELTA_BINARY_PACKED, [varint(128), varint(32), varint(100), zigzag(5), vec![0], vec![8; 32], vec![1; 128]].concat());
        of(vec![chunk(INT64, vec![page])], 100)
    }),
    // Reads that can end up in a result.
    ("codes far beyond a dictionary with numbers", Error, || {
        let pages = vec![dictionary(100, numbers(0..100)), data_page(16, RLE_DICTIONARY, codes(&[1, 50_000_000, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15], 32))];
        of(vec![chunk(INT64, pages)], 16)
    }),
    ("repeated code beyond a dictionary with numbers", Error, || {
        let pages = vec![dictionary(100, numbers(0..100)), data_page(16, RLE_DICTIONARY, repeated(50_000_000, 16, 32))];
        of(vec![chunk(INT64, pages)], 16)
    }),
    ("codes beyond a dictionary with text", Error, || {
        let pages = vec![dictionary(1, texts([(5, &b"hello"[..])])), data_page(16, RLE_DICTIONARY, codes(&[0, 1, 2, 3, 4, 100, 200, 255, 0, 0, 0, 0, 0, 0, 0, 0], 8))];
        of(vec![chunk(BYTE_ARRAY, pages)], 16)
    }),
    ("codes far beyond a dictionary with text", Error, || {
        let pages = vec![dictionary(1, texts([(5, &b"hello"[..])])), data_page(16, RLE_DICTIONARY, repeated(0x7fff_ffff, 16, 32))];
        of(vec![chunk(BYTE_ARRAY, pages)], 16)
    }),
    ("codes beyond a dictionary with text, in a few rows", Error, || {
        let mut all = vec![0; 2048];
        all[5] = 50_000_000;
        let pages = vec![dictionary(1, texts([(5, &b"hello"[..])])), data_page(2048, RLE_DICTIONARY, codes(&all, 32))];
        let chunks = vec![chunk(BYTE_ARRAY, pages), chunk(INT64, vec![data_page(2048, PLAIN, numbers(0..2048))])];
        Place { queries: strings(&["SELECT a FROM t WHERE b = 5", "SELECT upper(a) FROM t WHERE b BETWEEN 3 AND 7"]), ..of(chunks, 2048) }
    }),
    ("codes just beyond a dictionary with numbers", Safe, || {
        // Another dictionary with more values was in the same buffer before.
        let with = |entries: Vec<i64>, all: &[u64], width| {
            let pages = vec![dictionary(entries.len() as i64, numbers(entries)).in_snappy(), data_page(all.len() as i64, RLE_DICTIONARY, codes(all, width)).in_snappy()];
            file(vec![(all.len() as i64, vec![Chunk { codec: SNAPPY, ..chunk(INT64, pages) }])])
        };
        after_secret(with(vec![SECRET; 100], &[1; 8], 7), with(vec![3; 33], &(0..64).collect::<Vec<_>>(), 6))
    }),
    // Short runs have a loop of their own, and picking a few rows has another one.
    ("short runs just beyond a dictionary with numbers", Safe, || {
        let with = |entries: Vec<i64>, runs: Vec<(u64, u64)>, width| {
            let rows = runs.iter().map(|(_, count)| *count as i64).sum();
            let pages = vec![dictionary(entries.len() as i64, numbers(entries)).in_snappy(), data_page(rows, RLE_DICTIONARY, short_runs(runs, width)).in_snappy()];
            file(vec![(rows, vec![Chunk { codec: SNAPPY, ..chunk(INT64, pages) }, chunk(INT64, vec![data_page(rows, PLAIN, numbers(0..rows))])])])
        };
        let all = (0..192).map(|run| (run % 64, 12)).collect();
        Place { queries: strings(&["SELECT a FROM t1", "SELECT a FROM t1 WHERE b % 10 = 3", "SELECT a FROM t1 WHERE b BETWEEN 400 AND 450"]), ..after_secret(with(vec![SECRET; 100], vec![(1, 8)], 7), with(vec![3; 33], all, 6)) }
    }),
    ("short runs far beyond a dictionary with numbers", Error, || {
        let runs = (0..170).map(|run| (if run == 100 { 50_000_000 } else { run % 3 }, 12));
        let pages = vec![dictionary(3, numbers(0..3)), data_page(2040, RLE_DICTIONARY, short_runs(runs, 32))];
        of(vec![chunk(INT64, pages)], 2040)
    }),
    ("fewer short runs than rows", Error, || {
        let pages = vec![dictionary(4, numbers(0..4)), data_page(2048, RLE_DICTIONARY, short_runs((0..50).map(|run| (run % 4, 12)), 2))];
        of(vec![chunk(INT64, pages)], 2048)
    }),
    ("a short packed run that goes beyond the page", Error, || {
        // 100 single groups with 3 bits for each code, and then one that says it has four, of which there's a single byte.
        let runs = [vec![3], (0..100).flat_map(|i| [1 << 1 | 1, i, 7, 200]).collect(), vec![4 << 1 | 1, 77]].concat();
        let pages = vec![dictionary(8, numbers(0..8)), data_page(832, RLE_DICTIONARY, runs)];
        of(vec![chunk(INT64, pages)], 832)
    }),
    ("codes without a dictionary", Safe, || {
        // Those of the table before are still in a buffer.
        let secret = numbers([SECRET; 4]);
        let entries = texts([(secret.len() as u32, &secret[..]); 16]);
        let page = data_page(8, RLE_DICTIONARY, codes(&[5; 8], 4)).in_snappy();
        let of = |pages| file(vec![(8, vec![Chunk { codec: SNAPPY, ..chunk(BYTE_ARRAY, pages) }])]);
        Place { files: vec![of(vec![dictionary(16, entries).in_snappy(), page.clone()]), of(vec![page])], before: strings(&["SELECT count(DISTINCT a) FROM t"]), queries: strings(&["SELECT a FROM t1"]), is_mapped: false }
    }),
    ("plain text beyond the page", Error, || of(vec![chunk(BYTE_ARRAY, vec![data_page(2, PLAIN, texts([(5, &b"hello"[..]), (100_000, b"")]))])], 2)),
    ("fewer plain texts than rows", Error, || of(vec![chunk(BYTE_ARRAY, vec![data_page(2000, PLAIN, texts([(5, &b"hello"[..])]))])], 2000)),
    ("no plain texts in a page", Error, || of(vec![Chunk { codec: SNAPPY, ..chunk(BYTE_ARRAY, vec![data_page_v2(2000, PLAIN, vec![], vec![])]) }], 2000)),
    ("no texts after their lengths", Error, || of(vec![chunk(BYTE_ARRAY, vec![data_page(10, DELTA_LENGTH_BYTE_ARRAY, vec![])])], 10)),
    ("lengths of text beyond the page", Error, || of(vec![chunk(BYTE_ARRAY, vec![data_page(2, DELTA_LENGTH_BYTE_ARRAY, [delta(&[5, 100_000]), b"hello".to_vec()].concat())])], 2)),
    ("lengths of text beyond the page, in pieces", Error, || {
        // Long literals stay where they are, so this has two pieces.
        let mut random = Random(1);
        let content = [delta(&[60_000, 60_000, 60_000, 60_000]), (0..130_000).map(|_| random.next() as u8).collect()].concat();
        let page = data_page(4, DELTA_LENGTH_BYTE_ARRAY, snap::raw::Encoder::new().compress_vec(&content).unwrap()).claiming(content.len() as i64);
        of(vec![Chunk { codec: SNAPPY, ..chunk(BYTE_ARRAY, vec![page]) }], 4)
    }),
    ("shared bytes before the first text", Error, || {
        of(vec![chunk(BYTE_ARRAY, vec![data_page(2, DELTA_BYTE_ARRAY, [delta(&[100_000, 0]), delta(&[0, 5]), b"hello".to_vec()].concat())])], 2)
    }),
    ("shared bytes after a short text", Error, || {
        let pages = vec![data_page(3000, DELTA_BYTE_ARRAY, [delta(&vec![100_000; 3000]), delta(&vec![0; 3000])].concat())];
        of(vec![chunk(BYTE_ARRAY, pages)], 3000)
    }),
    // All texts together have enough for these.
    ("a few shared bytes before the first text", Error, || shared_by_one_of(0, 1500)),
    ("a few shared bytes after a short text", Error, || shared_by_one_of(199, 1500)),
    ("nearly 4 GB of shared bytes", Error, || shared_by_one_of(100, u32::MAX as i64)),
    ("snappy offset before the page", Error, || {
        let elements = [literals(&[1; 48]), copy(60_000, 64).repeat(100)].concat();
        of(vec![Chunk { codec: SNAPPY, ..chunk(INT64, vec![data_page(800, PLAIN, snappy(6448, elements)).claiming(6448)]) }], 800)
    }),
    ("zstd distance before the page", Error, || far_matches(&[(48, 1_000_000, 2000), (0, 900_000, 4000)])),
    // Kernels for short matches are chosen by the ones that come first.
    ("short zstd distance before the page", Error, || far_matches(&[vec![(48, 20, 10)], vec![(0, 20, 10); 200], vec![(3, 900_000, 11)]].concat())),
    ("longer zstd distance before the page", Error, || far_matches(&[vec![(48, 20, 20)], vec![(0, 20, 20); 200], vec![(4, 900_000, 20)]].concat())),
    ("zstd distance before the page after sorted numbers", Error, || far_matches(&[vec![(48, 8, 8)], vec![(1, 8, 7); 200], vec![(1, 900_000, 7)]].concat())),
    ("zstd distance of zero", Error, || {
        // It would copy what's in the buffer already. There are no literals, the offset stands for the last distance minus 1, and 34 bytes.
        let sequences = [0, 1, 0b0101_0100, 0, 1, 31, 0b11];
        let zero = data_page(10, PLAIN, zstd(&[(0, 46, vec![7; 46]), (COMPRESSED, sequences.len(), sequences.to_vec())])).claiming(80);
        after_secret(secret_numbers(), file(vec![(10, vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![zero]) }])]))
    }),
    ("zstd distance below zero", Error, || {
        // The last distance minus 1, which is 0 at first, and then as large as it can be. There are no literals, and all sequences have the
        // same symbols: 0 literals, 3 as the offset, for which one more bit is needed, and 34 bytes.
        const COUNT: usize = 1000;
        let sequences = [&[0, 128 + (COUNT >> 8) as u8, COUNT as u8, 0b0101_0100, 0, 1, 31][..], &[0xff; COUNT / 8], &[1]].concat();
        let block = (COMPRESSED, sequences.len(), sequences);
        let len = 48 + 2 * COUNT as i64 * 34;
        of(vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![data_page(len / 8, PLAIN, zstd(&[(0, 48, vec![7; 48]), block.clone(), block])).claiming(len)]) }], len / 8)
    }),
    ("zstd streams that end too early", Safe, || {
        let (_, page) = coded_literals(1000);
        let block = blocks(&page).swap_remove(0).2;
        // The same literals, but with a header that says that there are far more.
        let header = block[0] as u64 | (block[1] as u64) << 8 | (block[2] as u64) << 16;
        let (kind, size) = (header & 3, header >> 14 & 0x3ff);
        assert!(kind == 2 && header >> 2 & 3 == 1, "the literals have four streams and small lengths");
        let block = [&(kind | 3 << 2 | 100_000 << 4 | size << 22).to_le_bytes()[..5], &block[3..]].concat();
        of(vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![data_page(12_500, PLAIN, zstd(&[(COMPRESSED, block.len(), block)])).claiming(100_000)]) }], 12_500)
    }),
    ("split bytes of too few values", Error, || of(vec![chunk(INT64, vec![data_page(2000, BYTE_STREAM_SPLIT, vec![1; 80])])], 2000)),
    // The last group doesn't have to be complete, so what's missing comes from after the page.
    ("differences that are cut short, in snappy", Safe, || {
        // With copies, or the numbers would be used right where they are.
        let in_snappy = |page: Page| {
            let data = snap::raw::Encoder::new().compress_vec(&page.data).unwrap();
            Chunk { codec: SNAPPY, ..chunk(INT64, vec![page.compressed(data)]) }
        };
        after_secret(secret_numbers(), file(vec![(17, vec![in_snappy(cut_short())])]))
    }),
    ("differences that are cut short, in zstd", Safe, || cut_short_in_zstd(1)),
    ("differences that are cut short, in several pages with zstd", Safe, || cut_short_in_zstd(8)),
    ("differences that end after a whole group", Works, || {
        // The value after them is only written with the next group, which some writers leave out.
        let page = data_page(9, DELTA_BINARY_PACKED, [varint(128), varint(1), varint(9), zigzag(1 << 40), vec![2, 64], numbers([5; 8])].concat());
        of(vec![chunk(INT64, vec![page])], 9)
    }),
    ("fewer numbers with differences than rows", Error, || of(vec![chunk(INT64, vec![data_page(1000, DELTA_BINARY_PACKED, delta(&[5; 10]))])], 1000)),
    ("a run of levels that's longer than what's there", Error, || {
        let page = data_page_v2(800, PLAIN, [varint(100 << 1 | 1), vec![0; 10]].concat(), vec![]);
        of(vec![Chunk { optional: true, ..chunk(INT64, vec![page]) }], 800)
    }),
    ("chunk before the file", Error, || {
        // The other file ends with a page that has the secret. It's mapped right before the first one, and that's where the chunk is.
        let page = file(vec![(8, vec![chunk(INT64, vec![data_page(8, PLAIN, numbers([SECRET; 8]))])])]);
        let page = &page[4..4 + page[4..].windows(8).rposition(|bytes| bytes == SECRET.to_le_bytes()).unwrap() + 8];
        let after = 60;
        let secret = [vec![0; (1 << 16) - page.len() - after], page.to_vec(), vec![0; after]].concat();
        let place = Chunk { range: Some((-((page.len() + after) as i64), page.len() as i64)), ..chunk(INT64, vec![]) };
        // Both have the same size, or there could be other places for one of them.
        let more = chunk(INT64, vec![data_page(8, PLAIN, vec![0; 60_000])]);
        Place { files: vec![file(vec![(8, vec![place, more])]), secret], before: vec![], queries: strings(&["SELECT a FROM t"]), is_mapped: true }
    }),
    ("chunk after the file", Error, || of(vec![Chunk { range: Some((1 << 40, 100)), ..chunk(INT64, vec![]) }], 10)),
    ("chunk without any bytes", Error, || {
        let nothing = |range| Chunk { range: Some(range), ..chunk(INT64, vec![]) };
        let there = chunk(INT64, vec![data_page(10, PLAIN, numbers(0..10))]);
        // Mapped files look at their bytes before anything reads them.
        Place { files: vec![file(vec![(10, vec![nothing((4, 0)), nothing((0, 0)), there])])], queries: strings(&["SELECT a FROM t", "SELECT b FROM t", "SELECT c FROM t WHERE a = 1", "SELECT sum(b), sum(c) FROM t"]), is_mapped: true, ..Default::default() }
    }),
    ("chunk with a negative size", Error, || of(vec![Chunk { range: Some((4, -4)), ..chunk(INT64, vec![]) }], 10)),
    // Reads that can only crash.
    ("too many zstd sequences", Error, || {
        let mut random = Random(2);
        let mut data: Vec<u8> = (0..500).map(|_| random.next() as u8).collect();
        let mut sequences = vec![];
        for i in 0..200 {
            let distance = 3 + random.below(200);
            data.extend_from_within(data.len() - distance..data.len() - distance + 3);
            sequences.push(sequence(distance, if i == 0 { 500 } else { 0 }, 3));
        }
        sequences.push(sequence(0, 0, 0));
        let mut block = blocks(&with_any_matches(&data, &sequences, true, &mut |_| 0)).swap_remove(0).2;
        let at = crate::changes::literals_len(&block);
        assert!((128..255).contains(&block[at]));
        block[at..at + 2].fill(254);
        of(vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![data_page(100, PLAIN, zstd(&[(COMPRESSED, block.len(), block)])).claiming(data.len() as i64)]) }], 100)
    }),
    ("fewer zstd literals than sequences need", Error, || {
        let block = many_literals();
        // Only 4000 literals, which are all the same, and the same sequences.
        let block = [&(1 | 1 << 2 | 4000_u16 << 4).to_le_bytes()[..], &[7], &block[crate::changes::literals_len(&block)..]].concat();
        of(vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![data_page(100, PLAIN, zstd(&[(COMPRESSED, block.len(), block)])).claiming(130_000)]) }], 100)
    }),
    ("fewer zstd literals than sequences need, at the end of a file", Error, || {
        let block = many_literals();
        // These aren't compressed, so they are used where they are.
        let block = [&[20 << 3][..], &[7; 20], &block[crate::changes::literals_len(&block)..]].concat();
        // Only larger buffers are protected, so there's another page in the same column.
        let pages = vec![data_page(100, PLAIN, zstd(&[(0, 800, vec![0; 800])])).claiming(800), data_page(100, PLAIN, zstd(&[(COMPRESSED, block.len(), block)])).claiming(130_000)];
        of(vec![Chunk { codec: ZSTD, ..chunk(INT64, pages) }], 200)
    }),
    ("old timestamps at the end of a file", Works, || {
        let timestamps: Vec<u8> = (0..1001).flat_map(|i| [&(i * 1000_i64).to_le_bytes()[..], &2_440_588_i32.to_le_bytes()].concat()).collect();
        of(vec![chunk(INT96, vec![data_page(1001, PLAIN, timestamps)])], 1001)
    }),
    // No end, or too much memory.
    ("fewer numbers than rows", Error, || of(vec![chunk(INT64, vec![data_page(1000, PLAIN, numbers(0..10))])], 1000)),
    ("fewer narrow decimals than rows", Error, || {
        of(vec![Chunk { type_len: 5, meaning: Some(5), digits: (10, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, vec![data_page(1000, PLAIN, vec![0; 50])]) }], 1000)
    }),
    ("fewer decimals with 38 digits than rows", Error, || long_decimals(16, vec![data_page(1000, PLAIN, vec![0; 160])])),
    ("fewer decimals with 2^31 bytes than rows", Error, || long_decimals(i32::MAX as i64, vec![data_page(1000, PLAIN, vec![0; 160])])),
    ("fewer decimals in a dictionary than it says", Error, || long_decimals(16, vec![dictionary(100, vec![0; 160]), data_page(1000, RLE_DICTIONARY, codes(&[0; 1000], 7))])),
    ("decimals with more than 38 digits", Safe, || long_decimals(16, vec![data_page(1000, PLAIN, [&[0x7f; 160][..], &[0x80; 160], &[0xff; 15_680]].concat())])),
    ("levels that are longer than what's there", Error, || {
        let content = [&[0xff; 4][..], &varint(10 << 1), &[1], &numbers(0..10)].concat();
        of(vec![Chunk { optional: true, ..chunk(INT64, vec![data_page(10, PLAIN, content)]) }], 10)
    }),
    ("miniblocks without values", Error, || {
        let page = data_page(100, DELTA_BINARY_PACKED, [varint(1), varint(2), varint(100), zigzag(5), vec![0; 100]].concat());
        of(vec![chunk(INT64, vec![page])], 100)
    }),
    ("2^40 miniblocks", Error, || {
        let page = data_page(100, DELTA_BINARY_PACKED, [varint(1 << 47), varint(1 << 40), varint(100), zigzag(5), vec![0; 100]].concat());
        of(vec![chunk(INT64, vec![page])], 100)
    }),
    ("2^40 lengths", Error, || {
        let lengths = [varint(1 << 47), varint(1), varint(1 << 40), zigzag(5), vec![0; 100]].concat();
        let page = data_page(100, DELTA_LENGTH_BYTE_ARRAY, lengths);
        of(vec![Chunk { meaning: Some(5), digits: (10, 2), ..chunk(BYTE_ARRAY, vec![page]) }], 100)
    }),
    ("dictionary with 2^40 texts", Error, || {
        let pages = vec![dictionary(1 << 40, texts([(5, &b"hello"[..])])), data_page(8, RLE_DICTIONARY, codes(&[0; 8], 1))];
        of(vec![chunk(BYTE_ARRAY, pages)], 8)
    }),
    ("dictionary with 2^31 numbers", Error, || {
        let pages = vec![dictionary(i32::MAX as i64, numbers([5])), data_page(8, RLE_DICTIONARY, codes(&[0; 8], 1))];
        of(vec![chunk(INT64, pages)], 8)
    }),
    ("dictionary with 2^31 texts", Error, || {
        let pages = vec![dictionary(i32::MAX as i64, texts([(5, &b"hello"[..])])), data_page(8, RLE_DICTIONARY, codes(&[0; 8], 1))];
        of(vec![chunk(BYTE_ARRAY, pages)], 8)
    }),
    ("pages that claim to have 2 GB", Error, || {
        let page = || data_page(10, PLAIN, snappy(i32::MAX as u64, literals(&numbers(0..10)))).claiming(i32::MAX as i64);
        let chunks = (0..3).map(|_| Chunk { codec: SNAPPY, ..chunk(INT64, vec![page()]) }).collect();
        Place { queries: strings(&["SELECT a, b, c FROM t"]), ..of(chunks, 10) }
    }),
    ("negative number of values in a page", Error, || of(vec![chunk(INT64, vec![data_page(-1, PLAIN, numbers(0..10))])], 10)),
    ("skipping a field backwards", Error, || {
        // The field 100 with bytes, whose length wraps around to its own start.
        let field = [vec![0x08], zigzag(100), varint(-13_i64 as u64)].concat();
        Place { files: vec![with_footer(b"PAR1".to_vec(), &field)], queries: strings(&ALL), ..Default::default() }
    }),
    ("list with 2^60 numbers", Error, || {
        let field = [vec![0x19, 0xf3], varint(1 << 60)].concat();
        Place { files: vec![with_footer(b"PAR1".to_vec(), &field)], queries: strings(&ALL), ..Default::default() }
    }),
    ("list with 2^40 row groups", Error, || {
        let field = [vec![0x49, 0xfc], varint(1 << 40)].concat();
        Place { files: vec![with_footer(b"PAR1".to_vec(), &field)], queries: strings(&ALL), ..Default::default() }
    }),
    ("a million nested structs", Error, || Place { files: vec![with_footer(b"PAR1".to_vec(), &[0x1c; 1_000_000])], queries: strings(&ALL), ..Default::default() }),
    ("a million nested columns", Error, || {
        let nested = (0..1_000_000).map(|_| Struct::new().i32(3, 1).binary(4, b"a").i32(5, 1)).collect();
        let footer = Struct::new().structs(2, nested).end();
        Place { files: vec![with_footer(b"PAR1".to_vec(), &footer)], queries: strings(&ALL), ..Default::default() }
    }),
    ("2^60 rows without pages", Error, || of(vec![chunk(INT64, vec![data_page(10, PLAIN, numbers(0..10))])], 1 << 60)),
    ("2^60 rows with a single run", Error, || of(vec![chunk(INT64, vec![dictionary(1, numbers([5])), data_page(1 << 60, RLE_DICTIONARY, repeated(0, 1 << 60, 1))])], 1 << 60)),
    ("more nulls than rows", Error, || {
        let page = data_page(10, PLAIN, [&(varint(10 << 1).len() as u32 + 1).to_le_bytes()[..], &varint(10 << 1), &[1], &numbers(0..10)].concat());
        of(vec![Chunk { optional: true, nulls: Some(1000), ..chunk(INT64, vec![page]) }], 10)
    }),
    // Types that don't make sense, or don't fit.
    ("decimals with 200 digits after the point", Error, || of(vec![Chunk { meaning: Some(5), digits: (5, 200), ..chunk(INT64, vec![data_page(10, PLAIN, numbers(0..10))]) }], 10)),
    ("decimals with more digits than they claim", Safe, || of(vec![Chunk { meaning: Some(5), digits: (3, 2), ..chunk(INT64, vec![data_page(10, PLAIN, numbers([i64::MIN; 10]))]) }], 10)),
    ("decimals without bytes", Error, || of(vec![Chunk { meaning: Some(5), digits: (3, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, vec![data_page(10, PLAIN, vec![])]) }], 10)),
    ("decimals with a negative size", Error, || of(vec![Chunk { type_len: -8, meaning: Some(5), digits: (3, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, vec![data_page(10, PLAIN, vec![0; 100])]) }], 10)),
    // Lists.
    ("lists that are fine", Works, || {
        let repetition = [levels(0, 1), levels(1, 9), levels(0, 90)].concat();
        lists(data_of_lists(100, [repetition, [levels(3, 50), levels(2, 10), levels(1, 20), levels(0, 20)].concat()], 50), 91)
    }),
    ("a column with lists that starts within a row", Error, || lists(data_of_lists(100, [levels(1, 100), levels(3, 100)], 100), 1)),
    ("fewer repetition levels than values", Error, || lists(data_of_lists(100, [levels(0, 50), levels(3, 100)], 100), 100)),
    ("fewer definition levels than values", Error, || lists(data_of_lists(100, [levels(0, 100), levels(3, 50)], 100), 100)),
    ("fewer values than levels", Error, || {
        let Place { queries, files, .. } = lists(data_of_lists(10_000, [levels(0, 10_000), levels(3, 10_000)], 50), 10_000);
        // The lengths of lists don't depend on their values, so nothing looks at these.
        Place { queries: queries.into_iter().filter(|query| !query.contains("cardinality")).collect(), files, ..Default::default() }
    }),
    ("fewer rows in lists than in the row group", Error, || lists(data_of_lists(100, [[levels(0, 50), levels(1, 50)].concat(), levels(3, 100)], 100), 100)),
    ("more rows in lists than in the row group", Safe, || lists(data_of_lists(10_000, [levels(0, 10_000), levels(3, 10_000)], 10_000), 100)),
    ("null lists that go on", Safe, || lists(data_of_lists(6000, [[levels(0, 1), levels(1, 2999)].concat().repeat(2), [levels(0, 3000), levels(1, 3000)].concat()], 0), 2)),
    ("lists that have values after they were null", Safe, || lists(data_of_lists(6000, [[levels(0, 1), levels(1, 2999)].concat().repeat(2), [levels(0, 1), levels(3, 5999)].concat()], 5999), 2)),
    ("levels that are far too large", Safe, || lists(data_of_lists(6000, [[levels(0, 3000), levels(255, 3000)].concat(), levels(255, 6000)], 6000), 3000)),
    ("packed levels that are cut short", Error, || {
        let packed = |groups: u64| [varint(groups << 1 | 1), vec![0xff; 100]].concat();
        lists(data_of_lists(8000, [levels(0, 8000), packed(1000)], 8000), 8000)
    }),
    ("repetition levels that are longer than the page", Error, || {
        let page = data_page(100, PLAIN, [&u32::MAX.to_le_bytes()[..], &levels(0, 100), &numbers(0..100)].concat());
        lists(page, 100)
    }),
    ("a list with 2^30 values", Safe, || {
        let count = 1 << 30;
        let page = list_page(count, RLE_DICTIONARY, [[levels(0, 1), levels(1, count as u64 - 1)].concat(), levels(3, count as u64)], repeated(0, count as u64, 1));
        let queries = strings(&["SELECT a FROM t", "SELECT CAST(a AS VARCHAR) FROM t", "SELECT cardinality(a) FROM t"]);
        Place { queries, ..of(vec![Chunk { in_lists: true, ..chunk(INT64, vec![dictionary(1, numbers([5])), page]) }], 1) }
    }),
    // Vectors, whose numbers stay where they are in the page. Their runs repeat, so these are only compared.
    ("vectors that are fine", Works, || vectors([levels(0, 1), levels(1, 7)].concat().repeat(100), levels(3, 800), 800, 800, 100)),
    ("fewer numbers than the vectors have", Error, || vectors([levels(0, 1), levels(1, 7)].concat().repeat(100), levels(3, 800), 800, 700, 100)),
    ("fewer levels than the vectors have", Error, || vectors([levels(0, 1), levels(1, 7)].concat().repeat(99), levels(3, 800), 800, 800, 100)),
    ("more levels than the vectors have", Safe, || vectors([levels(0, 1), levels(1, 7)].concat().repeat(200), levels(3, 1600), 800, 800, 100)),
    ("fewer vectors than rows", Error, || vectors([levels(0, 1), levels(1, 7)].concat().repeat(50), levels(3, 400), 400, 400, 100)),
    ("vectors that only start", Safe, || vectors(levels(0, 1).repeat(800), levels(3, 800), 800, 800, 100)),
    ("vectors whose levels don't end", Error, || vectors([levels(0, 1), levels(1, 7)].concat().repeat(100), levels(3, 1 << 40), 1 << 40, 800, 100)),
    ("vectors that are null, but go on", Safe, || vectors([levels(0, 1), levels(1, 7)].concat().repeat(100), levels(0, 800), 800, 0, 100)),
    ("a vector with 2^40 numbers", Error, || vectors([levels(0, 1), levels(1, (1 << 40) - 1)].concat(), levels(3, 1 << 40), 1 << 40, 800, 1)),
    ("a vector with 2^40 nulls", Error, || vectors([levels(0, 1), levels(1, (1 << 40) - 1)].concat(), levels(2, 1 << 40), 1 << 40, 0, 1)),
    ("lists of texts beyond their dictionary", Error, || {
        let page = list_page(16, RLE_DICTIONARY, [levels(0, 16), levels(3, 16)], repeated(77, 16, 8));
        of(vec![Chunk { in_lists: true, ..chunk(BYTE_ARRAY, vec![dictionary(1, texts([(5, &b"hello"[..])])), page]) }], 16)
    }),
    ("bounds that are wrong", Safe, || {
        let values = (0..3000_i64).map(|i| i.wrapping_mul(0x1234_5678_9abc_def1).rotate_left(i as u32));
        of(vec![with_wrong_bounds(chunk(INT64, vec![data_page(3000, PLAIN, numbers(values))]))], 3000)
    }),
    // Text can need more bytes than it could have within the bounds.
    ("numbers as text that aren't between 5 and 7", Safe, || outside_of_bounds(5, 7)),
    ("numbers as text that aren't below 10^5", Safe, || outside_of_bounds(0, 100_000)),
    ("numbers as text that aren't below 2^31", Safe, || outside_of_bounds(0, i32::MAX as i64)),
    ("numbers as text that aren't below 10^15", Safe, || outside_of_bounds(0, 1_000_000_000_000_000)),
    ("numbers as text that aren't all negative", Safe, || outside_of_bounds(-20_000, -1)),
    // The start of each frame wraps around, because the bounds say that this can't happen. So it would be after the last row.
    ("bounds that are wrong, for frames of a window", Safe, || {
        let keys = with_wrong_bounds(chunk(INT64, vec![data_page(3000, PLAIN, numbers([i64::MIN + 1; 3000]))]));
        let text = chunk(BYTE_ARRAY, vec![data_page(3000, PLAIN, texts([(20, &b"a text that is longer"[..20]); 3000]))]);
        let queries = strings(&[
            "SELECT first_value(a) OVER (ORDER BY a RANGE BETWEEN 5 PRECEDING AND CURRENT ROW) FROM t",
            "SELECT first_value(b) OVER (ORDER BY a RANGE BETWEEN 5 PRECEDING AND CURRENT ROW) FROM t",
            "SELECT last_value(b) OVER (ORDER BY a DESC RANGE BETWEEN CURRENT ROW AND 5 FOLLOWING) FROM t",
            "SELECT sum(a) OVER (ORDER BY a RANGE BETWEEN 5 PRECEDING AND CURRENT ROW), max(b) OVER (ORDER BY a RANGE BETWEEN 5 PRECEDING AND CURRENT ROW) FROM t",
        ]);
        Place { queries, ..of(vec![keys, text], 3000) }
    }),
];

/// How much a buffer has more than the page in it.
const ROOM: i64 = 192 + kernels::generate::snappy::SNAPPY_SLACK as i64;

/// Everything that queries usually do with a column, in one table.
const ALL: [&str; 9] = [
    "SELECT a FROM t",
    "SELECT CAST(a AS VARCHAR) || '!' FROM t",
    "SELECT a, count(*) FROM t GROUP BY a",
    "SELECT a FROM t ORDER BY a LIMIT 100",
    "SELECT min(a), max(a), count(a), count(DISTINCT a) FROM t",
    "SELECT median(length(CAST(a AS VARCHAR))) FROM t",
    "SELECT row_number() OVER (ORDER BY a), count(*) OVER (PARTITION BY a ORDER BY a ROWS BETWEEN 3 PRECEDING AND CURRENT ROW) FROM t",
    "SELECT count(*) FROM t JOIN t AS other USING (a)",
    "SELECT count(*) FROM t",
];

fn strings(queries: &[&str]) -> Vec<String> {
    queries.iter().map(|query| query.to_string()).collect()
}

/// A single row group.
fn of(chunks: Vec<Chunk>, rows: i64) -> Place {
    Place { files: vec![file(vec![(rows, chunks)])], queries: strings(&ALL), ..Default::default() }
}

/// A page with 1 MB of numbers in Snappy.
fn too_long() -> Page {
    data_page(100, PLAIN, snappy(1 << 20, literals(&vec![0; 1 << 20])))
}

/// All values are between 5 and 7, according to the file.
fn with_wrong_bounds(chunk: Chunk) -> Chunk {
    Chunk { bounds: Some((numbers([5]), numbers([7]))), nulls: Some(0), ..chunk }
}

/// Columns with numbers and dates of all kinds, whose values can be anything, while the file says that they are between these two. The queries have
/// all functions that make text from them, or use them to make other text.
fn outside_of_bounds(min: i64, max: i64) -> Place {
    const ROWS: usize = 3000;
    let mut random = Random(1);
    let mut values = |is_narrow: bool| -> Vec<i64> {
        let limits = if is_narrow { [i32::MIN as i64, i32::MIN as i64 + 1, -1, 0, 1, i32::MAX as i64] } else { [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX] };
        let any = |random: &mut Random| random.next() as i64 >> if is_narrow { 32 } else { random.below(64) };
        // Whole batches with the same value need the most room.
        (0..ROWS).map(|row| if row < 2048 { limits[2] } else { [any(&mut random), *random.pick(&limits)][row % 2] }).collect()
    };
    let mut column = |physical: i64, meaning: Option<i64>, digits: (i64, i64)| {
        let bytes = |values: &[i64]| -> Vec<u8> { if physical == INT32 { values.iter().flat_map(|value| (*value as i32).to_le_bytes()).collect() } else { numbers(values.iter().copied()) } };
        let bound = |value: i64| bytes(&[if physical == INT32 { value.clamp(i32::MIN as i64, i32::MAX as i64) } else { value }]);
        let page = data_page(ROWS as i64, PLAIN, bytes(&values(physical == INT32)));
        Chunk { meaning, digits, bounds: Some((bound(min), bound(max))), nulls: Some(0), ..chunk(physical, vec![page]) }
    };
    let decimal = |digits, scale| (Some(5), (digits, scale));
    let types = [(INT32, (None, (0, 0))), (INT64, (None, (0, 0))), (INT32, decimal(9, 2)), (INT64, decimal(18, 2)), (INT64, decimal(18, 17)), (INT64, decimal(18, 18)), (INT32, (Some(6), (0, 0))), (INT64, (Some(10), (0, 0)))];
    let mut chunks: Vec<Chunk> = types.into_iter().map(|(physical, (meaning, digits))| column(physical, meaning, digits)).collect();
    // The last one is `i`.
    chunks.push(chunk(BYTE_ARRAY, vec![data_page(ROWS as i64, PLAIN, texts((0..ROWS).map(|i| (i as u32 % 40, &b"text with 40 bytes, not all of them here."[..i % 40]))))]));
    // One at a time, because many of them fail for some bounds.
    let texts = [
        "a", "b", "c", "d", "e", "f", "g", "h", "a || b", "b || c || d", "e || f || g", "h || a || h || a", "concat_ws(', ', a, b, c, d, e, f, g, h)", "concat(i, b, i, g)",
        "a * 3", "a * 100000", "a + b", "-b", "c * c", "d + 1", "CAST(a AS BIGINT) * 1000000", "b * 1000", "CAST(b AS DOUBLE)", "CAST(a AS REAL)", "a / 7", "b // 7", "b % 100", "abs(b)", "sign(b)", "round(d, 1)",
        "g + 1", "g - 100000", "g + INTERVAL 1 MONTH", "date_trunc('month', g)", "date_trunc('year', h)", "CAST(h AS DATE)", "CAST(g AS TIMESTAMP)", "epoch_ms(b)", "make_timestamp(b)", "h - INTERVAL 5 DAY",
        "year(g) || '-' || month(g) || '-' || day(g)", "hour(h) || ':' || minute(h) || ':' || second(h)", "greatest(a, b)", "CASE WHEN a > 6 THEN b ELSE a END", "coalesce(a, 1)", "CAST(CAST(b AS VARCHAR) AS BIGINT)",
        "lpad(CAST(b AS VARCHAR), 40, 'xy')", "rpad(CAST(d AS VARCHAR), 3)", "repeat(CAST(b AS VARCHAR), 5)", "replace(CAST(b AS VARCHAR), '9', 'nine')", "reverse(CAST(h AS VARCHAR))", "upper(CAST(h AS VARCHAR))",
        "left(i, a)", "right(i, a)", "substring(i, a)", "substring(i, a, 5)", "substring(i, b, 5)", "substring(i, 2, a)", "split_part(i, ' ', a)", "upper(left(i, b))", "repeat('', a)", "repeat(i, a % 5)", "repeat('ab', a)", "lpad(i, a % 50, 'x')", "lpad('', a, 'x')",
    ];
    let mut queries: Vec<String> = texts.iter().map(|text| format!("SELECT CAST({text} AS VARCHAR) FROM t")).collect();
    let others = [
        "SELECT CAST(a AS VARCHAR), count(*) FROM t GROUP BY 1",
        "SELECT a || '/' || g AS x FROM t ORDER BY x LIMIT 50",
        "SELECT string_agg(CAST(b AS VARCHAR), ',' ORDER BY b), string_agg(CAST(g AS VARCHAR), ',') FROM t",
        "SELECT min(CAST(b AS VARCHAR)), max(CAST(h AS VARCHAR)), max(a || i) FROM t",
        "SELECT CAST(min(a) AS VARCHAR), CAST(avg(b) AS VARCHAR), CAST(min(g) AS VARCHAR) || max(h) FROM t",
        "SELECT CAST(max(a) OVER (ORDER BY b ROWS 5 PRECEDING) AS VARCHAR), CAST(row_number() OVER (ORDER BY g) AS VARCHAR) || g FROM t",
        "SELECT a, b, c, d, e, f, g, h, i FROM t ORDER BY g, a, d, b LIMIT 1000",
        "SELECT a, i, count(*), max(b), min(d) FROM t GROUP BY a, i",
        "SELECT i, median(b), max(i || a) FROM t GROUP BY i",
        "SELECT t.a, median(other.b), max(other.i) FROM t JOIN t AS other ON t.a = other.a AND t.i = other.i GROUP BY t.a",
    ];
    queries.extend(others.map(String::from));
    Place { queries, ..of(chunks, ROWS as i64) }
}

/// They're read as they are, and calculated with.
fn long_decimals(size: i64, pages: Vec<Page>) -> Place {
    let queries = strings(&["SELECT a FROM t", "SELECT CAST(a AS VARCHAR) FROM t", "SELECT a * 3, a - 1, CAST(a AS DOUBLE) FROM t", "SELECT a, count(*) FROM t GROUP BY a", "SELECT a FROM t ORDER BY a LIMIT 5", "SELECT count(*) FROM t WHERE a > 5"]);
    Place { queries, ..of(vec![Chunk { type_len: size, meaning: Some(5), digits: (38, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, pages) }], 1000) }
}

/// A page of a column with lists, and with this many numbers.
fn data_of_lists(values: i64, levels: [Vec<u8>; 2], count: i64) -> Page {
    list_page(values, PLAIN, levels, numbers(0..count))
}

/// They are read as they are, for some rows, only for some of their values or their lengths, and without the lists around their values.
fn lists(page: Page, rows: i64) -> Place {
    let queries = strings(&["SELECT a FROM t", "SELECT a[2], a FROM t WHERE a[1] = 7", "SELECT a[1], a[-1], list_position(a, 7) FROM t", "SELECT a[a[1]] FROM t", "SELECT cardinality(a) FROM t", "SELECT unnest(a) FROM t", "SELECT a, count(*) FROM t GROUP BY a"]);
    Place { queries, ..of(vec![Chunk { in_lists: true, ..chunk(INT64, vec![page]) }], rows) }
}

/// The same as floats of which distances only need the numbers, given the levels, how many of them the page claims to have, how many numbers there are, and how many rows.
fn vectors(repetition: Vec<u8>, definition: Vec<u8>, levels: i64, count: i64, rows: i64) -> Place {
    let values = numbers((0..count).map(|number| (number as f64 / 7.0).to_bits() as i64));
    let pages = |page: Page| of(vec![Chunk { in_lists: true, ..chunk(DOUBLE, vec![page]) }], rows);
    let queries = strings(&[
        "SELECT list_dot_product(a, a) FROM t",
        "SELECT list_distance(a, [1, 2, 3, 4, 5, 6, 7, 8]) FROM t ORDER BY 1 LIMIT 10",
        "SELECT list_cosine_distance(a, [1, 2, 3, 4, 5, 6, 7, 8]) FROM t WHERE a[1] > 3",
        "SELECT a, list_dot_product(a, a) FROM t",
    ]);
    Place { queries, ..pages(list_page(levels, PLAIN, [repetition, definition], values)) }
}

/// They are put together with some text, which would be written far away.
fn booleans(page: Page) -> Place {
    let text = data_page(3000, PLAIN, texts([(20, &b"a text that is longer"[..20]); 3000]));
    let queries = strings(&["SELECT CAST(a AS VARCHAR) FROM t", "SELECT CAST(a AS VARCHAR) || b FROM t", "SELECT a, count(*) FROM t GROUP BY a", "SELECT a FROM t ORDER BY a", "SELECT count(*) FROM t WHERE a"]);
    Place { queries, ..of(vec![chunk(BOOLEAN, vec![page]), chunk(BYTE_ARRAY, vec![text])], 3000) }
}

/// A column in a file of its own for each number of bits from this one on. They would select a kernel for something else, so the first file makes sure
/// that most of these exist.
fn too_many_bits(from: u8, physical: i64, pages: impl Fn(u8) -> Vec<Page>) -> Place {
    // All numbers of bits that differences can have, each for 8 values.
    let widths: Vec<u8> = (0..=64).collect();
    let deltas = [varint(65 * 8), varint(65), varint(65 * 8 + 1), zigzag(1), vec![0], widths.clone(), vec![0; widths.iter().map(|width| *width as usize).sum()]].concat();
    const ROWS: usize = 65 * 8 + 1;
    let levels = [varint((ROWS as u64) << 1), vec![1]].concat();
    let some = || codes(&(0..ROWS as u64).map(|i| i % 2).collect::<Vec<_>>(), 1);
    let chunks = vec![
        chunk(INT64, vec![data_page(ROWS as i64, DELTA_BINARY_PACKED, deltas.clone())]),
        chunk(INT32, vec![data_page(ROWS as i64, DELTA_BINARY_PACKED, deltas)]),
        chunk(INT64, vec![data_page(ROWS as i64, BYTE_STREAM_SPLIT, vec![0; ROWS * 8])]),
        chunk(BYTE_ARRAY, vec![dictionary(2, texts([(2, &b"ab"[..]), (20, &[b'c'; 20])])), data_page(ROWS as i64, RLE_DICTIONARY, some())]),
        Chunk { type_len: 5, meaning: Some(5), digits: (10, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, vec![data_page(ROWS as i64, PLAIN, vec![0; ROWS * 5])]) },
        Chunk { optional: true, ..chunk(INT64, vec![data_page_v2(ROWS as i64, DELTA_BINARY_PACKED, levels, delta(&[7; ROWS]))]) },
    ];
    let broken = (from..=255).map(|width| file(vec![(16, vec![chunk(physical, pages(width))])]));
    let files: Vec<Vec<u8>> = [file(vec![(ROWS as i64, chunks)])].into_iter().chain(broken).collect();
    let queries = (1..files.len()).map(|number| format!("SELECT a FROM t{number}")).collect();
    Place { before: strings(&["SELECT a, b, c, d, e, f FROM t", "SELECT max(d || a), sum(f) FROM t", "SELECT d FROM t WHERE a = 1"]), files, queries, is_mapped: false }
}

/// A file that's read after another one, which leaves the secret in our memory.
fn after_secret(secret: Vec<u8>, broken: Vec<u8>) -> Place {
    Place { files: vec![secret, broken], before: strings(&["SELECT count(a) FROM t WHERE a <> 5", "SELECT min(a) FROM t WHERE a <> 5"]), queries: strings(&["SELECT a FROM t1", "SELECT a, a AS b FROM t1 ORDER BY a"]), is_mapped: false }
}

/// 16 differences with 64 bits that are all 0, but only the first 9 of them are there.
fn cut_short() -> Page {
    data_page(17, DELTA_BINARY_PACKED, [varint(128), varint(1), varint(17), zigzag(0), vec![0, 64], vec![0; 72]].concat())
}

fn cut_short_in_zstd(pages: usize) -> Place {
    // After the first 8 bytes, both only have the same byte again and again. Pages that aren't compressed would be used right where they are.
    let in_zstd = |page: Page| {
        let data = with_any_matches(&page.data, &[sequence(1, 8, page.data.len() - 8), sequence(0, 0, 0)], true, &mut |_| 0);
        file(vec![(page.values * pages as i64, vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![page.compressed(data); pages]) }])])
    };
    after_secret(in_zstd(data_page(1000, PLAIN, numbers([SECRET; 1000]))), in_zstd(cut_short()))
}

/// Numbers in Snappy, which are only the secret. They come from copies, so they aren't used right where they are.
fn secret_numbers() -> Vec<u8> {
    let page = data_page(998, PLAIN, numbers([SECRET; 998]));
    let data = snappy(998 * 8, [literals(&numbers([SECRET; 6])), copy(48, 64).repeat(124)].concat());
    file(vec![(998, vec![Chunk { codec: SNAPPY, ..chunk(INT64, vec![page.compressed(data)]) }])])
}

/// A block in zstd with 120,000 literals and 130,000 bytes.
fn many_literals() -> Vec<u8> {
    let page = with_any_matches(&[7; 130_000], &[sequence(1, 60_000, 5000), sequence(1, 60_000, 5000), sequence(0, 0, 0)], true, &mut |_| 0);
    blocks(&page).into_iter().find(|block| block.0 == COMPRESSED).expect("it's compressed").2
}

/// 200 texts with 10 bytes, where one of them claims to share this many more with the one before it.
fn shared_by_one_of(which: usize, bytes: i64) -> Place {
    let mut shared = vec![0; 200];
    shared[which] = bytes;
    let page = data_page(200, DELTA_BYTE_ARRAY, [delta(&shared), delta(&[10; 200]), vec![b'a'; 2000]].concat());
    of(vec![chunk(BYTE_ARRAY, vec![page])], 200)
}

/// A text with this many bytes and its length, in zstd without any matches, so that all of it has Huffman codes.
fn coded_literals(len: usize) -> (Vec<u8>, Vec<u8>) {
    let mut random = Random(3);
    let text: Vec<u8> = (0..len).map(|_| b'a' + (random.next().trailing_zeros() as u8).min(6)).collect();
    let data = [&(len as u32).to_le_bytes()[..], &text].concat();
    let page = with_any_matches(&data, &[sequence(0, data.len(), 0)], true, &mut |_| 0);
    (data, page)
}

/// Matches in zstd at any distance: how many literals come before each of them, and how many bytes they have.
fn far_matches(matches: &[(usize, usize, usize)]) -> Place {
    let len = matches.iter().map(|(literals, _, len)| literals + len).sum::<usize>();
    let sequences: Vec<_> = matches.iter().map(|(literals, distance, len)| sequence(*distance, *literals, *len)).chain([sequence(0, 0, 0)]).collect();
    // The matches don't have to be right, and nothing looks at what's there.
    let data: Vec<u8> = (0..len).map(|i| (i * 7919 >> 3) as u8).collect();
    let page = data_page(len as i64 / 8, PLAIN, with_any_matches(&data, &sequences, false, &mut |_| 0)).claiming(len as i64);
    of(vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![page]) }], len as i64 / 8)
}
