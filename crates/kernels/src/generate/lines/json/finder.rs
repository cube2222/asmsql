//! Generates the kernel that finds fields in lines of JSON.
//!
//! It doesn't go from one key to the next. Instead, it finds all places that matter in 64 bytes at once, and only looks at these:
//!
//! ```text
//! {"id": 5, "text": "say \"hi\"", "tags": ["id", 7], "user": "x" "size": 3}⏎
//! ·^······································^··································^    a key that could be needed, a bracket, or a line break
//! ·································································^··········    something that can't come here
//!  id                                     skipped                  error
//! ```
//!
//! To know what's a key, it has to know what's in a string, and what comes before that. This also shows whether all commas, colons
//! and values are where they should be, see `tokens.rs`. In the middle of a long text, none of that is necessary.
//!
//! The next key is usually the one that came next in the sample, so the kernel first compares with that. If its value is usually a
//! long string, it also writes down where that ends. After the last key that's needed, it only searches for the end of the line.
//! What comes there isn't checked, and neither is the value of that key. Whoever converts it has to do that.
//!
//! Lines that aren't as they usually are go to whoever called the kernel. These are ones that are broken before the last key
//! that's needed, and ones where a key is missing that could be written with escaped characters.

use super::{
    HAS_ESCAPES,
    nested::{look_back, skip_nested, skip_spaces_back},
    string_ends,
    tokens::{self, BLOCK, Block, Reader, any, bits, is, load},
};
use backend::{B16, BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of, ptr::null};

/// The lines, and what the kernel knows about them. It continues with the next row after an unusual line if that's added to `row`,
/// and `at` is the next line.
#[repr(C)]
#[derive(Debug)]
pub struct JsonLines {
    /// The first line, and the end of the last one, which is always a line break. It must be possible to read
    /// [`LINES_SLACK`](crate::generate::lines::LINES_SLACK) bytes after that.
    pub start: *const u8,
    pub end: *const u8,
    /// The next line. Not used if there's a list of rows.
    pub at: *const u8,
    /// How many rows are done, and how many there can be.
    pub row: usize,
    pub most: usize,
    /// Where each line starts, as a distance from `start`. The kernel adds those of new rows.
    pub starts: *mut u32,
    /// If the kernel is for some of the rows, their numbers. `row` and `most` are positions in this list.
    pub rows: *const u32,
    /// For each field, where its value starts in each row. All of them have to be `nowhere` before, and stay like this if there is
    /// none.
    pub places: *const *mut u32,
    pub nowhere: usize,
    /// The same for the ends of long strings, which have to be 0 before. See [`Fields::string_ends`](crate::generate::lines::Fields::string_ends).
    pub string_ends: *const *mut u32,
    pub search: *const Search,
}

/// Returns 0 if it's done, or 1 if the next line is unusual. In that case, it may have set some of its places already.
pub type JsonFindFn = unsafe extern "C" fn(*mut JsonLines) -> u64;

/// What a kernel gets about the fields. The keys come after it.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct Search {
    /// For both probes, what to compare with.
    wanted: [[u8; 16]; 2],
    /// For both probes, by the low half of the byte: a bit for each group of keys that can have it there.
    groups: [[u8; 16]; 2],
    /// The first key of each group.
    first: [*const u8; 8],
    /// How far away the probes are from the quote.
    offsets: [usize; 2],
    keys: *const u8,
    count: usize,
}

/// What follows after the bytes of a key and their mask.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct KeyInfo {
    /// With both quotes.
    len: usize,
    /// Its number in [`JsonLines::places`].
    number: usize,
    /// The next key of the same group, or null.
    next: *const u8,
    /// See [`Key::is_long`].
    is_long: usize,
}

/// A field to search for.
#[derive(Clone, Copy, Debug)]
pub struct Key<'a> {
    /// As it's written in the file, without its quotes.
    pub name: &'a [u8],
    /// See [`JsonLines::places`].
    pub number: usize,
    /// Whether it usually has long strings. Then the kernel looks for the end of them, instead of searching for keys in the text, and
    /// also writes it down. After the last key in a line, only the end of the line matters.
    pub is_long: bool,
}

/// Another byte that's compared, apart from the quote.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Probe {
    /// All keys have the same one.
    Same,
    /// Only compares the low half of the byte, but with those of all keys.
    Table,
}

/// A variant of the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JsonFinder {
    /// Where the lines come from: a list of rows, or one after the other.
    some_rows: bool,
    count: Count,
    probes: [Option<Probe>; 2],
    /// Whether to compare the probes at all places at once. Otherwise, every key is looked at.
    is_filtered: bool,
    /// How many vectors the longest key takes with its quotes.
    vectors: usize,
    /// Whether any of them has long strings.
    has_long: bool,
    /// Whether a key that can't be found could be written with other escaped characters than `\u00..`.
    any_escapes: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Count {
    Nothing,
    One,
    Several,
}

/// The fields that a query needs, and how to search for them.
pub struct JsonSearch {
    /// A [`Search`], and the keys.
    memory: Vec<[u8; 16]>,
    finder: JsonFinder,
}

// The pointers only go to its own memory.
unsafe impl Send for JsonSearch {}
unsafe impl Sync for JsonSearch {}

/// The longest key that this can search for, with its quotes. The kernel compares all of it, even at the end of the lines.
const LONGEST: usize = 6 * 16;

/// How far away from the quote a probe can be, so that everything it reads is within the slack after the lines.
const FURTHEST: usize = 40;

/// About how many cycles it takes to compare one probe in a block, to compare another one, and to look at a key that isn't needed.
const ONE_PROBE: usize = 4;
const SECOND_PROBE: usize = 2;
const OTHER_KEY: usize = 10;

/// The most keys of the sample to look at.
const MOST_KEYS: usize = 512;

impl JsonSearch {
    /// For keys in the order in which they usually come. The sample is only used to find out what's fast. `None` if a key is too long
    /// for the kernel.
    pub fn new(keys: &[Key], sample: &[u8]) -> Option<JsonSearch> {
        if keys.iter().any(|key| key.name.len() + 2 > LONGEST) {
            return None;
        }
        let quoted: Vec<Vec<u8>> = keys.iter().map(|key| [b"\"", key.name, b"\""].concat()).collect();
        let groups = groups(&quoted);
        let probes = Probes::new(&quoted, &groups, sample);
        let longest = quoted.iter().map(|key| key.len()).max().unwrap_or(0);
        let vectors = longest.div_ceil(16);
        let finder = JsonFinder {
            some_rows: false,
            count: match keys.len() {
                0 => Count::Nothing,
                1 => Count::One,
                _ => Count::Several,
            },
            probes: probes.offsets.map(|offset| offset.map(|offset| if same_byte(&quoted, offset).is_some() { Probe::Same } else { Probe::Table })),
            is_filtered: probes.are_worth_it,
            vectors,
            has_long: keys.iter().any(|key| key.is_long),
            any_escapes: keys.iter().any(|key| !key.name.is_ascii() || key.name.contains(&b'\\') || key.name.contains(&b'/')),
        };

        let (head, size) = (size_of::<Search>() / 16, key_size(vectors) / 16);
        // One more key, which nothing is the same as.
        let mut memory = vec![[0u8; 16]; head + (keys.len() + 1) * size];
        let start = memory.as_ptr();
        let address = |key: usize| unsafe { start.add(head + key * size) }.cast::<u8>();
        for (i, (quoted, key)) in quoted.iter().zip(keys).enumerate() {
            let entry = &mut memory[head + i * size..][..size];
            for (at, byte) in quoted.iter().enumerate() {
                entry[at / 16][at % 16] = *byte;
                entry[vectors + at / 16][at % 16] = 0xff;
            }
            let next = (i + 1..keys.len()).find(|other| groups[*other] == groups[i]).map_or(null(), address);
            let info = KeyInfo { len: quoted.len(), number: key.number, next, is_long: key.is_long as usize };
            unsafe { entry[2 * vectors..].as_mut_ptr().cast::<KeyInfo>().write(info) };
        }
        if vectors > 0 {
            memory[head + keys.len() * size + vectors][0] = 0xff;
        }
        let search = Search {
            wanted: probes.offsets.map(|offset| offset.map_or([0; 16], |offset| same_byte(&quoted, offset).map_or_else(|| table(&quoted, &groups, offset), |byte| [byte; 16]))),
            groups: probes.offsets.map(|offset| offset.map_or([0xff; 16], |offset| table(&quoted, &groups, offset))),
            first: from_fn(|group| (0..keys.len()).find(|key| groups[*key] == group).map_or(null(), address)),
            offsets: probes.offsets.map(|offset| offset.unwrap_or(0)),
            keys: address(0),
            count: keys.len(),
        };
        unsafe { memory.as_mut_ptr().cast::<Search>().write(search) };
        Some(JsonSearch { memory, finder })
    }

    /// The kernel for this, either for some rows, or for all lines.
    pub fn finder(&self, some_rows: bool) -> JsonFinder {
        JsonFinder { some_rows, ..self.finder }
    }

    /// For [`JsonLines::search`].
    pub fn as_ptr(&self) -> *const Search {
        self.memory.as_ptr().cast()
    }

    /// Everything that the kernel reads there.
    pub fn memory(&self) -> std::ops::Range<usize> {
        let range = self.memory.as_ptr_range();
        range.start as usize..range.end as usize
    }
}

/// How many bytes a key takes in memory.
fn key_size(vectors: usize) -> usize {
    2 * 16 * vectors + size_of::<KeyInfo>()
}

/// Splits keys into at most 8 groups. The ones in a group should look alike, so that a table doesn't find many others.
fn groups(keys: &[Vec<u8>]) -> Vec<usize> {
    let mut sorted: Vec<usize> = (0..keys.len()).collect();
    sorted.sort_by_key(|key| &keys[*key]);
    let mut groups = vec![0; keys.len()];
    sorted.into_iter().enumerate().for_each(|(i, key)| groups[key] = i * 8 / keys.len().max(8));
    groups
}

/// The byte at a place if it's the same in all keys.
fn same_byte(keys: &[Vec<u8>], offset: usize) -> Option<u8> {
    let first = *keys.first()?.get(offset)?;
    keys.iter().all(|key| key.get(offset) == Some(&first)).then_some(first)
}

/// See [`Search::groups`]. After the end of a key, anything can come.
fn table(keys: &[Vec<u8>], groups: &[usize], offset: usize) -> [u8; 16] {
    let has = |key: &Vec<u8>, half: usize| key.get(offset).is_none_or(|byte| *byte as usize % 16 == half);
    from_fn(|half| keys.iter().zip(groups).filter(|(key, _)| has(key, half)).fold(0, |bits, (_, group)| bits | 1 << group))
}

/// Which bytes of a key to compare first, and whether that's better than looking at every key.
struct Probes {
    offsets: [Option<usize>; 2],
    are_worth_it: bool,
}

impl Probes {
    /// Finds the ones that take the least time in the sample.
    fn new(keys: &[Vec<u8>], groups: &[usize], sample: &[u8]) -> Probes {
        let longest = keys.iter().map(|key| key.len()).max().unwrap_or(0).min(FURTHEST);
        let is_key = |at: &usize| sample[*at] == b'"' && matches!(sample[..*at].trim_ascii_end().last(), Some(b',' | b'{'));
        let places: Vec<usize> = (0..sample.len().saturating_sub(FURTHEST)).filter(is_key).collect();
        if places.is_empty() {
            return Probes { offsets: [(longest > 1).then_some(1), None], are_worth_it: false };
        }
        let step = places.len().div_ceil(MOST_KEYS);
        let places: Vec<usize> = places.into_iter().step_by(step).collect();
        let needed = places.iter().filter(|at| keys.iter().any(|key| sample[**at..].starts_with(key))).count();
        // The groups that each key could belong to if there's only a probe at this offset.
        let hits = (1..longest).map(|offset| {
            let (same, table) = (same_byte(keys, offset), table(keys, groups, offset));
            let hit = |at: &usize| {
                let byte = sample[at + offset];
                if same.is_some_and(|same| same != byte) { 0 } else { table[byte as usize % 16] }
            };
            places.iter().map(hit).collect()
        });
        let hits: Vec<Vec<u8>> = hits.collect();
        let count = |a: usize, b: usize| hits[a].iter().zip(&hits[b]).filter(|(a, b)| *a & *b != 0).count();
        let one = (0..hits.len()).map(|a| (count(a, a), [Some(a + 1), None])).min();
        let two = (0..hits.len()).flat_map(|a| (0..a).map(move |b| (b, a))).map(|(a, b)| (count(a, b), [Some(a + 1), Some(b + 1)])).min();
        let cost = |others: usize, per_block: usize| others * step * OTHER_KEY + sample.len() / BLOCK * per_block;
        let one = one.map(|(count, offsets)| (cost(count.saturating_sub(needed), ONE_PROBE), offsets));
        let two = two.map(|(count, offsets)| (cost(count.saturating_sub(needed), ONE_PROBE + SECOND_PROBE), offsets));
        let Some((least, offsets)) = one.into_iter().chain(two).min() else { return Probes { offsets: [None, None], are_worth_it: false } };
        Probes { offsets, are_worth_it: least < cost(places.len() - needed, 0) }
    }
}

/// What the code keeps in registers, and where it goes on.
struct Code {
    f: Builder,
    kind: JsonFinder,
    arguments: Var<P>,
    start: Var<P>,
    end: Var<P>,
    starts: Var<P>,
    places: Var<P>,
    nowhere: Var<X>,
    search: Var<P>,
    keys: Var<P>,
    count: Var<X>,
    most: Var<X>,
    /// How many rows are done, and the number of the current one.
    row: Var<X>,
    number: Var<X>,
    line: Var<P>,
    /// The current block, and what was found in it but not looked at yet.
    at: Var<P>,
    found: Var<X>,
    /// The key that should come next, and how many are still missing.
    key: Var<P>,
    left: Var<X>,
    /// The current place.
    place: Var<P>,
    /// `None` if there are no fields. Then only the line breaks matter.
    reader: Option<Reader>,
    /// 1 if the last block ended in a value of the object, or before one: after its colon.
    in_value: Var<X>,
    /// Places in the current block that show that the line is broken.
    wrong: Var<X>,
    /// Where a line can't end in the current block: in a string, or where a value or a comma has to come next.
    unfinished: Var<X>,
    wanted: [Var<B16>; 2],
    offsets: [Var<X>; 2],

    /// Starts the next row.
    next_line: Label,
    /// Searches the block after the current one, or the one at `at`.
    next_block: Label,
    search_block: Label,
    /// Takes the next place from the current block.
    next_place: Label,
    unusual: Label,
}

impl JsonFinder {
    /// See [`JsonFindFn`].
    pub fn generate(self) -> Function {
        let mut f = Builder::new();
        let arguments = f.parameter::<P>();
        let pointers = [
            offset_of!(JsonLines, start), offset_of!(JsonLines, end), offset_of!(JsonLines, at), offset_of!(JsonLines, starts), offset_of!(JsonLines, places),
            offset_of!(JsonLines, search),
        ];
        let [start, end, line, starts, places, search] = pointers.map(|offset| {
            let pointer = f.ldr_p(arguments, offset);
            f.variable(pointer)
        });
        let keys = f.ldr_p(search, offset_of!(Search, keys));
        let (keys, key) = (f.variable(keys), f.variable(keys));
        let wanted = [0, 1].map(|i| {
            let wanted = f.ldr_q(search, offset_of!(Search, wanted) + i * 16);
            f.variable(wanted.cast())
        });
        let offsets = [0, 1].map(|i| {
            let offset = f.ldr_x(search, offset_of!(Search, offsets) + i * 8);
            f.variable(offset)
        });
        let count = f.ldr_x(search, offset_of!(Search, count));
        let (count, left) = (f.variable(count), f.variable(count));
        let [row, most, nowhere] = [offset_of!(JsonLines, row), offset_of!(JsonLines, most), offset_of!(JsonLines, nowhere)].map(|offset| {
            let number = f.ldr_x(arguments, offset);
            f.variable(number)
        });
        let [found, number, in_value, wrong, unfinished]: [Var<X>; 5] = from_fn(|_| f.uninitialized());
        let [at, place]: [Var<P>; 2] = from_fn(|_| f.uninitialized());
        let reader = (self.count != Count::Nothing).then(|| Reader::new(&mut f));
        let [next_line, next_block, search_block, next_place, unusual] = from_fn(|_| f.label());
        let number = if self.some_rows { number } else { row };
        let code = Code {
            f, kind: self, arguments, start, end, starts, places, nowhere, search, keys, count, most, row, number, line, at, found, key, left, place, reader, in_value, wrong, unfinished, wanted, offsets, next_line,
            next_block, search_block, next_place, unusual,
        };
        code.generate()
    }
}

impl Code {
    fn generate(mut self) -> Function {
        let done = self.f.label();
        self.start_line(done);
        self.blocks();
        if let Some(reader) = self.reader {
            let (is_key, other, key) = (self.f.label(), self.f.label(), self.key);
            self.branch_different(key, other);
            // It can have the right name, but be in the wrong place.
            let is_wrong = self.is_here(self.wrong);
            self.f.branch_not_zero(is_wrong, self.unusual);
            self.f.place(is_key);
            self.take_value(reader);
            self.f.place(other);
            self.other_places(reader, is_key);
        }
        self.end_line();
        if let Some(reader) = self.reader {
            reader.skip_text(&mut self.f, self.at, self.search_block);
            self.f.set_rare(true);
            self.read_block(reader, true, self.next_block);
            self.f.jump(self.next_place);
            self.f.set_rare(false);
        }
        self.f.place(done);
        self.finish(0);
        let unusual = self.unusual;
        self.f.place(unusual);
        self.finish(1);
        self.f.finish()
    }

    fn finish(&mut self, result: usize) {
        let f = &mut self.f;
        f.str_p(self.line, self.arguments, offset_of!(JsonLines, at));
        f.str_x(self.row, self.arguments, offset_of!(JsonLines, row));
        let result = f.mov_x_imm(result);
        f.ret(result);
    }

    fn start_line(&mut self, done: Label) {
        let f = &mut self.f;
        f.place(self.next_line);
        f.branch_x(self.row, Cond::Eq, self.most, done);
        if self.kind.some_rows {
            let rows = f.ldr_p(self.arguments, offset_of!(JsonLines, rows));
            let number = f.ldr_w_at(rows, self.row);
            f.set(self.number, number);
            let line = f.ldr_w_at(self.starts, number);
            let line = f.add_p(self.start, line);
            f.set(self.line, line);
        } else {
            let left = f.distance(self.end, self.line);
            f.branch_zero(left, done);
        }
        f.set(self.at, self.line.fixed());
        let (is_open, is_space) = (f.label(), f.label());
        f.set_rare(true);
        let next = f.place_here();
        let first = f.ldrb(self.at, 0);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        f.branch_x_imm(first, Cond::Eq, b'{' as usize, is_open);
        f.branch_x_imm(first, Cond::Above, b' ' as usize, self.unusual);
        f.branch_x_imm(first, Cond::Ne, b'\n' as usize, is_space);
        // Lines without anything in them aren't rows.
        f.set(self.line, self.at.fixed());
        f.jump(self.next_line);
        f.place(is_space);
        f.jump(next);
        f.set_rare(false);
        f.place(is_open);
        self.open_line();
        self.start_object();
        self.f.jump(self.search_block);
    }

    /// Prepares for the keys of the next line.
    fn open_line(&mut self) {
        let f = &mut self.f;
        if !self.kind.some_rows {
            let start = f.distance(self.line, self.start);
            f.str_w_at(start, self.starts, self.row);
        }
        f.set(self.key, self.keys.fixed());
        f.set(self.left, self.count.fixed());
    }

    /// The next block starts after the first bracket of a line.
    fn start_object(&mut self) {
        if let Some(reader) = self.reader {
            reader.start(&mut self.f, true);
            self.set_in_value(false);
        }
    }

    fn set_in_value(&mut self, in_value: bool) {
        let in_value = self.f.mov_x_imm(in_value as usize);
        self.f.set(self.in_value, in_value);
    }

    /// Searches one block after the other, and goes on with a place.
    fn blocks(&mut self) {
        let next_block = self.next_block;
        self.f.place(next_block);
        let at = self.f.add_p_imm(self.at, BLOCK);
        self.f.set(self.at, at);
        self.f.place(self.search_block);
        if let Some(reader) = self.reader {
            self.read_block(reader, false, next_block);
        } else {
            let f = &mut self.f;
            let bytes = load(f, self.at.fixed());
            let breaks = is(f, bytes, b'\n');
            let any = any(f, breaks);
            f.branch_zero(any, next_block);
            let places = bits(f, breaks);
            f.set(self.found, places);
        }
        self.f.place(self.next_place);
        self.f.branch_zero(self.found, next_block);
        self.take_place();
    }

    /// Finds line breaks, brackets that open something, what could be a needed key, and what's wrong. Goes on with the next block if
    /// there's nothing. See [`Reader::tokens`] for `escapes`.
    fn read_block(&mut self, reader: Reader, escapes: bool, next_block: Label) {
        let tokens = reader.tokens(&mut self.f, self.at, escapes);
        let hits = self.kind.is_filtered.then(|| self.compare_probes());
        let f = &mut self.f;
        // Colons take turns with commas and the last bracket. So the difference between the two numbers has only ones from each colon up
        // to before the next one of the others, which is where values are. If one of them is missing, a bit is wrong at the next one.
        let starts = f.add_x(tokens.colons, self.in_value);
        let (values, in_value) = f.sub_x_borrow(tokens.ends, starts);
        f.set(self.in_value, in_value);
        let turns = f.orr_x(tokens.ends, tokens.colons);
        let out_of_turn = f.eor_x(values, tokens.colons);
        let out_of_turn = f.and_x(out_of_turn, turns);
        // Outside of values, there can only be keys.
        let wanted = f.bic_x(tokens.wanted, values);
        let not_keys = f.bic_x(wanted, tokens.strings);
        let wrong = f.orr_x(tokens.wrong, out_of_turn);
        let wrong = f.orr_x(wrong, not_keys);
        let keys = f.and_x(wanted, tokens.strings);
        let keys = hits.map_or(keys, |hits| f.and_x(keys, hits));
        let found = f.orr_x(keys, tokens.opening);
        let found = f.orr_x(found, tokens.breaks);
        let found = f.orr_x(found, wrong);
        f.branch_zero(found, next_block);
        f.set(self.found, found);
        f.set(self.wrong, wrong);
        let unfinished = f.orr_x(tokens.in_strings, values);
        f.set(self.unfinished, unfinished);
    }

    /// Sets the current place to the next one that was found in the block. There has to be one.
    fn take_place(&mut self) {
        let f = &mut self.f;
        let first = f.trailing_zeros_x(self.found);
        let place = f.add_p(self.at, first);
        f.set(self.place, place);
        let others = f.sub_x_imm(self.found, 1);
        let others = f.and_x(self.found, others);
        f.set(self.found, others);
    }

    /// Where a needed key could start in the current block.
    fn compare_probes(&mut self) -> Val<X> {
        let f = &mut self.f;
        let mut all: Option<Block> = None;
        for (i, probe) in self.kind.probes.into_iter().enumerate() {
            let Some(probe) = probe else { continue };
            let at = f.add_p(self.at, self.offsets[i]);
            let bytes = load(f, at);
            let wanted = self.wanted[i];
            let hits = match probe {
                Probe::Same => bytes.map(|bytes| f.cmeq_16b(bytes, wanted)),
                Probe::Table => {
                    let low = f.constant::<B16>([0xf; 16]);
                    bytes.map(|bytes| {
                        let half = f.and(bytes, low);
                        f.tbl_16b(wanted, half)
                    })
                }
            };
            all = Some(all.map_or(hits, |all| from_fn(|i| f.and(all[i], hits[i]))));
        }
        let mut hits = all.expect("there's a probe");
        if self.kind.probes.contains(&Some(Probe::Table)) {
            // These have a bit for each group.
            hits = hits.map(|hits| f.cmtst_16b(hits, hits));
        }
        bits(f, hits)
    }

    /// Jumps if the current place doesn't have this key.
    fn branch_different(&mut self, key: Var<P>, to: Label) {
        let (f, vectors) = (&mut self.f, self.kind.vectors);
        let different = (0..vectors).map(|i| {
            let bytes: Val<B16> = f.ldr_q(self.place, i * 16).cast();
            let (wanted, mask) = (f.ldr_q(key, i * 16).cast(), f.ldr_q(key, (vectors + i) * 16).cast());
            let different = f.eor(bytes, wanted);
            f.and(different, mask)
        });
        let different: Vec<Val<B16>> = different.collect();
        let different = different.into_iter().reduce(|a, b| f.orr(a, b)).expect("there's a key");
        let (low, high) = (f.fmov_x_d(different.cast()), f.umov_x_high(different.cast()));
        let different = f.orr_x(low, high);
        f.branch_not_zero(different, to);
    }

    fn info(&self, offset: usize) -> usize {
        2 * 16 * self.kind.vectors + offset
    }

    /// Sets the place of a field, given that its key is at the current one.
    fn take_value(&mut self, reader: Reader) {
        let len = self.info(offset_of!(KeyInfo, len));
        let number = self.info(offset_of!(KeyInfo, number));
        let is_long = self.info(offset_of!(KeyInfo, is_long));
        let (all_found, is_apart, no_value, set) = (self.f.label(), self.f.label(), self.f.label(), self.f.label());
        let f = &mut self.f;
        let value: Var<P> = f.uninitialized();
        let len = f.ldr_x(self.key, len);
        let after = f.add_p(self.place, len);
        f.set(value, after);
        let (colon, next) = (f.ldrb(after, 0), f.ldrb(after, 1));
        f.branch_x_imm(colon, Cond::Ne, b':' as usize, is_apart);
        // One space is as common as none.
        let space = f.compare_x_imm(next, Cond::Eq, b' ' as usize);
        let after = f.add_p(after, space);
        let after = f.add_p_imm(after, 1);
        f.set(value, after);
        let first = f.ldrb(after, 0);
        f.branch_x_imm(first, Cond::BelowEq, b' ' as usize, no_value);

        f.place(set);
        let number = f.ldr_x(self.key, number);
        let places = f.ldr_p_at(self.places, number);
        let known = f.ldr_w_at(places, self.number);
        // If a key comes twice, the first one counts.
        f.branch_x(known, Cond::Ne, self.nowhere, self.next_place);
        let place = f.distance(value, self.start);
        f.str_w_at(place, places, self.number);
        let left = f.sub_x_imm(self.left, 1);
        f.set(self.left, left);
        f.branch_zero(left, all_found);
        let long = f.label();
        if self.kind.has_long {
            let is_long = f.ldr_x(self.key, is_long);
            f.branch_not_zero(is_long, long);
        }
        let next = f.add_p_imm(self.key, key_size(self.kind.vectors));
        f.set(self.key, next);
        f.jump(self.next_place);
        f.place(long);
        if self.kind.has_long {
            self.long_string(reader, value);
        }

        // There can be more spaces.
        let f = &mut self.f;
        let after_colon = f.label();
        f.set_rare(true);
        f.place(is_apart);
        let byte = f.ldrb(value, 0);
        f.branch_x_imm(byte, Cond::Eq, b':' as usize, after_colon);
        f.branch_x_imm(byte, Cond::Above, b' ' as usize, self.unusual);
        f.branch_x_imm(byte, Cond::Eq, b'\n' as usize, self.unusual);
        let next = f.add_p_imm(value, 1);
        f.set(value, next);
        f.jump(is_apart);
        f.place(after_colon);
        let next = f.add_p_imm(value, 1);
        f.set(value, next);
        f.place(no_value);
        let byte = f.ldrb(value, 0);
        f.branch_x_imm(byte, Cond::Above, b' ' as usize, set);
        f.branch_x_imm(byte, Cond::Eq, b'\n' as usize, self.unusual);
        f.jump(after_colon);
        f.set_rare(false);

        f.place(all_found);
        self.leave_line();
    }

    /// The value of the current key is usually a long string. Finds its end, and goes on with that block.
    fn long_string(&mut self, reader: Reader, value: Var<P>) {
        let number = self.info(offset_of!(KeyInfo, number));
        let f = &mut self.f;
        let (block, found, is_string) = (f.label(), f.label(), f.label());
        let places: Var<X> = f.uninitialized();
        let (first, number) = (f.ldrb(value, 0), f.ldr_x(self.key, number));
        let number = f.variable(number);
        let next = f.add_p_imm(self.key, key_size(self.kind.vectors));
        f.set(self.key, next);
        f.branch_x_imm(first, Cond::Eq, b'"' as usize, is_string);
        f.jump(self.next_place);
        f.place(is_string);
        let inside = f.add_p_imm(value, 1);
        f.set(self.at, inside);

        f.place(block);
        let bytes = load(f, self.at.fixed());
        let ends = string_ends(f, bytes);
        let some = any(f, ends);
        let ends = bits(f, ends);
        f.set(places, ends);
        f.branch_not_zero(some, found);
        let at = f.add_p_imm(self.at, BLOCK);
        f.set(self.at, at);
        f.jump(block);

        f.place(found);
        let place = f.trailing_zeros_x(places);
        let place = f.add_p(self.at, place);
        let byte = f.ldrb(place, 0);
        let end = f.distance(place, self.start);
        let escaped = f.constant::<X>(HAS_ESCAPES as u64);
        let quote = f.constant::<X>(b'"' as u64);
        let end = f.select_x(byte, Cond::Eq, quote, end, escaped);
        let ends = f.ldr_p(self.arguments, offset_of!(JsonLines, string_ends));
        let ends = f.ldr_p_at(ends, number);
        f.str_w_at(end, ends, self.number);
        reader.start_in_string(f);
        self.set_in_value(true);
        self.f.jump(self.search_block);
    }

    /// Goes to the next line, after the last field that's needed in this one.
    fn leave_line(&mut self) {
        if self.kind.some_rows {
            self.count_row();
            self.f.jump(self.next_line);
            return;
        }
        let far = self.f.label();
        let f = &mut self.f;
        // The line can end in the current block. This looks for it again, because nothing else needs a register for that.
        let bytes = load(f, self.at.fixed());
        let breaks = is(f, bytes, b'\n');
        let breaks = bits(f, breaks);
        let breaks = f.and_x(breaks, self.found);
        f.branch_zero(breaks, far);
        let first = f.trailing_zeros_x(breaks);
        let place = f.add_p(self.at, first);
        f.set(self.place, place);
        let before = f.sub_x_imm(breaks, 1);
        let until = f.eor_x(breaks, before);
        let others = f.bic_x(self.found, until);
        f.set(self.found, others);
        self.end_line();

        // Nothing else matters from here on.
        let f = &mut self.f;
        f.place(far);
        let at = f.add_p_imm(self.at, BLOCK);
        f.set(self.at, at);
        let bytes = load(f, at);
        let breaks = is(f, bytes, b'\n');
        let any = any(f, breaks);
        f.branch_zero(any, far);
        let breaks = bits(f, breaks);
        let first = f.trailing_zeros_x(breaks);
        let line = f.add_p(self.at, first);
        let line = f.add_p_imm(line, 1);
        f.set(self.line, line);
        self.count_row();
        self.f.jump(self.next_line);
    }

    fn count_row(&mut self) {
        let row = self.f.add_x_imm(self.row, 1);
        self.f.set(self.row, row);
    }

    /// Goes on with the line after the current place, which is a line break. If a part of it is in the same block, that has
    /// been searched already.
    fn end_line(&mut self) {
        self.count_row();
        if self.kind.some_rows {
            self.f.jump(self.next_line);
            return;
        }
        let f = &mut self.f;
        let line = f.add_p_imm(self.place, 1);
        f.set(self.line, line);
        f.branch_zero(self.found, self.next_line);
        f.branch_x(self.row, Cond::Eq, self.most, self.next_line);
        // What's found after the last line isn't a part of it.
        let left = f.distance(self.end, self.line);
        f.branch_zero(left, self.next_line);
        let first = f.ldrb(self.line, 0);
        f.branch_x_imm(first, Cond::Ne, b'{' as usize, self.next_line);
        if self.kind.count == Count::Nothing {
            self.open_line();
            self.f.jump(self.next_place);
            return;
        }
        // If the end of the line is broken, that's not an error, but it says nothing about the next one.
        let is_unfinished = self.is_here(self.unfinished);
        self.f.branch_not_zero(is_unfinished, self.next_line);
        self.open_line();
        // The first place in the line is its bracket.
        let f = &mut self.f;
        let others = f.sub_x_imm(self.found, 1);
        let others = f.and_x(self.found, others);
        f.set(self.found, others);
        f.jump(self.next_place);
    }

    /// 1 if the bit for the current place is set, or 0.
    fn is_here(&mut self, bits: Var<X>) -> Val<X> {
        let f = &mut self.f;
        let bit = f.distance(self.place, self.at);
        let bits = f.lsr_x_by(bits, bit);
        f.and_x_imm(bits, Mask(BitRange { start: 0, len: 1 }))
    }

    /// If the current place doesn't have the key that should come next, it can be a nested value, another key, or something
    /// that's wrong. Goes on if it's the end of the line.
    fn other_places(&mut self, reader: Reader, is_key: Label) {
        let (is_break, is_bracket, is_wrong) = (self.f.label(), self.f.label(), self.f.label());
        let is_wrong_here = self.is_here(self.wrong);
        let f = &mut self.f;
        f.branch_not_zero(is_wrong_here, is_wrong);
        let byte = f.ldrb(self.place, 0);
        f.branch_x_imm(byte, Cond::Eq, b'\n' as usize, is_break);
        f.branch_x_imm(byte, Cond::Ne, b'"' as usize, is_bracket);
        if self.kind.count == Count::Several {
            self.other_key(is_key);
        }
        let f = &mut self.f;
        f.jump(self.next_place);

        f.place(is_bracket);
        let inside = f.add_p_imm(self.place, 1);
        f.set(self.at, inside);
        let nested = reader.another(f);
        skip_nested(f, nested, self.at, self.unusual);
        reader.start(f, false);
        self.set_in_value(true);
        self.f.jump(self.search_block);

        // An object without anything in it isn't wrong.
        let f = &mut self.f;
        f.set_rare(true);
        f.place(is_wrong);
        let byte = f.ldrb(self.place, 0);
        f.branch_x_imm(byte, Cond::Ne, b'}' as usize, self.unusual);
        look_back(f, self.place, self.unusual);
        let after = f.add_p_imm(self.place, 1);
        f.set(self.at, after);
        reader.start(f, false);
        self.set_in_value(false);
        self.f.jump(self.search_block);

        self.f.place(is_break);
        self.missing_key();
        self.f.set_rare(false);
    }

    /// Finds out which of the other keys is at the current place, if any. Only looks at those in the right groups.
    fn other_key(&mut self, is_key: Label) {
        let (next_group, next_key, found) = (self.f.label(), self.f.label(), self.f.label());
        let f = &mut self.f;
        let low = Mask(BitRange { start: 0, len: 4 });
        let mut groups: Option<Val<X>> = None;
        for i in (0..2).filter(|i| self.kind.probes[*i].is_some()) {
            let byte = f.ldrb_at(self.place, self.offsets[i]);
            let half = f.and_x_imm(byte, low);
            let table = f.add_p_imm(self.search, offset_of!(Search, groups) + i * 16);
            let bits = f.ldrb_at(table, half);
            groups = Some(groups.map_or(bits, |groups| f.and_x(groups, bits)));
        }
        let groups = groups.expect("several keys need a probe");
        let groups = f.variable(groups);
        let other: Var<P> = f.uninitialized();

        f.place(next_group);
        f.branch_zero(groups, self.next_place);
        let group = f.trailing_zeros_x(groups);
        let first = f.add_p_imm(self.search, offset_of!(Search, first));
        let first = f.ldr_p_at(first, group);
        f.set(other, first);
        let others = f.sub_x_imm(groups, 1);
        let others = f.and_x(groups, others);
        f.set(groups, others);

        f.place(next_key);
        let (different, next) = (f.label(), self.info(offset_of!(KeyInfo, next)));
        self.branch_different(other, different);
        self.f.jump(found);
        let f = &mut self.f;
        f.place(different);
        let next = f.ldr_p(other, next);
        f.set(other, next);
        let null = f.constant::<P>(0);
        let is_last = f.distance(next, null);
        f.branch_not_zero(is_last, next_key);
        f.jump(next_group);

        f.place(found);
        f.set(self.key, other.fixed());
        f.jump(is_key);
    }

    /// At the end of a line that doesn't have all keys, checks that it ends with the last bracket of the object, and looks for keys that
    /// are written in another way than in the sample.
    fn missing_key(&mut self) {
        let is_unfinished = self.is_here(self.unfinished);
        let f = &mut self.f;
        f.branch_not_zero(is_unfinished, self.unusual);
        // Some bracket was the last one, but it could be of the wrong kind.
        let before = f.sub_p_imm(self.place, 1);
        let before = f.variable(before);
        skip_spaces_back(f, before);
        let last = f.ldrb(before, 0);
        f.branch_x_imm(last, Cond::Ne, b'}' as usize, self.unusual);
        let at: Var<P> = f.uninitialized();
        f.set(at, self.line.fixed());
        let (go_on, clean) = (f.label(), f.label());
        let block = f.place_here();
        // Usual characters don't have to be escaped. If one is, it starts with `\u00`.
        let wanted: &[u8] = if self.kind.any_escapes { b"\\" } else { b"u00" };
        let hits = wanted.iter().enumerate().map(|(i, byte)| {
            let at = f.add_p_imm(at, i);
            let bytes = load(f, at);
            is(f, bytes, *byte)
        });
        let hits: Vec<Block> = hits.collect();
        let hits = hits.into_iter().reduce(|a, b| from_fn(|i| f.and(a[i], b[i]))).unwrap();
        let some = tokens::any(f, hits);
        f.branch_zero(some, go_on);
        let places = bits(f, hits);
        let first = f.trailing_zeros_x(places);
        let first = f.add_p(at, first);
        let left = f.distance(self.place, first);
        f.branch_x_imm(left, Cond::Gt, 0, self.unusual);
        f.jump(clean);
        f.place(go_on);
        let next = f.add_p_imm(at, BLOCK);
        f.set(at, next);
        let left = f.distance(self.place, at);
        f.branch_x_imm(left, Cond::Gt, 0, block);
        f.place(clean);
    }
}
