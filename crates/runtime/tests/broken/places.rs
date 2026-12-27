//! Files that are broken in exactly one place, where the reader could be led outside of its memory, run forever, or need far too much of it.

use crate::{
    common::Random,
    handmade::*,
    parquet_writer::{
        BOOLEAN, BYTE_ARRAY, BYTE_STREAM_SPLIT, DELTA_BINARY_PACKED, DELTA_BYTE_ARRAY, DELTA_LENGTH_BYTE_ARRAY, FIXED_LEN_BYTE_ARRAY, INT32, INT64, INT96, PLAIN, RLE, RLE_DICTIONARY, Struct, varint, zigzag,
    },
    random_zstd::{sequence, with_any_matches},
};

/// A number and a text that no result may have. They are only where a broken file could reach them by mistake.
pub const SECRET: i64 = 0x5ec2_e75e_c2e7;

pub struct Place {
    /// The files of the tables `t`, `u` and so on.
    pub files: Vec<Vec<u8>>,
    pub queries: Vec<String>,
    /// Whether files are mapped from a directory, and not read into buffers.
    pub is_mapped: bool,
}

/// What should happen.
#[derive(Clone, Copy, PartialEq)]
pub enum Expected {
    /// The query can return anything or fail.
    Safe,
    /// The file is valid.
    Works,
}
use Expected::*;

/// All places, by their names.
pub const PLACES: &[(&str, Expected, fn() -> Place)] = &[
    // Writes outside of a buffer.
    ("snappy with more output than the header says", Safe, || of(vec![Chunk { codec: SNAPPY, ..chunk(INT64, vec![too_long().claiming(800)]) }], 100)),
    ("text in snappy with more output than the header says", Safe, || {
        let page = data_page(1, PLAIN, snappy(1 << 20, literals(&vec![b'a'; 1 << 20]))).claiming(100);
        of(vec![Chunk { codec: SNAPPY, ..chunk(BYTE_ARRAY, vec![page]) }], 1)
    }),
    ("negative size with snappy", Safe, || of(vec![Chunk { codec: SNAPPY, ..chunk(INT64, vec![too_long().claiming(1000 - ROOM)]) }], 100)),
    ("negative size with zstd", Safe, || {
        // The same byte many times.
        let page = data_page(100, PLAIN, zstd(&[(1, 100_000, vec![7])])).claiming(1000 - ROOM);
        of(vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![page]) }], 100)
    }),
    ("levels that are longer than the page", Safe, || {
        let levels = [varint(100 << 1), vec![1], vec![0; 50_000]].concat();
        let len = levels.len() as i64;
        let page = data_page_v2(100, PLAIN, levels, snappy(100_000, literals(&vec![0; 100_000]))).claiming(len + 1000 - ROOM);
        of(vec![Chunk { codec: SNAPPY, optional: true, ..chunk(INT64, vec![page]) }], 100)
    }),
    ("shared lengths of more than 4 GB", Safe, || {
        // Each of them is fine, but the sum doesn't fit in 32 bits.
        let len = (1 << 32) / 2047 + 1;
        let (shared, lengths) = ([vec![0], vec![len; 2047]].concat(), [vec![len], vec![0; 2047]].concat());
        of(vec![chunk(BYTE_ARRAY, vec![data_page(2048, DELTA_BYTE_ARRAY, [delta(&shared), delta(&lengths), vec![b'a'; len as usize]].concat())])], 2048)
    }),
    ("four zstd streams for one literal", Safe, || {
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
    ("true and false as differences", Safe, || booleans(data_page(3000, DELTA_BINARY_PACKED, delta(&[-1_000_000; 3000])))),
    ("dictionary with 2^61 values", Safe, || {
        let pages = vec![dictionary((1 << 61) + 1000, numbers(0..1000)), data_page(8, RLE_DICTIONARY, codes(&[1; 8], 10))];
        of(vec![Chunk { type_len: 8, meaning: Some(5), digits: (18, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, pages) }], 8)
    }),
    ("codes with 110 bits", Safe, || {
        let pages = vec![dictionary(4, numbers([1 << 45, 1, 2, 3])), data_page(16, RLE_DICTIONARY, [vec![110], varint(2 << 1 | 1), vec![0; 220]].concat())];
        after_split(chunk(INT64, pages), 16)
    }),
    ("differences with 77 bits", Safe, || {
        let page = data_page(100, DELTA_BINARY_PACKED, [varint(128), varint(1), varint(100), zigzag(1 << 45), vec![0, 77], vec![0; 77 * 16]].concat());
        after_split(chunk(INT64, vec![page]), 100)
    }),
    ("miniblocks with 4 values", Safe, || {
        let page = data_page(100, DELTA_BINARY_PACKED, [varint(128), varint(32), varint(100), zigzag(5), vec![0], vec![8; 32], vec![1; 128]].concat());
        of(vec![chunk(INT64, vec![page])], 100)
    }),
    // Reads that can end up in a result.
    ("codes far beyond a dictionary with numbers", Safe, || {
        let pages = vec![dictionary(100, numbers(0..100)), data_page(16, RLE_DICTIONARY, codes(&[1, 50_000_000, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15], 32))];
        of(vec![chunk(INT64, pages)], 16)
    }),
    ("repeated code beyond a dictionary with numbers", Safe, || {
        let pages = vec![dictionary(100, numbers(0..100)), data_page(16, RLE_DICTIONARY, repeated(50_000_000, 16, 32))];
        of(vec![chunk(INT64, pages)], 16)
    }),
    ("codes beyond a dictionary with text", Safe, || {
        let pages = vec![dictionary(1, texts([(5, &b"hello"[..])])), data_page(16, RLE_DICTIONARY, codes(&[0, 1, 2, 3, 4, 100, 200, 255, 0, 0, 0, 0, 0, 0, 0, 0], 8))];
        of(vec![chunk(BYTE_ARRAY, pages)], 16)
    }),
    ("codes far beyond a dictionary with text", Safe, || {
        let pages = vec![dictionary(1, texts([(5, &b"hello"[..])])), data_page(16, RLE_DICTIONARY, repeated(0x7fff_ffff, 16, 32))];
        of(vec![chunk(BYTE_ARRAY, pages)], 16)
    }),
    ("codes without a dictionary", Safe, || {
        // Those of the table before are still in a buffer.
        let secret = format!("a text with the number {SECRET}");
        let entries = texts([(secret.len() as u32, secret.as_bytes()); 16]);
        let page = data_page(8, RLE_DICTIONARY, codes(&[5; 8], 4)).in_snappy();
        let of = |pages| file(vec![(8, vec![Chunk { codec: SNAPPY, ..chunk(BYTE_ARRAY, pages) }])]);
        Place { files: vec![of(vec![dictionary(16, entries).in_snappy(), page.clone()]), of(vec![page])], queries: strings(&["SELECT count(DISTINCT a) FROM t", "SELECT a FROM u"]), is_mapped: false }
    }),
    ("plain text beyond the page", Safe, || of(vec![chunk(BYTE_ARRAY, vec![data_page(2, PLAIN, texts([(5, &b"hello"[..]), (100_000, b"")]))])], 2)),
    ("fewer plain texts than rows", Safe, || of(vec![chunk(BYTE_ARRAY, vec![data_page(2000, PLAIN, texts([(5, &b"hello"[..])]))])], 2000)),
    ("no plain texts in a page", Safe, || of(vec![Chunk { codec: SNAPPY, ..chunk(BYTE_ARRAY, vec![data_page_v2(2000, PLAIN, vec![], vec![])]) }], 2000)),
    ("no texts after their lengths", Safe, || of(vec![chunk(BYTE_ARRAY, vec![data_page(10, DELTA_LENGTH_BYTE_ARRAY, vec![])])], 10)),
    ("lengths of text beyond the page", Safe, || of(vec![chunk(BYTE_ARRAY, vec![data_page(2, DELTA_LENGTH_BYTE_ARRAY, [delta(&[5, 100_000]), b"hello".to_vec()].concat())])], 2)),
    ("lengths of text beyond the page, in pieces", Safe, || {
        // Long literals stay where they are, so this has two pieces.
        let mut random = Random(1);
        let content = [delta(&[60_000, 60_000, 60_000, 60_000]), (0..130_000).map(|_| random.next() as u8).collect()].concat();
        let page = data_page(4, DELTA_LENGTH_BYTE_ARRAY, snap::raw::Encoder::new().compress_vec(&content).unwrap()).claiming(content.len() as i64);
        of(vec![Chunk { codec: SNAPPY, ..chunk(BYTE_ARRAY, vec![page]) }], 4)
    }),
    ("shared bytes before the first text", Safe, || {
        of(vec![chunk(BYTE_ARRAY, vec![data_page(2, DELTA_BYTE_ARRAY, [delta(&[100_000, 0]), delta(&[0, 5]), b"hello".to_vec()].concat())])], 2)
    }),
    ("shared bytes after a short text", Safe, || {
        let pages = vec![data_page(3000, DELTA_BYTE_ARRAY, [delta(&vec![100_000; 3000]), delta(&vec![0; 3000])].concat())];
        of(vec![chunk(BYTE_ARRAY, pages)], 3000)
    }),
    // All texts together have enough for these.
    ("a few shared bytes before the first text", Safe, || shared_by_one_of(0)),
    ("a few shared bytes after a short text", Safe, || shared_by_one_of(199)),
    ("snappy offset before the page", Safe, || {
        let elements = [literals(&[1; 48]), copy(60_000, 64).repeat(100)].concat();
        of(vec![Chunk { codec: SNAPPY, ..chunk(INT64, vec![data_page(800, PLAIN, snappy(6448, elements)).claiming(6448)]) }], 800)
    }),
    ("zstd distance before the page", Safe, || far_matches(&[(48, 1_000_000, 2000), (0, 900_000, 4000)])),
    ("zstd distance below zero", Safe, || {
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
    ("split bytes of too few values", Safe, || of(vec![chunk(INT64, vec![data_page(2000, BYTE_STREAM_SPLIT, vec![1; 80])])], 2000)),
    ("chunk before the file", Safe, || {
        // The other file ends with a page that has the secret. It's mapped right before the first one, and that's where the chunk is.
        let page = file(vec![(8, vec![chunk(INT64, vec![data_page(8, PLAIN, numbers([SECRET; 8]))])])]);
        let page = &page[4..4 + page[4..].windows(8).rposition(|bytes| bytes == SECRET.to_le_bytes()).unwrap() + 8];
        let after = 60;
        let secret = [vec![0; (1 << 16) - page.len() - after], page.to_vec(), vec![0; after]].concat();
        let place = Chunk { range: Some((-((page.len() + after) as i64), page.len() as i64)), ..chunk(INT64, vec![]) };
        // Both have the same size, or there could be other places for one of them.
        let more = chunk(INT64, vec![data_page(8, PLAIN, vec![0; 60_000])]);
        Place { files: vec![file(vec![(8, vec![place, more])]), secret], queries: strings(&["SELECT a FROM t"]), is_mapped: true }
    }),
    ("chunk after the file", Safe, || of(vec![Chunk { range: Some((1 << 40, 100)), ..chunk(INT64, vec![]) }], 10)),
    ("chunk with a negative size", Safe, || of(vec![Chunk { range: Some((4, -4)), ..chunk(INT64, vec![]) }], 10)),
    // Reads that can only crash.
    ("too many zstd sequences", Safe, || {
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
    ("fewer zstd literals than sequences need", Safe, || {
        let data = vec![7; 130_000];
        let page = with_any_matches(&data, &[sequence(1, 60_000, 5000), sequence(1, 60_000, 5000), sequence(0, 0, 0)], true, &mut |_| 0);
        let block = blocks(&page).into_iter().find(|block| block.0 == COMPRESSED).expect("it's compressed").2;
        // Only 4000 literals, which are all the same, and the same sequences.
        let block = [&(1 | 1 << 2 | 4000_u16 << 4).to_le_bytes()[..], &[7], &block[crate::changes::literals_len(&block)..]].concat();
        let page = data_page(100, PLAIN, zstd(&[(COMPRESSED, block.len(), block)])).claiming(data.len() as i64);
        of(vec![Chunk { codec: ZSTD, ..chunk(INT64, vec![page]) }], 100)
    }),
    ("old timestamps at the end of a file", Works, || {
        let timestamps: Vec<u8> = (0..1001).flat_map(|i| [&(i * 1000_i64).to_le_bytes()[..], &2_440_588_i32.to_le_bytes()].concat()).collect();
        of(vec![chunk(INT96, vec![data_page(1001, PLAIN, timestamps)])], 1001)
    }),
    // No end, or too much memory.
    ("fewer numbers than rows", Safe, || of(vec![chunk(INT64, vec![data_page(1000, PLAIN, numbers(0..10))])], 1000)),
    ("fewer narrow decimals than rows", Safe, || {
        of(vec![Chunk { type_len: 5, meaning: Some(5), digits: (10, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, vec![data_page(1000, PLAIN, vec![0; 50])]) }], 1000)
    }),
    ("levels that are longer than what's there", Safe, || {
        let content = [&[0xff; 4][..], &varint(10 << 1), &[1], &numbers(0..10)].concat();
        of(vec![Chunk { optional: true, ..chunk(INT64, vec![data_page(10, PLAIN, content)]) }], 10)
    }),
    ("miniblocks without values", Safe, || {
        let page = data_page(100, DELTA_BINARY_PACKED, [varint(1), varint(2), varint(100), zigzag(5), vec![0; 100]].concat());
        of(vec![chunk(INT64, vec![page])], 100)
    }),
    ("2^40 miniblocks", Safe, || {
        let page = data_page(100, DELTA_BINARY_PACKED, [varint(1 << 47), varint(1 << 40), varint(100), zigzag(5), vec![0; 100]].concat());
        of(vec![chunk(INT64, vec![page])], 100)
    }),
    ("2^40 lengths", Safe, || {
        let lengths = [varint(1 << 47), varint(1), varint(1 << 40), zigzag(5), vec![0; 100]].concat();
        let page = data_page(100, DELTA_LENGTH_BYTE_ARRAY, lengths);
        of(vec![Chunk { meaning: Some(5), digits: (10, 2), ..chunk(BYTE_ARRAY, vec![page]) }], 100)
    }),
    ("dictionary with 2^40 texts", Safe, || {
        let pages = vec![dictionary(1 << 40, texts([(5, &b"hello"[..])])), data_page(8, RLE_DICTIONARY, codes(&[0; 8], 1))];
        of(vec![chunk(BYTE_ARRAY, pages)], 8)
    }),
    ("pages that claim to have 2 GB", Safe, || {
        let page = || data_page(10, PLAIN, snappy(i32::MAX as u64, literals(&numbers(0..10)))).claiming(i32::MAX as i64);
        let chunks = (0..3).map(|_| Chunk { codec: SNAPPY, ..chunk(INT64, vec![page()]) }).collect();
        Place { queries: strings(&["SELECT a, b, c FROM t"]), ..of(chunks, 10) }
    }),
    ("negative number of values in a page", Safe, || of(vec![chunk(INT64, vec![data_page(-1, PLAIN, numbers(0..10))])], 10)),
    ("skipping a field backwards", Safe, || {
        // The field 100 with bytes, whose length wraps around to its own start.
        let field = [vec![0x08], zigzag(100), varint(-13_i64 as u64)].concat();
        Place { files: vec![with_footer(b"PAR1".to_vec(), &field)], queries: strings(&ALL), is_mapped: false }
    }),
    ("list with 2^60 numbers", Safe, || {
        let field = [vec![0x19, 0xf3], varint(1 << 60)].concat();
        Place { files: vec![with_footer(b"PAR1".to_vec(), &field)], queries: strings(&ALL), is_mapped: false }
    }),
    ("list with 2^40 row groups", Safe, || {
        let field = [vec![0x49, 0xfc], varint(1 << 40)].concat();
        Place { files: vec![with_footer(b"PAR1".to_vec(), &field)], queries: strings(&ALL), is_mapped: false }
    }),
    ("a million nested structs", Safe, || Place { files: vec![with_footer(b"PAR1".to_vec(), &[0x1c; 1_000_000])], queries: strings(&ALL), is_mapped: false }),
    ("a million nested columns", Safe, || {
        let nested = (0..1_000_000).map(|_| Struct::new().i32(3, 1).binary(4, b"a").i32(5, 1)).collect();
        let footer = Struct::new().structs(2, nested).end();
        Place { files: vec![with_footer(b"PAR1".to_vec(), &footer)], queries: strings(&ALL), is_mapped: false }
    }),
    ("2^60 rows without pages", Safe, || of(vec![chunk(INT64, vec![data_page(10, PLAIN, numbers(0..10))])], 1 << 60)),
    ("2^60 rows with a single run", Safe, || of(vec![chunk(INT64, vec![dictionary(1, numbers([5])), data_page(1 << 60, RLE_DICTIONARY, repeated(0, 1 << 60, 1))])], 1 << 60)),
    ("more nulls than rows", Safe, || {
        let page = data_page(10, PLAIN, [&(varint(10 << 1).len() as u32 + 1).to_le_bytes()[..], &varint(10 << 1), &[1], &numbers(0..10)].concat());
        of(vec![Chunk { optional: true, nulls: Some(1000), ..chunk(INT64, vec![page]) }], 10)
    }),
    // Types that don't make sense, or don't fit.
    ("decimals with 200 digits after the point", Safe, || of(vec![Chunk { meaning: Some(5), digits: (5, 200), ..chunk(INT64, vec![data_page(10, PLAIN, numbers(0..10))]) }], 10)),
    ("decimals with more digits than they claim", Safe, || of(vec![Chunk { meaning: Some(5), digits: (3, 2), ..chunk(INT64, vec![data_page(10, PLAIN, numbers([i64::MIN; 10]))]) }], 10)),
    ("decimals without bytes", Safe, || of(vec![Chunk { meaning: Some(5), digits: (3, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, vec![data_page(10, PLAIN, vec![])]) }], 10)),
    ("decimals with a negative size", Safe, || of(vec![Chunk { type_len: -8, meaning: Some(5), digits: (3, 2), ..chunk(FIXED_LEN_BYTE_ARRAY, vec![data_page(10, PLAIN, vec![0; 100])]) }], 10)),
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
const ROOM: i64 = 192 + compiler::SNAPPY_SLACK as i64;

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
    Place { files: vec![file(vec![(rows, chunks)])], queries: strings(&ALL), is_mapped: false }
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

/// They are put together with some text, which would be written far away.
fn booleans(page: Page) -> Place {
    let text = data_page(3000, PLAIN, texts([(20, &b"a text that is longer"[..20]); 3000]));
    let queries = strings(&["SELECT CAST(a AS VARCHAR) FROM t", "SELECT CAST(a AS VARCHAR) || b FROM t", "SELECT a, count(*) FROM t GROUP BY a", "SELECT a FROM t ORDER BY a", "SELECT count(*) FROM t WHERE a"]);
    Place { queries, ..of(vec![chunk(BOOLEAN, vec![page]), chunk(BYTE_ARRAY, vec![text])], 3000) }
}

/// Another column makes sure that the kernel exists which a width that's too large would select.
fn after_split(chunk_with_width: Chunk, rows: i64) -> Place {
    let split = chunk(INT64, vec![data_page(rows, BYTE_STREAM_SPLIT, vec![0; rows as usize * 8])]);
    Place { queries: strings(&["SELECT a FROM t", "SELECT b FROM t", "SELECT sum(b) FROM t"]), ..of(vec![split, chunk_with_width], rows) }
}

/// 200 texts with 10 bytes, where one of them claims to share 1500 more with the one before it.
fn shared_by_one_of(which: usize) -> Place {
    let mut shared = vec![0; 200];
    shared[which] = 1500;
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
