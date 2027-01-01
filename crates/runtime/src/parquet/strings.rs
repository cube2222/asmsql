//! The strings of a page, however they are stored.

use super::{
    column::{Delta, Encoded, Values},
    content::{Content, PageBuffer},
    metadata::Encoding,
};
use crate::{broken::{broken, require}, limit::{Buffer, Counted, ReadMemory}};
use compiler::{Bytes, ColumnType, ROWS_PER_STEP, TEXT_SLACK};
use ::kernels::{TEXT_DECODE_SLACK, cached::decode_text, generate::decode_text::{TextDecoder, TextInput}, pick::pick_at};
use std::{
    ptr::{null, null_mut},
    slice::{from_raw_parts, from_raw_parts_mut},
};

/// Memory for the strings of a batch, which is reused for the next one, and for what it takes to find them.
#[derive(Default)]
pub struct StringBuffers {
    pub memory: BatchMemory,
    /// Pages with strings of the batch, and buffers for others.
    pages: Vec<PageBuffer>,
    unused_pages: Vec<PageBuffer>,
    lengths: Vec<u32>,
    shared: Vec<u32>,
    addresses: Vec<*const u8>,
    pub texts: Vec<Bytes>,
    /// For the last string before the batch, if others start like it, and for lengths that all come before the strings.
    before: Counted,
    lengths_of_page: Counted,
}

// Nobody follows the addresses after a call.
unsafe impl Send for StringBuffers {}

/// Memory that's used again for the next batch.
#[derive(Default)]
pub struct BatchMemory {
    used: Vec<Buffer<u8>>,
    unused: Vec<Buffer<u8>>,
}

impl BatchMemory {
    pub fn start_batch(&mut self) {
        self.unused.append(&mut self.used);
    }

    /// Memory for strings, with something after them.
    pub fn take(&mut self, len: usize, memory: &ReadMemory) -> *mut u8 {
        let mut buffer = self.unused.pop().unwrap_or_default();
        let needed = len + TEXT_SLACK.max(TEXT_DECODE_SLACK);
        buffer.make_room(needed, memory);
        if buffer.len() < needed {
            buffer.resize(needed, 0);
        }
        let start = buffer.as_mut_ptr();
        self.used.push(buffer);
        start
    }

    /// The same text, which stays there until the next batch.
    ///
    /// # Safety
    /// It has to be there.
    pub unsafe fn copy(&mut self, text: &Bytes, memory: &ReadMemory) -> Bytes {
        if !text.has_address() {
            return *text;
        }
        let bytes = unsafe { text.bytes() };
        let to = self.take(bytes.len(), memory);
        unsafe {
            to.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            Bytes::new(from_raw_parts(to, bytes.len()))
        }
    }

    /// Where the next string is. It's only copied if it isn't in one piece.
    pub fn next_string(&mut self, content: &mut Content, len: usize, memory: &ReadMemory) -> *const u8 {
        require(len <= content.len(), TOO_LONG);
        if len <= content.in_one_piece() {
            return content.take(len).as_ptr();
        }
        let start = self.take(len, memory);
        content.copy_to(unsafe { from_raw_parts_mut(start, len) });
        start
    }
}

impl StringBuffers {
    pub fn start_batch(&mut self) {
        self.memory.start_batch();
        self.unused_pages.append(&mut self.pages);
    }

    /// Keeps a page until the next batch. Its buffer can then be used for another one.
    pub fn keep(&mut self, page: &mut PageBuffer) {
        self.pages.push(std::mem::replace(page, self.unused_pages.pop().unwrap_or_default()));
    }
}

const TOO_LONG: &str = "a string is longer than what's there";

/// All strings of a batch have to fit into this, if they are put together.
pub const MOST_IN_BATCH: usize = 4 << 30;

/// If at most one in this many strings is needed, only these are read, and the lengths of the others are added up.
const FEW: usize = 16;

/// The strings that haven't been read yet.
pub enum Strings<'a> {
    /// Each one comes after its length. This is where the next one starts, and the end of the last one.
    Plain(*const u8, *const u8),
    /// One comes right after the other.
    Lengths { bytes: Content<'a>, lengths: Box<Lengths> },
    /// The same, but if a string starts like the one before, some of these bytes are left out. How many that is comes first,
    /// and last the string that was read before, with some bytes after it.
    Shared { shared: Box<Lengths>, bytes: Content<'a>, lengths: Box<Lengths>, before: Vec<u8> },
}

/// Delta-packed numbers of 32 bits.
pub struct Lengths {
    count: usize,
    values: Values<'static>,
    /// What the values are read from.
    _packed: Vec<u8>,
}

impl Lengths {
    fn new(content: &mut Content) -> Self {
        let delta = content.read(Delta::new);
        let (count, packed) = (delta.count, delta.blocks(content));
        let blocks = Content::uncompressed(unsafe { from_raw_parts(packed.as_ptr(), packed.len()) });
        Lengths { count, values: Values::new(ColumnType::Int32, Encoded::Delta(delta), blocks), _packed: packed }
    }

    fn read<'a>(&mut self, count: usize, to: &'a mut Vec<u32>) -> &'a [u32] {
        to.resize(count + ROWS_PER_STEP, 0);
        let bytes = unsafe { from_raw_parts_mut(to.as_mut_ptr().cast(), size_of_val(&to[..])) };
        self.values.read(count, bytes, &mut vec![]);
        &to[..count]
    }
}

/// Together, they can be far longer than their page. But there are never enough of them for more than 64 bits, and with a check for that, the CPU
/// couldn't add up several at once.
fn sum(lengths: &[u32]) -> usize {
    lengths.iter().fold(0, |sum: usize, len| sum.wrapping_add(*len as usize))
}

/// How many of the strings are in the first `room` bytes.
fn count_within(lengths: &[u32], room: usize) -> usize {
    let (mut len, mut count) = (0, 0);
    for lengths in lengths.chunks(64) {
        let all = sum(lengths);
        if len + all > room {
            let fits = |more: &&u32| {
                len += **more as usize;
                len <= room
            };
            return count + lengths.iter().take_while(fits).count();
        }
        len += all;
        count += lengths.len();
    }
    count
}

fn run(decoder: TextDecoder, mut input: TextInput, to: &mut [Bytes]) -> *const u8 {
    let result = unsafe { decode_text(decoder)(&mut input, to.len(), to.as_mut_ptr()) };
    require(result == 0, TOO_LONG);
    input.next
}

const NO_INPUT: TextInput = TextInput { next: null(), end: null(), lengths: null(), shared: null(), before: null(), before_len: 0, buffer: null_mut() };

impl<'a> Strings<'a> {
    /// Unless only their lengths come first, they have to be in one piece.
    pub fn new(encoding: Encoding, mut bytes: Content<'a>, buffers: &mut StringBuffers, memory: &ReadMemory) -> Self {
        if encoding != Encoding::Plain {
            // They are copied, and are never more than there is in the page.
            buffers.lengths_of_page.grow_to(bytes.len(), memory);
        }
        match encoding {
            Encoding::Plain => {
                assert!(bytes.is_last_piece());
                let bytes = bytes.peek(1).as_ptr_range();
                Strings::Plain(bytes.start, bytes.end)
            }
            // Pages with only nulls can be empty.
            _ if bytes.peek(1).is_empty() => Strings::Plain(null(), null()),
            Encoding::DeltaLength => {
                let lengths = Box::new(Lengths::new(&mut bytes));
                Strings::Lengths { bytes, lengths }
            }
            Encoding::DeltaBytes => {
                assert!(bytes.is_last_piece());
                let [shared, lengths] = [(); 2].map(|()| Box::new(Lengths::new(&mut bytes)));
                Strings::Shared { shared, bytes, lengths, before: vec![0; TEXT_DECODE_SLACK] }
            }
            _ => broken("strings have an encoding for numbers"),
        }
    }

    /// How many there are in the page, unless they are plain.
    pub fn count(&self) -> usize {
        match self {
            Strings::Plain(..) => 0,
            Strings::Lengths { lengths, .. } | Strings::Shared { lengths, .. } => lengths.count,
        }
    }

    /// Finds the next strings. They are valid as long as the page is, and until the buffers are used for the next batch.
    pub fn read(&mut self, to: &mut [Bytes], buffers: &mut StringBuffers, memory: &ReadMemory) {
        if to.is_empty() {
            return;
        }
        match self {
            Strings::Plain(next, end) => {
                require(next < end, "a page has fewer strings than it says");
                *next = run(TextDecoder::Plain, TextInput { next: *next, end: *end, ..NO_INPUT }, to);
            }
            Strings::Lengths { bytes, lengths } => {
                let mut lengths = lengths.read(to.len(), &mut buffers.lengths);
                let mut to = to;
                while !to.is_empty() {
                    let room = bytes.in_one_piece();
                    let count = if bytes.is_last_piece() { to.len() } else { count_within(lengths, room) };
                    let (now, later) = to.split_at_mut(count.max(1));
                    let next = if count > 0 { bytes.start() } else { buffers.memory.next_string(bytes, lengths[0] as usize, memory) };
                    // A single string is copied if it isn't in one piece.
                    let end = next.wrapping_add(if count > 0 { room } else { lengths[0] as usize });
                    let end = run(TextDecoder::Lengths, TextInput { next, end, lengths: lengths.as_ptr(), ..NO_INPUT }, now);
                    if count > 0 {
                        bytes.skip(end.addr() - next.addr());
                    }
                    (to, lengths) = (later, &lengths[count.max(1)..]);
                }
            }
            Strings::Shared { shared, bytes, lengths, before } => {
                let (shared, lengths) = (shared.read(to.len(), &mut buffers.shared), lengths.read(to.len(), &mut buffers.lengths));
                // The bytes that are left out can add up to more than there is in a page.
                let (left_out, rest) = (sum(shared), sum(lengths));
                require(rest <= bytes.in_one_piece(), TOO_LONG);
                let before_len = before.len() - TEXT_DECODE_SLACK;
                // The kernel checks each string, but only once there's memory for all of them. None can be longer than everything before it.
                require(left_out <= to.len() * (before_len + rest), "a string shares more than there is");
                require(left_out <= MOST_IN_BATCH, "the strings of a page need too much memory");
                let (next, buffer) = (bytes.start(), buffers.memory.take(left_out + rest, memory));
                let input = TextInput { next, lengths: lengths.as_ptr(), shared: shared.as_ptr(), before: before.as_ptr(), before_len, buffer, ..NO_INPUT };
                let end = run(TextDecoder::Shared, input, to);
                bytes.skip(end.addr() - next.addr());
                // The memory may be gone when the next string needs this one.
                let last = &to[to.len() - 1];
                buffers.before.grow_to(last.len() + TEXT_DECODE_SLACK, memory);
                before.clear();
                before.extend_from_slice(unsafe { last.bytes() });
                before.extend_from_slice(&[0; TEXT_DECODE_SLACK]);
            }
        }
    }

    /// Finds some of the next `count` strings, by position and in order, and moves on by all of them. After the positions come
    /// 7 zeros, and `to` needs room for 7 more strings.
    pub fn pick(&mut self, count: usize, positions: &[u32], to: &mut [Bytes], buffers: &mut StringBuffers, memory: &ReadMemory) {
        if let Strings::Lengths { bytes, lengths } = self
            && positions.len() * FEW <= count
        {
            let lengths = lengths.read(count, &mut buffers.lengths);
            let (picked, addresses) = (&mut buffers.shared, &mut buffers.addresses);
            picked.clear();
            addresses.clear();
            // How far the next string is from the start of what's in one piece.
            let (mut room, mut start, mut at) = (bytes.in_one_piece(), bytes.start(), 0);
            let mut done = 0;
            for position in positions.iter().map(|position| *position as usize) {
                let len = lengths[position];
                at += sum(&lengths[done..position]);
                picked.push(len);
                if at + len as usize <= room {
                    addresses.push(start.wrapping_add(at));
                    at += len as usize;
                } else {
                    bytes.skip_far(at);
                    addresses.push(buffers.memory.next_string(bytes, len as usize, memory));
                    (room, start, at) = (bytes.in_one_piece(), bytes.start(), 0);
                }
                done = position + 1;
            }
            bytes.skip_far(at + sum(&lengths[done..]));
            if !positions.is_empty() {
                let input = TextInput { next: addresses.as_ptr().cast(), lengths: picked.as_ptr(), ..NO_INPUT };
                run(TextDecoder::Addresses, input, &mut to[..positions.len()]);
            }
            return;
        }
        let mut all = std::mem::take(&mut buffers.texts);
        all.resize(all.len().max(count), Bytes::default());
        self.read(&mut all[..count], buffers, memory);
        assert!(to.len() >= positions.len().next_multiple_of(ROWS_PER_STEP));
        unsafe { pick_at(ColumnType::Text, all.as_ptr().cast(), positions.as_ptr(), positions.len(), to.as_mut_ptr().cast()) };
        buffers.texts = all;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        limit::unlimited,
        parquet::{
            content::PADDING,
            metadata::{Codec, Page, PageKind},
        },
    };
    use random::Random;

    /// Delta-packed numbers, in blocks that all have 32 bits for each difference.
    fn pack(numbers: &[u32]) -> Vec<u8> {
        let varint = |mut number: u64| {
            let mut bytes = vec![];
            while number >= 0x80 {
                bytes.push(number as u8 | 0x80);
                number >>= 7;
            }
            bytes.push(number as u8);
            bytes
        };
        let mut packed = [vec![0x80, 1, 1], varint(numbers.len() as u64), varint((numbers[0] as u64) << 1)].concat();
        for block in numbers.windows(2).collect::<Vec<_>>().chunks(128) {
            // The smallest difference is 0, as they may wrap around.
            packed.extend([0, 32]);
            packed.extend(block.iter().flat_map(|pair| pair[1].wrapping_sub(pair[0]).to_le_bytes()));
            packed.resize(packed.len() + (128 - block.len()) * 4, 0);
        }
        packed
    }

    /// Strings that Snappy can't compress stay where they are, except for those that are in two pieces.
    #[test]
    fn strings_in_pieces() {
        let mut random = Random(1);
        for _ in 0..30 {
            let mut strings: Vec<Vec<u8>> = vec![];
            for _ in 0..3000 {
                let most = [1, 20, 200, 3000][random.below(4)];
                let len = random.below(most);
                // A copy ends the literal that it's in.
                let is_copy = random.below(300) == 0 && !strings.is_empty();
                strings.push(if is_copy { strings[strings.len() - 1].clone() } else { (0..len).map(|_| random.below(256) as u8).collect() });
            }
            let lengths: Vec<u32> = strings.iter().map(|text| text.len() as u32).collect();
            let data = [pack(&lengths), strings.concat()].concat();
            let mut page = snap::raw::Encoder::new().compress_vec(&data).unwrap();
            let len = page.len();
            page.resize(len + PADDING, 0xff);
            let mut buffer = PageBuffer::default();
            let page = Page { kind: PageKind::V1(Encoding::DeltaLength), repetition: &[], values: 0, data: &page[..len], before: 0, after: 0, codec: Some(Codec::Snappy), uncompressed_len: data.len(), is_sampled: false };
            let content = unsafe { Content::in_steps(&page, usize::MAX, &mut buffer, unlimited()) };
            let mut buffers = StringBuffers::default();
            let mut read = Strings::new(Encoding::DeltaLength, content, &mut buffers, unlimited());
            assert_eq!(read.count(), strings.len());

            let mut left = &strings[..];
            while !left.is_empty() {
                let (now, later) = left.split_at((1 + random.below(700)).min(left.len()));
                let share = [0, 1, 20, 300][random.below(4)];
                let positions: Vec<u32> = (0..now.len() as u32).filter(|_| random.below(300) < share).collect();
                let mut texts = vec![Bytes::default(); now.len() + ROWS_PER_STEP];
                buffers.start_batch();
                let expected: Vec<&Vec<u8>> = if random.below(3) == 0 {
                    read.read(&mut texts[..now.len()], &mut buffers, unlimited());
                    now.iter().collect()
                } else {
                    let padded = [&positions[..], &[0; ROWS_PER_STEP]].concat();
                    read.pick(now.len(), &padded[..positions.len()], &mut texts, &mut buffers, unlimited());
                    positions.iter().map(|position| &now[*position as usize]).collect()
                };
                assert!(texts.iter().zip(&expected).all(|(text, expected)| unsafe { text.bytes() } == **expected));
                left = later;
            }
        }
    }
}
