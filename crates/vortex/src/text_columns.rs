//! Decodes texts with [kernels](crate::kernels).
//!
//! An [`Array`] of texts becomes a [`TextColumn`] here, as one of numbers becomes a [`Column`]. Lengths, starts and codes are numbers, so they are columns themselves.
//!
//! Wherever there are only a few different texts, these are [entries](TextEntries) that rows have codes for: dictionaries, runs, and values that take the place of others. The engine gets the codes
//! then, and only calculates a function once for each entry.

use crate::{
    array::{Array, Encoding},
    bits::Bits,
    kernels::{AFTER_LIMIT, LONGEST_SYMBOL, LONGEST_TOKEN, Symbols, Tokens, find_texts},
    numbers::{Column, Entries, Space, Target, place},
    packed::BLOCK,
    texts::{MISSING_CODES, OTHER_LENGTH, UNUSUAL_TOKENS, tokens_are_fine},
    values::{Content, Room, Values},
};
use extension::{BATCH, Bytes, Dictionary, SHORT_TEXT, TEXT_SLACK, broken, require};
use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// A piece of a column with texts, from a single segment.
pub struct TextColumn {
    pub len: usize,
    texts: Texts,
    pub valid: Bits,
}

enum Texts {
    /// With [`TEXT_SLACK`] more bytes.
    Same { text: Arc<Vec<u8>>, can_match: bool },
    /// Right after each other in the file.
    Plain { place: Range<usize>, starts: Column },
    /// See [`Views`](crate::texts::Views).
    Views { views: Range<usize>, buffers: Vec<Range<usize>> },
    /// Right after each other, but compressed. The starts are about the codes, and the lengths about the texts.
    Compressed { codes: Codes, starts: Column, lengths: Column },
    OfEntries { codes: Column, entries: Arc<TextEntries> },
}

/// What compressed texts are made of.
enum Codes {
    OnPair { codes: Column, tokens: Tokens },
    Fsst { place: Range<usize>, symbols: Symbols },
}

/// Texts that rows have codes for.
pub struct TextEntries {
    /// Empty in place of nulls. There's at least one, also if there are no entries.
    texts: Vec<Bytes>,
    /// How many entries there are.
    count: usize,
    valid: Option<Arc<Vec<bool>>>,
    /// No others have the same one.
    number: u64,
    /// Whether any row can match the conditions of the query.
    can_match: bool,
    /// What the texts refer to, if it isn't in the file.
    bytes: Vec<Vec<u8>>,
    of_values: Option<Owned>,
}

/// What texts can refer to that belongs to a column.
#[derive(Clone)]
enum Owned {
    Text(Arc<Vec<u8>>),
    Entries(Arc<TextEntries>),
}

/// What a column is made with.
#[derive(Clone, Copy)]
pub struct Given<'g, 'a> {
    pub segment: &'g [u8],
    pub room: &'g Room<'a>,
    /// Whether a text can match the conditions of the query.
    pub can_match: &'g dyn Fn(&[u8]) -> bool,
    /// Whether entries are needed for longer than the bytes of the segment. Then nothing in them may be in there.
    pub lasts: bool,
}

/// Which rows somebody wants.
#[derive(Clone)]
pub struct Rows<'r> {
    pub all: Range<usize>,
    /// Only these, in order, and counted from the first one.
    pub some: Option<&'r [u32]>,
}

/// Room for the texts of a batch.
#[derive(Default)]
pub struct TextSpace {
    pub texts: Vec<Bytes>,
    /// Whether texts are copied that could stay in the file.
    copies: bool,
    buffers: Buffers,
    lengths: Space<i32>,
    codes: Space<i32>,
    /// Which codes these are.
    loaded: Range<usize>,
    starts: Space<i64>,
    /// Where the codes of all wanted texts are.
    ranges: Vec<Range<usize>>,
}

/// What texts refer to, for each piece that they come from.
#[derive(Default)]
struct Buffers {
    all: Vec<Vec<u8>>,
    /// Only the first ones are in use.
    used: usize,
    /// How many bytes of each one count. That can be fewer than it has, if it's left from a query that needed more.
    counted: Vec<usize>,
}

/// Larger buffers aren't kept for the next query.
const MOST_KEPT: usize = 4 << 20;

/// How many codes of OnPair are decoded at once. With more, there would have to be more room after the last text, because each of them can have 16 bytes.
const AT_ONCE: usize = 256;

/// How many bytes there have to be after the last text while it's decoded, and while it's used.
const AFTER: usize = LONGEST_TOKEN * AT_ONCE + TEXT_SLACK;

impl Rows<'_> {
    pub fn len(&self) -> usize {
        self.some.map_or(self.all.len(), |some| some.len())
    }

    /// Only keeps the numbers of these rows, given those of all.
    pub fn pick<T: Copy>(&self, numbers: &mut [T]) {
        if let Some(some) = self.some {
            // They are in order, so nothing is overwritten that's still needed.
            some.iter().enumerate().for_each(|(i, row)| numbers[i] = numbers[*row as usize]);
        }
    }

    /// Calls this with each of them, counted from the first one.
    fn each(&self, mut then: impl FnMut(usize)) {
        match self.some {
            Some(some) => some.iter().for_each(|row| then(*row as usize)),
            None => (0..self.all.len()).for_each(then),
        }
    }
}

// ---- From arrays ----

impl TextColumn {
    /// `None` if there's no fast way.
    pub fn of(array: &Array, given: Given) -> Option<Self> {
        let Given { segment, room, can_match, .. } = given;
        let len = array.len;
        let valid = |valid| Bits::of_valid(valid, segment, room);
        let column = |texts: Texts, valid: Bits| TextColumn { len, texts, valid };
        let without_nulls = |array: &Array, target: Target| Column::of(array, target, segment, room).filter(|column| column.valid.is_all());
        let of_entries = |values: &Array, first: Option<&Values>| {
            Entries::are_worth_it(values.len, len).then_some(())?;
            Some(Arc::new(TextEntries::new(first, &TextColumn::of(values, given)?, len, given)))
        };
        let nulls = || column(Texts::Same { text: vec![0; TEXT_SLACK].into(), can_match: false }, Bits::All(false));
        Some(match &array.encoding {
            Encoding::Nulls => nulls(),
            Encoding::Constant(value) if value.valid.is_some() => nulls(),
            Encoding::Constant(value) => {
                let text = with_slack(value, room);
                column(Texts::Same { can_match: can_match(&text[..text.len() - TEXT_SLACK]), text: text.into() }, Bits::All(true))
            }
            Encoding::Same(of) => TextColumn::of(of, given)?,
            Encoding::Masked { values, valid: of_all } => TextColumn::of(values, given)?.and_valid(valid(of_all)?),
            Encoding::Struct { field: Some(field), valid: of_all } => TextColumn::of(field, given)?.and_valid(valid(of_all)?),
            Encoding::Texts { texts, valid: of_all } => column(Texts::Plain { place: place(texts.bytes, segment), starts: without_nulls(&texts.starts.array, Target::Places)? }, valid(of_all)?),
            Encoding::Views { views, valid: of_all } => column(Texts::Views { views: place(views.views, segment), buffers: views.buffers.iter().map(|buffer| place(buffer, segment)).collect() }, valid(of_all)?),
            Encoding::Pairs { pairs, lengths, valid: of_all } => {
                let bytes = pairs.tokens.bytes;
                let starts: Vec<usize> = without_nulls(&pairs.tokens.starts.array, Target::Places)?.all(segment, room).into_iter().map(|start| start as usize).collect();
                require(starts.is_sorted() && tokens_are_fine(&starts) && starts.last().is_none_or(|end| *end <= bytes.len()), UNUSUAL_TOKENS);
                room.take(Tokens::size(starts.len().saturating_sub(1)), 1);
                let codes = Codes::OnPair { tokens: Tokens::new(bytes, &starts), codes: without_nulls(&pairs.codes, Target::Codes(1 << 16))? };
                column(Texts::Compressed { codes, starts: without_nulls(&pairs.starts.array, Target::Places)?, lengths: Column::of(lengths, Target::Lengths, segment, room)? }, valid(of_all)?)
            }
            Encoding::Codes { codes: of_texts, lengths, valid: of_all } => {
                let codes = Codes::Fsst { place: place(of_texts.codes.bytes, segment), symbols: Symbols::new(of_texts.symbols.iter().copied()) };
                column(Texts::Compressed { codes, starts: without_nulls(&of_texts.codes.starts.array, Target::Places)?, lengths: Column::of(lengths, Target::Lengths, segment, room)? }, valid(of_all)?)
            }
            Encoding::Dictionary { codes, values } => TextColumn::of_codes(codes, of_entries(values, None)?, segment, room)?,
            Encoding::Runs { ends, offset, values } => {
                let entries = of_entries(values, None)?;
                let ends = Column::ends(ends, segment, room)?;
                TextColumn::with_codes(|| Some(Column::numbers_of_runs(ends.clone(), *offset, len)), entries)?
            }
            Encoding::Sparse { fill, patches } => {
                let entries = of_entries(&patches.values, Some(fill))?;
                let places = Arc::new(Column::places(patches, segment, room)?);
                TextColumn::with_codes(|| Some(Column::numbers_of_places(places.clone(), len)), entries)?
            }
            _ => return None,
        })
    }

    /// Texts that belong to the entries of a dictionary.
    pub fn of_codes(codes: &Array, entries: Arc<TextEntries>, segment: &[u8], room: &Room) -> Option<Self> {
        TextColumn::with_codes(|| Column::of(codes, Target::Codes(entries.count), segment, room), entries.clone())
    }

    fn with_codes(codes_of: impl Fn() -> Option<Column>, entries: Arc<TextEntries>) -> Option<Self> {
        let codes = codes_of()?;
        let mut valid = codes.valid.clone();
        if let Some(each) = &entries.valid {
            valid = valid.and(Bits::OfEntries { codes: Arc::new(codes_of()?), each: each.clone() });
        }
        Some(TextColumn { len: codes.len, texts: Texts::OfEntries { codes, entries }, valid })
    }

    fn and_valid(self, valid: Bits) -> Self {
        TextColumn { valid: self.valid.and(valid), ..self }
    }

    /// What has to stay in memory for its texts, apart from the file and the space of a batch.
    fn owned(&self) -> Option<Owned> {
        match &self.texts {
            Texts::Same { text, .. } => Some(Owned::Text(text.clone())),
            Texts::OfEntries { entries, .. } => Some(Owned::Entries(entries.clone())),
            Texts::Plain { .. } | Texts::Views { .. } | Texts::Compressed { .. } => None,
        }
    }

    /// Whether any row can match the conditions of the query. That only looks at texts that are there once for many rows.
    pub fn can_match(&self) -> bool {
        let is_null = matches!(self.valid, Bits::All(false));
        !is_null && match &self.texts {
            Texts::Same { can_match, .. } => *can_match,
            Texts::OfEntries { entries, .. } => entries.can_match,
            _ => true,
        }
    }
}

/// A single text, with everything that generated code can read after it.
fn with_slack(value: &Values, room: &Room) -> Vec<u8> {
    let Content::Texts(texts) = &value.content else { broken("it has something else where there should be texts") };
    room.take(texts[0].bytes().len() + TEXT_SLACK, 1);
    [texts[0].bytes(), &[0; TEXT_SLACK]].concat()
}

impl TextEntries {
    /// If there's a first one, it comes before the values. `rows` is how many have a code for one of them.
    pub fn new(first: Option<&Values>, values: &TextColumn, rows: usize, given: Given) -> Self {
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let Given { segment, room, can_match, lasts } = given;
        let count = first.is_some() as usize + values.len;
        room.take(count + 1, size_of::<Bytes>());
        let mut entries = TextEntries { texts: Vec::with_capacity(count + 1), count, valid: None, number: NUMBER.fetch_add(1, Ordering::Relaxed), can_match: false, bytes: vec![], of_values: values.owned() };
        let mut valid = vec![];
        if let Some(first) = first {
            let text = with_slack(first, room);
            entries.texts.push(Bytes::new(&text[..text.len() - TEXT_SLACK]));
            entries.bytes.push(text);
            valid.push(first.is_valid(0));
        }
        let mut space = TextSpace { copies: lasts, ..TextSpace::default() };
        for start in (0..values.len).step_by(BATCH) {
            space.clear();
            values.write(segment, &Rows { all: start..values.len.min(start + BATCH), some: None }, &mut space, room);
            entries.texts.append(&mut space.texts);
            // Their addresses stay the same.
            entries.bytes.append(&mut space.buffers.all);
        }
        if !values.valid.is_all() || valid.contains(&false) {
            valid.extend(values.valid.all(segment, values.len, room));
            entries.texts.iter_mut().zip(&valid).filter(|(_, valid)| !**valid).for_each(|(text, _)| *text = Bytes::default());
            entries.valid = Some(Arc::new(valid));
        }
        // They are compared one after the other, which isn't worth it if there are many.
        entries.can_match = count > rows / 8 + 1 || entries.any(segment, can_match);
        if entries.texts.is_empty() {
            entries.texts.push(Bytes::default());
        }
        entries
    }

    /// Whether this is the case for any of the texts.
    fn any(&self, segment: &[u8], is_one: &dyn Fn(&[u8]) -> bool) -> bool {
        let is_valid = |number: usize| self.valid.as_ref().is_none_or(|valid| valid[number]);
        let mut all_bytes = vec![segment];
        self.add_bytes(&mut all_bytes);
        self.texts.iter().enumerate().filter(|(number, _)| is_valid(*number)).any(|(_, text)| {
            if !text.has_address() {
                let bytes = [text.first.to_le_bytes(), text.rest.to_le_bytes()].concat();
                return is_one(&bytes[4..4 + text.len()]);
            }
            let within = |bytes: &[u8]| {
                let start = (text.rest as usize).wrapping_sub(bytes.as_ptr() as usize);
                bytes.get(start..start.checked_add(text.len())?).map(is_one)
            };
            all_bytes.iter().copied().find_map(within).expect("a text is where it was written to")
        })
    }

    /// Everything that isn't in the file.
    fn add_bytes<'t>(&'t self, to: &mut Vec<&'t [u8]>) {
        to.extend(self.bytes.iter().map(|bytes| &bytes[..]));
        match &self.of_values {
            Some(Owned::Text(text)) => to.push(text),
            Some(Owned::Entries(entries)) => entries.add_bytes(to),
            None => {}
        }
    }

    #[cfg(test)]
    pub fn get(&self, number: usize) -> Bytes {
        self.texts[number]
    }

    /// For the engine.
    pub fn dictionary(&self) -> Dictionary {
        Dictionary { entries: self.texts.as_ptr(), count: self.texts.len(), number: self.number }
    }
}

// ---- To rows ----

impl TextSpace {
    /// For other rows. What was written before can't be used anymore.
    pub fn clear(&mut self) {
        self.texts.clear();
        self.buffers.used = 0;
        self.loaded = 0..0;
    }

    /// For whoever needs it next, who has to count the memory again.
    pub fn pass_on(&mut self) {
        self.clear();
        self.buffers.all.retain(|buffer| buffer.len() <= MOST_KEPT);
        self.buffers.counted = vec![0; self.buffers.all.len()];
    }
}

impl Buffers {
    /// The number of another one, with anything in it.
    fn next(&mut self, len: usize, room: &Room) -> usize {
        if self.used == self.all.len() {
            self.all.push(vec![]);
            self.counted.push(0);
        }
        let (buffer, counted) = (&mut self.all[self.used], &mut self.counted[self.used]);
        self.used += 1;
        // The next batches need about as much.
        let more = len + len / 4;
        if len > *counted {
            room.take(more - *counted, 1);
            *counted = more;
        }
        if buffer.len() < len {
            *buffer = vec![0; more];
        }
        self.used - 1
    }
}

impl TextColumn {
    /// Whether rows have codes for entries.
    pub fn has_codes(&self) -> bool {
        matches!(self.texts, Texts::OfEntries { .. })
    }

    /// The codes of some rows, and what they stand for, if that's how they are stored. Nulls have any code.
    pub fn codes(&self, segment: &[u8], rows: &Rows, out: &mut Space<i32>) -> Option<&TextEntries> {
        let Texts::OfEntries { codes, entries } = &self.texts else { return None };
        if !rows.some.is_some_and(|some| some.len() * 20 <= rows.all.len() && codes.write_some(segment, rows.all.start, some, out)) {
            codes.write(segment, rows.all.clone(), out, 0);
            rows.pick(out.numbers_mut());
        }
        Some(entries)
    }

    /// Adds the texts of some rows, at most [`BATCH`]. There can be anything in place of nulls.
    pub fn write(&self, segment: &[u8], rows: &Rows, space: &mut TextSpace, room: &Room) {
        let (first, count) = (space.texts.len(), rows.len());
        if count == 0 {
            return;
        }
        match &self.texts {
            Texts::Same { text, .. } => space.texts.extend(std::iter::repeat_n(Bytes::new(&text[..text.len() - TEXT_SLACK]), count)),
            Texts::OfEntries { entries, .. } => {
                self.codes(segment, rows, &mut space.codes);
                space.loaded = 0..0;
                space.texts.extend(space.codes.numbers()[..count].iter().map(|code| entries.texts[*code as usize]));
                if space.copies {
                    let mut all_bytes = vec![segment];
                    entries.add_bytes(&mut all_bytes);
                    space.copy(first, &all_bytes, room);
                }
            }
            Texts::Plain { place, starts } => {
                let bytes = &segment[place.clone()];
                starts.write(segment, rows.all.start..rows.all.end + 1, &mut space.starts, 0);
                let starts = space.starts.numbers();
                rows.each(|row| space.texts.push(Bytes::new(short_enough(bytes.get(starts[row] as usize..starts[row + 1] as usize).unwrap_or_else(|| broken("the texts in it end after their buffer"))))));
                space.copy(first, &[bytes], room);
            }
            Texts::Views { views, buffers } => {
                let views = &segment[views.clone()];
                rows.each(|row| {
                    let row = rows.all.start + row;
                    let (first, rest) = views[16 * row..][..16].split_at(8);
                    let [first, rest] = [first, rest].map(|half| u64::from_le_bytes(half.try_into().expect("it has 8 bytes")));
                    let (len, buffer, start) = (first as u32 as usize, rest as u32 as usize, (rest >> 32) as usize);
                    space.texts.push(if len <= SHORT_TEXT {
                        Bytes { first, rest }
                    } else {
                        match buffers.get(buffer).and_then(|buffer| segment[buffer.clone()].get(start..start + len)) {
                            Some(text) => Bytes::new(short_enough(text)),
                            // What's there for nulls can refer to anything.
                            None if !self.valid.is_set(segment, row) => Bytes::default(),
                            None => broken("a text in it is in a buffer that isn't there, or ends after it"),
                        }
                    });
                });
                let buffers: Vec<&[u8]> = buffers.iter().map(|buffer| &segment[buffer.clone()]).collect();
                space.copy(first, &buffers, room);
            }
            Texts::Compressed { codes, starts, lengths } => {
                lengths.write(segment, rows.all.clone(), &mut space.lengths, 0);
                rows.pick(space.lengths.numbers_mut());
                space.find_codes(segment, starts, rows);
                let bytes = codes.write(segment, count, space, room);
                space.texts.resize(first + count, Bytes::default());
                find_texts(&space.lengths.numbers()[..count], &space.buffers.all[bytes], &mut space.texts[first..]);
            }
        }
    }
}

impl TextSpace {
    /// If somebody needs them for longer: gives all texts from this one on a copy of what they have in one of these buffers.
    fn copy(&mut self, first: usize, buffers: &[&[u8]], room: &Room) {
        let texts = &mut self.texts[first..];
        let is_long = |text: &&mut Bytes| text.has_address();
        let all: usize = texts.iter_mut().filter(is_long).map(|text| text.len()).sum();
        if !self.copies || all == 0 {
            return;
        }
        let number = self.buffers.next(all + TEXT_SLACK, room);
        let bytes = &mut self.buffers.all[number];
        let mut at = 0;
        for text in texts.iter_mut().filter(is_long) {
            let len = text.len();
            let found = buffers.iter().find_map(|buffer| {
                let start = (text.rest as usize).wrapping_sub(buffer.as_ptr() as usize);
                buffer.get(start..start.checked_add(len)?)
            });
            bytes[at..at + len].copy_from_slice(found.expect("a text is in one of these"));
            text.rest = bytes[at..].as_ptr() as u64;
            at += len;
        }
    }

    /// Where the codes of some rows are, given where they start for each one.
    fn find_codes(&mut self, segment: &[u8], starts: &Column, rows: &Rows) {
        self.ranges.clear();
        if rows.some.is_none() {
            let [start, end] = [rows.all.start, rows.all.end].map(|row| starts.one(segment, row, &mut self.starts) as usize);
            self.ranges.push(start..end);
            return;
        }
        starts.write(segment, rows.all.start..rows.all.end + 1, &mut self.starts, 0);
        let starts = self.starts.numbers();
        rows.each(|row| {
            let (start, end) = (starts[row] as usize, starts[row + 1] as usize);
            match self.ranges.last_mut() {
                Some(last) if last.end == start && last.start <= end => last.end = end,
                _ => self.ranges.push(start..end),
            }
        });
    }
}

impl Codes {
    /// How many there are.
    fn len(&self) -> usize {
        match self {
            Codes::OnPair { codes, .. } => codes.len,
            Codes::Fsst { place, .. } => place.len(),
        }
    }

    /// Writes texts right after each other, given their lengths, and where their codes are. Returns the number of their buffer.
    fn write(&self, segment: &[u8], count: usize, space: &mut TextSpace, room: &Room) -> usize {
        let TextSpace { ranges, lengths, buffers, codes: some_codes, loaded, .. } = space;
        require(ranges.iter().all(|range| range.start <= range.end && range.end <= self.len()), MISSING_CODES);
        let all: usize = lengths.numbers()[..count].iter().map(|len| *len as usize).sum();
        // Before there's memory for them, because a file can say anything.
        let of_codes = ranges.iter().map(|range| range.len()).sum::<usize>();
        let is_possible = match self {
            Codes::OnPair { .. } => of_codes <= all && all <= LONGEST_TOKEN * of_codes,
            Codes::Fsst { .. } => all <= LONGEST_SYMBOL * of_codes,
        };
        require(is_possible, OTHER_LENGTH);
        let number = buffers.next(all + AFTER, room);
        let bytes = &mut buffers.all[number];
        let mut at = 0;
        match self {
            Codes::OnPair { codes, tokens } => {
                // All of them follow each other, or there are parts here and there.
                let step = if ranges.len() == 1 { BATCH } else { BLOCK };
                for range in ranges {
                    while range.start < range.end {
                        if !loaded.contains(&range.start) {
                            let first = range.start / step * step;
                            *loaded = first..codes.len.min(first + step);
                            codes.write(segment, loaded.clone(), some_codes, 0);
                        }
                        let end = range.end.min(loaded.end);
                        for codes in some_codes.numbers()[range.start - loaded.start..end - loaded.start].chunks(AT_ONCE) {
                            at += tokens.write(codes, &mut bytes[at..]);
                            require(at <= all, OTHER_LENGTH);
                        }
                        range.start = end;
                    }
                }
                *loaded = 0..0;
            }
            Codes::Fsst { place, symbols } => {
                let codes = &segment[place.clone()];
                for range in ranges {
                    at += symbols.write(&codes[range.clone()], &mut bytes[at..all + AFTER_LIMIT]).unwrap_or_else(|| broken(OTHER_LENGTH));
                }
            }
        }
        require(at == all, OTHER_LENGTH);
        number
    }
}

pub fn short_enough(text: &[u8]) -> &[u8] {
    require(text.len() <= i32::MAX as usize, "a text or a list in it has more than 2 GB");
    text
}
