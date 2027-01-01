//! Leaves out row groups that certainly don't have any of the few values that a query looks for, for `x = 5`, `x IN (5, 7)`, and joins with a small table.
//!
//! - **A [Bloom filter](crate::bloom)** says that before anything else of the row group is read, if the file has one.
//! - **A dictionary** has all different values, if every page of the column has codes. It's the first page, and all others don't have to be decompressed then.
//!
//! If that doesn't help for the first row groups, the others aren't asked anymore.

use super::{
    InFile, ParquetTable, SkipOptions,
    content::{Content, PageBuffer},
    metadata::{Encoding, Page, PageKind, Physical, RowGroup},
};
use crate::{Type, broken::catch, limit::ReadMemory, parquet::thrift::{Field, Reader}, storage::Storage};
use compiler::Comparison;
use extension::Hints;
use ::kernels::{bloom::{BLOCK, hash, may_have, place}, generate::{decode::{Conversion, TimeUnit}, uuid}};
use std::{
    ops::Range,
    sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}},
};

/// With more values, it's likely that a filter doesn't rule out one of them, and a dictionary probably has one.
const MOST_VALUES: usize = 100;

/// How many row groups are asked in any case, and how few of them have to be left out to go on.
const TRIES: usize = 16;
const LEAST_SUCCESS: usize = 16;

/// Up to this many values, only their blocks of a filter are read, and not all of it.
const FEW_VALUES: usize = 8;

/// Reading a filter is a request of its own, so it has to be at least so many times smaller than what it can save.
pub const LEAST_SAVED: usize = 8;

/// On S3, a request takes as long as reading about 3 MB. If there are many of them at the same time, it's still worth it for less.
pub const LEAST_REMOTE: usize = 1 << 20;

/// All columns of a table that can only have some values.
pub struct Searches {
    all: Vec<Search>,
    options: SkipOptions,
    filters: Success,
    dictionaries: Success,
}

/// The only values that a column can have in rows that pass.
struct Search {
    /// Its number in the table.
    column: usize,
    /// They look different in files that store the column in another way.
    forms: Vec<(Physical, Option<Conversion>, Arc<Values>)>,
}

/// As a file has them. If one can't be in there, it's left out.
struct Values {
    /// Sorted.
    values: Wanted,
    hashes: Vec<u64>,
}

enum Wanted {
    /// With 32 or 64 bits.
    Numbers(Vec<i64>),
    /// All others.
    Bytes(Vec<Vec<u8>>),
}

/// How often asking about a row group has helped.
#[derive(Default)]
pub struct Success {
    asked: AtomicUsize,
    left_out: AtomicUsize,
}

impl Success {
    pub fn is_worth_it(&self) -> bool {
        let asked = self.asked.load(Relaxed);
        asked < TRIES || self.left_out.load(Relaxed) * LEAST_SUCCESS >= asked
    }

    pub fn count(&self, is_left_out: bool) {
        self.asked.fetch_add(1, Relaxed);
        self.left_out.fetch_add(is_left_out as usize, Relaxed);
    }
}

impl Searches {
    /// `None` if there's nothing to ask about.
    pub fn new(table: &ParquetTable, hints: &Hints, options: SkipOptions) -> Option<Self> {
        let of_equal = hints.conditions.iter().filter(|condition| condition.op == Comparison::Eq).map(|condition| (condition.column, std::slice::from_ref(&condition.constant)));
        let of_numbers = hints.key_conditions.iter().map(|condition| (condition.column, &condition.numbers[..]));
        let numbers = of_equal.chain(of_numbers).filter(|(_, numbers)| numbers.len() <= MOST_VALUES);
        let numbers = numbers.filter_map(|(column, numbers)| Search::new(table, column, |ty, physical, conversion| Values::of_numbers(numbers, ty, physical, conversion)));
        let texts = hints.text_key_conditions.iter().filter(|condition| condition.texts.len() <= MOST_VALUES);
        let texts = texts.filter_map(|condition| Search::new(table, condition.column, |ty, physical, conversion| Values::of_texts(&condition.texts, ty, physical, conversion)));
        let all: Vec<Search> = numbers.chain(texts).collect();
        (!all.is_empty() && (options.filters || options.dictionaries)).then(|| Searches { all, options, filters: Success::default(), dictionaries: Success::default() })
    }

    /// Whether some columns have filters that are worth asking, and what to ask them, if so many bytes of a row group are needed.
    pub fn questions(&self, table: &ParquetTable, file: usize, group: &RowGroup, needed: usize) -> Vec<Question> {
        if !self.options.filters || !self.filters.is_worth_it() {
            return vec![];
        }
        let question = |search: &Search| {
            let InFile::Values { leaf, physical, conversion, nesting: None, .. } = &table.columns[search.column].files[file] else { return None };
            let filter = Filter::new(group.filter(*leaf)?)?;
            Some(Question { filter, values: search.of(*physical, *conversion)?, needed })
        };
        self.all.iter().filter_map(question).collect()
    }

    /// Notes whether that was successful.
    pub fn count_filter(&self, is_left_out: bool) {
        self.filters.count(is_left_out);
    }

    /// Whether the dictionary of a column says that none of its rows can pass. If there's one to look at, it's decompressed afterwards. The pages are those of the column, and
    /// the buffer must not be used for anything else while they are.
    pub fn rules_out(&self, column: usize, (physical, conversion): (Physical, Option<Conversion>), pages: &mut [Page], buffer: &mut PageBuffer, memory: &ReadMemory) -> bool {
        if !self.options.dictionaries || !self.dictionaries.is_worth_it() {
            return false;
        }
        let searches = || self.all.iter().filter(|search| search.column == column).filter_map(|search| search.of(physical, conversion));
        let [dictionary, others @ ..] = pages else { return false };
        let has_codes = |page: &Page| page.values == 0 || matches!(page.kind, PageKind::V1(Encoding::Dictionary) | PageKind::V2(Encoding::Dictionary, _) | PageKind::Missing);
        if !matches!(dictionary.kind, PageKind::Dictionary) || !others.iter().all(has_codes) || searches().next().is_none() {
            return false;
        }
        dictionary.decompress(buffer, memory);
        let is_left_out = searches().any(|values| !values.are_in(dictionary.data, physical));
        self.dictionaries.count(is_left_out);
        is_left_out
    }

    /// Whether a dictionary may be asked about a column.
    pub fn is_about(&self, column: usize) -> bool {
        self.options.dictionaries && self.all.iter().any(|search| search.column == column)
    }

    /// For the record of a statement.
    pub fn result(&self) -> Option<String> {
        let part = |success: &Success, what: &str| {
            let (asked, left_out) = (success.asked.load(Relaxed), success.left_out.load(Relaxed));
            (asked > 0).then(|| format!("{what} ruled out {left_out} of {asked} row group{}", if asked == 1 { "" } else { "s" }))
        };
        let parts: Vec<String> = [part(&self.filters, "Bloom filters"), part(&self.dictionaries, "dictionaries")].into_iter().flatten().collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

impl Search {
    /// `None` if no file has the column in a way that we can ask about.
    fn new(table: &ParquetTable, column: usize, values: impl Fn(Type, Physical, Option<Conversion>) -> Option<Values>) -> Option<Search> {
        // The others are the same for a whole file, and that's known already.
        let of_table = table.columns.get(column)?;
        let mut forms: Vec<(Physical, Option<Conversion>, Arc<Values>)> = vec![];
        for in_file in &of_table.files.kinds {
            let InFile::Values { physical, conversion, nesting: None, .. } = in_file else { continue };
            if !forms.iter().any(|(known, other, _)| (known, other) == (physical, conversion)) {
                forms.extend(values(of_table.ty, *physical, *conversion).map(|values| (*physical, *conversion, Arc::new(values))));
            }
        }
        (!forms.is_empty()).then_some(Search { column, forms })
    }

    fn of(&self, physical: Physical, conversion: Option<Conversion>) -> Option<Arc<Values>> {
        self.forms.iter().find(|(known, other, _)| (*known, *other) == (physical, conversion)).map(|(_, _, values)| values.clone())
    }
}

impl Values {
    fn new(values: Wanted) -> Values {
        let hashes = match &values {
            Wanted::Numbers(_) => vec![],
            Wanted::Bytes(all) => all.iter().map(|bytes| hash(bytes)).collect(),
        };
        Values { values, hashes }
    }

    fn of_texts(texts: &[Arc<[u8]>], ty: Type, physical: Physical, conversion: Option<Conversion>) -> Option<Values> {
        if conversion == Some(Conversion::Uuid) {
            // None of them is equal to a text that looks different.
            let mut all: Vec<Vec<u8>> = texts.iter().filter_map(|text| Some(uuid::from_text(text)?.to_vec())).collect();
            all.sort_unstable();
            return Some(Values::new(Wanted::Bytes(all)));
        }
        if let (Some(Conversion::Bytes(_)), Physical::FixedBytes(size)) = (conversion, physical) {
            let mut all: Vec<Vec<u8>> = texts.iter().filter(|text| text.len() == size).map(|text| text.to_vec()).collect();
            all.sort_unstable();
            return Some(Values::new(Wanted::Bytes(all)));
        }
        // Others look different in memory.
        let is_same = matches!(ty, Type::Text | Type::Json) && physical == Physical::Bytes;
        is_same.then(|| Values::new(Wanted::Bytes(texts.iter().map(|text| text.to_vec()).collect())))
    }

    fn of_numbers(numbers: &[i64], ty: Type, physical: Physical, conversion: Option<Conversion>) -> Option<Values> {
        // Equal floats can have different bits, and true and false have no dictionary.
        if ty.is_float() || matches!(ty, Type::Boolean) {
            return None;
        }
        // The opposite of what happens to them when they are read.
        let stored = |number: i64| match conversion {
            None => Some(number),
            Some(Conversion::Time(TimeUnit::Milliseconds)) => (number % 1000 == 0).then_some(number / 1000),
            Some(Conversion::Unsigned32) => u32::try_from(number).ok().map(|number| number as i32 as i64),
            Some(Conversion::Unsigned64) => Some(number ^ i64::MIN),
            Some(Conversion::Time(TimeUnit::Julian) | Conversion::Uuid | Conversion::Bytes(_)) => unreachable!("they have another physical type"),
        };
        match physical {
            Physical::Int32 => {
                let numbers: Vec<i64> = numbers.iter().filter_map(|number| i32::try_from(stored(*number)?).ok()).map(|number| number as i64).collect();
                Some(Values { hashes: numbers.iter().map(|number| hash(&(*number as i32).to_le_bytes())).collect(), values: Wanted::Numbers(sorted(numbers)) })
            }
            Physical::Int64 => {
                let numbers: Vec<i64> = numbers.iter().filter_map(|number| stored(*number)).collect();
                Some(Values { hashes: numbers.iter().map(|number| hash(&number.to_le_bytes())).collect(), values: Wanted::Numbers(sorted(numbers)) })
            }
            // Decimals, with the most significant byte first.
            Physical::FixedBytes(size @ 1..=16) => {
                let bytes = |number: &i64| {
                    let all = (*number as i128).to_be_bytes();
                    let shifted = 128 - 8 * size as u32;
                    ((*number as i128) << shifted >> shifted == *number as i128).then(|| all[16 - size..].to_vec())
                };
                let mut all: Vec<Vec<u8>> = numbers.iter().filter_map(bytes).collect();
                all.sort_unstable();
                Some(Values::new(Wanted::Bytes(all)))
            }
            // These could have any number of bytes in front of them, or have an order of their own.
            Physical::FixedBytes(_) | Physical::Bytes | Physical::Int96 | Physical::Bit => None,
        }
    }

    /// Whether any of them is among the values of a dictionary.
    fn are_in(&self, dictionary: &[u8], physical: Physical) -> bool {
        let is_one = |number: i64| if let Wanted::Numbers(numbers) = &self.values { numbers.binary_search(&number).is_ok() } else { false };
        match (&self.values, physical) {
            (Wanted::Numbers(numbers), Physical::Int32) => match numbers[..] {
                [only] => dictionary.as_chunks::<4>().0.iter().any(|bytes| i32::from_le_bytes(*bytes) as i64 == only),
                _ => dictionary.as_chunks::<4>().0.iter().any(|bytes| is_one(i32::from_le_bytes(*bytes) as i64)),
            },
            (Wanted::Numbers(numbers), _) => match numbers[..] {
                [only] => dictionary.as_chunks::<8>().0.iter().any(|bytes| i64::from_le_bytes(*bytes) == only),
                _ => dictionary.as_chunks::<8>().0.iter().any(|bytes| is_one(i64::from_le_bytes(*bytes))),
            },
            (Wanted::Bytes(all), Physical::FixedBytes(size)) => dictionary.chunks_exact(size).any(|bytes| all.binary_search_by(|other| other[..].cmp(bytes)).is_ok()),
            (Wanted::Bytes(all), _) => {
                let (shortest, longest) = (all.iter().map(Vec::len).min().unwrap_or(0), all.iter().map(Vec::len).max().unwrap_or(0));
                let mut rest = dictionary;
                while let Some((len, after)) = rest.split_first_chunk::<4>() {
                    // If it's broken, whoever reads the values finds out.
                    let Some((text, after)) = after.split_at_checked(u32::from_le_bytes(*len) as usize) else { return true };
                    if (shortest..=longest).contains(&text.len()) && all.binary_search_by(|other| other[..].cmp(text)).is_ok() {
                        return true;
                    }
                    rest = after;
                }
                false
            }
        }
    }
}

fn sorted(mut numbers: Vec<i64>) -> Vec<i64> {
    numbers.sort_unstable();
    numbers
}

/// Where the parts of a filter are in the file.
#[derive(Clone)]
struct Filter {
    header: Range<u64>,
    blocks: Range<u64>,
}

impl Filter {
    fn new(range: Range<u64>) -> Option<Filter> {
        // The header has less than 32 bytes, and after that come whole blocks.
        let header = (range.end - range.start) % BLOCK as u64;
        let blocks = range.start + header..range.end;
        (header > 0 && !blocks.is_empty()).then_some(Filter { header: range.start..blocks.start, blocks })
    }

    fn block(&self, number: usize) -> Range<u64> {
        let start = self.blocks.start + (number * BLOCK) as u64;
        start..start + BLOCK as u64
    }
}

/// Whether it's a header that says that so many bytes come after it, and that everything is as we know it.
fn is_usual_header(header: &[u8], len: usize) -> bool {
    catch(|| Ok(has_usual_kinds(header, len))).unwrap_or(false)
}

/// Panics if it's broken.
fn has_usual_kinds(header: &[u8], len: usize) -> bool {
    let mut r = Reader::new(header);
    let (mut size, mut kinds) = (0, 0);
    let mut field = Field::default();
    while r.next(&mut field) {
        if field.id == 1 {
            size = r.zigzag();
            continue;
        }
        // The algorithm, the hash and the compression each have a struct with a single field, whose number says which one it is.
        let mut kind = Field::default();
        while r.next(&mut kind) {
            kinds += (kind.id == 1) as usize;
            r.skip(kind.kind);
        }
    }
    kinds == 3 && size == len as i64
}

/// Whether any of these values may be in a column.
pub struct Question {
    filter: Filter,
    values: Arc<Values>,
    /// How many bytes nobody has to read if it's none of them.
    needed: usize,
}

impl Question {
    /// If the filter is in memory already, the answer. Then asking costs nothing.
    pub fn ask_now(&self, file: &dyn Storage) -> Option<bool> {
        let bytes = file.cached(self.filter.header.start..self.filter.blocks.end, 0)?;
        let (header, blocks) = bytes.split_at((self.filter.blocks.start - self.filter.header.start) as usize);
        Some(!is_usual_header(header, blocks.len()) || self.values.hashes.iter().any(|hash| may_have(&blocks.as_chunks().0[place(*hash, blocks.len() / BLOCK)], *hash)))
    }

    pub fn is_worth_reading(&self, file: &dyn Storage) -> bool {
        let size = (self.filter.blocks.end - self.filter.header.start) as usize;
        let read = if self.values.hashes.len() <= FEW_VALUES { size.min(4096) } else { size };
        self.needed >= read * LEAST_SAVED && (!file.is_remote() || self.needed >= LEAST_REMOTE)
    }

    /// If the filter can't be read, a value may be there.
    pub async fn ask(&self, file: &dyn Storage) -> bool {
        let Question { filter, values, .. } = self;
        let count = (filter.blocks.end - filter.blocks.start) as usize / BLOCK;
        let places: Vec<usize> = values.hashes.iter().map(|hash| place(*hash, count)).collect();
        let are_few = places.len() <= FEW_VALUES;
        let of_blocks = if are_few { places.iter().map(|place| filter.block(*place)).collect() } else { vec![filter.blocks.clone()] };
        let ranges = [filter.header.clone()].into_iter().chain(of_blocks).map(|range| (range.clone(), vec![0; (range.end - range.start) as usize]));
        let Ok(read) = file.read(ranges.collect()).await else { return true };
        if !is_usual_header(&read[0], count * BLOCK) {
            return true;
        }
        let block = |number: usize| if are_few { read[1 + number].as_chunks().0[0] } else { read[1].as_chunks().0[places[number]] };
        values.hashes.iter().enumerate().any(|(number, hash)| may_have(&block(number), *hash))
    }
}

impl<'a> Page<'a> {
    /// From then on, its data isn't compressed.
    fn decompress(&mut self, buffer: &mut PageBuffer, memory: &ReadMemory) {
        if self.codec.is_some() {
            let data = unsafe { Content::whole(self, buffer, memory) }.all();
            (self.codec, self.data, self.after) = (None, data, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The random files of the tests have all of these, but this says exactly what's looked for.
    #[test]
    fn numbers_as_files_have_them() {
        let millis = Some(Conversion::Time(TimeUnit::Milliseconds));
        let cases: [(i64, Physical, Option<Conversion>, Option<Vec<u8>>); 12] = [
            (-7, Physical::Int32, None, Some((-7i32).to_le_bytes().to_vec())),
            (1 << 31, Physical::Int32, None, None),
            (-7, Physical::Int64, None, Some((-7i64).to_le_bytes().to_vec())),
            (5_000, Physical::Int64, millis, Some(5i64.to_le_bytes().to_vec())),
            (5_000, Physical::Int32, millis, Some(5i32.to_le_bytes().to_vec())),
            // No number of milliseconds is that.
            (5_001, Physical::Int64, millis, None),
            (u32::MAX as i64, Physical::Int32, Some(Conversion::Unsigned32), Some(vec![0xff; 4])),
            (-1, Physical::Int32, Some(Conversion::Unsigned32), None),
            (i64::MIN + 5, Physical::Int64, Some(Conversion::Unsigned64), Some(5u64.to_le_bytes().to_vec())),
            (-2, Physical::FixedBytes(3), None, Some(vec![0xff, 0xff, 0xfe])),
            (1 << 23, Physical::FixedBytes(3), None, None),
            (300, Physical::FixedBytes(16), None, Some([vec![0; 14], vec![1, 44]].concat())),
        ];
        for (number, physical, conversion, expected) in cases {
            let values = Values::of_numbers(&[number], Type::Int64, physical, conversion).unwrap();
            assert_eq!(values.hashes, expected.iter().map(|bytes| hash(bytes)).collect::<Vec<_>>(), "{number} as {physical:?}, {conversion:?}");
            let other = vec![0x55; expected.as_ref().map_or(4, Vec::len)];
            assert!(!values.are_in(&other, physical));
            if let Some(expected) = expected {
                assert!(values.are_in(&[&other[..], &expected].concat(), physical));
            }
        }
        assert!(Values::of_numbers(&[0], Type::Float64, Physical::Int64, None).is_none());
    }

    #[test]
    fn headers_of_filters() {
        // The size, and three structs with a single field.
        let header = |size: u8, kind: u8| [&[0x15, 2 * size][..], &[0x1c, kind << 4 | 12, 0, 0], &[0x1c, 0x1c, 0, 0], &[0x1c, 0x1c, 0, 0], &[0]].concat();
        assert!(is_usual_header(&header(32, 1), 32));
        // Another size, another algorithm, and one that ends too early.
        assert!(!is_usual_header(&header(32, 1), 64));
        assert!(!is_usual_header(&header(32, 2), 32));
        assert!(!is_usual_header(&header(32, 1)[..7], 32));
        assert_eq!(Filter::new(100..100 + 15 + 64).map(|filter| (filter.header.clone(), filter.block(1))), Some((100..115, 147..179)));
        assert!(Filter::new(100..164).is_none() && Filter::new(100..115).is_none());
    }
}
