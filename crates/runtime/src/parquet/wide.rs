//! Values that become texts, so this is a part of the reader for texts:
//!
//! - [Decimals](compiler::large) with more than 18 digits, unless the statistics say that all of them fit in 64 bits.
//! - [Intervals](compiler::intervals).
//! - [UUIDs](compiler::uuid).
//! - Bytes with a fixed length. These only need an address and a length for each value.

use super::{
    column::{join, make_plain, packed, with_length},
    content::Content,
    metadata::{Encoding, Page, Physical, wide},
    strings::{BatchMemory, StringBuffers},
};
use crate::{Error, broken::{fail, require}, limit::{Buffer, ReadMemory}};
use compiler::{Bytes, ColumnType, ROWS_PER_STEP, Type, large};
use ::kernels::{cached::decode, generate::{decode::{Conversion, Decoder}, intervals::{IN_FILE, LONG, is_cut}, uuid}};
use std::slice::{from_raw_parts, from_raw_parts_mut};

/// How much memory one of them can need.
const LONGEST: usize = uuid::LEN;
const _: () = assert!(LONGEST >= LONG && LONGEST >= large::LONGEST);

/// What a reader keeps from one page to the next, and for the next row group.
#[derive(Default)]
pub struct WideBuffers {
    /// The long ones of the dictionary.
    pub dictionary: BatchMemory,
    /// The current page, if it had another encoding, and what it takes to read that. The numbers of a batch are somewhere else, because it can have several pages.
    plain: Buffer<u8>,
    strings: StringBuffers,
}

/// Which numbers they are, and how the file stores them.
#[derive(Clone, Copy)]
pub enum WideKind {
    Decimals(Physical),
    /// Whether their lengths are needed, and not only the parts. Then they have to fit in 64 bits.
    Intervals { needs_length: bool },
    Uuids,
    /// With this many bytes each.
    Bytes(usize),
}

impl WideKind {
    pub fn physical(self) -> Physical {
        match self {
            WideKind::Decimals(physical) => physical,
            WideKind::Intervals { .. } => Physical::FixedBytes(IN_FILE),
            WideKind::Uuids => Physical::FixedBytes(uuid::IN_FILE),
            WideKind::Bytes(len) => Physical::FixedBytes(len),
        }
    }
}

/// If the values of a column are intervals, UUIDs or bytes with a fixed length. For intervals, `needs_length` says whether [their lengths matter](WideKind::Intervals).
pub fn kind_of(ty: Type, conversion: Option<Conversion>, needs_length: bool) -> Option<WideKind> {
    match (ty, conversion) {
        (Type::Interval(_), _) => Some(WideKind::Intervals { needs_length }),
        (_, Some(Conversion::Uuid)) => Some(WideKind::Uuids),
        (_, Some(Conversion::Bytes(len))) => Some(WideKind::Bytes(len as usize)),
        _ => None,
    }
}

/// The numbers of a page that haven't been read yet.
pub struct WideNumbers<'a> {
    kind: WideKind,
    /// They're packed, or each one comes after its length.
    content: Content<'a>,
    /// Numbers that weren't all in one piece.
    stored: Vec<u8>,
    /// Whether that's the page itself, which stays for as long as its texts are used.
    is_page: bool,
}

impl<'a> WideNumbers<'a> {
    pub fn new(kind: WideKind, page: &Page, mut content: Content<'a>, buffers: &mut WideBuffers, memory: &ReadMemory) -> Self {
        let physical = kind.physical();
        let WideBuffers { plain, strings, .. } = buffers;
        let content = match page.encoding() {
            // Pages with only nulls can be empty.
            _ if content.peek(1).is_empty() => content,
            Encoding::Split => {
                let bytes = content.rest(plain, memory);
                join(bytes, physical, plain, memory)
            }
            encoding @ (Encoding::DeltaLength | Encoding::DeltaBytes) => make_plain(content, encoding, page.values, physical, plain, strings, memory),
            _ => content,
        };
        WideNumbers { is_page: !matches!(page.encoding(), Encoding::Split | Encoding::DeltaLength | Encoding::DeltaBytes), ..WideNumbers::plain(kind, content) }
    }

    /// The same for a page that has them one after the other, such as a dictionary.
    pub fn plain(kind: WideKind, content: Content<'a>) -> Self {
        WideNumbers { kind, content, stored: vec![], is_page: true }
    }

    /// Reads the next numbers. There has to be room for 7 more. Long ones go to this memory, until its next batch.
    pub fn read(&mut self, count: usize, to: &mut [Bytes], long: &mut BatchMemory, memory: &ReadMemory) {
        if count == 0 {
            return;
        }
        let all = count.next_multiple_of(ROWS_PER_STEP);
        assert!(to.len() >= all);
        if let WideKind::Bytes(len) = self.kind {
            return self.read_bytes(count, len, to, long, memory);
        }
        let mut long = long.take(all * LONGEST, memory);
        if let Physical::FixedBytes(size) = self.kind.physical() {
            let (start, bytes) = packed(&mut self.content, count, size, &mut self.stored);
            let kernel = match self.kind {
                WideKind::Intervals { .. } => Decoder::Intervals,
                WideKind::Uuids => Decoder::Uuids,
                WideKind::Decimals(_) => Decoder::BigEndian { ty: ColumnType::Text, bytes },
                WideKind::Bytes(_) => unreachable!("these stay as they are"),
            };
            unsafe { decode(kernel)(start, all / ROWS_PER_STEP, long, to.as_mut_ptr().cast()) };
            if matches!(self.kind, WideKind::Intervals { needs_length: true }) && to[..count].iter().any(|interval| interval.len() == LONG && is_cut(unsafe { interval.bytes() })) {
                // The planner takes [large ones](compiler::IntervalKind::Large) then. Short ones always fit, because their time has 32 bits in the file.
                fail(Error::from(compiler::Error::OutOfRange));
            }
        } else {
            to[..count].fill_with(|| self.content.read(|r| unsafe { large::to_text(wide(with_length(r)), &mut long) }));
        }
    }

    /// They stay in the page if they can.
    fn read_bytes(&mut self, count: usize, len: usize, to: &mut [Bytes], long: &mut BatchMemory, memory: &ReadMemory) {
        let size = count * len;
        require(size <= self.content.len(), "a page has fewer values than it says");
        let start = if self.is_page {
            long.next_string(&mut self.content, size, memory)
        } else {
            let start = long.take(size, memory);
            self.content.copy_to(unsafe { from_raw_parts_mut(start, size) });
            start
        };
        // The kernel would also read values after the last one, and these can be large.
        let (groups, mut len) = (count / ROWS_PER_STEP, len as u64);
        if groups > 0 {
            unsafe { decode(Decoder::SameLength)(start, groups, (&raw mut len).cast(), to.as_mut_ptr().cast()) };
        }
        for (number, to) in to[..count].iter_mut().enumerate().skip(groups * ROWS_PER_STEP) {
            *to = unsafe { Bytes::new(from_raw_parts(start.add(number * len as usize), len as usize)) };
        }
    }

    pub fn skip(&mut self, count: usize) {
        if let Physical::FixedBytes(size) = self.kind.physical() {
            self.content.skip_far(count * size);
        } else {
            (0..count).for_each(|_| self.content.read(|r| _ = with_length(r)));
        }
    }
}
