//! Reads a column with numbers in batches: decompresses its pages, and runs the generated kernels on them.

use super::{
    content::{Content, MOST, PADDING},
    metadata::{Encoding, Page, PageKind, Physical, big_endian},
    runs::{Levels, bits_at, find_present},
    strings::{StringBuffers, Strings},
    thrift::Reader,
};
use crate::{ColumnType, kernels::decode, sink::BATCH, snappy::FIRST_STEP};
use compiler::{ColumnBatch, DECODE_SLACK, Decoder, DeltaState, MAX_DECIMAL_BYTES, ROWS_PER_STEP, Text, TimeUnit};
use std::{array::from_fn, iter::Peekable, ptr::null_mut, slice::from_raw_parts, vec::IntoIter};

const _: () = {
    let step = ROWS_PER_STEP * 8;
    assert!(step <= PADDING && DECODE_SLACK <= PADDING);
};

/// Buffers for reading one column, which are reused for all morsels.
#[derive(Default)]
pub struct Buffers {
    /// The dictionary as it's stored, and its values.
    dictionary_page: Vec<u8>,
    dictionary: Vec<u8>,
    levels: Vec<u8>,
    page: Vec<u8>,
    /// A page whose values have their bytes in different places, if it wasn't all in one piece.
    split: Vec<u8>,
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
}

pub struct ColumnReader<'a> {
    ty: ColumnType,
    physical: Physical,
    unit: Option<TimeUnit>,
    optional: bool,
    /// The pages after `open`.
    pages: Peekable<IntoIter<Page<'a>>>,
    open: Option<OpenPage<'a>>,
    dictionary: Dictionary<'a>,
    levels: &'a mut Vec<u8>,
    page: &'a mut Vec<u8>,
    split: &'a mut Vec<u8>,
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

/// It's only read if a page needs it.
enum Dictionary<'a> {
    Page(Page<'a>, &'a mut Vec<u8>, &'a mut Vec<u8>),
    Values(&'a [u8]),
}

/// A page that is being read.
struct OpenPage<'a> {
    /// Rows that haven't been read yet.
    rows: usize,
    levels: Option<Levels<'a>>,
    values: Values<'a>,
}

impl<'a> ColumnReader<'a> {
    pub fn new(ty: ColumnType, physical: Physical, unit: Option<TimeUnit>, optional: bool, pages: Vec<Page<'a>>, buffers: &'a mut Buffers) -> Self {
        let Buffers { dictionary_page, dictionary, levels, page, split, stored, values, expanded, valid, positions, picked, picked_valid } = buffers;
        let values = aligned(values, (BATCH + 8) * 8 + PADDING);
        let expanded = aligned(expanded, BATCH * 8 + PADDING);
        let valid = aligned(valid, BATCH / 8 + 8);
        let picked = aligned(picked, (BATCH + 8) * 8 + PADDING);

        let mut pages = pages.into_iter().peekable();
        let page_with_dictionary = pages.next_if(|page| matches!(page.kind, PageKind::Dictionary));
        let dictionary = page_with_dictionary.map_or(Dictionary::Values(&[]), |page| Dictionary::Page(page, dictionary_page, dictionary));
        ColumnReader {
            ty,
            physical,
            // The other one is always converted right away.
            unit: unit.filter(|unit| *unit != TimeUnit::Julian),
            optional,
            pages,
            open: None,
            dictionary,
            levels,
            page,
            split,
            stored,
            values,
            expanded,
            valid,
            positions,
            picked,
            picked_valid,
        }
    }

    fn dictionary(&mut self) -> &'a [u8] {
        let entries = match std::mem::replace(&mut self.dictionary, Dictionary::Values(&[])) {
            Dictionary::Values(entries) => entries,
            Dictionary::Page(page, buffer, dictionary) => {
                let len = page.values * self.ty.width();
                let (_, content) = page.open(false, &mut vec![], buffer);
                let mut values = Values::new(self.ty, Encoded::plain(self.ty, self.physical), content);
                if let Some(start) = values.in_place(page.values) {
                    unsafe { from_raw_parts(start, len) }
                } else {
                    dictionary.resize(len + 7 * self.ty.width(), 0);
                    values.read(page.values, dictionary, self.stored);
                    &dictionary[..len]
                }
            }
        };
        self.dictionary = Dictionary::Values(entries);
        entries
    }

    /// Opens the next page. Nothing of the one before can be used anymore, as its buffers are reused.
    fn next_page(&mut self) -> OpenPage<'a> {
        let page = self.pages.next().expect("the pages have as many rows as the row group");
        let (PageKind::V1(encoding) | PageKind::V2(encoding, _)) = page.kind else { unreachable!("only the first page can be a dictionary") };
        let open = if encoding == Encoding::DeltaBytes { Page::open_whole } else { Page::open };
        let (levels, mut content) = open(&page, self.optional, self.levels, self.page);
        let encoded = match encoding {
            Encoding::Plain if self.physical == Physical::Bit => Encoded::Dictionary(Codes::bits()),
            Encoding::Plain => Encoded::plain(self.ty, self.physical),
            // Pages with only nulls can be empty.
            _ if content.peek(1).is_empty() => Encoded::Plain,
            Encoding::Dictionary => {
                let width = content.read(|r| r.byte()) as usize;
                Encoded::Dictionary(Codes::new(width, Some(self.dictionary())))
            }
            Encoding::Runs => {
                // They come after their size, which nobody needs.
                content.copy_to(&mut [0; 4]);
                Encoded::Dictionary(Codes::new(1, None))
            }
            Encoding::Delta => Encoded::Delta(content.read(Delta::new)),
            Encoding::Split => {
                let bytes = std::mem::replace(&mut content, Content::uncompressed(&[])).rest(self.split);
                match Encoded::plain(self.ty, self.physical) {
                    Encoded::Converted(physical) => {
                        content = join(bytes, physical, self.split);
                        Encoded::Converted(physical)
                    }
                    _ => Encoded::Split { bytes, count: bytes.len() / self.ty.width(), at: 0 },
                }
            }
            Encoding::DeltaLength | Encoding::DeltaBytes => {
                content = make_plain(content, encoding, self.physical, self.split);
                Encoded::plain(self.ty, self.physical)
            }
        };
        OpenPage { rows: page.values, levels: levels.map(Levels::new), values: Values::new(self.ty, encoded, content) }
    }

    /// Moves on without looking at these rows. What was read before isn't valid anymore.
    pub fn skip(&mut self, mut rows: usize) {
        while rows > 0 {
            let Some(page) = self.open.as_mut().filter(|page| page.rows > rows) else {
                rows -= self.open.take().map_or(0, |page| page.rows);
                // Pages where nothing is needed don't even have to be decompressed.
                while let Some(page) = self.pages.next_if(|page| page.values <= rows) {
                    rows -= page.values;
                }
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
        if self.optional {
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
        if let Some(unit) = self.unit
            && present > 0
        {
            unsafe { decode(Decoder::Timestamps(unit))(start, present.div_ceil(8), null_mut(), self.values.as_mut_ptr()) };
            start = self.values.as_ptr();
        }
        if present == rows {
            return ColumnBatch { values: start, valid: std::ptr::null() };
        }
        if present > 0 {
            let groups = rows.div_ceil(8);
            let expand = Decoder::Expand { ty: self.ty };
            unsafe { decode(expand)(start, groups, self.valid.as_mut_ptr(), self.expanded.as_mut_ptr()) };
        }
        ColumnBatch { values: self.expanded.as_ptr(), valid: self.valid.as_ptr() }
    }

    /// Moves on by `rows` rows like `read`, but the result only has some of them, by number and in order. Doesn't do
    /// anything if that isn't faster.
    pub fn read_some(&mut self, rows: usize, wanted: &[u32]) -> Option<ColumnBatch> {
        if self.open.as_ref().is_none_or(|page| page.rows == 0) {
            self.open = Some(self.next_page());
        }
        let is_faster = match self.open.as_ref().unwrap().values.encoded {
            Encoded::Dictionary(_) => true,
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
        if let Some(unit) = self.unit
            && present > 0
        {
            let picked = self.picked.as_mut_ptr();
            unsafe { decode(Decoder::Timestamps(unit))(picked, present.div_ceil(8), null_mut(), picked) };
        }
        if present == wanted.len() {
            return Some(ColumnBatch { values: self.picked.as_ptr(), valid: std::ptr::null() });
        }
        if present > 0 {
            let expand = decode(Decoder::Expand { ty: self.ty });
            unsafe { expand(self.picked.as_ptr(), wanted.len().div_ceil(8), self.picked_valid.as_mut_ptr(), self.expanded.as_mut_ptr()) };
        }
        Some(ColumnBatch { values: self.expanded.as_ptr(), valid: self.picked_valid.as_ptr() })
    }
}

/// Picks the values at some positions.
///
/// # Safety
/// After the positions come some more, up to a multiple of 8, which have to be valid as well. Their values are also written.
pub unsafe fn gather(ty: ColumnType, from: *const u8, positions: *const u32, count: usize, to: *mut u8) {
    if count > 0 {
        unsafe { decode(Decoder::Gather { ty })(from, count.div_ceil(ROWS_PER_STEP), positions.cast_mut().cast(), to) };
    }
}

/// Puts the bytes of each value together, for decimals that are stored in some other way than in memory. That's rare, so
/// there's no kernel for it. The bytes can be in the buffer, which has the result afterwards.
fn join<'a>(bytes: &[u8], physical: Physical, buffer: &mut Vec<u8>) -> Content<'a> {
    let width = match physical {
        Physical::Int64 => 8,
        Physical::FixedBytes(size) => size,
        Physical::Bit | Physical::Int32 | Physical::Int96 | Physical::Bytes => unreachable!("these are never split and converted"),
    };
    let count = bytes.len() / width;
    let mut joined: Vec<u8> = (0..count).flat_map(|i| (0..width).map(move |byte| bytes[byte * count + i])).collect();
    joined.resize(count * width + PADDING, 0);
    *buffer = joined;
    Content::uncompressed(unsafe { from_raw_parts(buffer.as_ptr(), count * width) })
}

/// Turns a page of decimals with an encoding for strings into a plain one.
fn make_plain<'a>(content: Content, encoding: Encoding, physical: Physical, plain: &mut Vec<u8>) -> Content<'a> {
    let mut strings = Strings::new(encoding, content);
    let mut values = vec![Text::default(); strings.count()];
    let mut buffers = StringBuffers::default();
    strings.read(&mut values, &mut buffers);
    plain.clear();
    for value in &values {
        if physical == Physical::Bytes {
            plain.extend((value.len() as u32).to_le_bytes());
        }
        plain.extend_from_slice(unsafe { value.bytes() });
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
    Dictionary(Codes<'a>),
    Delta(Delta),
    /// The first bytes of all values, then all second ones, and so on. `at` is the number of the next value.
    Split { bytes: &'a [u8], count: usize, at: usize },
}

/// Dictionary codes, which are a mix of runs and bit-packed groups.
pub struct Codes<'a> {
    /// Can be larger than necessary.
    width: usize,
    /// If there is none, the values are the codes themselves, with 32 bits.
    dictionary: Option<&'a [u8]>,
    run: Run,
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

impl<'a> Codes<'a> {
    pub fn new(width: usize, dictionary: Option<&'a [u8]>) -> Self {
        Codes { width, dictionary, run: Run::Packed { count: 0 } }
    }

    /// For values with one bit each, up to the end of the page. That's the same as a single packed run.
    fn bits() -> Self {
        Codes { width: 1, dictionary: None, run: Run::Packed { count: usize::MAX / 8 * 8 } }
    }

    /// The value for a code, which has to be real.
    fn entry<T: Copy>(&self, code: usize) -> T {
        // Not a choice between two addresses, because then the code would have to be in memory.
        match self.dictionary {
            Some(dictionary) => unsafe { dictionary.as_ptr().cast::<T>().add(code).read_unaligned() },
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
        // Calls the function for each position before `end`.
        let mut pick = |end: usize, code: &dyn Fn(usize) -> u32| {
            while let Some(position) = positions.get(picked).filter(|position| (**position as usize) < end) {
                unsafe { out.add(picked).write_unaligned(code(*position as usize)) };
                picked += 1;
            }
        };
        while at < end {
            match &mut self.run {
                Run::Repeated { count: 0, .. } | Run::Packed { count: 0 } => self.run = Run::read(reader, self.width),
                Run::Repeated { value, count: left } => {
                    let n = (end - at).min(*left);
                    *left -= n;
                    at += n;
                    pick(at, &|_| *value as u32);
                }
                Run::Packed { count: left } => {
                    // The last group of the data can be cut short.
                    let whole = (reader.data.len() - reader.pos).checked_div(self.width).unwrap_or(usize::MAX);
                    let groups = ((end - at) / 8).min(*left / 8).min(whole);
                    if groups == 0 {
                        break;
                    }
                    let (packed, first) = (reader.data[reader.pos..].as_ptr(), at);
                    reader.pos += groups * self.width;
                    *left -= groups * 8;
                    at += groups * 8;
                    pick(at, &|position| {
                        let bit = (position - first) * self.width;
                        // There's always something after the last group.
                        let word = unsafe { packed.add(bit / 8).cast::<u64>().read_unaligned() };
                        (word >> (bit % 8) & mask) as u32
                    });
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
    fn read<T: Copy + Default>(&mut self, ty: ColumnType, reader: &mut Reader, count: usize, out: *mut T) -> usize {
        let kernel = decode(if self.dictionary.is_some() { Decoder::Dictionary { ty, width: self.width } } else { Decoder::Codes { width: self.width } });
        let dictionary = self.dictionary.map_or(null_mut(), |dictionary| dictionary.as_ptr().cast_mut());
        // Many columns have very short runs, so everything that changes stays in local variables.
        let mut codes = Reader { data: reader.data, pos: reader.pos };
        let last = codes.data.len().saturating_sub(MOST);
        let (mut run, mut done) = (self.run, 0);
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
                    // The group at the end of the data may have codes that aren't real, which can be larger than
                    // the dictionary.
                    let before_last = data.len().saturating_sub(1).checked_div(self.width).unwrap_or(usize::MAX);
                    let mut groups = (count - done).div_ceil(8).min(*left / 8).min(before_last);
                    if groups > 0 {
                        unsafe { kernel(data.as_ptr(), groups, dictionary, to.cast()) };
                    } else {
                        groups = 1;
                        unsafe { to.cast::<[T; 8]>().write_unaligned(self.last_group(data)) };
                    }
                    codes.pos += data.len().min(groups * self.width);
                    *left -= groups * 8;
                    done += groups * 8;
                }
            }
            if codes.pos > last {
                break;
            }
        }
        self.run = run;
        reader.pos = codes.pos;
        done
    }

    /// The values for 8 codes. Those that aren't in the dictionary become 0.
    fn last_group<T: Copy + Default>(&self, data: &[u8]) -> [T; 8] {
        from_fn(|i| {
            let code = (bits_at(data, i * self.width) & ((1 << self.width) - 1)) as usize;
            let is_real = self.dictionary.is_none_or(|dictionary| (code + 1) * size_of::<T>() <= dictionary.len());
            if is_real { self.entry(code) } else { T::default() }
        })
    }
}

impl Run {
    /// Many columns have very short runs, so a call would take a good part of the time.
    #[inline(always)]
    fn read(reader: &mut Reader, width: usize) -> Run {
        let header = reader.varint() as usize;
        if header & 1 == 1 {
            return Run::Packed { count: header >> 1 << 3 };
        }
        let value = reader.bytes(width.div_ceil(8)).iter().rev().fold(0, |v, b| v << 8 | *b as usize);
        Run::Repeated { value, count: header >> 1 }
    }
}

impl<'a> Page<'a> {
    /// The definition levels, if the column is optional, and the content after them. The buffers must not be used for
    /// anything else while these are.
    pub fn open(&self, optional: bool, levels: &mut Vec<u8>, buffer: &mut Vec<u8>) -> (Option<&'a [u8]>, Content<'a>) {
        let first_step = if self.is_sampled { FIRST_STEP } else { usize::MAX };
        let content = if self.snappy { unsafe { Content::snappy(self.data, self.uncompressed_len, first_step, buffer) } } else { Content::uncompressed(self.data) };
        self.split(optional, levels, content)
    }

    /// The same, but the content is in one piece.
    pub fn open_whole(&self, optional: bool, levels: &mut Vec<u8>, buffer: &mut Vec<u8>) -> (Option<&'a [u8]>, Content<'a>) {
        if !self.snappy {
            return self.open(optional, levels, buffer);
        }
        let len = self.uncompressed_len + PADDING.max(crate::snappy::SLACK);
        if buffer.len() < len {
            buffer.resize(len, 0);
        }
        let bytes = unsafe {
            crate::snappy::decompress(self.data, buffer.as_mut_ptr());
            from_raw_parts(buffer.as_ptr(), self.uncompressed_len)
        };
        self.split(optional, levels, Content::uncompressed(bytes))
    }

    fn split(&self, optional: bool, levels: &mut Vec<u8>, mut content: Content<'a>) -> (Option<&'a [u8]>, Content<'a>) {
        match self.kind {
            PageKind::V1(_) if optional => {
                let mut len = [0; 4];
                content.copy_to(&mut len);
                levels.resize(u32::from_le_bytes(len) as usize, 0);
                content.copy_to(levels);
                (Some(unsafe { from_raw_parts(levels.as_ptr(), levels.len()) }), content)
            }
            PageKind::V2(_, levels) if optional => (Some(levels), content),
            _ => (None, content),
        }
    }
}

impl Encoded<'_> {
    fn plain(ty: ColumnType, physical: Physical) -> Self {
        match (ty, physical) {
            (ColumnType::Int32, Physical::Int32) | (ColumnType::Int64, Physical::Int64) => Encoded::Plain,
            _ => Encoded::Converted(physical),
        }
    }
}

impl<'a> Values<'a> {
    pub fn new(ty: ColumnType, encoded: Encoded<'a>, content: Content<'a>) -> Self {
        Values { ty, content, encoded, extra: [0; 64], extra_start: 0, extra_end: 0 }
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
        let from = self.in_place(count).unwrap_or_else(|| {
            self.read(count, values, stored);
            values.as_ptr()
        });
        assert!(out.len() >= positions.len().next_multiple_of(8) * self.ty.width());
        unsafe { gather(self.ty, from, positions.as_ptr(), positions.len(), out.as_mut_ptr()) };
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
                    Some(dictionary) => unsafe { gather(self.ty, dictionary.as_ptr(), codes.as_ptr().cast(), picked, out.as_mut_ptr()) },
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
            Encoded::Plain => width,
            Encoded::Converted(Physical::Int64) => 8,
            Encoded::Converted(Physical::Int96) => 12,
            Encoded::Converted(Physical::FixedBytes(size)) => size,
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
                    let (from, distance) = (bytes[*at..].as_ptr(), &raw mut *distance);
                    unsafe { decode(Decoder::Split { ty: self.ty })(from, count.div_ceil(8), distance.cast(), out.as_mut_ptr()) };
                    *at += count;
                    return;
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

/// Writes the next `count` values, which are stored differently than in memory. `out` needs room for 7 more.
fn convert(physical: Physical, content: &mut Content, ty: ColumnType, count: usize, out: &mut [u8], stored: &mut Vec<u8>) {
    let (kernel, size) = match physical {
        Physical::Bit => unreachable!("these are packed runs"),
        Physical::Int32 => unreachable!("there's no type that needs more"),
        Physical::Int64 => (Decoder::Narrow, 8),
        Physical::Int96 => (Decoder::Timestamps(TimeUnit::Julian), 12),
        Physical::FixedBytes(size) => (Decoder::BigEndian { ty, bytes: size.min(MAX_DECIMAL_BYTES) }, size),
        Physical::Bytes => {
            for value in out.chunks_exact_mut(ty.width()).take(count) {
                let number = content.read(|r| {
                    let len = u32::from_le_bytes(r.bytes(4).try_into().unwrap());
                    big_endian(r.bytes(len as usize))
                });
                value.copy_from_slice(&number.to_le_bytes()[..ty.width()]);
            }
            return;
        }
    };
    let len = count * size;
    let mut start = content.peek(1).as_ptr();
    if content.peek(1).len() >= len && size <= MAX_DECIMAL_BYTES {
        content.skip(len);
    } else {
        stored.resize(len + PADDING, 0);
        content.copy_to(&mut stored[..len]);
        if size > MAX_DECIMAL_BYTES && physical != Physical::Int96 {
            // The first bytes are only copies of the sign.
            for i in 0..count {
                stored.copy_within((i + 1) * size - MAX_DECIMAL_BYTES..(i + 1) * size, i * MAX_DECIMAL_BYTES);
            }
        }
        start = stored.as_ptr();
    }
    unsafe { decode(kernel)(start, count.div_ceil(8), null_mut(), out.as_mut_ptr()) };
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
}

impl Delta {
    /// Only reads the header.
    pub fn new(reader: &mut Reader) -> Self {
        let [block_len, miniblocks, values] = [(); 3].map(|()| reader.varint() as usize);
        let state = DeltaState { next: reader.zigzag(), min_delta: 0 };
        Delta {
            count: values,
            state,
            miniblock_len: block_len / miniblocks,
            differences: values.saturating_sub(1),
            widths: vec![0; miniblocks],
            started: miniblocks,
            left: 0,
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
            let len: usize = blocks[start + widths..][..miniblocks].iter().map(|width| *width as usize * self.miniblock_len / 8).sum();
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
                // Nothing comes after the last value, so it isn't followed by a difference.
                unsafe { out.copy_from_nonoverlapping(self.state.next.to_le_bytes().as_ptr(), ty.width()) };
                return 1;
            }
            if self.started == self.widths.len() {
                self.state.min_delta = content.read(|r| r.zigzag());
                content.copy_to(&mut self.widths);
                self.started = 0;
            }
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
                Page { kind: *kind, values: *values, data, uncompressed_len: data.len(), snappy: false, is_sampled: false }
            });
            let mut buffers = Buffers::default();
            let mut reader = ColumnReader::new(ColumnType::Int32, Physical::Int32, None, true, pages.collect(), &mut buffers);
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
                let page = || Page { kind: PageKind::V1(encoding), values: values.len(), data: &padded[..data.len()], uncompressed_len: data.len(), snappy: false, is_sampled: false };
                let mut buffers = Buffers::default();
                let mut reader = ColumnReader::new(ColumnType::Int32, Physical::Bit, None, false, vec![page(), page()], &mut buffers);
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
