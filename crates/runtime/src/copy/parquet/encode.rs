//! Turns the rows of a row group into bytes, one column after the other.
//!
//! Each column gets a dictionary if that makes it smaller, and it's only compressed if that does as well.

use super::{
    super::texts::{Numbered, Texts},
    columns::{Column, Piece, Values},
    delta,
    dictionary::{self, Dictionary},
    hybrid,
    schema::{Around, ColumnChunk, Leaf, Physical, RowGroup},
    snappy,
    thrift::Struct,
};
use crate::{broken::fail, compress::zstd, sink::BATCH};
use compiler::{Compression, DAY, ParquetOptions, Type, intervals, large, lists::{Item, List}, parts_of_interval, unsigned};
use std::{mem::take, ops::Range};

/// How many rows a page has, unless they are long. Readers can skip pages on their own, and a batch of ours never is in two of them.
const PAGE: usize = 10 * BATCH;

/// How many bytes a page with texts should have at most, and how many at once are fine if a few rows have more.
const LARGE_PAGE: usize = 1 << 20;
const LARGEST_STEP: usize = 1 << 24;

/// Larger dictionaries don't fit into the caches of whoever reads the file.
const MOST_DIFFERENT: usize = 1 << 17;
const LARGEST_DICTIONARY: usize = 1 << 24;

/// Longer texts are cut in the statistics.
const LONGEST_BOUND: usize = 256;

/// How many values show which encoding is the best one, from how many places. Rows next to each other are often alike, so a single place can be misleading.
const SAMPLE: usize = 4096;
const SAMPLED_PLACES: usize = 8;

/// How the values of a column are written.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Encoding {
    Plain,
    Dictionary,
    /// The differences between numbers.
    Differences,
    /// The lengths of texts first, as differences, and then all of their bytes.
    Lengths,
    /// The first bytes of all floats, then the second ones, and so on. That only helps to compress them.
    Split,
}

impl Encoding {
    fn number(self) -> i32 {
        match self {
            Encoding::Plain => PLAIN,
            Encoding::Dictionary => 8,
            Encoding::Differences => 5,
            Encoding::Lengths => 6,
            Encoding::Split => 9,
        }
    }
}

/// Numbers in `parquet.thrift`.
const PLAIN: i32 = 0;
const RLE: i32 = 3;
const UNCOMPRESSED: i32 = 0;
const SNAPPY: i32 = 1;
const ZSTD: i32 = 6;
const DATA_PAGE: i32 = 0;
const DICTIONARY_PAGE: i32 = 2;

/// A finished row group.
pub struct Encoded {
    pub bytes: Vec<u8>,
    pub group: RowGroup,
    /// Whether all texts of each column are valid UTF-8.
    pub are_texts: Vec<bool>,
}

/// The values of a column, without any lists and structs around them.
struct Flat {
    ty: Type,
    physical: Physical,
    values: Values,
    /// Whether each value is there, and otherwise, how much of what's around it. `None` if all are.
    definition: Option<Vec<u8>>,
    /// For each value in a list, whether it goes on or a new one starts.
    repetition: Option<Vec<u8>>,
    /// The largest ones that are possible.
    most: [u8; 2],
    /// How many values there are, also those that aren't there.
    count: usize,
}

pub fn row_group(leaves: &[Leaf], pieces: &[(&Piece, Range<usize>)], options: &ParquetOptions, compression: Compression) -> Encoded {
    let rows = pieces.iter().map(|(_, rows)| rows.len()).sum();
    let mut bytes = vec![];
    let columns = leaves.iter().map(|leaf| Flat::new(leaf, pieces, rows).encode(options, compression, &mut bytes));
    let (columns, are_texts) = columns.unzip();
    Encoded { bytes, group: RowGroup { rows, start: 0, columns }, are_texts }
}

/// How the values of a result with this type are collected, given how they were last time.
pub fn start_of(ty: Type, are_different: bool) -> Values {
    if matches!(ty, Type::Text | Type::Json) && !are_different { Values::Repeated(Numbered::default(), vec![]) } else { values_for(ty) }
}

/// The same for values in lists.
fn values_for(ty: Type) -> Values {
    match Physical::of(ty) {
        _ if ty.is_text() => Values::Bytes(Texts::default()),
        Physical::Boolean | Physical::Int32 | Physical::Float => Values::Small(vec![]),
        _ => Values::Long(vec![]),
    }
}

// ---- Lists and structs ----

/// The values of lists, with everything that says where the lists start and end.
struct Levels {
    definition: Vec<u8>,
    repetition: Vec<u8>,
    values: Values,
}

/// Where a value is in what's around it.
#[derive(Clone, Copy)]
struct Place {
    /// How much of that is there.
    definition: u8,
    /// Whether it's the first value of a list, or how many lists go on.
    repetition: u8,
    /// How many lists are around it.
    lists: u8,
}

impl Levels {
    /// Adds a value, which can be a list. `structs` says for each struct that's still around it whether it's there, or has lists of that. All have their type.
    fn add(&mut self, around: &[Around], (ty, item): (Type, Option<Item>), structs: &[(Type, Option<Item>)], place: Place) {
        let Place { definition, repetition, lists } = place;
        let mut push = |more: u8| {
            self.repetition.push(repetition);
            self.definition.push(definition + more);
        };
        match around {
            [] => {
                push(item.is_some() as u8);
                match (item, &mut self.values) {
                    (None, _) => {}
                    (Some(Item::Number(number)), Values::Small(values)) => values.push(number as i32),
                    (Some(Item::Number(number)), Values::Long(values)) => values.push(number),
                    (Some(Item::Bytes(bytes)), Values::Bytes(texts)) => texts.push(bytes),
                    _ => unreachable!("they were made for this type"),
                }
            }
            [Around::Struct(_), rest @ ..] => match structs[0].1 {
                None => push(0),
                Some(_) => self.add(rest, (ty, item), &structs[1..], Place { definition: definition + 1, ..place }),
            },
            [Around::List, rest @ ..] => {
                let Some((of, values)) = as_list(ty, item) else { return push(0) };
                if values.is_empty() {
                    return push(1);
                }
                // They all have as many values.
                let structs: Vec<_> = structs.iter().map(|(ty, item)| as_list(*ty, *item).expect("it's there as well")).collect();
                let mut of_value: Vec<(Type, Option<Item>)> = vec![];
                for (number, item) in values.iter().enumerate() {
                    of_value.clear();
                    of_value.extend(structs.iter().map(|(of, list)| (*of, list.get(number))));
                    let repetition = if number == 0 { repetition } else { lists + 1 };
                    self.add(rest, (of, item), &of_value, Place { definition: definition + 2, repetition, lists: lists + 1 });
                }
            }
        }
    }
}

impl Flat {
    fn new(leaf: &Leaf, pieces: &[(&Piece, Range<usize>)], rows: usize) -> Flat {
        let ty = leaf.ty;
        let physical = Physical::of(ty);
        let column = Column::gather(pieces, leaf.column);
        let structs: Vec<Column> = leaf.around.iter().filter_map(|around| if let Around::Struct(column) = around { Some(Column::gather(pieces, *column)) } else { None }).collect();
        let lists = leaf.around.len() - structs.len();
        let most = [(2 * lists + structs.len() + 1) as u8, lists as u8];
        if lists == 0 {
            // Without a struct, its fields are null as well.
            let mut present: Vec<Vec<bool>> = structs.into_iter().chain([column.clone()]).filter_map(|column| column.present).collect();
            let always = most[0] - present.len() as u8;
            let definition = present.pop().map(|last| {
                let mut levels: Vec<u8> = last.into_iter().map(|present| always + present as u8).collect();
                present.iter().for_each(|present| levels.iter_mut().zip(present).for_each(|(level, present)| *level += *present as u8));
                levels
            });
            return Flat { ty, physical, values: stored(column.values, ty, physical), definition, repetition: None, most, count: rows };
        }
        // The columns before the first list have a value for each row, and all others a list.
        let mut columns: Vec<(Type, Items)> = vec![];
        let mut seen = 0;
        let mut structs = structs.iter();
        for around in &leaf.around {
            match around {
                Around::List => seen += 1,
                Around::Struct(_) => columns.push((in_lists(Type::Boolean, seen), Items::new(structs.next().expect("there's one for each")))),
            }
        }
        let mut items = (in_lists(ty, lists), Items::new(&column));
        let mut levels = Levels { definition: vec![], repetition: vec![], values: values_for(ty) };
        let mut of_row: Vec<(Type, Option<Item>)> = vec![];
        for row in 0..rows {
            of_row.clear();
            of_row.extend(columns.iter_mut().map(|(ty, items)| (*ty, items.next(row))));
            levels.add(&leaf.around, (items.0, items.1.next(row)), &of_row, Place { definition: 0, repetition: 0, lists: 0 });
        }
        let Levels { definition, repetition, values } = levels;
        let count = definition.len();
        Flat { ty, physical, values: stored(values, ty, physical), definition: Some(definition), repetition: Some(repetition), most, count }
    }

    /// The pages: which places each of them has, and which of the values. A list is never in two of them. If texts are written as they are, a page has fewer of them if
    /// they are long.
    fn pages(&self, texts: Option<&Texts>) -> Vec<[Range<usize>; 2]> {
        let (mut pages, mut start, mut first) = (vec![], 0, 0);
        // Where some of the next places end, and how many values and bytes are in there.
        let next = |from: usize, first: usize, count: usize| {
            let mut end = (from + count).min(self.count);
            if let Some(repetition) = &self.repetition {
                end += repetition[end..].iter().take_while(|level| **level > 0).count();
            }
            let values = self.definition.as_ref().map_or(end - from, |levels| levels[from..end].iter().map(|level| (*level == self.most[0]) as usize).sum());
            (end, values, texts.map_or(0, |texts| texts.size(first..first + values)))
        };
        while start < self.count || pages.is_empty() {
            let (mut end, mut count, mut size, mut step) = (start, 0, 0, BATCH);
            while end < self.count && end - start < PAGE {
                let (after, values, bytes) = next(end, first + count, step);
                if bytes > LARGEST_STEP && step > 1 {
                    step /= 2;
                    continue;
                }
                if end > start && size + bytes > LARGE_PAGE {
                    break;
                }
                (end, count, size) = (after, count + values, size + bytes);
            }
            pages.push([start..end, first..first + count]);
            (start, first) = (end, first + count);
        }
        pages
    }

    /// Adds the column to `out`. Also returns whether it's valid text.
    fn encode(mut self, options: &ParquetOptions, compression: Compression, out: &mut Vec<u8>) -> (ColumnChunk, bool) {
        let bounds = Bounds::of(&self.values, self.ty, self.physical);
        let mut dictionary = self.dictionary(&bounds);
        if dictionary.is_none() {
            self.values = take(&mut self.values).plain();
        }
        let encoding = self.best_encoding(&dictionary, options, compression);
        dictionary = dictionary.filter(|_| encoding == Encoding::Dictionary);
        // Texts of a dictionary are all that there are.
        let different = if let Some(Dictionary { values: Values::Bytes(texts), .. }) = &dictionary { Some(texts) } else if let Values::Bytes(texts) = &self.values { Some(texts) } else { None };
        let of_texts = different.filter(|_| self.physical == Physical::Bytes);
        let is_text = of_texts.is_none_or(are_valid);
        let statistics = match of_texts {
            Some(texts) => bounds_of_texts(texts, is_text),
            None => bounds.map(|bounds| bounds.bytes(self.physical)),
        };

        let mut pages: Vec<Page> = vec![];
        if let Some(Dictionary { values, .. }) = &dictionary {
            let mut body = vec![];
            plain(values, 0..values.len(), self.physical, &mut body);
            pages.push(Page { values: values.len(), is_dictionary: true, body });
        }
        let plain_texts = if let (Values::Bytes(texts), None) = (&self.values, &dictionary) { Some(texts) } else { None };
        for [places, values] in self.pages(plain_texts) {
            let mut body = vec![];
            for (levels, most) in [(&self.repetition, self.most[1]), (&self.definition, self.most[0])] {
                if most > 0 {
                    add_levels(levels.as_ref().map(|levels| &levels[places.clone()]), places.len(), most, &mut body);
                }
            }
            self.write(encoding, &dictionary, values, &mut body);
            pages.push(Page { values: places.len(), is_dictionary: false, body });
        }

        let start = out.len();
        // The largest page decides for all of them.
        let largest = pages.iter_mut().max_by_key(|page| page.body.len()).expect("there's at least one");
        let compression = if smaller(compression, &mut largest.body).is_some() { compression } else { Compression::None };
        let (mut uncompressed, mut first_page) = (0, None);
        for page in &mut pages {
            if !page.is_dictionary {
                first_page.get_or_insert(out.len());
            }
            uncompressed += page.write(encoding, compression, out);
        }
        let null_count = self.count - self.values.len();
        let statistics = Struct::default().long(3, null_count as i64).maybe(statistics, |all, Written { min, max }| {
            let is_exact = |bound: &Option<Bound>| bound.as_ref().map(|bound| bound.is_exact);
            let exact = [is_exact(&max), is_exact(&min)];
            all.maybe(max, |all, max| all.binary(5, &max.bytes))
                .maybe(min, |all, min| all.binary(6, &min.bytes))
                .maybe(exact[0], |all, is_exact| all.boolean(7, is_exact))
                .maybe(exact[1], |all, is_exact| all.boolean(8, is_exact))
        });
        let chunk = ColumnChunk {
            encodings: if encoding == Encoding::Dictionary { vec![PLAIN, RLE, encoding.number()] } else { vec![RLE, encoding.number()] },
            codec: match compression {
                Compression::None => UNCOMPRESSED,
                Compression::Snappy => SNAPPY,
                Compression::Zstd => ZSTD,
                Compression::Gzip => unreachable!("that's only for lines"),
            },
            values: self.count,
            uncompressed,
            compressed: out.len() - start,
            first_page: first_page.expect("there's always a page with values"),
            dictionary: dictionary.is_some().then_some(start),
            statistics,
        };
        (chunk, is_text)
    }

    /// Adds some of the values to a page.
    fn write(&self, encoding: Encoding, dictionary: &Option<Dictionary<Values>>, range: Range<usize>, out: &mut Vec<u8>) {
        match (encoding, &self.values) {
            (Encoding::Plain, values) => plain(values, range, self.physical, out),
            (Encoding::Dictionary, _) => {
                let Dictionary { values, codes } = dictionary.as_ref().expect("it's there then");
                let width = hybrid::width_for(values.len());
                out.push(width as u8);
                hybrid::encode(&codes[range], width, out);
            }
            (Encoding::Differences, Values::Small(numbers)) => delta::encode(&numbers[range], out),
            (Encoding::Differences, Values::Long(numbers)) if self.physical == Physical::UInt64 => {
                delta::encode(&numbers[range].iter().map(|number| unsigned(*number) as i64).collect::<Vec<_>>(), out);
            }
            (Encoding::Differences, Values::Long(numbers)) => delta::encode(&numbers[range], out),
            (Encoding::Split, Values::Small(numbers)) => split(bytes_of(&numbers[range]), 4, out),
            (Encoding::Split, Values::Long(numbers)) => split(bytes_of(&numbers[range]), 8, out),
            (Encoding::Lengths, Values::Bytes(texts)) => {
                let lengths: Vec<i32> = range.clone().map(|number| length(texts.size(number..number + 1))).collect();
                delta::encode(&lengths, out);
                out.extend_from_slice(&texts.bytes[texts.start(range.start)..texts.start(range.end)]);
            }
            _ => unreachable!("it isn't one of the choices for these"),
        }
    }

    /// Tries all encodings that make sense for the type on some of the values. The smallest one wins, but the unusual ones have to save something.
    fn best_encoding(&self, dictionary: &Option<Dictionary<Values>>, options: &ParquetOptions, compression: Compression) -> Encoding {
        let usual = if dictionary.is_some() { Encoding::Dictionary } else { Encoding::Plain };
        let other = match (self.physical, usual) {
            _ if !options.has_new_encodings || self.values.len() == 0 => return usual,
            (Physical::Int32 | Physical::Int64 | Physical::UInt64, _) => Encoding::Differences,
            (Physical::Float | Physical::Double, Encoding::Plain) => Encoding::Split,
            (Physical::Bytes, Encoding::Plain) => Encoding::Lengths,
            _ => return usual,
        };
        let count = self.values.len();
        let places = if count > SAMPLE { SAMPLED_PLACES } else { 1 };
        let samples = (0..places).map(|place| count * place / places).map(|start| start..(start + SAMPLE / places).min(count));
        let cost = |encoding: Encoding| {
            let mut body = vec![];
            samples.clone().for_each(|range| self.write(encoding, dictionary, range, &mut body));
            let mut size = smaller(compression, &mut body).map_or(16 * body.len(), |compressed| 18 * compressed);
            if encoding == Encoding::Dictionary && let Some(Dictionary { values, .. }) = dictionary {
                let mut all = vec![];
                plain(values, 0..values.len(), self.physical, &mut all);
                size += 16 * all.len() * count.min(SAMPLE) / count;
            }
            size
        };
        if cost(other) * 17 / 16 < cost(usual) { other } else { usual }
    }

    /// `None` if the column is smaller without one.
    fn dictionary(&self, bounds: &Option<Bounds>) -> Option<Dictionary<Values>> {
        let count = self.values.len();
        // With more than that, readers are faster without one, too.
        let most = (count / 5).min(MOST_DIFFERENT);
        let range = if let Some(Bounds::Numbers { min, max }) = bounds { (*min, *max) } else { (i64::MIN, i64::MAX) };
        let bytes = match &self.values {
            Values::Repeated(different, numbers) => numbers.iter().map(|number| different.texts.size(*number as usize..*number as usize + 1)).sum(),
            Values::Bytes(texts) => texts.bytes.len(),
            _ => 0,
        };
        let most_bytes = (bytes / 2).min(LARGEST_DICTIONARY);
        let found = match &self.values {
            Values::Repeated(different, _) if different.texts.len() > most || different.texts.bytes.len() > most_bytes => return None,
            Values::Repeated(different, numbers) => Some(Dictionary { values: Values::Bytes(different.texts.clone()), codes: numbers.clone() }),
            Values::Small(_) if self.physical == Physical::Boolean => return None,
            Values::Small(numbers) => dictionary::of_numbers(numbers, range, most).map(|Dictionary { values, codes }| Dictionary { values: Values::Small(values), codes }),
            Values::Long(numbers) => dictionary::of_numbers(numbers, range, most).map(|Dictionary { values, codes }| Dictionary { values: Values::Long(values), codes }),
            Values::Bytes(texts) => dictionary::of_texts(texts, most, most_bytes).map(|Dictionary { values, codes }| Dictionary { values: Values::Bytes(values), codes }),
        }?;
        let bits = hybrid::width_for(found.values.len()) as usize * count;
        let size = |values: &Values| match values {
            Values::Small(numbers) => 4 * numbers.len(),
            Values::Long(numbers) => 8 * numbers.len(),
            Values::Bytes(texts) => texts.bytes.len() + if self.physical == Physical::Bytes { 4 * texts.len() } else { 0 },
            Values::Repeated(_, numbers) => bytes + 4 * numbers.len(),
        };
        (size(&found.values) + bits / 8 < size(&self.values)).then_some(found)
    }
}

/// The same values the way the file has them, if that's different.
fn stored(values: Values, ty: Type, physical: Physical) -> Values {
    let Physical::Fixed(len) = physical else { return values };
    let mut fixed = Texts::default();
    let mut interval = |[months, days, micros]: [i64; 3]| {
        // If that's more milliseconds than there's room for, whole days of them are among the days.
        let (days, micros) = if micros / 1000 <= u32::MAX as i64 { (days, micros) } else { (days + micros / DAY, micros % DAY) };
        let part = |number: i64| u32::try_from(number).map(u32::to_le_bytes).unwrap_or_else(|_| fail(compiler::Error::Unsupported("negative intervals in Parquet files. As text, they can be written".into()).into()));
        fixed.push(&[months, days, micros / 1000].map(part).concat());
    };
    match (&values, ty) {
        (Values::Bytes(texts), Type::Interval(_)) => texts.iter().for_each(|bytes| interval(intervals::unpacked(bytes))),
        (Values::Small(numbers), Type::Interval(kind)) => numbers.iter().for_each(|number| interval(parts_of_interval(*number as i64, kind))),
        (Values::Long(numbers), Type::Interval(kind)) => numbers.iter().for_each(|number| interval(parts_of_interval(*number, kind))),
        (Values::Bytes(texts), _) => texts.iter().for_each(|bytes| fixed.push(&large::from_bytes(bytes).to_be_bytes()[16 - len..])),
        (Values::Long(numbers), _) => numbers.iter().for_each(|number| fixed.push(&(*number as i128).to_be_bytes()[16 - len..])),
        _ => unreachable!("only these have a fixed number of bytes"),
    }
    Values::Bytes(fixed)
}

/// The type of its values, and the list.
fn as_list(ty: Type, item: Option<Item>) -> Option<(Type, List)> {
    if let (Type::List(of), Some(Item::Bytes(bytes))) = (ty, item) { Some((*of, List::new(*of, bytes))) } else { None }
}

/// Lists within each other with values of a type.
fn in_lists(ty: Type, depth: usize) -> Type {
    (0..depth).fold(ty, |ty, _| Type::list(ty))
}

/// The values of a column, row by row.
struct Items<'a> {
    column: &'a Column,
    /// The next one that isn't null.
    next: usize,
}

impl<'a> Items<'a> {
    fn new(column: &'a Column) -> Self {
        Items { column, next: 0 }
    }

    /// The rows have to come in order.
    fn next(&mut self, row: usize) -> Option<Item<'a>> {
        if self.column.present.as_ref().is_some_and(|present| !present[row]) {
            return None;
        }
        self.next += 1;
        Some(match &self.column.values {
            Values::Small(numbers) => Item::Number(numbers[self.next - 1] as i64),
            Values::Long(numbers) => Item::Number(numbers[self.next - 1]),
            Values::Bytes(texts) => Item::Bytes(texts.get(self.next - 1)),
            Values::Repeated(..) => unreachable!("lists aren't stored like that"),
        })
    }
}

/// Adds values as they are.
fn plain(values: &Values, range: Range<usize>, physical: Physical, out: &mut Vec<u8>) {
    match values {
        Values::Small(numbers) if physical == Physical::Boolean => {
            out.extend(numbers[range].chunks(8).map(|bits| bits.iter().rev().fold(0, |byte, bit| byte << 1 | *bit as u8)));
        }
        Values::Small(numbers) => out.extend_from_slice(bytes_of(&numbers[range])),
        Values::Long(numbers) if physical == Physical::UInt64 => out.extend(numbers[range].iter().flat_map(|number| unsigned(*number).to_le_bytes())),
        Values::Long(numbers) => out.extend_from_slice(bytes_of(&numbers[range])),
        Values::Bytes(texts) => {
            let mut start = texts.start(range.start);
            if let Physical::Fixed(_) = physical {
                out.extend_from_slice(&texts.bytes[start..texts.start(range.end)]);
                return;
            }
            for end in &texts.ends[range] {
                out.extend_from_slice(&((end - start) as u32).to_le_bytes());
                out.extend_from_slice(&texts.bytes[start..*end]);
                start = *end;
            }
        }
        Values::Repeated(..) => unreachable!("these have a dictionary"),
    }
}

/// ARM64 stores numbers the way that files do.
fn bytes_of<T: Copy>(numbers: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(numbers.as_ptr().cast(), size_of_val(numbers)) }
}

/// Adds repetition or definition levels. Without any, all of them are the largest one.
fn add_levels(levels: Option<&[u8]>, count: usize, most: u8, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend([0; 4]);
    let width = u8::BITS - most.leading_zeros();
    match levels {
        Some(levels) => hybrid::encode(levels, width, out),
        None => {
            super::thrift::varint(out, count as u64 * 2);
            out.push(most);
        }
    }
    let len = (out.len() - start - 4) as u32;
    out[start..start + 4].copy_from_slice(&len.to_le_bytes());
}

/// Without compression, nothing is added to `out`. The input only needs to be changed to have some room after its end.
fn compress(compression: Compression, input: &mut Vec<u8>, out: &mut Vec<u8>) {
    match compression {
        Compression::Snappy => snappy::compress(input, out),
        Compression::Zstd => zstd::compress(input, out),
        Compression::None | Compression::Gzip => {}
    }
}

/// The size after compressing, if that saves enough to be worth it.
fn smaller(compression: Compression, body: &mut Vec<u8>) -> Option<usize> {
    let mut compressed = vec![];
    compress(compression, body, &mut compressed);
    (compression != Compression::None && compressed.len() < body.len() / 16 * 15).then_some(compressed.len())
}

/// How the format writes a length. Only a single text can be too long for that.
fn length(bytes: usize) -> i32 {
    i32::try_from(bytes).unwrap_or_else(|_| fail(compiler::Error::Unsupported("a text with more than 2 GB in a Parquet file".into()).into()))
}

/// Puts all first bytes of numbers with so many bytes next to each other, then all second ones, and so on.
fn split(bytes: &[u8], width: usize, out: &mut Vec<u8>) {
    (0..width).for_each(|place| out.extend(bytes[place..].iter().step_by(width)));
}

struct Page {
    values: usize,
    is_dictionary: bool,
    body: Vec<u8>,
}

impl Page {
    /// Returns how many bytes it would have without compression.
    fn write(&mut self, encoding: Encoding, compression: Compression, out: &mut Vec<u8>) -> usize {
        let mut compressed = vec![];
        compress(compression, &mut self.body, &mut compressed);
        let body = if compression == Compression::None { &self.body } else { &compressed };
        let (values, [len, stored]) = (self.values as i32, [self.body.len(), body.len()].map(length));
        let header = Struct::default().int(1, if self.is_dictionary { DICTIONARY_PAGE } else { DATA_PAGE }).int(2, len).int(3, stored);
        let header = if self.is_dictionary {
            header.structure(7, Struct::default().int(1, values).int(2, PLAIN))
        } else {
            header.structure(5, Struct::default().int(1, values).int(2, encoding.number()).int(3, RLE).int(4, RLE))
        };
        let header = header.finish();
        out.extend_from_slice(&header);
        out.extend_from_slice(body);
        header.len() + self.body.len()
    }
}

// ---- Statistics ----

/// The smallest and the largest value.
#[derive(Clone, Copy)]
enum Bounds {
    Numbers { min: i64, max: i64 },
    Floats { min: f64, max: f64 },
    Large { min: i128, max: i128 },
}

struct Bound {
    bytes: Vec<u8>,
    is_exact: bool,
}

/// How the statistics have them.
struct Written {
    min: Option<Bound>,
    max: Option<Bound>,
}

fn range<T: Copy + PartialOrd>(mut values: impl Iterator<Item = T>) -> Option<(T, T)> {
    let first = values.next()?;
    Some(values.fold((first, first), |(min, max), value| (if value < min { value } else { min }, if value > max { value } else { max })))
}

impl Bounds {
    /// Not for text. There are none if nothing is known about the order, such as for `NaN`.
    fn of(values: &Values, ty: Type, physical: Physical) -> Option<Bounds> {
        let of_floats = |floats: &mut dyn Iterator<Item = f64>| {
            let mut has_nan = false;
            let (min, max) = range(floats.inspect(|float| has_nan |= float.is_nan()))?;
            // Both zeros are the same, so there may be another one than the one that was found.
            (!has_nan).then_some(Bounds::Floats { min: if min == 0.0 { -0.0 } else { min }, max: if max == 0.0 { 0.0 } else { max } })
        };
        let of_numbers = |(min, max): (i64, i64)| Bounds::Numbers { min, max };
        match (values, physical) {
            (Values::Small(numbers), Physical::Float) => of_floats(&mut numbers.iter().map(|bits| f32::from_bits(*bits as u32) as f64)),
            (Values::Long(numbers), Physical::Double) => of_floats(&mut numbers.iter().map(|bits| f64::from_bits(*bits as u64))),
            (Values::Small(numbers), _) => range(numbers.iter().copied()).map(|(min, max)| of_numbers((min as i64, max as i64))),
            (Values::Long(numbers), _) => range(numbers.iter().copied()).map(of_numbers),
            (Values::Bytes(texts), Physical::Fixed(len)) if matches!(ty, Type::Decimal { .. } | Type::LargeDecimal { .. }) => {
                let number = |bytes: &[u8]| bytes.iter().fold(0i128, |number, byte| number << 8 | *byte as i128) << (128 - 8 * len) >> (128 - 8 * len);
                range(texts.iter().map(number)).map(|(min, max)| Bounds::Large { min, max })
            }
            _ => None,
        }
    }

    fn bytes(self, physical: Physical) -> Written {
        let of_number = |number: i64| match physical {
            Physical::Boolean => vec![number as u8],
            Physical::Int32 => (number as i32).to_le_bytes().to_vec(),
            Physical::UInt64 => unsigned(number).to_le_bytes().to_vec(),
            _ => number.to_le_bytes().to_vec(),
        };
        let of_float = |float: f64| if physical == Physical::Float { (float as f32).to_le_bytes().to_vec() } else { float.to_le_bytes().to_vec() };
        let of_large = |number: i128| if let Physical::Fixed(len) = physical { number.to_be_bytes()[16 - len..].to_vec() } else { unreachable!("they all have as many bytes") };
        let (min, max) = match self {
            Bounds::Numbers { min, max } => (of_number(min), of_number(max)),
            Bounds::Floats { min, max } => (of_float(min), of_float(max)),
            Bounds::Large { min, max } => (of_large(min), of_large(max)),
        };
        let exact = |bytes: Vec<u8>| Some(Bound { bytes, is_exact: true });
        Written { min: exact(min), max: exact(max) }
    }
}

/// Whether each of them is valid UTF-8. That's the case if all together are, and none of them starts in the middle of a character.
fn are_valid(texts: &Texts) -> bool {
    let is_middle = |start: &usize| texts.bytes.get(*start).is_some_and(|byte| byte & 0xc0 == 0x80);
    std::str::from_utf8(&texts.bytes).is_ok() && !texts.ends.iter().any(is_middle)
}

fn bounds_of_texts(texts: &Texts, are_valid: bool) -> Option<Written> {
    let (min, max) = range(texts.iter())?;
    let cut = |text: &[u8]| {
        let is_end = |at: &usize| !are_valid || text[*at] & 0xc0 != 0x80;
        (1..=LONGEST_BOUND).rev().find(is_end).map_or(vec![], |at| text[..at].to_vec())
    };
    let min = if min.len() <= LONGEST_BOUND { Bound { bytes: min.to_vec(), is_exact: true } } else { Bound { bytes: cut(min), is_exact: false } };
    let max = if max.len() <= LONGEST_BOUND { Some(Bound { bytes: max.to_vec(), is_exact: true }) } else {
        // The next larger one that's still valid text.
        let mut bytes = cut(max);
        while bytes.last().is_some_and(|byte| *byte >= 0x7f) {
            bytes.pop();
        }
        bytes.last_mut().map(|last| *last += 1).map(|()| Bound { bytes, is_exact: false })
    };
    Some(Written { min: Some(min), max })
}

