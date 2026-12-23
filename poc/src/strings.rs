//! Two ClickBench string queries:
//!
//! ```sql
//! SELECT count(*) FROM hits WHERE URL LIKE '%google%'
//! SELECT SearchPhrase, count(*) AS c FROM hits WHERE SearchPhrase <> ''
//! GROUP BY SearchPhrase ORDER BY c DESC LIMIT 10
//! ```

use crate::{decode, par, parquet::{Encoding, Page, ParquetFile, PADDING}};
use std::{arch::aarch64::*, cmp::Reverse};

/// Finds `needle` in `data[from..]`. Compares its first and last bytes at 64 positions at a time
/// and checks candidates in full. Reads up to 64 bytes past the end, plus the needle's length.
#[inline(always)]
unsafe fn find(data: *const u8, from: usize, end: usize, needle: &[u8]) -> Option<usize> {
    unsafe {
        let last = needle.len() - 1;
        let (first_byte, last_byte) = (vdupq_n_u8(needle[0]), vdupq_n_u8(needle[last]));
        let mut at = from;
        while at + last < end {
            let hits: [uint8x16_t; 4] = std::array::from_fn(|i| {
                let p = data.add(at + 16 * i);
                vandq_u8(vceqq_u8(vld1q_u8(p), first_byte), vceqq_u8(vld1q_u8(p.add(last)), last_byte))
            });
            let any = vorrq_u8(vorrq_u8(hits[0], hits[1]), vorrq_u8(hits[2], hits[3]));
            if vmaxvq_u32(vreinterpretq_u32_u8(any)) != 0 {
                for (i, hit) in hits.into_iter().enumerate() {
                    // Narrows each byte of the mask to 4 bits.
                    let mut bits = vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(hit))));
                    while bits != 0 {
                        let lane = bits.trailing_zeros() as usize / 4;
                        let p = at + 16 * i + lane;
                        if p + last < end && std::slice::from_raw_parts(data.add(p), needle.len()) == needle {
                            return Some(p);
                        }
                        bits &= !(0xf << (lane * 4));
                    }
                }
            }
            at += 64;
        }
        None
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Search {
    /// Walk the values and search each one.
    PerValue,
    /// Search the whole page, and only walk the values if something matches.
    WholePage,
}

#[inline(always)]
unsafe fn value_len(data: *const u8, at: usize) -> usize {
    unsafe { (data.add(at) as *const u32).read_unaligned() as usize }
}

/// Calls `f` for each value of a plain-encoded page.
#[inline(always)]
fn for_each_value<'a>(data: &'a [u8], rows: usize, mut f: impl FnMut(&'a [u8])) {
    let mut at = 0;
    for _ in 0..rows {
        let len = unsafe { value_len(data.as_ptr(), at) };
        f(&data[at + 4..at + 4 + len]);
        at += 4 + len;
    }
}

fn count_matches(data: &[u8], rows: usize, needle: &[u8], search: Search) -> usize {
    let mut count = 0;
    let p = data.as_ptr();
    match search {
        Search::PerValue => for_each_value(data, rows, |value| {
            count += unsafe { find(value.as_ptr(), 0, value.len(), needle) }.is_some() as usize;
        }),
        Search::WholePage => unsafe {
            let (mut from, mut row) = (0, 0);
            while let Some(hit) = find(p, from, data.len(), needle) {
                let mut row_end = row + 4 + value_len(p, row);
                while row_end <= hit {
                    row = row_end;
                    row_end = row + 4 + value_len(p, row);
                }
                if hit >= row + 4 && hit + needle.len() <= row_end {
                    count += 1;
                    from = row_end;
                } else {
                    // Not inside a single value: it overlaps a length field.
                    from = hit + 1;
                }
            }
        },
    }
    count
}

pub enum Source {
    /// Decompressed pages of plain values.
    Memory(Vec<(usize, Vec<u8>)>),
    Parquet(Vec<ParquetFile>),
}

/// Reads one string column into memory, in pieces of about a megabyte.
pub fn load(files: &[ParquetFile], column: &str) -> Source {
    let mut pieces: Vec<(usize, Vec<u8>)> = vec![];
    let mut push = |value: &[u8]| {
        if pieces.last().is_none_or(|(_, p)| p.len() > 1 << 20) {
            pieces.push((0, Vec::with_capacity((1 << 20) + (1 << 16))));
        }
        let (rows, piece) = pieces.last_mut().unwrap();
        *rows += 1;
        piece.extend_from_slice(&(value.len() as u32).to_le_bytes());
        piece.extend_from_slice(value);
    };
    for file in files {
        for rg in 0..file.row_groups.len() {
            let mut dictionary: Vec<Vec<u8>> = vec![];
            let pages: Vec<Page> = file.pages(rg, file.column(column)).collect();
            for_each_page(&pages, &mut vec![], |page, values| {
                if page.is_dictionary {
                    for_each_value(values, page.rows, |v| dictionary.push(v.to_vec()));
                } else if page.encoding == Encoding::Plain {
                    for_each_value(values, page.rows, &mut push);
                } else {
                    decode::dictionary_codes(values, page.rows, |c| push(&dictionary[c as usize]));
                }
            });
        }
    }
    for (_, piece) in &mut pieces {
        piece.reserve(PADDING);
    }
    Source::Memory(pieces)
}

/// Decompresses pages three at a time, and calls `f` with each page and its values.
fn for_each_page<'a>(pages: &[Page<'a>], bufs: &mut Vec<Vec<u8>>, mut f: impl FnMut(&Page<'a>, &[u8])) {
    for pages in pages.chunks(3) {
        for (page, values) in pages.iter().zip(Page::values_of(pages, bufs)) {
            f(page, values);
        }
    }
}

struct Chunk<'a> {
    dictionary: Option<Page<'a>>,
    data: Vec<Page<'a>>,
}

fn chunks<'a>(files: &'a [ParquetFile], column: &str, threads: usize) -> Vec<Chunk<'a>> {
    let row_groups: Vec<_> = files.iter().flat_map(|f| (0..f.row_groups.len()).map(move |rg| (f, rg))).collect();
    let chunks = par::run(threads, row_groups.len(), |queue| {
        let mut out = vec![];
        while let Some(i) = queue.next() {
            let (file, rg) = row_groups[i];
            let (dictionary, data): (Vec<_>, _) = file.pages(rg, file.column(column)).partition(|p| p.is_dictionary);
            out.push(Chunk { dictionary: dictionary.into_iter().next(), data });
        }
        out
    });
    chunks.into_iter().flatten().collect()
}

/// `SELECT count(*) WHERE column LIKE '%needle%'`
pub fn count_like(source: &Source, column: &str, needle: &str, search: Search, threads: usize) -> usize {
    let needle = needle.as_bytes();
    let files = match source {
        Source::Memory(pieces) => {
            let counts = par::run(threads, pieces.len(), |queue| {
                let mut count = 0;
                while let Some(i) = queue.next() {
                    count += count_matches(&pieces[i].1, pieces[i].0, needle, search);
                }
                count
            });
            return counts.into_iter().sum();
        }
        Source::Parquet(files) => files,
    };

    // Up to three plain pages are a morsel, because they decompress faster together. Dictionary
    // pages stay together with the pages that use them.
    enum Task<'a> {
        Plain(Vec<Page<'a>>),
        Dictionary(Page<'a>, Vec<Page<'a>>),
    }
    let mut tasks = vec![];
    for chunk in chunks(files, column, threads) {
        let (plain, coded): (Vec<_>, _) = chunk.data.into_iter().partition(|p| p.encoding == Encoding::Plain);
        tasks.extend(plain.chunks(3).map(|p| Task::Plain(p.to_vec())));
        if let Some(dictionary) = chunk.dictionary {
            tasks.push(Task::Dictionary(dictionary, coded));
        }
    }
    let counts = par::run(threads, tasks.len(), |queue| {
        let (mut count, mut bufs) = (0, vec![]);
        while let Some(i) = queue.next() {
            match &tasks[i] {
                Task::Plain(pages) => {
                    for_each_page(pages, &mut bufs, |page, values| count += count_matches(values, page.rows, needle, search))
                }
                Task::Dictionary(dictionary, pages) => {
                    // The predicate runs once per dictionary entry. Pages only look up the answers.
                    let mut matches = Vec::with_capacity(dictionary.rows);
                    for_each_page(std::slice::from_ref(dictionary), &mut bufs, |page, values| {
                        for_each_value(values, page.rows, |v| {
                            matches.push(unsafe { find(v.as_ptr(), 0, v.len(), needle) }.is_some() as u8)
                        })
                    });
                    for_each_page(pages, &mut bufs, |page, values| count += decode::dictionary_sum(values, page.rows, &matches));
                }
            }
        }
        count
    });
    counts.into_iter().sum()
}

#[inline(always)]
fn hash(s: &[u8]) -> u64 {
    #[inline(always)]
    fn mix(a: u64, b: u64) -> u64 {
        let m = a as u128 * b as u128;
        m as u64 ^ (m >> 64) as u64
    }
    let word = |i: usize| unsafe { (s.as_ptr().add(i) as *const u64).read_unaligned() };
    const K: [u64; 2] = [0x9E37_79B9_7F4A_7C15, 0xD6E8_FEB8_6659_FD93];
    let n = s.len();
    let mut h = n as u64 ^ K[0];
    if n >= 16 {
        for i in (0..n - 15).step_by(16) {
            h = mix(word(i) ^ K[1], word(i + 8) ^ h);
        }
        return mix(mix(word(n - 16) ^ K[1], word(n - 8) ^ h), K[0]);
    }
    let (a, b) = if n >= 8 {
        (word(0), word(n - 8))
    } else {
        // The bytes after a short value are readable, so load a word and cut off the rest.
        (if n == 0 { 0 } else { word(0) << (64 - 8 * n) }, 0)
    };
    mix(mix(a ^ K[1], b ^ h), K[0])
}

/// Counts per string. The hash and length sit next to the count, so most mismatches are
/// detected without reading the string.
struct StringCounts {
    slots: Vec<StringSlot>,
    used: usize,
}

#[derive(Clone, Copy)]
struct StringSlot {
    hash: u64,
    ptr: *const u8,
    len: u32,
    count: u32,
}

impl StringSlot {
    const EMPTY: Self = StringSlot { hash: 0, ptr: std::ptr::null(), len: 0, count: 0 };

    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize) }
    }
}

impl StringCounts {
    fn new() -> Self {
        StringCounts { slots: vec![StringSlot::EMPTY; 256], used: 0 }
    }

    /// `keep` makes the string outlive its page. It's only called for new groups.
    #[inline(always)]
    fn add(&mut self, hash: u64, s: &[u8], count: u32, keep: impl FnOnce(&[u8]) -> *const u8) {
        if self.used * 2 >= self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut i = hash as usize & mask;
        loop {
            let slot = &mut self.slots[i];
            if slot.count == 0 {
                *slot = StringSlot { hash, ptr: keep(s), len: s.len() as u32, count };
                self.used += 1;
                return;
            }
            if slot.hash == hash && slot.bytes() == s {
                slot.count += count;
                return;
            }
            i = (i + 1) & mask;
        }
    }

    #[cold]
    fn grow(&mut self) {
        let mask = self.slots.len() * 2 - 1;
        let old = std::mem::replace(&mut self.slots, vec![StringSlot::EMPTY; mask + 1]);
        for slot in old.into_iter().filter(|s| s.count != 0) {
            let mut i = slot.hash as usize & mask;
            while self.slots[i].count != 0 {
                i = (i + 1) & mask;
            }
            self.slots[i] = slot;
        }
    }
}

/// Append-only storage for group keys.
#[derive(Default)]
struct Arena {
    blocks: Vec<Vec<u8>>,
}

impl Arena {
    fn keep(&mut self, s: &[u8]) -> *const u8 {
        const BLOCK: usize = 1 << 18;
        // Leaves 8 readable bytes after each string, for hashing.
        if self.blocks.last().is_none_or(|b| b.capacity() - b.len() < s.len() + 8) {
            self.blocks.push(Vec::with_capacity(BLOCK.max(s.len() + 8)));
        }
        let block = self.blocks.last_mut().unwrap();
        let at = block.len();
        block.extend_from_slice(s);
        unsafe { block.as_ptr().add(at) }
    }
}

const PARTITION_BITS: u32 = 6;

/// One thread's groups, split by the top hash bits so that merging needs no locks.
struct Local {
    parts: Vec<StringCounts>,
    arena: Arena,
}

unsafe impl Send for Local {}
unsafe impl Sync for Local {}

impl Local {
    #[inline(always)]
    fn add(&mut self, s: &[u8], count: u32) {
        let h = hash(s);
        self.parts[(h >> (64 - PARTITION_BITS)) as usize].add(h, s, count, |s| self.arena.keep(s));
    }
}

/// `SELECT column, count(*) AS c WHERE column <> '' GROUP BY column ORDER BY c DESC LIMIT n`
///
/// Ties are broken by the string, so that the result is deterministic.
pub fn top_counts(source: &Source, column: &str, n: usize, threads: usize) -> Vec<(String, u32)> {
    let local = || Local { parts: (0..1 << PARTITION_BITS).map(|_| StringCounts::new()).collect(), arena: Arena::default() };
    let add_values = |local: &mut Local, data: &[u8], rows| {
        for_each_value(data, rows, |s| {
            if !s.is_empty() {
                local.add(s, 1);
            }
        })
    };
    let locals = match source {
        Source::Memory(pieces) => par::run(threads, pieces.len(), |queue| {
            let mut local = local();
            while let Some(i) = queue.next() {
                add_values(&mut local, &pieces[i].1, pieces[i].0);
            }
            local
        }),
        Source::Parquet(files) => {
            let mut chunks = chunks(files, column, threads);
            // Biggest first, so that no thread starts a big one at the end.
            chunks.sort_by_key(|c| Reverse(c.data.iter().map(|p| p.uncompressed_len).sum::<usize>()));
            par::run(threads, chunks.len(), |queue| {
                let mut local = local();
                let (mut bufs, mut dictionary_buf, mut counts) = (vec![], vec![], vec![]);
                while let Some(i) = queue.next() {
                    counts.clear();
                    if let Some(dictionary) = &chunks[i].dictionary {
                        counts.resize(dictionary.rows, 0);
                    }
                    for_each_page(&chunks[i].data, &mut bufs, |page, values| match page.encoding {
                        Encoding::Dictionary => decode::dictionary_histogram(values, page.rows, &mut counts),
                        _ => add_values(&mut local, values, page.rows),
                    });
                    // Strings are only touched once per dictionary entry.
                    if let Some(dictionary) = &chunks[i].dictionary {
                        let mut counts = counts.iter();
                        let values = Page::values_of(std::slice::from_ref(dictionary), &mut dictionary_buf);
                        for_each_value(values[0], dictionary.rows, |s| {
                            let count = *counts.next().unwrap();
                            if count > 0 && !s.is_empty() {
                                local.add(s, count);
                            }
                        });
                    }
                }
                local
            })
        }
    };

    let tops = par::run(threads, 1 << PARTITION_BITS, |queue| {
        let mut top: Vec<(Reverse<u32>, Vec<u8>)> = vec![];
        while let Some(p) = queue.next() {
            let mut merged = StringCounts::new();
            for slot in locals.iter().flat_map(|l| &l.parts[p].slots).filter(|s| s.count != 0) {
                merged.add(slot.hash, slot.bytes(), slot.count, |s| s.as_ptr());
            }
            for slot in merged.slots.iter().filter(|s| s.count != 0) {
                let beats_worst = top.len() < n || top.last().is_some_and(|w| (Reverse(slot.count), slot.bytes()) < (w.0, &w.1[..]));
                if beats_worst {
                    let entry = (Reverse(slot.count), slot.bytes().to_vec());
                    top.insert(top.partition_point(|t| *t < entry), entry);
                    top.truncate(n);
                }
            }
        }
        top
    });
    let mut top: Vec<_> = tops.into_iter().flatten().collect();
    top.sort();
    top.truncate(n);
    top.into_iter().map(|(count, s)| (String::from_utf8(s).unwrap(), count.0)).collect()
}
