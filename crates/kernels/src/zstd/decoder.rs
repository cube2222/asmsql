//! Decodes blocks, several of them at once.
//!
//! Decoding is mostly waiting for the previous code, so it's a lot faster to decode several streams at the same time. For their
//! literals and sequences, blocks don't need to know anything about the output of those before. Only copying that together has to be in
//! order.

use super::{
    Around, BROKEN,
    prepared::{Earlier, Prepared},
    format::{Block, BlockKind, Blocks, Literals, literals, sequence_count},
    tables::{Codes, KINDS, MOST_CODE_BITS, SIZES, USUAL_BITS, only, read_counts, usual_counts},
};
use crate::{
    cached,
    generate::zstd::{COPY_SLACK, Copier, CopyState, Entry, Huffman, LANES, Lane, MOST_IN_ROUND, PairHuffman, PairStream, STRIDE, SYMBOLS, Sequence, Stream},
};
use extension::{broken, require};
use std::{
    array::from_fn,
    ops::Range,
    ptr::{null, null_mut},
    slice::from_raw_parts,
};

/// How many streams of literals are decoded at once.
const STREAMS: usize = 8;

/// With this many literals, it's worth to look for pairs of them, as building the table takes some time.
const WORTH_PAIRS: usize = 8 << 10;

/// Kernels read this much more than the literals.
const LITERALS_SLACK: usize = 32;

/// In broken data, streams with Huffman codes can go on before their start. That's not checked while decoding them, so there has to be something
/// that can be read. This is for a stream with as many literals as possible.
const BEFORE_STREAMS: usize = before_stream((1 << 18) / 4);

/// How far before its start a stream with this many literals can go. Kernels may decode some more.
const fn before_stream(literals: usize) -> usize {
    (literals + 2 * MOST_IN_ROUND) * MOST_CODE_BITS / 8 + 16
}

/// How many rounds a kernel for pairs decodes at once.
const MOST_ROUNDS: usize = 256;

/// How many tables of each kind there are. If the first of the blocks that are decoded at once uses an earlier one, only the others can
/// have new ones.
const TABLES: usize = LANES;

/// Decompresses one page after the other. It only has memory that's used again for the next blocks.
pub struct Decoder {
    /// The tables for the numbers of sequences. Those of each kind follow each other, and after all of them come the usual ones, which
    /// blocks don't have to describe.
    states: Vec<Entry>,
    codes: Vec<Codes>,
    literals: Vec<u8>,
    sequences: Vec<Sequence>,
    symbols: Vec<u16>,
    /// Copies of streams that are too close to the start of their column, each after [`BEFORE_STREAMS`] zeros.
    copies: Vec<Vec<u8>>,
    /// The last tables that were built, by number. The next ones replace the oldest ones.
    last_states: [usize; KINDS],
    last_codes: usize,
    /// The tables of the last block, which the next one can use again.
    recent: [Option<Table>; KINDS],
    recent_codes: Option<usize>,
    /// See [`Codes::add_pairs`].
    least_pairs: f32,
}

#[derive(Clone, Copy)]
struct Table {
    /// Where the first entry is.
    first: usize,
    /// How many bits select an entry.
    bits: usize,
}

/// A page to decompress, and where its output goes.
pub struct Task<'a> {
    pub blocks: Blocks<'a>,
    /// What can be read, which is the page and everything else of its column.
    readable: Range<*const u8>,
    copy: CopyState,
}

impl<'a> Task<'a> {
    /// The safety rules are those of [`Decoder::run`].
    pub fn new(Around { data, before, after }: Around<'a>, output: *mut u8, len: usize) -> Self {
        let Range { start, end } = data.as_ptr_range();
        let copy = CopyState { sequence: null(), literals: null(), output_start: output, output, output_end: output.wrapping_add(len), recent: START };
        Task { blocks: Blocks::new(data), readable: start.wrapping_sub(before)..end.wrapping_add(after), copy }
    }

    /// For blocks of a frame that has some output already. That's `before` bytes, right in front of the place for more of it.
    pub fn resumed(Around { data, before: bytes_before, after }: Around<'a>, output: *mut u8, before: usize, len: usize, recent: [u32; 3]) -> Self {
        let mut task = Task::new(Around { data, before: bytes_before, after }, output, len);
        task.blocks = Blocks::in_frame(data);
        (task.copy.output_start, task.copy.recent) = (output.wrapping_sub(before), recent);
        task
    }

    pub fn recent(&self) -> [u32; 3] {
        self.copy.recent
    }

    /// Where the next output goes.
    pub fn output(&self) -> *mut u8 {
        self.copy.output
    }

    pub fn is_done(&self) -> bool {
        self.copy.output == self.copy.output_end
    }

    /// How much output is missing.
    fn left(&self) -> usize {
        self.copy.output_end as usize - self.copy.output as usize
    }

    /// Makes sure that there's enough room for more output, and returns where it goes.
    fn room(&mut self, len: usize) -> *mut u8 {
        require(len <= self.left(), BROKEN);
        let output = self.copy.output;
        self.copy.output = output.wrapping_add(len);
        output
    }
}

/// What the last distances are at the start of a frame.
pub const START: [u32; 3] = [1, 4, 8];

/// What to do for a block, and for which page.
struct Step<'a> {
    task: usize,
    is_first: bool,
    action: Action<'a>,
}

enum Action<'a> {
    Store(&'a [u8]),
    Repeat(u8, usize),
    Copy { literals: Place<'a>, literals_len: usize, first_sequence: usize, sequences: usize },
}

/// Where the literals of a block are.
enum Place<'a> {
    Page(&'a [u8]),
    /// In `Decoder::literals`.
    Buffer(usize),
}

/// The blocks that are decoded at once, and how much of the buffers they need.
#[derive(Default)]
struct Batch<'a> {
    steps: Vec<Step<'a>>,
    coded: Vec<Coded>,
    pairs: Vec<CodedPairs>,
    sequences: Vec<Sequences>,
    literals_len: usize,
    sequences_len: usize,
    /// How many of [`Decoder::copies`] are in use.
    copies: usize,
    /// Whether literals that weren't compressed are also copied to the buffer.
    has_all_literals: bool,
}

/// Literals in four streams.
struct Coded {
    streams: Huffman,
    /// Where the output starts and ends. Each stream has as much as `len` of it, only the last one can have less.
    output: usize,
    end: usize,
    len: usize,
    done: usize,
}

/// The same if there are often two symbols at once.
struct CodedPairs {
    /// By number.
    codes: usize,
    streams: [Stream; 4],
    /// Where the next output of each stream goes, and where it ends.
    next: [usize; 4],
    ends: [usize; 4],
}

/// The sequences of a block.
struct Sequences {
    lane: Lane,
    first: usize,
    left: usize,
}

const fn first_state(kind: usize, table: usize) -> usize {
    let mut first = table * SIZES[kind];
    let mut before = 0;
    while before < kind {
        first += TABLES * SIZES[before];
        before += 1;
    }
    first
}

/// Where the usual tables start.
const USUAL: usize = first_state(KINDS - 1, TABLES);
const USUAL_SIZE: usize = 64;

impl Default for Decoder {
    fn default() -> Self {
        Decoder::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        let mut states = vec![Entry::default(); USUAL + KINDS * USUAL_SIZE];
        for kind in 0..KINDS {
            usual_counts(kind).build(kind, &mut states, USUAL + kind * USUAL_SIZE);
        }
        Decoder {
            states,
            codes: (0..TABLES).map(|_| Codes::new()).collect(),
            literals: vec![],
            sequences: vec![],
            symbols: vec![0; STREAMS * STRIDE],
            copies: vec![],
            last_states: [0; KINDS],
            last_codes: 0,
            recent: [None; KINDS],
            recent_codes: None,
            least_pairs: 0.0,
        }
    }

    /// Decompresses the next blocks of these pages, up to `most` of those that are compressed, and those between them. Returns false
    /// if there was nothing left.
    ///
    /// # Safety
    /// It must be possible to read what [`Around`] says, 64 bytes after that, and as many before each page as the header of a Parquet page has.
    /// There must be room for the output, and [`SLACK`](super::SLACK) more bytes.
    pub unsafe fn run(&mut self, tasks: &mut [Task], most: usize) -> bool {
        debug_assert!(most <= LANES);
        let mut batch = Batch::default();
        // Pairs help with waiting for the previous code, but take more instructions. Two blocks at once don't wait as much.
        self.least_pairs = if most == 1 { 0.1 } else { 0.3 };
        let mut left = most;
        for (number, task) in tasks.iter_mut().enumerate() {
            while left > 0
                && let Some(block) = task.blocks.next()
            {
                left -= (block.kind == BlockKind::Compressed) as usize;
                let action = unsafe { self.prepare(&block, task, &mut batch) };
                batch.steps.push(Step { task: number, is_first: block.is_first, action });
            }
        }
        // Sequences can use more literals than there are, which is only noticed at the end. But they never use more than the output has.
        let most = tasks.iter().map(Task::left).max().unwrap_or(0);
        self.reserve_literals(batch.literals_len + most + COPY_SLACK);
        unsafe {
            self.decode(&mut batch);
            batch.steps.iter().for_each(|step| self.output(step, &mut tasks[step.task]));
        }
        !batch.steps.is_empty()
    }

    /// Decodes all blocks in `around`, which are up to [`LANES`] of a frame, without the output before them. What's left to do goes to `prepared`.
    ///
    /// # Safety
    /// As for [`run`](Self::run), only that there's no output.
    pub unsafe fn prepare_all(&mut self, around: Around, earlier: &Earlier, prepared: &mut Prepared) {
        self.start_frame();
        earlier.restore(around.data, self);
        self.least_pairs = 0.3;
        // They go right to where they have to be in the end.
        std::mem::swap(&mut self.literals, &mut prepared.literals);
        let mut batch = Batch { has_all_literals: true, ..Batch::default() };
        let mut task = Task::new(around, null_mut(), 0);
        for (number, block) in Blocks::in_frame(around.data).enumerate() {
            require(number < LANES, BROKEN);
            let action = unsafe { self.prepare(&block, &mut task, &mut batch) };
            batch.steps.push(Step { task: 0, is_first: false, action });
        }
        unsafe { self.decode(&mut batch) };
        std::mem::swap(&mut self.literals, &mut prepared.literals);
        for Step { action, .. } in &batch.steps {
            match *action {
                Action::Store(_) | Action::Copy { literals: Place::Page(_), .. } => unreachable!("they are in the buffer"),
                Action::Repeat(byte, len) => prepared.repeat(byte, len),
                Action::Copy { literals: Place::Buffer(start), literals_len, first_sequence, sequences } => prepared.add(start..start + literals_len, &self.sequences[first_sequence..][..sequences]),
            }
        }
    }

    /// Decodes the literals and sequences of these blocks.
    unsafe fn decode(&mut self, batch: &mut Batch) {
        unsafe {
            self.decode_literals(&mut batch.coded);
            self.decode_pairs(&mut batch.pairs);
            self.decode_sequences(&mut batch.sequences, batch.sequences_len);
        }
    }

    /// The next block is the first one of a frame, so it can't use earlier tables.
    pub fn start_frame(&mut self) {
        (self.recent, self.recent_codes) = ([None; KINDS], None);
    }

    /// Builds the tables of a block, and finds its streams.
    unsafe fn prepare<'a>(&mut self, block: &Block<'a>, task: &Task<'a>, batch: &mut Batch<'a>) -> Action<'a> {
        if block.is_first {
            self.start_frame();
        }
        match block.kind {
            BlockKind::Stored if batch.has_all_literals => {
                let start = self.reserve(batch, block.len);
                self.literals[start..start + block.len].copy_from_slice(block.data);
                return Action::Copy { literals: Place::Buffer(start), literals_len: block.len, first_sequence: 0, sequences: 0 };
            }
            BlockKind::Stored => return Action::Store(block.data),
            BlockKind::Repeated => return Action::Repeat(block.data[0], block.len),
            BlockKind::Compressed => {}
        }
        let (literals, rest) = literals(block.data);
        let (place, literals_len) = match literals {
            // See `run`.
            Literals::Stored(bytes) if batch.has_all_literals || task.left() > task.readable.end.addr() - bytes.as_ptr().addr() => {
                let start = self.reserve(batch, bytes.len());
                self.literals[start..start + bytes.len()].copy_from_slice(bytes);
                (Place::Buffer(start), bytes.len())
            }
            Literals::Stored(bytes) => (Place::Page(bytes), bytes.len()),
            Literals::Repeated(byte, len) => {
                let start = self.reserve(batch, len);
                self.literals[start..start + len].fill(byte);
                (Place::Buffer(start), len)
            }
            Literals::Coded { data, len, has_codes, has_four } => {
                let start = self.reserve(batch, len);
                unsafe { self.prepare_codes(data, task, start..start + len, has_codes, has_four, batch) };
                (Place::Buffer(start), len)
            }
        };
        let (count, rest) = sequence_count(rest);
        let first = batch.sequences_len;
        if count > 0 {
            batch.sequences_len += count;
            let lane = unsafe { self.prepare_sequences(rest) };
            batch.sequences.push(Sequences { lane, first, left: count });
        }
        Action::Copy { literals: place, literals_len, first_sequence: first, sequences: count }
    }

    /// Finds a place for literals.
    fn reserve(&mut self, batch: &mut Batch, len: usize) -> usize {
        let start = batch.literals_len;
        batch.literals_len += len + LITERALS_SLACK;
        self.reserve_literals(batch.literals_len);
        start
    }

    fn reserve_literals(&mut self, len: usize) {
        if self.literals.len() < len {
            self.literals.resize(len, 0);
        }
    }

    /// Copies streams to where there's enough before them.
    fn copy(&mut self, data: &[u8], batch: &mut Batch) -> &'static [u8] {
        if batch.copies == self.copies.len() {
            self.copies.push(vec![0; BEFORE_STREAMS]);
        }
        let copy = &mut self.copies[batch.copies];
        batch.copies += 1;
        copy.truncate(BEFORE_STREAMS);
        copy.extend_from_slice(data);
        // Nobody uses it for something else until the streams are decoded.
        unsafe { from_raw_parts(copy.as_ptr().add(BEFORE_STREAMS), data.len()) }
    }

    /// Builds the tables for this many literals. Returns how many bytes describe them.
    pub(super) unsafe fn read_codes(&mut self, data: &[u8], literals: usize) -> usize {
        self.last_codes = (self.last_codes + 1) % TABLES;
        let codes = &mut self.codes[self.last_codes];
        let len = unsafe { codes.read(data) };
        if literals >= WORTH_PAIRS {
            codes.add_pairs(self.least_pairs);
        }
        self.recent_codes = Some(self.last_codes);
        len
    }

    unsafe fn prepare_codes(&mut self, mut data: &[u8], task: &Task, output: Range<usize>, has_codes: bool, has_four: bool, batch: &mut Batch) {
        if has_codes {
            data = &data[unsafe { self.read_codes(data, output.len()) }..];
        }
        if data.as_ptr().addr() - task.readable.start.addr() < before_stream(if has_four { output.len().div_ceil(4) } else { output.len() }) {
            data = self.copy(data, batch);
        }
        let codes = &self.codes[self.recent_codes.unwrap_or_else(|| broken(BROKEN))];
        let shift = 64 - codes.bits as u64;
        if !has_four {
            let mut stream = unsafe { start(data) };
            for symbol in &mut self.literals[output] {
                *symbol = unsafe { decode_symbol(codes, &mut stream) };
            }
            return;
        }
        // Otherwise, the last stream would start after its end.
        require(output.len() >= 6 && data.len() >= 6, BROKEN);
        let mut ends = [6; 5];
        for i in 0..3 {
            ends[i + 1] = ends[i] + u16::from_le_bytes([data[2 * i], data[2 * i + 1]]) as usize;
        }
        ends[4] = data.len();
        let streams = from_fn(|i| unsafe { start(&data[ends[i]..ends[i + 1]]) });
        let len = output.len().div_ceil(4);
        if codes.has_pairs {
            let ends = from_fn(|i| (output.start + (i + 1) * len).min(output.end));
            let starts = from_fn(|i| output.start + i * len);
            batch.pairs.push(CodedPairs { codes: self.recent_codes.unwrap(), streams, next: starts, ends });
        } else {
            batch.coded.push(Coded { streams: Huffman { codes: codes.singles.as_ptr(), shift, streams }, output: output.start, len, end: output.end, done: 0 });
        }
    }

    unsafe fn prepare_sequences(&mut self, data: &[u8]) -> Lane {
        let data = unsafe { self.prepare_tables(data, [true; KINDS]) };
        let mut lane = Lane { stream: data.as_ptr().wrapping_sub(7), left: bits_of(data), states: [0; 3], output: null_mut() };
        let [literals, offset, len] = self.recent.map(|table| {
            let Table { first, bits } = table.unwrap_or_else(|| broken(BROKEN));
            first as u64 + unsafe { read_bits(&mut lane, bits as u64) }
        });
        lane.states = [literals, len, offset];
        lane
    }

    /// Builds the tables of these kinds, unless the block uses earlier ones. Returns what comes after all of them.
    pub(super) unsafe fn prepare_tables<'a>(&mut self, data: &'a [u8], wanted: [bool; KINDS]) -> &'a [u8] {
        let (modes, mut data) = (data[0], &data[1..]);
        for kind in 0..KINDS {
            let mode = modes >> (6 - 2 * kind) & 3;
            if !wanted[kind] {
                data = &data[match mode { 1 => 1, 2 => unsafe { read_counts(data).1 }, _ => 0 }..];
                continue;
            }
            let first = match mode {
                0 => USUAL + kind * USUAL_SIZE,
                1 | 2 => {
                    self.last_states[kind] = (self.last_states[kind] + 1) % TABLES;
                    first_state(kind, self.last_states[kind])
                }
                _ => continue,
            };
            let bits = match mode {
                0 => USUAL_BITS[kind],
                1 => {
                    self.states[first] = only(kind, data[0], first);
                    data = &data[1..];
                    0
                }
                _ => {
                    let (counts, size) = unsafe { read_counts(data) };
                    data = &data[size..];
                    counts.build(kind, &mut self.states, first)
                }
            };
            self.recent[kind] = Some(Table { first, bits });
        }
        data
    }

    /// Decodes the literals of all blocks, if possible those of two at once.
    unsafe fn decode_literals(&mut self, coded: &mut [Coded]) {
        let (mut active, mut next) = (vec![], coded.iter_mut());
        loop {
            active.retain(|coded: &&mut Coded| coded.done < coded.len);
            active.extend(next.by_ref().take(STREAMS / 4 - active.len()));
            let Some(rounds) = active.iter().map(|coded| (coded.len - coded.done).div_ceil(SYMBOLS)).min() else { return };
            let rounds = rounds.min(STRIDE / SYMBOLS);
            let mut streams = [active[0].streams; STREAMS / 4];
            for (streams, coded) in streams.iter_mut().zip(&active) {
                *streams = coded.streams;
            }
            unsafe { cached::zstd_huffman(active.len())(streams.as_mut_ptr(), self.symbols.as_mut_ptr(), rounds) };
            for (i, coded) in active.iter_mut().enumerate() {
                coded.streams = streams[i];
                for stream in 0..4 {
                    let start = coded.output + stream * coded.len;
                    let to = start + coded.done..(start + coded.len).min(coded.end).min(start + coded.done + rounds * SYMBOLS);
                    let from = &self.symbols[(i * 4 + stream) * STRIDE..];
                    // Rare: the last stream can be shorter than what was done before.
                    if to.start < to.end {
                        self.literals[to].iter_mut().zip(from).for_each(|(literal, symbol)| *literal = (symbol >> 8) as u8);
                    }
                }
                coded.done += rounds * SYMBOLS;
            }
        }
    }

    /// The same for those with pairs. There, streams don't end at the same time.
    unsafe fn decode_pairs(&mut self, coded: &mut [CodedPairs]) {
        // Where the output of streams goes that are done already.
        let mut unused = [0_u8; MOST_ROUNDS * MOST_IN_ROUND];
        let (mut active, mut next) = (vec![], coded.iter_mut());
        loop {
            while active.len() < STREAMS / 4
                && let Some(coded) = next.next()
            {
                active.push(coded);
            }
            // Kernels need enough room for the most symbols that there can be in a round.
            for CodedPairs { codes, streams, next, ends } in active.iter_mut().map(|coded| &mut **coded) {
                for ((stream, next), end) in streams.iter_mut().zip(next).zip(ends).filter(|((_, next), end)| **end - **next < MOST_IN_ROUND) {
                    for symbol in &mut self.literals[*next..*end] {
                        *symbol = unsafe { decode_symbol(&self.codes[*codes], stream) };
                    }
                    *next = *end;
                }
            }
            let count = active.len();
            active.retain(|coded| coded.next != coded.ends);
            if active.len() < count {
                continue;
            }
            let left = |coded: &CodedPairs| -> [usize; 4] { from_fn(|i| coded.ends[i] - coded.next[i]) };
            let Some(least) = active.iter().flat_map(|coded| left(coded)).filter(|left| *left > 0).min() else { return };

            let output = self.literals.as_mut_ptr();
            let unused = unused.as_mut_ptr();
            let prepare = |coded: &CodedPairs| {
                let left = left(coded);
                let longest = (0..4).max_by_key(|i| left[*i]).unwrap();
                let streams = from_fn(|i| {
                    // Those that are done repeat what another one does.
                    let (from, output) = if left[i] == 0 { (longest, unused) } else { (i, output.wrapping_add(coded.next[i])) };
                    PairStream { stream: coded.streams[from], output }
                });
                PairHuffman { pairs: self.codes[coded.codes].pairs.as_ptr(), streams }
            };
            let mut blocks: Vec<PairHuffman> = active.iter().map(|coded| prepare(coded)).collect();
            unsafe { cached::zstd_pair_huffman(active.len())(blocks.as_mut_ptr(), (least / MOST_IN_ROUND).min(MOST_ROUNDS)) };
            for (coded, block) in active.iter_mut().zip(blocks) {
                for (i, PairStream { stream, output: end }) in block.streams.into_iter().enumerate() {
                    if coded.next[i] < coded.ends[i] {
                        coded.streams[i] = stream;
                        coded.next[i] = end as usize - output as usize;
                    }
                }
            }
        }
    }

    /// Decodes the sequences of all blocks at once.
    unsafe fn decode_sequences(&mut self, sequences: &mut Vec<Sequences>, len: usize) {
        // A kernel that goes through them also loads a bit more.
        if self.sequences.len() <= len {
            self.sequences.resize(len + 1, Sequence::default());
        }
        for block in sequences.iter_mut() {
            block.lane.output = unsafe { self.sequences.as_mut_ptr().add(block.first) };
        }
        while let Some(count) = sequences.iter().map(|block| block.left - 1).min() {
            let mut lanes = [sequences[0].lane; LANES];
            lanes.iter_mut().zip(sequences.iter()).for_each(|(lane, block)| *lane = block.lane);
            if count > 0 {
                unsafe { cached::zstd_sequences(sequences.len())(self.states.as_ptr(), lanes.as_mut_ptr(), count) };
            }
            for (block, lane) in sequences.iter_mut().zip(lanes) {
                block.left -= unsafe { lane.output.offset_from_unsigned(block.lane.output) };
                block.lane = lane;
            }
            // The kernel stops before the last one of a block, and before one with more bits than it can load, or than there are.
            for block in sequences.iter_mut() {
                unsafe { decode_one(&self.states, &mut block.lane, block.left == 1) };
                block.left -= 1;
                require(block.left > 0 || block.lane.left == 0, BROKEN);
            }
            sequences.retain(|block| block.left > 0);
        }
    }

    /// Writes the output of a block.
    unsafe fn output(&self, step: &Step, task: &mut Task) {
        if step.is_first {
            task.copy.recent = START;
        }
        match &step.action {
            Action::Store(bytes) => unsafe { task.room(bytes.len()).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) },
            Action::Repeat(byte, len) => unsafe { task.room(*len).write_bytes(*byte, *len) },
            Action::Copy { literals, literals_len, first_sequence, sequences } => {
                let start = match literals {
                    Place::Page(bytes) => bytes.as_ptr(),
                    Place::Buffer(start) => self.literals[*start..].as_ptr(),
                };
                task.copy.literals = start;
                if *sequences > 0 {
                    let sequences = &self.sequences[*first_sequence..][..*sequences];
                    let copier = choose(sequences, task.copy.recent);
                    unsafe { copy_sequences(&mut task.copy, sequences, copier) };
                }
                // What's left comes at the end.
                let used = task.copy.literals as usize - start as usize;
                let left = literals_len.checked_sub(used).unwrap_or_else(|| broken(BROKEN));
                let from = task.copy.literals;
                unsafe { task.room(left).copy_from_nonoverlapping(from, left) };
            }
        }
    }
}

/// Copies what these sequences say, which isn't nothing.
pub(super) unsafe fn copy_sequences(copy: &mut CopyState, sequences: &[Sequence], copier: Copier) {
    copy.sequence = sequences.as_ptr();
    // This one needs the last 8 bytes. Each sequence has at least 3.
    let first = if copier == Copier::Near { sequences.len().min(3) } else { 0 };
    for (copier, count) in [(Copier::Short, first), (copier, sequences.len() - first)] {
        if count > 0 {
            let result = unsafe { cached::zstd_copy(copier)(copy, count) };
            require(result == 0, BROKEN);
        }
    }
}

/// Picks the kernel for these sequences, by looking at some of the first ones. A wrong choice only takes longer.
pub(super) fn choose(sequences: &[Sequence], mut recent: [u32; 3]) -> Copier {
    // The very first ones are often different.
    const SKIP: usize = 24;
    const LOOK_AT: usize = 100;
    let (mut near, mut over_7, mut over_16, mut over_32) = (0, 0, 0, 0);
    for (i, Sequence { literals, len, offset }) in sequences.iter().take(SKIP + LOOK_AT).enumerate() {
        // Without literals, the last distances count from the second one.
        let which = *offset as usize - (*literals > 0) as usize;
        let distance = match which {
            _ if *offset > 3 => offset - 3,
            // It can also be 0 already, if the data is broken.
            3 => recent[0].wrapping_sub(1),
            which => recent[which],
        };
        recent = match which {
            0 => recent,
            1 => [distance, recent[0], recent[2]],
            _ => [distance, recent[0], recent[1]],
        };
        if i >= SKIP {
            let longest = literals.max(len);
            near += (distance < 16) as usize;
            over_7 += (*literals > 7 || distance < 8 || *len > if distance == 8 { 32 } else { 7 }) as usize;
            over_16 += (*longest >= 16) as usize;
            over_32 += (*longest >= 32) as usize;
        }
    }
    // About how many clock cycles they take, with some more for those that aren't what the kernel is made for.
    let cost = |copier: &Copier| match copier {
        Copier::Short => 50 * LOOK_AT + 150 * over_16.max(near),
        Copier::Medium => 55 * LOOK_AT + 150 * over_32.max(near),
        Copier::Near => 80 * LOOK_AT + 150 * over_7,
    };
    Copier::ALL.into_iter().min_by_key(cost).unwrap()
}

/// How many bits a stream has. They end before the highest one that is set.
fn bits_of(stream: &[u8]) -> u64 {
    let last = *stream.last().unwrap_or_else(|| broken(BROKEN));
    require(last != 0, BROKEN);
    stream.len() as u64 * 8 - last.leading_zeros() as u64 - 1
}

/// Reads bits from the end of a stream.
unsafe fn read_bits(lane: &mut Lane, count: u64) -> u64 {
    lane.left = lane.left.checked_sub(count).unwrap_or_else(|| broken(BROKEN));
    let word = unsafe { lane.stream.wrapping_add(7).wrapping_offset((lane.left as i64 >> 3) as isize).cast::<u64>().read_unaligned() };
    word >> (lane.left & 7) & ((1 << count) - 1)
}

/// Decodes any sequence.
unsafe fn decode_one(states: &[Entry], lane: &mut Lane, is_last: bool) {
    let [literals, len, offset] = lane.states.map(|state| states[state as usize]);
    // This order is a part of the format.
    let [offset_value, len_value, literals_value] = [offset, len, literals].map(|state| state.base() + unsafe { read_bits(lane, state.extra()) } as u32);
    unsafe { lane.output.write(Sequence { literals: literals_value, len: len_value, offset: offset_value }) };
    lane.output = lane.output.wrapping_add(1);
    if !is_last {
        for (i, state) in [(0, literals), (1, len), (2, offset)] {
            lane.states[i] = state.next() + unsafe { read_bits(lane, state.next_bits()) };
        }
    }
}

/// The start of a stream with Huffman codes, which is at its end.
unsafe fn start(stream: &[u8]) -> Stream {
    let at = stream.as_ptr_range().end.wrapping_sub(8);
    let unused = stream.last().map_or(0, |last| last.leading_zeros()) + 1;
    require(unused <= 8, BROKEN);
    Stream { bits: (unsafe { at.cast::<u64>().read_unaligned() } | 1) << unused, at }
}

/// Decodes a single symbol.
unsafe fn decode_symbol(codes: &Codes, stream: &mut Stream) -> u8 {
    let code = codes.singles[(stream.bits >> (64 - codes.bits)) as usize];
    stream.bits <<= code & 0xff;
    unsafe { refill(stream) };
    (code >> 8) as u8
}

/// Loads the bits after those that were used.
unsafe fn refill(stream: &mut Stream) {
    let used = stream.bits.trailing_zeros();
    stream.at = stream.at.wrapping_sub(used as usize / 8);
    stream.bits = (unsafe { stream.at.cast::<u64>().read_unaligned() } | 1) << (used % 8);
}
