//! Decodes texts with [kernels](crate::kernels).
//!
//! An [`Array`] of texts becomes a [`TextColumn`] here, as one of numbers becomes a [`Column`]. Lengths, starts and codes are numbers, so they are columns themselves.
//!
//! Wherever there are only a few different texts, these are [entries](TextEntries) that rows have codes for: dictionaries, runs, and values that take the place of others. The engine gets the codes
//! then, and only calculates a function once for each entry.

use crate::{
    array::{Array, Encoding},
    bits::Bits,
    conditions::Lengths,
    kernels::{AFTER_LIMIT, LONGEST_SYMBOL, LONGEST_TOKEN, Stored, Symbols, Tokens, find_texts},
    numbers::{Column, Entries, Space, Target, place},
    packed::BLOCK,
    patterns::{Pattern, Search, SearchSpace},
    texts::{MISSING_CODES, OTHER_LENGTH, UNUSUAL_TOKENS, tokens_are_fine},
    values::{Content, Room, Values},
};
use extension::{BATCH, Bytes, Dictionary, Memory, Result, SHORT_TEXT, TEXT_SLACK, broken, require};
use std::{
    ops::Range,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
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
    Compressed { codes: Codes, starts: Column, lengths: Column, searches: ByPattern<Search> },
    OfEntries { codes: Column, entries: Arc<TextEntries> },
}

/// What's made once for each pattern of the query, by its number. `None` if it's better to decode the texts.
type ByPattern<T> = Vec<OnceLock<Option<T>>>;

fn for_patterns<T>(count: usize) -> ByPattern<T> {
    (0..count).map(|_| OnceLock::new()).collect()
}

/// What compressed texts are made of.
enum Codes {
    OnPair { codes: Column, tokens: Tokens },
    Fsst { place: Range<usize>, symbols: Symbols },
}

/// Texts that rows have codes for.
pub struct TextEntries {
    /// How many entries there are.
    pub count: usize,
    valid: Option<Arc<Vec<bool>>>,
    /// No others have the same one.
    number: u64,
    /// Whether any row can match the conditions of the query.
    can_match: bool,
    /// This one comes before all others, with [`TEXT_SLACK`] more bytes.
    first: Option<Vec<u8>>,
    values: TextColumn,
    /// The segment with the values, if it's another one than that of the codes.
    pub segment: Option<u32>,
    /// Whether nothing in the texts may refer to that segment.
    lasts: bool,
    /// Compressed ones are only decoded once somebody needs many of them.
    texts: OnceLock<EntryTexts>,
    /// For how many rows entries were decoded [one by one](Self::one_by_one).
    asked: AtomicUsize,
    /// 1 for each entry that matches.
    matches: ByPattern<Vec<i32>>,
}

struct EntryTexts {
    /// Empty in place of nulls. There's at least one, also if there are no entries.
    texts: Vec<Bytes>,
    /// What they refer to, if it's neither in the file nor belongs to the column with the values.
    bytes: Vec<Vec<u8>>,
}

/// For something that's counted already.
struct Counted;

impl Memory for Counted {
    fn take(&self, _: usize) -> Result<()> {
        Ok(())
    }

    fn give_back(&self, _: usize) {}
}

/// The segments that the rows of a piece refer to.
#[derive(Clone, Copy)]
pub struct Sources<'s> {
    pub segment: &'s [u8],
    /// The one with the entries of its dictionary, which can be the same.
    pub of_entries: &'s [u8],
}

/// What a column is made with.
#[derive(Clone, Copy)]
pub struct Given<'g, 'a> {
    pub segment: &'g [u8],
    pub room: &'g Room<'a>,
    pub wanted: WantedTexts<'g>,
    /// Whether entries are needed for longer than the bytes of the segment. Then nothing in them may be in there.
    pub lasts: bool,
}

/// Which texts can match the conditions of the query.
#[derive(Clone, Copy)]
pub struct WantedTexts<'g> {
    pub can_match: &'g dyn Fn(&[u8]) -> bool,
    /// The lengths of all that can, if these are known.
    pub lengths: Option<&'g Lengths>,
    /// How many patterns the query compares them with.
    pub patterns: usize,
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
    /// The codes of a batch that's searched, and how many bytes of them count.
    searched: Vec<u16>,
    counted: usize,
    found: SearchSpace,
}

/// What texts refer to, for each piece that they come from.
#[derive(Default)]
pub struct Buffers {
    all: Vec<Vec<u8>>,
    /// Only the first ones are in use.
    used: usize,
    /// How many bytes of each one count. That can be fewer than it has, if it's left from a query that needed more.
    counted: Vec<usize>,
}

/// Larger buffers aren't kept for the next query.
pub const MOST_KEPT: usize = 4 << 20;

/// Looking at texts of the right length first is worth it if there's at most one in so many. If one of them matches, they are decoded a second time.
pub const WORTH_IT: usize = 4;

/// Entries are decoded one by one for up to one row in so many entries, and then all of them.
const ONE_BY_ONE: usize = 16;

/// The same for comparing them with a pattern, because searching all of them takes less time than decoding.
const SEARCHED: usize = 64;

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

    /// Writes the numbers of these rows. If there are only few, the others aren't unpacked.
    pub fn write<T: Stored>(&self, column: &Column, segment: &[u8], out: &mut Space<T>) {
        let is_done = self.some.is_some_and(|some| are_few(some.len(), self.all.len()) && column.write_some(segment, self.all.start, some, out));
        if !is_done {
            column.write(segment, self.all.clone(), out, 0);
            self.pick(out.numbers_mut());
        }
    }

    /// Calls this with each of them, counted from the first one.
    pub fn each(&self, mut then: impl FnMut(usize)) {
        match self.some {
            Some(some) => some.iter().for_each(|row| then(*row as usize)),
            None => (0..self.all.len()).for_each(then),
        }
    }
}

/// Up to about a 20th of some rows, unpacking each of them on its own is faster than all of them together.
pub fn are_few(some: usize, all: usize) -> bool {
    some * 20 <= all
}

// ---- From arrays ----

impl TextColumn {
    /// `None` if there's no fast way.
    pub fn of(array: &Array, given: Given) -> Option<Self> {
        let Given { segment, room, wanted, .. } = given;
        let len = array.len;
        let valid = |valid| Bits::of_valid(valid, segment, room);
        let column = |texts: Texts, valid: Bits| TextColumn { len, texts, valid };
        let without_nulls = |array: &Array, target: Target| Column::of(array, target, segment, room).filter(|column| column.valid.is_all());
        let of_entries = |values: &Array, first: Option<&Values>| {
            Entries::are_worth_it(values.len, len).then_some(())?;
            Some(Arc::new(TextEntries::new(first, TextColumn::of(values, given)?, len, None, given)))
        };
        let nulls = || column(Texts::Same { text: vec![0; TEXT_SLACK].into(), can_match: false }, Bits::All(false));
        Some(match &array.encoding {
            Encoding::Nulls => nulls(),
            Encoding::Constant(value) if value.valid.is_some() => nulls(),
            Encoding::Constant(value) => {
                let text = with_slack(value, room);
                column(Texts::Same { can_match: (wanted.can_match)(&text[..text.len() - TEXT_SLACK]), text: text.into() }, Bits::All(true))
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
                let count = starts.len().saturating_sub(1);
                room.take(Tokens::size(count) + wanted.patterns * Search::size(count), 1);
                let codes = Codes::OnPair { tokens: Tokens::new(bytes, &starts), codes: without_nulls(&pairs.codes, Target::Codes(1 << 16))? };
                column(Texts::Compressed { codes, starts: without_nulls(&pairs.starts.array, Target::Places)?, lengths: Column::of(lengths, Target::Lengths, segment, room)?, searches: for_patterns(wanted.patterns) }, valid(of_all)?)
            }
            Encoding::Codes { codes: of_texts, lengths, valid: of_all } => {
                let codes = Codes::Fsst { place: place(of_texts.codes.bytes, segment), symbols: Symbols::new(of_texts.symbols.iter().copied()) };
                column(Texts::Compressed { codes, starts: without_nulls(&of_texts.codes.starts.array, Target::Places)?, lengths: Column::of(lengths, Target::Lengths, segment, room)?, searches: for_patterns(wanted.patterns) }, valid(of_all)?)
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
    pub fn new(first: Option<&Values>, values: TextColumn, rows: usize, segment_number: Option<u32>, given: Given) -> Self {
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let Given { segment, room, wanted, lasts } = given;
        let count = first.is_some() as usize + values.len;
        room.take(count + 1, size_of::<Bytes>());
        let valid = (!values.valid.is_all() || first.is_some_and(|first| !first.is_valid(0))).then(|| {
            let of_values = values.valid.all(segment, values.len, room);
            Arc::new(first.iter().map(|first| first.is_valid(0)).chain(of_values).collect())
        });
        let first = first.map(|first| with_slack(first, room));
        let is_compressed = values.are_compressed();
        let mut entries = TextEntries { count, valid, number: NUMBER.fetch_add(1, Ordering::Relaxed), can_match: true, first, values, segment: segment_number, lasts, texts: OnceLock::new(), asked: AtomicUsize::new(0), matches: for_patterns(wanted.patterns) };
        if is_compressed {
            room.take(count * wanted.patterns, size_of::<i32>());
            entries.values.count_all(segment, room);
        } else {
            let _ = entries.texts.set(entries.decode(segment, room));
        }
        entries.can_match = entries.any_can_match(rows, segment, wanted);
        entries
    }

    fn any_can_match(&self, rows: usize, segment: &[u8], wanted: WantedTexts) -> bool {
        let first_can = self.first.as_ref().is_some_and(|first| self.is_valid(0) && (wanted.can_match)(&first[..first.len() - TEXT_SLACK]));
        if first_can {
            return true;
        }
        let (mut space, room) = (TextSpace::default(), Room::new(&Counted));
        let batches = (0..self.values.len).step_by(BATCH).map(|start| start..self.values.len.min(start + BATCH));
        let mut most = self.count / WORTH_IT;
        // The first batch that has a match, or where that isn't quick to say. Then all texts are compared one after the other, which isn't worth it if there are many.
        let any = batches.map(|rows| self.values.matching(segment, rows, wanted, &mut most, &mut space, &room).map(|matching| !matching.is_empty())).find(|any| *any != Some(false));
        any.map_or(false, |any| any.unwrap_or_else(|| self.count > rows / 8 + 1 || self.any(segment, wanted.can_match)))
    }

    /// Whether so many rows should get their entries [one by one](TextColumn::write_few), because so few were needed so far that decoding all of them isn't worth it. Whoever asks has to do that then.
    pub fn one_by_one(&self, rows: usize) -> bool {
        self.texts.get().is_none() && self.asked.fetch_add(rows, Ordering::Relaxed) + rows <= self.count / ONE_BY_ONE
    }

    /// Which of them match a pattern: 1 or 0 for each entry, with anything for nulls. `None` if that isn't faster than decoding them, or if it isn't known yet, and so few rows were needed so far that
    /// their entries are better decoded [one by one](Self::one_by_one).
    fn matching(&self, (number, pattern): (usize, &Pattern), few: Option<usize>, segment: &[u8]) -> Option<&[i32]> {
        let are_few = few.is_some_and(|rows| self.asked.load(Ordering::Relaxed) + rows <= self.count / SEARCHED);
        if !self.values.are_compressed() || are_few && self.matches[number].get().is_none() {
            return None;
        }
        let find = || {
            let mut all: Vec<i32> = self.first.iter().map(|first| pattern.of.matches(&first[..first.len() - TEXT_SLACK]) as i32).collect();
            let before = all.len();
            all.resize(self.count, 0);
            let (mut space, room) = (TextSpace::default(), Room::new(&Counted));
            for start in (0..self.values.len).step_by(BATCH) {
                let rows = start..self.values.len.min(start + BATCH);
                let out = &mut all[before + start..][..rows.len()];
                self.values.find_matches(Sources { segment, of_entries: segment }, rows, (number, pattern), None, &mut space, &room, out).then_some(())?;
            }
            Some(all)
        };
        self.matches[number].get_or_init(find).as_deref()
    }

    fn is_valid(&self, number: usize) -> bool {
        self.valid.as_ref().is_none_or(|valid| valid[number])
    }

    /// All of them, given the bytes of their segment.
    fn texts(&self, segment: &[u8]) -> &EntryTexts {
        self.texts.get_or_init(|| self.decode(segment, &Room::new(&Counted)))
    }

    fn decode(&self, segment: &[u8], room: &Room) -> EntryTexts {
        let mut all = EntryTexts { texts: Vec::with_capacity(self.count + 1), bytes: vec![] };
        all.texts.extend(self.first.iter().map(|first| Bytes::new(&first[..first.len() - TEXT_SLACK])));
        let mut space = TextSpace { copies: self.lasts, ..TextSpace::default() };
        for start in (0..self.values.len).step_by(BATCH) {
            space.clear();
            self.values.write(Sources { segment, of_entries: segment }, &Rows { all: start..self.values.len.min(start + BATCH), some: None }, &mut space, room);
            all.texts.append(&mut space.texts);
            // Their addresses stay the same.
            all.bytes.append(&mut space.buffers.all);
        }
        if let Some(valid) = &self.valid {
            all.texts.iter_mut().zip(&**valid).filter(|(_, valid)| !**valid).for_each(|(text, _)| *text = Bytes::default());
        }
        if all.texts.is_empty() {
            all.texts.push(Bytes::default());
        }
        all
    }

    /// Whether this is the case for any of the texts.
    fn any(&self, segment: &[u8], is_one: &dyn Fn(&[u8]) -> bool) -> bool {
        let mut buffers = vec![segment];
        self.add_bytes(segment, &mut buffers);
        self.texts(segment).texts.iter().take(self.count).enumerate().filter(|(number, _)| self.is_valid(*number)).any(|(_, text)| with_bytes(text, &buffers, is_one))
    }

    /// Everything that isn't in the file.
    fn add_bytes<'t>(&'t self, segment: &[u8], to: &mut Vec<&'t [u8]>) {
        to.extend(self.first.iter().chain(&self.texts(segment).bytes).map(|bytes| &bytes[..]));
        match &self.values.texts {
            Texts::Same { text, .. } => to.push(text),
            Texts::OfEntries { entries, .. } => entries.add_bytes(segment, to),
            Texts::Plain { .. } | Texts::Views { .. } | Texts::Compressed { .. } => {}
        }
    }

    #[cfg(test)]
    pub fn get(&self, number: usize, segment: &[u8]) -> Bytes {
        self.texts(segment).texts[number]
    }

    /// For the engine, given the bytes of the segment with the values.
    pub fn dictionary(&self, segment: &[u8]) -> Dictionary {
        let texts = &self.texts(segment).texts;
        Dictionary { entries: texts.as_ptr(), count: texts.len(), number: self.number }
    }
}

/// Calls this with the bytes of a text, which are in one of these buffers if it isn't a short one.
pub fn with_bytes<R>(text: &Bytes, buffers: &[&[u8]], then: impl FnOnce(&[u8]) -> R) -> R {
    if !text.has_address() {
        let bytes = [text.first.to_le_bytes(), text.rest.to_le_bytes()].concat();
        return then(&bytes[4..4 + text.len()]);
    }
    let found = buffers.iter().find_map(|buffer| {
        let start = (text.rest as usize).wrapping_sub(buffer.as_ptr() as usize);
        buffer.get(start..start.checked_add(text.len())?)
    });
    then(found.expect("a text is where it was written to"))
}

// ---- To rows ----

impl TextSpace {
    /// For other rows. What was written before can't be used anymore.
    pub fn clear(&mut self) {
        self.texts.clear();
        self.buffers.clear();
        self.loaded = 0..0;
    }

    /// From now on, all texts refer to [these buffers](Self::buffers), also those that could stay in the file.
    pub fn keep_copies(&mut self) {
        self.copies = true;
    }

    pub fn buffers(&self) -> &[Vec<u8>] {
        self.buffers.used()
    }

    /// For whoever needs it next, who has to count the memory again.
    pub fn pass_on(&mut self) {
        self.clear();
        self.buffers.pass_on();
        self.counted = 0;
        if self.searched.capacity() * size_of::<u16>() > MOST_KEPT {
            (self.searched, self.found) = Default::default();
        }
    }
}

impl Buffers {
    /// How large one is made that has to have so many bytes, because the next batches need about as much.
    fn size(len: usize) -> usize {
        len + len / 4
    }

    /// The number of another one, with anything in it.
    pub fn next(&mut self, len: usize, room: &Room) -> usize {
        if self.used == self.all.len() {
            self.all.push(vec![]);
            self.counted.push(0);
        }
        let (buffer, counted) = (&mut self.all[self.used], &mut self.counted[self.used]);
        self.used += 1;
        let more = Buffers::size(len);
        if len > *counted {
            room.take(more - *counted, 1);
            *counted = more;
        }
        if buffer.len() < len {
            *buffer = vec![0; more];
        }
        self.used - 1
    }

    pub fn all_mut(&mut self, number: usize) -> &mut [u8] {
        &mut self.all[number]
    }

    pub fn used(&self) -> &[Vec<u8>] {
        &self.all[..self.used]
    }

    pub fn clear(&mut self) {
        self.used = 0;
    }

    pub fn pass_on(&mut self) {
        self.all.retain(|buffer| buffer.len() <= MOST_KEPT);
        self.counted = vec![0; self.all.len()];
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
        rows.write(codes, segment, out);
        Some(entries)
    }

    pub fn are_compressed(&self) -> bool {
        matches!(self.texts, Texts::Compressed { .. })
    }

    /// What rows have codes for, if they have any.
    pub fn entries(&self) -> Option<&TextEntries> {
        if let Texts::OfEntries { entries, .. } = &self.texts { Some(entries) } else { None }
    }

    /// The same as [`Self::write`] for rows that have codes, but without decoding the entries that they don't need.
    pub fn write_few(&self, Sources { segment, of_entries }: Sources, rows: &Rows, space: &mut TextSpace, room: &Room) {
        let Texts::OfEntries { codes, entries } = &self.texts else { unreachable!("only entries can be decoded one by one") };
        rows.write(codes, segment, &mut space.codes);
        let codes: Vec<usize> = space.codes.numbers()[..rows.len()].iter().map(|code| *code as usize).collect();
        let mut wanted = codes.clone();
        wanted.sort_unstable();
        wanted.dedup();
        // Those of the wanted ones, one after the other.
        let (before, first) = (space.texts.len(), entries.first.is_some() as usize);
        if let (Some(text), Some(0)) = (&entries.first, wanted.first()) {
            space.texts.push(Bytes::new(&text[..text.len() - TEXT_SLACK]));
        }
        let of_values = &wanted[wanted.partition_point(|code| *code < first)..];
        for wanted in of_values.chunk_by(|a, b| (a - first) / BATCH == (b - first) / BATCH) {
            let start = (wanted[0] - first) / BATCH * BATCH;
            let some: Vec<u32> = wanted.iter().map(|code| (code - first - start) as u32).collect();
            entries.values.write(Sources { segment: of_entries, of_entries }, &Rows { all: start..entries.values.len.min(start + BATCH), some: Some(&some) }, space, room);
        }
        let texts = space.texts.split_off(before);
        space.texts.extend(codes.iter().map(|code| texts[wanted.binary_search(code).expect("it's one of them")]));
    }

    /// Which of some rows can match, going by how long compressed texts are before they're decoded. `None` if more than this many have the right length. There can be nulls among those that it
    /// returns.
    pub fn matching(&self, segment: &[u8], rows: Range<usize>, wanted: WantedTexts, most: &mut usize, space: &mut TextSpace, room: &Room) -> Option<Vec<u32>> {
        let (Texts::Compressed { lengths, .. }, Some(wanted_lengths)) = (&self.texts, wanted.lengths) else { return None };
        lengths.write(segment, rows.clone(), &mut space.lengths, 0);
        let mut found = wanted_lengths.find(&space.lengths.numbers()[..rows.len()]);
        *most = most.checked_sub(found.len())?;
        space.clear();
        self.write(Sources { segment, of_entries: segment }, &Rows { all: rows, some: Some(&found) }, space, room);
        let buffers: Vec<&[u8]> = space.buffers.all.iter().map(|buffer| &buffer[..]).collect();
        let mut texts = space.texts.iter();
        found.retain(|_| with_bytes(texts.next().expect("there's one for each row"), &buffers, wanted.can_match));
        Some(found)
    }

    /// Writes 1 for each of some rows whose text matches a pattern, and 0 for the others, without decoding them. There can be anything in place of nulls. Returns false if that isn't faster than decoding
    /// them, which can depend on how many of these rows are needed, if that's few.
    #[allow(clippy::too_many_arguments)]
    pub fn find_matches(&self, Sources { segment, of_entries }: Sources, rows: Range<usize>, (number, pattern): (usize, &Pattern), few: Option<usize>, space: &mut TextSpace, room: &Room, out: &mut [i32]) -> bool {
        match &self.texts {
            Texts::OfEntries { codes, entries } => {
                let Some(matches) = entries.matching((number, pattern), few, of_entries) else { return false };
                codes.write(segment, rows.clone(), &mut space.codes, 0);
                space.loaded = 0..0;
                out.iter_mut().zip(&space.codes.numbers()[..rows.len()]).for_each(|(out, code)| *out = matches[*code as usize]);
                true
            }
            Texts::Compressed { codes: Codes::OnPair { codes, tokens }, starts, searches, .. } => {
                if few.is_some() || pattern.within().is_none() || matches!(searches[number].get(), Some(None)) {
                    return false;
                }
                let [first, end] = [rows.start, rows.end].map(|row| starts.one(segment, row, &mut space.starts) as usize);
                require(first <= end && end <= codes.len, MISSING_CODES);
                let more = ((end - first) * size_of::<u16>()).saturating_sub(space.counted);
                room.take(more, 1);
                space.counted += more;
                space.searched.clear();
                for start in (first / BLOCK * BLOCK..end).step_by(BATCH) {
                    let part = start..codes.len.min(start + BATCH);
                    codes.write(segment, part.clone(), &mut space.codes, 0);
                    let wanted = &space.codes.numbers()[first.max(start) - start..end.min(part.end) - start];
                    space.searched.extend(wanted.iter().map(|code| *code as u16));
                }
                space.loaded = 0..0;
                let Some(search) = searches[number].get_or_init(|| Search::new(pattern, tokens, &space.searched)) else { return false };
                if !search.look(&mut space.searched, &mut space.found) {
                    out.fill(0);
                    return true;
                }
                starts.write(segment, rows.start..rows.end + 1, &mut space.starts, 0);
                search.find(tokens, &space.searched, &space.starts.numbers()[..rows.len() + 1], &space.found, out);
                true
            }
            _ => false,
        }
    }

    /// Counts the memory that all of its texts take, if they are compressed.
    fn count_all(&self, segment: &[u8], room: &Room) {
        let Texts::Compressed { codes, lengths, .. } = &self.texts else { return };
        let mut space = Space::<i32>::default();
        for start in (0..self.len).step_by(BATCH) {
            let rows = start..self.len.min(start + BATCH);
            lengths.write(segment, rows.clone(), &mut space, 0);
            let all = space.numbers()[..rows.len()].iter().map(|len| *len as usize).sum::<usize>();
            require(all <= codes.longest() * codes.len(), OTHER_LENGTH);
            room.take(Buffers::size(all + AFTER), 1);
        }
    }

    /// Adds the texts of some rows, at most [`BATCH`]. There can be anything in place of nulls.
    pub fn write(&self, Sources { segment, of_entries }: Sources, rows: &Rows, space: &mut TextSpace, room: &Room) {
        let (first, count) = (space.texts.len(), rows.len());
        if count == 0 {
            return;
        }
        match &self.texts {
            Texts::Same { text, .. } => space.texts.extend(std::iter::repeat_n(Bytes::new(&text[..text.len() - TEXT_SLACK]), count)),
            Texts::OfEntries { entries, .. } => {
                self.codes(segment, rows, &mut space.codes);
                space.loaded = 0..0;
                let texts = &entries.texts(of_entries).texts;
                space.texts.extend(space.codes.numbers()[..count].iter().map(|code| texts[*code as usize]));
                if space.copies {
                    let mut buffers = vec![of_entries];
                    entries.add_bytes(of_entries, &mut buffers);
                    space.copy(first, &buffers, room);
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
            Texts::Compressed { codes, starts, lengths, .. } => {
                rows.write(lengths, segment, &mut space.lengths);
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
            with_bytes(text, buffers, |text| bytes[at..at + len].copy_from_slice(text));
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
        let (starts_of, ranges) = (&mut self.starts, &mut self.ranges);
        let mut add = |start: i64, end: i64| match ranges.last_mut() {
            Some(last) if last.end == start as usize && last.start <= end as usize => last.end = end as usize,
            _ => ranges.push(start as usize..end as usize),
        };
        // Each text ends where the next one starts.
        let mut both: Vec<u32> = vec![];
        if are_few(2 * rows.len(), rows.all.len()) {
            rows.each(|row| both.extend([row as u32, row as u32 + 1]));
            both.dedup();
        }
        if !both.is_empty() && starts.write_some(segment, rows.all.start, &both, starts_of) {
            let (starts, mut at) = (starts_of.numbers(), 0);
            rows.each(|row| {
                at += both[at..].iter().position(|of| *of as usize == row).expect("it's one of these");
                add(starts[at], starts[at + 1]);
            });
        } else {
            starts.write(segment, rows.all.start..rows.all.end + 1, starts_of, 0);
            let starts = starts_of.numbers();
            rows.each(|row| add(starts[row], starts[row + 1]));
        }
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

    /// How many bytes a code can stand for.
    fn longest(&self) -> usize {
        match self {
            Codes::OnPair { .. } => LONGEST_TOKEN,
            Codes::Fsst { .. } => LONGEST_SYMBOL,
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
            Codes::OnPair { .. } => of_codes <= all,
            Codes::Fsst { .. } => true,
        };
        require(is_possible && all <= self.longest() * of_codes, OTHER_LENGTH);
        let number = buffers.next(all + AFTER, room);
        let bytes = &mut buffers.all[number];
        let mut at = 0;
        match self {
            Codes::OnPair { codes, tokens } => {
                // All of them follow each other, or there are parts here and there. Unpacking single codes isn't faster than whole blocks, even for one row in a thousand.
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
