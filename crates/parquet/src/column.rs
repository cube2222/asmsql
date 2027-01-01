//! Reads a column with numbers in batches: decompresses its pages, and runs the generated kernels on them.

use super::{
    content::{Content, FIRST_STEP, MOST, PADDING, PageBuffer},
    metadata::{Encoding, Page, PageKind, Physical, big_endian},
    pages::{Ahead, Pages},
    runs::{Definition, Levels},
    strings::{StringBuffers, Strings},
    thrift::Reader,
};
use kernels::{
    cached::decode,
    generate::{decode::{Conversion, Decoder, DeltaState, MAX_CODE_WIDTH, MAX_DECIMAL_BYTES, TimeUnit}, levels::PACKED_SLACK},
    pick::{bits_at, find_present, pick_at},
};
use extension::{BATCH, Buffer, Bytes, ColumnBatch, ColumnType, NumberDictionary, ROWS_PER_STEP, ReadMemory, require};
use std::{
    array::from_fn,
    ptr::{null, null_mut},
    slice::from_raw_parts,
};

/// Buffers for reading one column, which are reused for all morsels.
#[derive(Default)]
pub struct Buffers {
    /// The dictionary as it's stored, and its values.
    dictionary_page: PageBuffer,
    dictionary: Buffer<u8>,
    levels: Buffer<u8>,
    page: PageBuffer,
    ahead: Ahead,
    /// A page whose values have their bytes in different places, if it wasn't all in one piece.
    split: Buffer<u8>,
    /// For decimals with an encoding for strings.
    strings: StringBuffers,
    /// Stored values that weren't all in one piece.
    stored: Vec<u8>,
    /// The values of a batch, without gaps for nulls.
    values: Vec<u8>,
    /// The values of a batch at their rows.
    expanded: Vec<u8>,
    valid: Vec<u8>,
    /// If only some of the rows are read: where their values are, the values themselves, and which rows have one.
    positions: Vec<u32>,
    picked: Vec<u8>,
    picked_valid: Vec<u8>,
    /// The number of the last dictionary.
    dictionaries: u64,
}

pub struct ColumnReader<'a> {
    ty: ColumnType,
    physical: Physical,
    conversion: Option<Conversion>,
    /// Without them, there are no nulls.
    levels_mean: Option<Definition>,
    /// The pages after `open`.
    pages: Pages<'a>,
    open: Option<OpenPage<'a>>,
    dictionary: Dictionary<'a>,
    memory: &'a ReadMemory<'a>,
    levels: &'a mut Buffer<u8>,
    page: &'a mut PageBuffer,
    split: &'a mut Buffer<u8>,
    strings: &'a mut StringBuffers,
    stored: &'a mut Vec<u8>,
    values: &'a mut [u8],
    expanded: &'a mut [u8],
    valid: &'a mut [u8],
    positions: &'a mut Vec<u32>,
    picked: &'a mut [u8],
    picked_valid: &'a mut Vec<u8>,
}

/// Part of a buffer that starts at a cache line, so that no vector is in two of them.
fn aligned(buffer: &mut Vec<u8>, len: usize) -> &mut [u8] {
    buffer.resize(len + 63, 0);
    let start = buffer.as_ptr().align_offset(64);
    &mut buffer[start..start + len]
}

/// The values that codes stand for. It's only read if a page needs it.
struct Dictionary<'a> {
    page: Option<Page<'a>>,
    page_buffer: &'a mut PageBuffer,
    buffer: &'a mut Buffer<u8>,
    memory: &'a ReadMemory<'a>,
    /// Where the values are, and how many.
    start: *const u8,
    count: usize,
    /// For how many codes there's something at their place, and for how many there's room. What comes after the values are zeros, or
    /// something else from the file.
    readable: usize,
    room: usize,
    /// Whether somebody may still have the address of the entries, so that they have to stay there.
    is_shared: bool,
    /// Whoever wants something for each entry can tell from this whether it's still the same one.
    number: u64,
    /// What the values are replaced by, see [`ColumnReader::read_as`].
    in_place: Option<InPlace>,
}

/// What rows get in place of the entry of their code.
#[derive(Clone, Copy)]
enum InPlace {
    /// One of so many numbers.
    Numbers(*const u32, usize),
    /// The code, which is below this one.
    Code(usize),
}

/// Where to look up codes.
#[derive(Clone, Copy)]
enum Entries {
    /// Every code with the width of the page has its place.
    All(*const u8),
    /// Codes have to be compared with their number first. Then only they are needed if there's null.
    Some(*const u8, usize),
    /// Only the codes are needed.
    Codes,
}

/// How many times more codes than values there can be before it's better to compare all of them with the number of values.
const MANY_CODES: usize = 4;
/// A dictionary can always be as large as this.
const SMALL_DICTIONARY: usize = 4 << 10;

impl Dictionary<'_> {
    fn load(&mut self, ty: ColumnType, physical: Physical, stored: &mut Vec<u8>) {
        let Some(page) = self.page.take() else { return };
        let (width, encoded) = (ty.width(), Encoded::plain(ty, physical));
        // There's room for as much again, because the codes can usually be up to the next power of two.
        let content = unsafe { Content::with_room(&page, page.uncompressed_len, self.page_buffer, self.memory) };
        self.count = page.values;
        require(self.count <= content.len() / encoded.least_size(ty), "a dictionary has fewer values than it says");
        let mut values = Values::new(ty, encoded, content);
        if let Some(start) = values.in_place(self.count) {
            self.start = start;
            (self.readable, self.room) = match page.codec {
                // Behind it, there are other pages of the same column.
                None => (self.count + page.after / width, 0),
                Some(_) => (self.count, (self.page_buffer.end().addr() - start.addr()) / width),
            };
        } else {
            let size = (2 * self.count + 7) * width;
            self.buffer.clear();
            self.buffer.make_room(size, self.memory);
            self.buffer.resize(size, 0);
            values.read(self.count, self.buffer, stored);
            (self.start, self.readable, self.room) = (self.buffer.as_ptr(), self.count, self.buffer.len() / width);
        }
    }

    /// Makes sure that all codes with this width can be looked up, if that doesn't take much memory. So nobody has to compare them with the
    /// number of values, which is usually more than half of that.
    fn entries(&mut self, ty: ColumnType, code_width: usize) -> Entries {
        let (codes, width) = (1 << code_width, ty.width());
        match self.in_place {
            Some(InPlace::Numbers(numbers, known)) => return if codes <= known { Entries::All(numbers.cast()) } else { Entries::Some(numbers.cast(), self.count) },
            Some(InPlace::Code(most)) => return if codes <= most { Entries::Codes } else { Entries::Some(null(), self.count) },
            None => {}
        }
        let has_to_move = codes > self.readable && codes > self.room;
        if self.count == 0 || codes > (self.count * MANY_CODES).max(SMALL_DICTIONARY) || has_to_move && self.is_shared {
            return Entries::Some(self.start, self.count);
        }
        if has_to_move {
            // They can be in the same buffer already.
            let values = unsafe { from_raw_parts(self.start, self.count * width) }.to_vec();
            self.buffer.clear();
            self.buffer.make_room(codes * width, self.memory);
            self.buffer.extend(values);
            self.buffer.resize(codes * width, 0);
            (self.start, self.readable, self.room) = (self.buffer.as_ptr(), codes, codes);
        } else if codes > self.readable {
            unsafe { self.start.cast_mut().add(self.count * width).write_bytes(0, (codes - self.count) * width) };
            self.readable = codes;
        }
        Entries::All(self.start)
    }
}

/// A page that is being read.
struct OpenPage<'a> {
    /// Rows that haven't been read yet.
    rows: usize,
    levels: Option<Levels<'a>>,
    values: Values<'a>,
}

impl<'a> ColumnReader<'a> {
    pub fn new(ty: ColumnType, physical: Physical, conversion: Option<Conversion>, levels_mean: Option<Definition>, pages: Vec<Page<'a>>, buffers: &'a mut Buffers, memory: &'a ReadMemory<'a>) -> Self {
        let Buffers { dictionary_page, dictionary, levels, page, ahead, split, strings, stored, values, expanded, valid, positions, picked, picked_valid, dictionaries } = buffers;
        *dictionaries += 1;
        let values = aligned(values, (BATCH + 8) * 8 + PADDING);
        let expanded = aligned(expanded, BATCH * 8 + PADDING);
        let valid = aligned(valid, BATCH / 8 + 8);
        let picked = aligned(picked, (BATCH + 8) * 8 + PADDING);

        let mut pages = Pages::new(pages, ahead, memory);
        let dictionary = Dictionary { page: pages.dictionary(), page_buffer: dictionary_page, buffer: dictionary, memory, start: null(), count: 0, readable: 0, room: 0, is_shared: false, number: *dictionaries, in_place: None };
        ColumnReader {
            ty,
            physical,
            // This one is always converted right away.
            conversion: conversion.filter(|conversion| *conversion != Conversion::Time(TimeUnit::Julian)),
            levels_mean,
            pages,
            open: None,
            dictionary,
            memory,
            levels,
            page,
            split,
            strings,
            stored,
            values,
            expanded,
            valid,
            positions,
            picked,
            picked_valid,
        }
    }

    /// Opens the next page. Nothing of the one before can be used anymore, as its buffers are reused.
    fn next_page(&mut self) -> OpenPage<'a> {
        let page = self.pages.next(self.page);
        let (levels, content) = page.open(self.levels_mean.is_some(), self.levels, self.how(&page), self.page, self.memory);
        OpenPage { rows: page.values, levels: levels.zip(self.levels_mean).map(|(levels, mean)| Levels::new(levels, mean)), values: self.values_of(&page, content) }
    }

    /// Opens the next page of a column with lists, and returns its levels. After that, this only reads values that aren't null. With `only_levels`, there are no
    /// values to read.
    pub fn next_nested(&mut self, levels: &mut [Buffer<u8>; 2], only_levels: bool) -> Option<NestedPage<'a>> {
        let page = self.pages.next_if_any(self.page)?;
        let how = if only_levels { Opening::InSteps } else { self.how(&page) };
        let (levels, content) = page.open_nested(levels, how, self.page, self.memory);
        self.open = (!only_levels).then(|| OpenPage { rows: page.values, levels: None, values: self.values_of(&page, content) });
        Some(NestedPage { values: page.values, levels })
    }

    /// The same for vectors. What they have of earlier pages stays where it is, because the next page gets another buffer. The one of the last page is in `kept` after that.
    pub fn next_vectors(&mut self, levels: &mut [Buffer<u8>; 2], kept: &mut PageBuffer) -> Option<NestedPage<'a>> {
        std::mem::swap(self.page, kept);
        self.next_nested(levels, false)
    }

    /// Where the next values of a page with [vectors](Self::next_vectors) are. If they aren't in one piece, or have to be decoded, this doesn't move on.
    pub fn in_place(&mut self, count: usize) -> Option<*const u8> {
        let Values { ty, content, encoded, .. } = self.open_values();
        let len = count * ty.width();
        (matches!(encoded, Encoded::Plain) && len <= content.in_one_piece()).then(|| content.take(len).as_ptr())
    }

    /// Adds the next values of such a page to others.
    pub fn add_values(&mut self, count: usize, out: &mut Vec<u8>) {
        let (width, page) = (self.ty.width(), self.open.as_mut().expect("it was just opened"));
        for start in (0..count).step_by(BATCH) {
            let (now, before) = (BATCH.min(count - start), out.len());
            // Some more can be written after them.
            out.resize(before + (now + ROWS_PER_STEP) * width, 0);
            page.values.read(now, &mut out[before..], self.stored);
            out.truncate(before + now * width);
        }
    }

    pub fn skip_values(&mut self, count: usize) {
        let page = self.open.as_mut().expect("it was just opened");
        for start in (0..count).step_by(BATCH) {
            page.values.skip(BATCH.min(count - start), self.values, self.stored);
        }
    }

    fn open_values(&mut self) -> &mut Values<'a> {
        &mut self.open.as_mut().expect("it was just opened").values
    }

    fn how(&self, page: &Page) -> Opening {
        opening(self.physical, page)
    }

    /// The dictionary, if the next `rows` rows only have codes.
    pub fn dictionary(&mut self, rows: usize) -> Option<NumberDictionary> {
        // Its values would have to be converted first, which is rare.
        if self.conversion.is_some() {
            return None;
        }
        if self.open.as_ref().is_none_or(|page| page.rows == 0) {
            self.open = Some(self.next_page());
        }
        let page = self.open.as_ref().expect("it was just opened");
        let codes = page.values.different_codes()?;
        let Dictionary { start: entries, count, number, .. } = self.dictionary;
        if count == 0 || !self.pages.have_codes(rows.saturating_sub(page.rows)) {
            return None;
        }
        self.dictionary.is_shared = true;
        Some(NumberDictionary { entries, count, number, codes: codes.max(count) })
    }

    /// The same as [`Self::read`] or [`Self::read_some`] for rows with codes, but with one of these numbers in place of each value, or the code itself.
    pub fn read_as(&mut self, rows: usize, wanted: Option<&[u32]>, numbers: Option<&[u32]>) -> ColumnBatch {
        let ty = std::mem::replace(&mut self.ty, ColumnType::Int32);
        let codes = self.open.as_ref().and_then(|page| page.values.different_codes()).expect("it has a dictionary");
        let most = codes.max(self.dictionary.count);
        assert!(numbers.is_none_or(|numbers| numbers.len() >= most));
        self.dictionary.in_place = Some(numbers.map_or(InPlace::Code(most), |numbers| InPlace::Numbers(numbers.as_ptr(), numbers.len())));
        self.replace_entries();
        let batch = match wanted {
            None => self.read(rows),
            Some(wanted) => self.read_some(rows, wanted).expect("codes can be picked"),
        };
        (self.ty, self.dictionary.in_place) = (ty, None);
        self.replace_entries();
        batch
    }

    /// The open page gets its values from somewhere else.
    fn replace_entries(&mut self) {
        let Some(page) = &mut self.open else { return };
        let entries = match page.values.encoded {
            Encoded::Checked { .. } => match self.dictionary.in_place {
                Some(InPlace::Numbers(numbers, _)) => Some(numbers.cast()),
                Some(InPlace::Code(_)) => None,
                None => Some(self.dictionary.start),
            },
            Encoded::Dictionary(Codes { width, are_of_entries: true, .. }) => match self.dictionary.entries(self.ty, width) {
                Entries::All(entries) => Some(entries),
                Entries::Codes => None,
                Entries::Some(..) => unreachable!("there's something for all codes"),
            },
            // It only has nulls.
            _ => return,
        };
        page.values.replace_entries(self.ty, entries);
    }

    fn values_of(&mut self, page: &Page<'a>, mut content: Content<'a>) -> Values<'a> {
        let encoding = page.encoding();
        let encoded = match encoding {
            Encoding::Plain if self.physical == Physical::Bit => Encoded::Dictionary(Codes::bits()),
            Encoding::Plain => Encoded::plain(self.ty, self.physical),
            // Pages with only nulls can be empty.
            _ if content.peek(1).is_empty() => Encoded::Plain,
            Encoding::Dictionary => {
                let width = code_width(&mut content);
                self.dictionary.load(self.ty, self.physical, self.stored);
                match self.dictionary.entries(self.ty, width) {
                    Entries::All(values) => Encoded::Dictionary(Codes::new(width, Some(values))),
                    Entries::Codes => Encoded::Dictionary(Codes { are_of_entries: true, ..Codes::new(width, None) }),
                    Entries::Some(values, count) => {
                        let codes = Values::new(ColumnType::Int32, Encoded::Dictionary(Codes::new(width, None)), std::mem::replace(&mut content, Content::uncompressed(&[])));
                        Encoded::Checked { codes: Box::new(codes), buffer: vec![], values, count }
                    }
                }
            }
            Encoding::Runs => {
                // They come after their size, which nobody needs.
                content.skip_far(4);
                Encoded::Dictionary(Codes::new(1, None))
            }
            Encoding::Delta => Encoded::Delta(content.read(Delta::new)),
            Encoding::Split => {
                let bytes = std::mem::replace(&mut content, Content::uncompressed(&[])).rest(self.split, self.memory);
                match Encoded::plain(self.ty, self.physical) {
                    Encoded::Converted(physical) => {
                        content = join(bytes, physical, self.split, self.memory);
                        Encoded::Converted(physical)
                    }
                    _ => Encoded::Split { bytes, count: bytes.len() / self.ty.width(), at: 0 },
                }
            }
            Encoding::DeltaLength | Encoding::DeltaBytes => {
                content = make_plain(content, encoding, page.values, self.physical, self.split, self.strings, self.memory);
                Encoded::plain(self.ty, self.physical)
            }
        };
        Values::new(self.ty, encoded, content)
    }

    /// Moves on without looking at these rows. What was read before isn't valid anymore.
    pub fn skip(&mut self, mut rows: usize) {
        while rows > 0 {
            let Some(page) = self.open.as_mut().filter(|page| page.rows > rows) else {
                rows -= self.open.take().map_or(0, |page| page.rows);
                // Pages where nothing is needed don't even have to be decompressed.
                rows = self.pages.skip(rows);
                if rows > 0 {
                    self.open = Some(self.next_page());
                }
                continue;
            };
            let now = rows.min(BATCH);
            let are_present = page.levels.as_mut().is_none_or(|levels| levels.skip_present(now));
            let count = if are_present {
                now
            } else {
                self.valid.fill(0);
                page.levels.as_mut().map_or(now, |levels| levels.read(self.valid, 0, now))
            };
            page.values.skip(count, self.values, self.stored);
            page.rows -= now;
            rows -= now;
        }
    }

    /// The next `rows` rows. The result is valid until the next call.
    pub fn read(&mut self, rows: usize) -> ColumnBatch {
        let width = self.ty.width();
        let (mut done, mut present) = (0, 0);
        // Where the values are. That's usually in the buffer, but plain ones can stay in the page.
        let mut start = self.values.as_ptr();
        if self.levels_mean.is_some() {
            self.valid.fill(0);
        }
        while done < rows {
            let page = match &mut self.open {
                Some(page) if page.rows > 0 => page,
                _ => {
                    let page = self.next_page();
                    self.open.insert(page)
                }
            };
            let n = page.rows.min(rows - done);
            // If there are no nulls in the batch, nobody needs the bits.
            let are_present = n == rows && page.levels.as_mut().is_none_or(|levels| levels.skip_present(n));
            let count = if are_present { n } else { page.levels.as_mut().map_or(n, |levels| levels.read(self.valid, done, n)) };
            if n == rows && let Some(values) = page.values.in_place(count) {
                start = values;
            } else {
                page.values.read(count, &mut self.values[present * width..], self.stored);
            }
            page.rows -= n;
            done += n;
            present += count;
        }
        if let Some(conversion) = self.conversion
            && present > 0
        {
            unsafe { decode(Decoder::Convert(conversion))(start, present.div_ceil(8), null_mut(), self.values.as_mut_ptr()) };
            start = self.values.as_ptr();
        }
        if present == rows {
            return ColumnBatch { values: start, valid: std::ptr::null() };
        }
        if present > 0 {
            let groups = rows.div_ceil(8);
            let expand = Decoder::Expand { ty: self.ty };
            unsafe { decode(expand)(start, groups, self.valid.as_mut_ptr(), self.expanded.as_mut_ptr()) };
        } else {
            self.expand_nothing();
        }
        ColumnBatch { values: self.expanded.as_ptr(), valid: self.valid.as_ptr() }
    }

    /// All rows are null. That only matters if somebody [relies on their numbers](Self::read_as).
    fn expand_nothing(&mut self) {
        if self.dictionary.in_place.is_some() {
            self.expanded.fill(0);
        }
    }

    /// Moves on by `rows` rows like `read`, but the result only has some of them, by number and in order. Doesn't do
    /// anything if that isn't faster.
    pub fn read_some(&mut self, rows: usize, wanted: &[u32]) -> Option<ColumnBatch> {
        if self.open.as_ref().is_none_or(|page| page.rows == 0) {
            self.open = Some(self.next_page());
        }
        let is_faster = match self.open.as_ref().unwrap().values.encoded {
            Encoded::Dictionary(_) | Encoded::Checked { .. } => true,
            Encoded::Plain => wanted.len() * FEW_PLAIN <= rows,
            // All of them have to be decoded anyway.
            Encoded::Converted(_) | Encoded::Delta(_) | Encoded::Split { .. } => false,
        };
        if !is_faster {
            return None;
        }
        let width = self.ty.width();
        let (mut done, mut found, mut present) = (0, 0, 0);
        self.picked_valid.clear();
        while done < rows {
            let page = match &mut self.open {
                Some(page) if page.rows > 0 => page,
                _ => {
                    let page = self.next_page();
                    self.open.insert(page)
                }
            };
            let n = page.rows.min(rows - done);
            let are_present = n == rows && page.levels.as_mut().is_none_or(|levels| levels.skip_present(n));
            let (count, positions) = if are_present {
                (n, wanted)
            } else {
                if done == 0 {
                    self.valid.fill(0);
                    self.picked_valid.resize(wanted.len().div_ceil(64) * 8, 0);
                }
                let here = found..found + wanted[found..].partition_point(|row| (*row as usize) < done + n);
                found = here.end;
                let count = match &mut page.levels {
                    Some(levels) => {
                        let count = levels.read(self.valid, done, n);
                        find_present(self.valid, done, wanted, here, self.positions, self.picked_valid);
                        count
                    }
                    None => {
                        self.positions.clear();
                        self.positions.extend(wanted[here].iter().map(|row| row - done as u32));
                        n
                    }
                };
                // Kernels need something there.
                let len = self.positions.len();
                self.positions.extend([0; ROWS_PER_STEP]);
                self.positions.truncate(len);
                (count, &self.positions[..])
            };
            page.values.pick(count, positions, &mut self.picked[present * width..], self.values, self.stored);
            page.rows -= n;
            done += n;
            present += positions.len();
        }
        if let Some(conversion) = self.conversion
            && present > 0
        {
            let picked = self.picked.as_mut_ptr();
            unsafe { decode(Decoder::Convert(conversion))(picked, present.div_ceil(8), null_mut(), picked) };
        }
        if present == wanted.len() {
            return Some(ColumnBatch { values: self.picked.as_ptr(), valid: std::ptr::null() });
        }
        if present > 0 {
            let expand = decode(Decoder::Expand { ty: self.ty });
            unsafe { expand(self.picked.as_ptr(), wanted.len().div_ceil(8), self.picked_valid.as_mut_ptr(), self.expanded.as_mut_ptr()) };
        } else {
            self.expand_nothing();
        }
        Some(ColumnBatch { values: self.expanded.as_ptr(), valid: self.picked_valid.as_ptr() })
    }
}

/// The width of the codes of a page, which comes first.
pub fn code_width(content: &mut Content) -> usize {
    let width = content.read(|r| r.byte()) as usize;
    require(width <= MAX_CODE_WIDTH, "codes have too many bits");
    width
}

/// Puts the bytes of each value together, for decimals and times that are stored in some other way than in memory. That's rare, so
/// there's no kernel for it. The bytes can be in the buffer, which has the result afterwards.
pub fn join<'a>(bytes: &[u8], physical: Physical, buffer: &mut Buffer<u8>, memory: &ReadMemory) -> Content<'a> {
    let width = match physical {
        Physical::Int32 => 4,
        Physical::Int64 => 8,
        Physical::FixedBytes(size) => size,
        Physical::Bit | Physical::Int96 | Physical::Bytes => unreachable!("these are never split and converted"),
    };
    let count = bytes.len() / width;
    let size = count * width + PADDING;
    buffer.counted.grow_to(size, memory);
    let mut joined = Vec::with_capacity(size);
    joined.extend((0..count).flat_map(|i| (0..width).map(move |byte| bytes[byte * count + i])));
    joined.resize(size, 0);
    **buffer = joined;
    Content::uncompressed(unsafe { from_raw_parts(buffer.as_ptr(), count * width) })
}

/// Turns a page of decimals or bytes with an encoding for strings into a plain one.
pub fn make_plain<'a>(content: Content, encoding: Encoding, most: usize, physical: Physical, plain: &mut Buffer<u8>, buffers: &mut StringBuffers, memory: &ReadMemory) -> Content<'a> {
    /// Real decimals have up to 38 digits, which need 16 bytes.
    const LONGEST: usize = 1 << 10;
    let mut strings = Strings::new(encoding, content, buffers, memory);
    let mut left = strings.count();
    require(left <= most, "a page has more values than rows");
    let mut values = vec![Bytes::default(); left.min(BATCH)];
    plain.clear();
    while left > 0 {
        let values = &mut values[..left.min(BATCH)];
        left -= values.len();
        buffers.start_batch();
        strings.read(values, buffers, memory);
        let is_right = |value: &Bytes| if let Physical::FixedBytes(size) = physical { value.len() == size } else { value.len() <= LONGEST };
        require(values.iter().all(is_right), "a value has another length than it should");
        let more: usize = values.iter().map(|value| size_of::<u32>() + value.len()).sum();
        plain.make_room(plain.len() + more + PADDING, memory);
        for value in values {
            if physical == Physical::Bytes {
                plain.extend((value.len() as u32).to_le_bytes());
            }
            plain.extend_from_slice(unsafe { value.bytes() });
        }
    }
    let len = plain.len();
    plain.resize(len + PADDING, 0);
    Content::uncompressed(unsafe { from_raw_parts(plain.as_ptr(), len) })
}

/// The values of a page that haven't been read yet.
pub struct Values<'a> {
    ty: ColumnType,
    content: Content<'a>,
    encoded: Encoded<'a>,
    /// Values that were decoded, but not asked for yet, because kernels always decode 8 at once.
    /// The positions are in bytes.
    extra: [u8; 64],
    extra_start: usize,
    extra_end: usize,
}

pub enum Encoded<'a> {
    /// Just like in memory.
    Plain,
    /// Plain as well, but not stored in the way that the type needs.
    Converted(Physical),
    Dictionary(Codes),
    /// The same if there may be codes without a value. They are unpacked first, and then compared with the number of values. If there's null in place of these, only the codes are needed.
    Checked { codes: Box<Values<'a>>, buffer: Vec<u8>, values: *const u8, count: usize },
    Delta(Delta),
    /// The first bytes of all values, then all second ones, and so on. `at` is the number of the next value.
    Split { bytes: &'a [u8], count: usize, at: usize },
}

/// Dictionary codes, which are a mix of runs and bit-packed groups.
pub struct Codes {
    /// Can be larger than necessary.
    width: usize,
    /// Something for every code with this width. If there is none, the values are the codes themselves, with 32 bits.
    dictionary: Option<*const u8>,
    /// Whether they stand for the entries of a dictionary, also if there's something else in place of these now.
    are_of_entries: bool,
    run: Run,
    /// The last group that was unpacked, if not all of it was needed.
    last: [u32; 8],
}

/// If at most one in this many values is needed, the others aren't decoded.
const FEW: usize = 4;

/// The same for plain values, which don't have to be decoded. It only helps if most cache lines aren't needed.
const FEW_PLAIN: usize = 32;

/// The rest of a run.
#[derive(Clone, Copy)]
enum Run {
    Repeated { value: usize, count: usize },
    /// The number of codes is a multiple of 8, so the last ones may not be real.
    Packed { count: usize },
}

impl Codes {
    pub fn new(width: usize, dictionary: Option<*const u8>) -> Self {
        Codes { width, dictionary, are_of_entries: dictionary.is_some(), run: Run::Packed { count: 0 }, last: [0; 8] }
    }

    /// For values with one bit each, up to the end of the page. That's the same as a single packed run.
    fn bits() -> Self {
        Codes { run: Run::Packed { count: usize::MAX / 8 * 8 }, ..Codes::new(1, None) }
    }

    /// The value for a code.
    fn entry<T: Copy>(&self, code: usize) -> T {
        // Not a choice between two addresses, because then the code would have to be in memory.
        match self.dictionary {
            Some(dictionary) => unsafe { dictionary.cast::<T>().add(code).read_unaligned() },
            None => unsafe { (&raw const code).cast::<T>().read_unaligned() },
        }
    }

    /// Moves on by up to `count` values, as many as there are in this piece, and stops before the last group if not all of it
    /// is included. Writes only the codes at some positions, which are in order and count from `start`. Returns how many
    /// values and how many positions that was.
    fn pick(&mut self, reader: &mut Reader, start: usize, count: usize, positions: &[u32], out: *mut u32) -> (usize, usize) {
        let last = reader.data.len().saturating_sub(MOST);
        let mask = (1u64 << self.width) - 1;
        let (mut at, mut picked) = (start, 0);
        let end = start + count;
        // Where the next one is.
        let position = |picked: usize| positions.get(picked).map_or(usize::MAX, |position| *position as usize);
        let mut next = position(0);
        while at < end {
            match &mut self.run {
                Run::Repeated { count: 0, .. } | Run::Packed { count: 0 } => self.run = Run::read(reader, self.width),
                Run::Repeated { value, count: left } => {
                    let n = (end - at).min(*left);
                    *left -= n;
                    at += n;
                    // Many columns have short runs, and nobody can predict whether one of them is needed. So the first one is always written.
                    unsafe { out.add(picked).write_unaligned(*value as u32) };
                    picked += (next < at) as usize;
                    next = position(picked);
                    while next < at {
                        unsafe { out.add(picked).write_unaligned(*value as u32) };
                        picked += 1;
                        next = position(picked);
                    }
                }
                Run::Packed { count: left } => {
                    // The last group of the data can be cut short.
                    let groups = whole_groups(reader.data.len() - reader.pos, self.width, ((end - at) / 8).min(*left / 8));
                    if groups == 0 {
                        break;
                    }
                    let (packed, first) = (reader.data[reader.pos..].as_ptr(), at);
                    reader.pos += groups * self.width;
                    *left -= groups * 8;
                    at += groups * 8;
                    while next < at {
                        let bit = (next - first) * self.width;
                        // There's always something after the last group.
                        let word = unsafe { packed.add(bit / 8).cast::<u64>().read_unaligned() };
                        unsafe { out.add(picked).write_unaligned((word >> (bit % 8) & mask) as u32) };
                        picked += 1;
                        next = position(picked);
                    }
                }
            }
            if reader.pos > last {
                break;
            }
        }
        (at - start, picked)
    }

    /// Writes up to `count` values, as many as there are in this piece, and returns how many it was. `out`
    /// needs room for 7 more.
    fn read<T: Copy>(&mut self, ty: ColumnType, reader: &mut Reader, count: usize, out: *mut T) -> usize {
        let kernel = decode(if self.dictionary.is_some() { Decoder::Dictionary { ty, width: self.width } } else { Decoder::Codes { width: self.width } });
        let dictionary = self.dictionary.map_or(null_mut(), |dictionary| dictionary.cast_mut());
        // Many columns have very short runs, so everything that changes stays in local variables.
        let mut codes = Reader { data: reader.data, pos: reader.pos };
        let last = codes.data.len().saturating_sub(MOST);
        let (mut run, mut done, mut last_group) = (self.run, 0, 0);
        while done < count {
            let to = unsafe { out.add(done) };
            match &mut run {
                Run::Repeated { count: 0, .. } | Run::Packed { count: 0 } => {
                    run = Run::read(&mut codes, self.width);
                }
                Run::Repeated { value, count: left } => {
                    let n = (count - done).min(*left);
                    unsafe {
                        let entry = self.entry::<T>(*value);
                        // Whole steps, because the CPU can't predict how many single ones are left.
                        for i in 0..n.div_ceil(8) {
                            to.cast::<[T; 8]>().add(i).write_unaligned([entry; 8]);
                        }
                    }
                    *left -= n;
                    done += n;
                }
                Run::Packed { count: left } => {
                    let data = &codes.data[codes.pos..];
                    // The group at the end of the data can be cut short.
                    let mut groups = whole_groups(data.len().saturating_sub(1), self.width, (count - done).div_ceil(8).min(*left / 8));
                    if groups > 0 {
                        unsafe { kernel(data.as_ptr(), groups, dictionary, to.cast()) };
                    } else {
                        require(!data.is_empty() || self.width == 0, "a page has fewer codes than values");
                        groups = 1;
                        unsafe { to.cast::<[T; 8]>().write_unaligned(self.last_group(data)) };
                    }
                    last_group = codes.pos + (groups - 1) * self.width;
                    codes.pos += data.len().min(groups * self.width);
                    *left -= groups * 8;
                    done += groups * 8;
                }
            }
            if codes.pos > last {
                break;
            }
        }
        if done > count {
            let data = &codes.data[last_group..];
            self.last = from_fn(|i| (bits_at(data, i * self.width) & ((1 << self.width) - 1)) as u32);
        }
        self.run = run;
        reader.pos = codes.pos;
        done
    }

    /// The values for 8 codes, some of which can be missing.
    fn last_group<T: Copy>(&self, data: &[u8]) -> [T; 8] {
        from_fn(|i| self.entry((bits_at(data, i * self.width) & ((1 << self.width) - 1)) as usize))
    }
}

impl Run {
    /// Many columns have very short runs, so a call would take a good part of the time.
    #[inline(always)]
    fn read(reader: &mut Reader, width: usize) -> Run {
        // Most runs have fewer than 64 values. Unless it's the end, all of their bytes can be read at once.
        if let Some(bytes) = reader.data.get(reader.pos..).and_then(|rest| rest.first_chunk::<8>())
            && bytes[0] < 0x80
        {
            let word = u64::from_le_bytes(*bytes);
            let count = (word as usize & 0x7f) >> 1;
            if word & 1 == 1 {
                reader.pos += 1;
                return Run::Packed { count: count << 3 };
            }
            reader.pos += 1 + width.div_ceil(8);
            // The bytes can have more bits than a code.
            return Run::Repeated { value: (word >> 8) as usize & ((1 << width) - 1), count };
        }
        let header = reader.varint() as usize;
        if header & 1 == 1 {
            return Run::Packed { count: header >> 1 << 3 };
        }
        let value = reader.bytes(width.div_ceil(8)).iter().rev().fold(0, |v, b| v << 8 | *b as usize);
        // The bytes can have more bits than a code.
        Run::Repeated { value: value & ((1 << width) - 1), count: header >> 1 }
    }
}

/// How many of these groups of 8 values are in so many bytes. A division would take longer than all the rest of a short run, and nearly always, there are enough.
fn whole_groups(bytes: usize, width: usize, groups: usize) -> usize {
    if groups.saturating_mul(width) <= bytes { groups } else { bytes / width }
}

/// For a page with numbers.
pub fn opening(physical: Physical, page: &Page) -> Opening {
    require(page.encoding().is_for(physical), "a page has an encoding that isn't for its type");
    if page.encoding() == Encoding::DeltaBytes { Opening::Whole } else { Opening::InSteps }
}

/// How to open a page.
#[derive(Clone, Copy, PartialEq)]
pub enum Opening {
    /// It's decompressed in several steps if it's part of a sample, and long literals stay where they are.
    InSteps,
    /// The content is in one piece.
    Whole,
}

/// A page of a column with lists.
pub struct NestedPage<'a> {
    /// How many values it has, which includes null and empty lists.
    pub values: usize,
    /// The repetition levels, and the definition levels. There are [`PACKED_SLACK`] more bytes after each of them.
    pub levels: [&'a [u8]; 2],
}

const _: () = assert!(PACKED_SLACK <= PADDING);

impl<'a> Page<'a> {
    pub fn encoding(&self) -> Encoding {
        let (PageKind::V1(encoding) | PageKind::V2(encoding, _)) = self.kind else { unreachable!("only the first page can be a dictionary") };
        encoding
    }

    /// The definition levels, if the column is optional, and the content after them. The buffers must not be used for
    /// anything else while these are.
    pub fn open(&self, optional: bool, levels: &mut Buffer<u8>, how: Opening, buffer: &mut PageBuffer, memory: &ReadMemory) -> (Option<&'a [u8]>, Content<'a>) {
        let mut content = self.content(how, buffer, memory);
        let levels = match self.kind {
            PageKind::V1(_) if optional => Some(read_levels(&mut content, levels, memory)),
            PageKind::V2(_, levels) if optional => Some(levels),
            _ => None,
        };
        (levels, content)
    }

    /// The same with both kinds of levels, which every column with lists has.
    pub fn open_nested(&self, levels: &mut [Buffer<u8>; 2], how: Opening, buffer: &mut PageBuffer, memory: &ReadMemory) -> ([&'a [u8]; 2], Content<'a>) {
        let mut content = self.content(how, buffer, memory);
        let levels = match self.kind {
            PageKind::V2(_, definition) => [self.repetition, definition],
            _ => levels.each_mut().map(|levels| read_levels(&mut content, levels, memory)),
        };
        (levels, content)
    }

    fn content(&self, how: Opening, buffer: &mut PageBuffer, memory: &ReadMemory) -> Content<'a> {
        let first_step = if self.is_sampled { FIRST_STEP } else { usize::MAX };
        unsafe { if how == Opening::Whole { Content::whole(self, buffer, memory) } else { Content::in_steps(self, first_step, buffer, memory) } }
    }
}

/// Copies levels that come after their length.
fn read_levels<'a>(content: &mut Content, levels: &mut Buffer<u8>, memory: &ReadMemory) -> &'a [u8] {
    let mut len = [0; 4];
    content.copy_to(&mut len);
    let len = u32::from_le_bytes(len) as usize;
    require(len <= content.len(), "the levels are longer than their page");
    levels.make_room(len + PACKED_SLACK, memory);
    levels.resize(len + PACKED_SLACK, 0);
    let (used, slack) = levels.split_at_mut(len);
    content.copy_to(used);
    slack.fill(0);
    unsafe { from_raw_parts(levels.as_ptr(), len) }
}

impl Encoded<'_> {
    fn plain(ty: ColumnType, physical: Physical) -> Self {
        match (ty, physical) {
            (ColumnType::Int32, Physical::Int32) | (ColumnType::Int64, Physical::Int64) => Encoded::Plain,
            _ => Encoded::Converted(physical),
        }
    }

    /// How many bytes each value has at least, if they are plain.
    fn least_size(&self, ty: ColumnType) -> usize {
        match self {
            Encoded::Converted(Physical::Int32) => 4,
            Encoded::Converted(Physical::Int64) => 8,
            Encoded::Converted(Physical::Int96) => 12,
            Encoded::Converted(Physical::FixedBytes(size)) => *size,
            Encoded::Converted(Physical::Bytes) => 4,
            _ => ty.width(),
        }
    }
}

impl<'a> Values<'a> {
    pub fn new(ty: ColumnType, encoded: Encoded<'a>, content: Content<'a>) -> Self {
        Values { ty, content, encoded, extra: [0; 64], extra_start: 0, extra_end: 0 }
    }

    /// How many different codes there can be, if they stand for the values of a dictionary.
    fn different_codes(&self) -> Option<usize> {
        match self.encoded {
            Encoded::Dictionary(Codes { width, are_of_entries: true, .. }) => Some(1 << width),
            Encoded::Checked { count, .. } => Some(count),
            _ => None,
        }
    }

    /// Looks up the next codes somewhere else, where there are values of this type. Without anything, they are the values themselves.
    fn replace_entries(&mut self, ty: ColumnType, entries: Option<*const u8>) {
        let (before, width) = (self.ty.width(), ty.width());
        self.ty = ty;
        match &mut self.encoded {
            Encoded::Checked { values, .. } => *values = entries.unwrap_or(null()),
            Encoded::Dictionary(codes) => {
                codes.dictionary = entries;
                // Those that were decoded already are the last ones of their group.
                let left = (self.extra_end - self.extra_start) / before;
                for (code, to) in codes.last[8 - left..].iter().zip(self.extra.chunks_exact_mut(width)) {
                    let from = entries.map_or((&raw const *code).cast(), |entries| unsafe { entries.add(*code as usize * width) });
                    to.copy_from_slice(unsafe { from_raw_parts(from, width) });
                }
                (self.extra_start, self.extra_end) = (0, left * width);
            }
            _ => {}
        }
    }

    /// Where the next `count` values are, if they don't have to be decoded or put together.
    fn in_place(&mut self, count: usize) -> Option<*const u8> {
        let len = count * self.ty.width();
        let bytes = self.content.peek(1);
        if !matches!(self.encoded, Encoded::Plain) || bytes.len() < len {
            return None;
        }
        let start = bytes.as_ptr();
        self.content.skip(len);
        Some(start)
    }

    /// Picks some of the next `count` values, by position and in order, and moves on by all of them. After the positions come
    /// 7 zeros, and `out` needs room for 7 more values. The last two are only buffers, and the first one needs room for a
    /// batch.
    pub fn pick(&mut self, count: usize, positions: &[u32], out: &mut [u8], values: &mut [u8], stored: &mut Vec<u8>) {
        if let Encoded::Dictionary(_) = self.encoded
            && positions.len() * FEW <= count
        {
            return self.pick_codes(count, positions, out, values, stored);
        }
        if let Encoded::Checked { codes, buffer, values: entries, count: known } = &mut self.encoded {
            buffer.resize((BATCH + 2 * ROWS_PER_STEP) * 4, 0);
            codes.pick(count, positions, buffer, values, stored);
            return look_up(self.ty, buffer, positions.len(), *entries, *known, out);
        }
        let from = self.in_place(count).unwrap_or_else(|| {
            self.read(count, values, stored);
            values.as_ptr()
        });
        assert!(out.len() >= positions.len().next_multiple_of(8) * self.ty.width());
        unsafe { pick_at(self.ty, from, positions.as_ptr(), positions.len(), out.as_mut_ptr()) };
    }

    /// The same for codes, without unpacking the others.
    fn pick_codes(&mut self, count: usize, positions: &[u32], out: &mut [u8], codes: &mut [u8], stored: &mut Vec<u8>) {
        let width = self.ty.width();
        let (mut done, mut found) = (0, 0);
        while done < count {
            // What was decoded already.
            let mut n = (self.extra_end - self.extra_start) / width;
            if let Encoded::Dictionary(encoded) = &mut self.encoded
                && n == 0
            {
                let left = &positions[found..];
                let (moved, picked) = self.content.read(|reader| encoded.pick(reader, done, count - done, left, codes.as_mut_ptr().cast()));
                codes[picked * 4..][..32].fill(0);
                let out = &mut out[found * width..];
                match encoded.dictionary {
                    Some(dictionary) => unsafe { pick_at(self.ty, dictionary, codes.as_ptr().cast(), picked, out.as_mut_ptr()) },
                    None => out[..picked * 4].copy_from_slice(&codes[..picked * 4]),
                }
                (done, found) = (done + moved, found + picked);
                // A group that's cut short, in two pieces, or needed again for the next values.
                n = 8;
            }
            n = n.min(count - done);
            let mut values = [0; (8 + 7) * 8];
            self.read(n, &mut values, stored);
            while let Some(position) = positions.get(found).map(|position| *position as usize).filter(|position| *position < done + n) {
                out[found * width..][..width].copy_from_slice(&values[(position - done) * width..][..width]);
                found += 1;
            }
            done += n;
        }
    }

    /// Moves on by `count` values. The other two are only buffers, and the first one needs room for a batch.
    pub fn skip(&mut self, mut count: usize, values: &mut [u8], stored: &mut Vec<u8>) {
        let width = self.ty.width();
        let extra = count.min((self.extra_end - self.extra_start) / width);
        self.extra_start += extra * width;
        count -= extra;
        let size = match self.encoded {
            Encoded::Split { ref mut at, .. } => return *at += count,
            Encoded::Checked { ref mut codes, .. } => return codes.skip(count, values, stored),
            Encoded::Plain | Encoded::Converted(Physical::Int32 | Physical::Int64 | Physical::Int96 | Physical::FixedBytes(_)) => self.encoded.least_size(self.ty),
            Encoded::Dictionary(_) => return self.pick_codes(count, &[], &mut [], values, stored),
            _ => return self.read(count, values, stored),
        };
        self.content.skip_far(count * size);
    }

    /// Writes the next `count` values. `out` needs room for 7 more. `stored` is only a buffer.
    pub fn read(&mut self, count: usize, out: &mut [u8], stored: &mut Vec<u8>) {
        let width = self.ty.width();
        assert!(out.len() >= (count + 7) * width);
        let end = count * width;
        // All positions are in bytes.
        let mut at = end.min(self.extra_end - self.extra_start);
        out[..at].copy_from_slice(&self.extra[self.extra_start..self.extra_start + at]);
        self.extra_start += at;
        if at == end {
            // There may be more left for the next call.
            return;
        }

        while at < end {
            match &mut self.encoded {
                Encoded::Plain => {
                    self.content.copy_to(&mut out[at..end]);
                    return;
                }
                Encoded::Converted(physical) => return convert(*physical, &mut self.content, self.ty, count, out, stored),
                Encoded::Split { bytes, count: distance, at } => {
                    require(count <= distance.saturating_sub(*at), "a page has fewer values than it says");
                    let (from, distance) = (bytes[*at..].as_ptr(), &raw mut *distance);
                    unsafe { decode(Decoder::Split { ty: self.ty })(from, count.div_ceil(8), distance.cast(), out.as_mut_ptr()) };
                    *at += count;
                    return;
                }
                Encoded::Checked { codes, buffer, values, count: known } => {
                    buffer.resize((count + 2 * ROWS_PER_STEP) * 4, 0);
                    codes.read(count, buffer, stored);
                    return look_up(self.ty, buffer, count, *values, *known, out);
                }
                Encoded::Dictionary(codes) => {
                    let count = (end - at) / width;
                    let to = out[at..].as_mut_ptr();
                    at += width
                        * self.content.read(|reader| match self.ty {
                            ColumnType::Int32 => codes.read::<u32>(self.ty, reader, count, to.cast()),
                            ColumnType::Int64 => codes.read::<u64>(self.ty, reader, count, to.cast()),
                            ColumnType::Text => unreachable!("text has its own reader"),
                        });
                }
                Encoded::Delta(delta) => at += delta.read(&mut self.content, self.ty, (end - at).div_ceil(8 * width), out[at..].as_mut_ptr()) * width,
            }
        }
        let extra = &out[end..at];
        self.extra[..extra.len()].copy_from_slice(extra);
        (self.extra_start, self.extra_end) = (0, extra.len());
    }
}

/// Writes the values of some codes, of which there have to be enough. After the codes, there's room for 7 more, and `out` needs that as well.
fn look_up(ty: ColumnType, codes: &mut [u8], count: usize, values: *const u8, known: usize, out: &mut [u8]) {
    let codes = &mut codes.as_chunks_mut::<4>().0[..count + ROWS_PER_STEP];
    codes[count..].fill([0; 4]);
    check_codes(codes[..count].iter().map(|code| u32::from_le_bytes(*code)), known);
    if values.is_null() {
        return out[..count * 4].copy_from_slice(codes[..count].as_flattened());
    }
    assert!(out.len() >= count.next_multiple_of(ROWS_PER_STEP) * ty.width());
    unsafe { pick_at(ty, values, codes.as_ptr().cast(), count, out.as_mut_ptr()) };
}

/// All codes have to be smaller than the number of values that there are. It takes far less time to only compare the largest one.
pub fn check_codes(codes: impl ExactSizeIterator<Item = u32>, known: usize) {
    if codes.len() > 0 {
        require((codes.fold(0, u32::max) as usize) < known, if known == 0 { "a page needs a dictionary, but there is none" } else { "a code isn't in the dictionary" });
    }
}

/// Writes the next `count` values, which are stored differently than in memory. `out` needs room for 7 more.
fn convert(physical: Physical, content: &mut Content, ty: ColumnType, count: usize, out: &mut [u8], stored: &mut Vec<u8>) {
    let (kernel, size) = match physical {
        Physical::Bit => unreachable!("these are packed runs"),
        Physical::Int32 => (Decoder::Widen, 4),
        Physical::Int64 => (Decoder::Narrow, 8),
        Physical::Int96 => (Decoder::Convert(Conversion::Time(TimeUnit::Julian)), 12),
        Physical::FixedBytes(size) => (Decoder::BigEndian { ty, bytes: size.min(MAX_DECIMAL_BYTES) }, size),
        Physical::Bytes => {
            for value in out.chunks_exact_mut(ty.width()).take(count) {
                let number = content.read(|r| big_endian(with_length(r)));
                value.copy_from_slice(&number.to_le_bytes()[..ty.width()]);
            }
            return;
        }
    };
    let (start, _) = packed(content, count, size, stored);
    unsafe { decode(kernel)(start, count.div_ceil(8), null_mut(), out.as_mut_ptr()) };
}

/// Where the next `count` values are, one right after the other, and how many bytes each of them has there: at most [`MAX_DECIMAL_BYTES`], because the first ones of wider
/// decimals are only copies of the sign. `stored` is a buffer in case they aren't in one piece.
pub fn packed(content: &mut Content, count: usize, size: usize, stored: &mut Vec<u8>) -> (*const u8, usize) {
    let len = count * size;
    require(len <= content.len(), "a page has fewer values than it says");
    let start = content.peek(1).as_ptr();
    if content.peek(1).len() >= len && size <= MAX_DECIMAL_BYTES {
        content.skip(len);
        return (start, size);
    }
    stored.resize(len + PADDING, 0);
    content.copy_to(&mut stored[..len]);
    if size > MAX_DECIMAL_BYTES {
        for i in 0..count {
            stored.copy_within((i + 1) * size - MAX_DECIMAL_BYTES..(i + 1) * size, i * MAX_DECIMAL_BYTES);
        }
    }
    (stored.as_ptr(), size.min(MAX_DECIMAL_BYTES))
}

/// The bytes of a value that come after their length.
pub fn with_length<'a>(reader: &mut Reader<'a>) -> &'a [u8] {
    let len = u32::from_le_bytes(reader.bytes(size_of::<u32>()).try_into().expect("there are 4"));
    reader.bytes(len as usize)
}

/// Runs a kernel on up to `groups` groups of 8 packed values, as many as there are in this piece. Returns
/// how many it was.
fn unpack(reader: &mut Reader, width: usize, groups: usize, kernel: impl FnOnce(*const u8, usize) -> u64) -> usize {
    let data = &reader.data[reader.pos..];
    // Some writers cut the last group short.
    let whole = data.len().checked_div(width).unwrap_or(groups).max(1);
    let groups = groups.min(whole);
    kernel(data.as_ptr(), groups);
    reader.pos += data.len().min(groups * width);
    groups
}

/// Delta-packed values: a header, then blocks of differences, whose miniblocks each have their own
/// bit width.
pub struct Delta {
    /// How many values there are in total.
    pub count: usize,
    state: DeltaState,
    miniblock_len: usize,
    /// Differences in miniblocks that haven't started yet.
    differences: usize,
    /// The widths of the block's miniblocks, and how many of them have started.
    widths: Vec<u8>,
    started: usize,
    /// How many differences are left in the current miniblock.
    left: usize,
    /// Whether the last value was read, which isn't followed by a difference.
    is_done: bool,
}

/// Real files have at most a few dozen in each block.
const MOST_MINIBLOCKS: usize = 1 << 12;

const MOST_DELTA_BITS: u8 = 64;

impl Delta {
    /// Only reads the header.
    pub fn new(reader: &mut Reader) -> Self {
        let [block_len, miniblocks, values] = [(); 3].map(|()| reader.varint() as usize);
        require((1..=MOST_MINIBLOCKS).contains(&miniblocks) && block_len <= i32::MAX as usize && values <= i32::MAX as usize, "differences have an impossible size");
        // They should have a multiple of 32 values, but every multiple of 8 works.
        let miniblock_len = block_len / miniblocks;
        require(miniblock_len > 0 && miniblock_len.is_multiple_of(ROWS_PER_STEP), "miniblocks have an impossible size");
        let state = DeltaState { next: reader.zigzag(), min_delta: 0 };
        Delta {
            count: values,
            state,
            miniblock_len,
            differences: values.saturating_sub(1),
            widths: vec![0; miniblocks],
            started: miniblocks,
            left: 0,
            is_done: values == 0,
        }
    }

    /// Moves past all blocks, and returns a copy of them.
    pub fn blocks(&self, content: &mut Content) -> Vec<u8> {
        let (mut blocks, mut left) = (vec![], self.differences);
        while left > 0 {
            let start = blocks.len();
            let mut header = Reader::new(content.peek(MOST));
            header.zigzag();
            let widths = header.pos;
            blocks.resize(start + widths + self.widths.len(), 0);
            content.copy_to(&mut blocks[start..]);
            let miniblocks = left.div_ceil(self.miniblock_len).min(self.widths.len());
            let widths = &blocks[start + widths..][..miniblocks];
            require(widths.iter().all(|width| *width <= MOST_DELTA_BITS), "differences have too many bits");
            let len: usize = widths.iter().map(|width| *width as usize * self.miniblock_len / 8).sum();
            require(len <= content.len(), "a page has fewer values than it says");
            let end = blocks.len();
            blocks.resize(end + len, 0);
            content.copy_to(&mut blocks[end..]);
            left = left.saturating_sub(miniblocks * self.miniblock_len);
        }
        let len = blocks.len();
        blocks.resize(len + PADDING, 0);
        blocks.truncate(len);
        blocks
    }

    /// Writes up to `groups` groups of 8 values, and returns how many values it was.
    fn read(&mut self, content: &mut Content, ty: ColumnType, groups: usize, out: *mut u8) -> usize {
        if self.left == 0 {
            if self.differences == 0 {
                require(!std::mem::replace(&mut self.is_done, true), "a page has fewer values than it says");
                // Nothing comes after the last value, so it isn't followed by a difference.
                unsafe { out.copy_from_nonoverlapping(self.state.next.to_le_bytes().as_ptr(), ty.width()) };
                return 1;
            }
            if self.started == self.widths.len() {
                self.state.min_delta = content.read(|r| r.zigzag());
                content.copy_to(&mut self.widths);
                self.started = 0;
            }
            require(self.widths[self.started] <= MOST_DELTA_BITS, "differences have too many bits");
            self.started += 1;
            self.left = self.miniblock_len;
            self.differences = self.differences.saturating_sub(self.miniblock_len);
        }
        let width = self.widths[self.started - 1] as usize;
        let kernel = decode(Decoder::Delta { ty, width });
        let state = (&raw mut self.state).cast();
        let groups = groups.min(self.left / 8);
        let groups = content.read(|r| unpack(r, width, groups, |data, groups| unsafe { kernel(data, groups, state, out) }));
        self.left -= groups * 8;
        groups * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unlimited;

    /// Packs numbers into as few bytes as possible, without completing the last group of 8.
    fn pack(values: &[u32], width: usize) -> Vec<u8> {
        let mut bytes = vec![0; (values.len() * width).div_ceil(8)];
        for bit in 0..values.len() * width {
            bytes[bit / 8] |= ((values[bit / width] >> (bit % width) & 1) << (bit % 8)) as u8;
        }
        bytes
    }

    /// A page with garbage after it.
    fn page(kind: PageKind<'static>, values: usize, data: &[u8]) -> (PageKind<'static>, usize, Vec<u8>) {
        (kind, values, [data, &[0xff; PADDING]].concat())
    }

    fn check(pages: &[(PageKind, usize, Vec<u8>)], expected: &[Option<i32>]) {
        for batch in [1, 3, 8, 28] {
            let pages = pages.iter().map(|(kind, values, data)| {
                let data = &data[..data.len() - PADDING];
                Page { kind: *kind, repetition: &[], values: *values, data, before: 0, after: 0, uncompressed_len: data.len(), codec: None, is_sampled: false }
            });
            let mut buffers = Buffers::default();
            let mut reader = ColumnReader::new(ColumnType::Int32, Physical::Int32, None, Some(Definition { present: 1, most: 1 }), pages.collect(), &mut buffers, unlimited());
            let mut read = vec![];
            while read.len() < expected.len() {
                let rows = batch.min(expected.len() - read.len());
                let ColumnBatch { values, valid } = reader.read(rows);
                for i in 0..rows {
                    let is_valid = valid.is_null() || unsafe { *valid.add(i / 8) } >> (i % 8) & 1 == 1;
                    read.push(is_valid.then(|| unsafe { values.cast::<i32>().add(i).read_unaligned() }));
                }
            }
            assert_eq!(read, expected, "in batches of {batch}");
        }
    }

    /// Neither DuckDB nor PyArrow write pages like these.
    /// Pages end anywhere within a byte.
    #[test]
    fn true_and_false() {
        for rows in [1, 5, 8, 9, 13, 16, 17, 64, 100, 2047] {
            let values: Vec<i32> = (0..rows).map(|row| (row % 3 == 0 || row % 7 == 5) as i32).collect();
            let mut bits = vec![0u8; values.len().div_ceil(8)];
            values.iter().enumerate().for_each(|(row, value)| bits[row / 8] |= (*value as u8) << (row % 8));
            // The same as one packed run. Its size comes first, and then how many groups it has.
            let groups = bits.len();
            let header = if groups < 64 { vec![(groups << 1 | 1) as u8] } else { vec![(groups << 1 | 0x81) as u8, (groups >> 6) as u8] };
            let runs = [&((header.len() + bits.len()) as u32).to_le_bytes()[..], &header, &bits].concat();
            for (encoding, data) in [(Encoding::Plain, &bits), (Encoding::Runs, &runs)] {
                let padded = [&data[..], &[0xff; PADDING]].concat();
                let page = || Page { kind: PageKind::V1(encoding), repetition: &[], values: values.len(), data: &padded[..data.len()], before: 0, after: 0, uncompressed_len: data.len(), codec: None, is_sampled: false };
                let mut buffers = Buffers::default();
                let mut reader = ColumnReader::new(ColumnType::Int32, Physical::Bit, None, None, vec![page(), page()], &mut buffers, unlimited());
                let mut read = vec![];
                for n in [3.min(values.len()), values.len() - 3.min(values.len()), values.len()] {
                    let batch = reader.read(n);
                    read.extend_from_slice(unsafe { from_raw_parts(batch.values.cast::<i32>(), n) });
                }
                assert_eq!(read, [&values[..], &values].concat(), "{rows} rows, {encoding:?}");
            }
        }
    }

    #[test]
    fn pages_that_are_cut_short() {
        let entries: Vec<u8> = (0..8).flat_map(|i: i32| (i * 100).to_le_bytes()).collect();
        let codes = [1, 7, 0, 3, 3, 6, 2, 5, 4, 0, 7, 7, 1];
        let differences = [3, 0, 31, 1, 1, 9, 17, 2, 30];
        // A width of 3 bits, and a run of two packed groups.
        let packed = [&[3, 2 << 1 | 1][..], &pack(&codes, 3)].concat();
        // Blocks of 128 values in 4 miniblocks, 10 values, the first one is 50, and the smallest difference
        // is -1.
        let delta = [&[0x80, 1, 4, 10, 100, 1, 5, 0, 0, 0][..], &pack(&differences, 5)].concat();
        let pages = [
            page(PageKind::Dictionary, 8, &entries),
            page(PageKind::V2(Encoding::Dictionary, &[13 << 1, 1]), 13, &packed),
            page(PageKind::V2(Encoding::Dictionary, &[5 << 1, 0]), 5, &[]),
            page(PageKind::V2(Encoding::Delta, &[10 << 1, 1]), 10, &delta),
        ];
        let mut expected: Vec<Option<i32>> = codes.iter().map(|c| Some(*c as i32 * 100)).collect();
        expected.extend([None; 5]);
        expected.push(Some(50));
        for difference in differences {
            expected.push(Some(expected.last().unwrap().unwrap() + difference as i32 - 1));
        }
        check(&pages, &expected);
    }

    /// Codes can take up to 32 bits, however small the dictionary is. The ones that fill up the last group
    /// can be anything.
    #[test]
    fn codes_that_are_wider_than_necessary() {
        let entries: Vec<u8> = [5, 6, 7].iter().flat_map(|i: &i32| i.to_le_bytes()).collect();
        let mut codes = [2, 0, 1, 1, 2, 0, 0, 1, 2, 2, 1].to_vec();
        let expected: Vec<Option<i32>> = codes.iter().map(|c| Some(*c as i32 + 5)).collect();
        codes.resize(16, u32::MAX);
        for width in 2..=32 {
            let packed = [&[width as u8, 2 << 1 | 1][..], &pack(&codes, width)].concat();
            let pages = [page(PageKind::Dictionary, 3, &entries), page(PageKind::V2(Encoding::Dictionary, &[11 << 1, 1]), 11, &packed)];
            check(&pages, &expected);
        }
    }
}
