//! Values that become texts, so this is a part of the reader for texts:
//!
//! - [Decimals](compiler::large) with more than 18 digits, unless the statistics say that all of them fit in 64 bits.
//! - [Intervals](compiler::intervals).
//! - [UUIDs](compiler::uuid).

use super::{
    column::{join, make_plain, packed, with_length},
    content::Content,
    metadata::{Encoding, Page, Physical, wide},
    strings::{BatchMemory, StringBuffers},
};
use crate::{
    broken::require,
    kernels::decode,
    limit::{Buffer, ReadMemory},
};
use compiler::{
    ColumnType, Conversion, Decoder, ROWS_PER_STEP, Text, Type,
    intervals::{IN_FILE, LONG},
    large, uuid,
};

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
    Intervals,
    Uuids,
}

impl WideKind {
    pub fn physical(self) -> Physical {
        match self {
            WideKind::Decimals(physical) => physical,
            WideKind::Intervals => Physical::FixedBytes(IN_FILE),
            WideKind::Uuids => Physical::FixedBytes(uuid::IN_FILE),
        }
    }
}

/// If the values of a column are intervals or UUIDs.
pub fn kind_of(ty: Type, conversion: Option<Conversion>) -> Option<WideKind> {
    match (ty, conversion) {
        (Type::Interval(_), _) => Some(WideKind::Intervals),
        (_, Some(Conversion::Uuid)) => Some(WideKind::Uuids),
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
        WideNumbers::plain(kind, content)
    }

    /// The same for a page that has them one after the other, such as a dictionary.
    pub fn plain(kind: WideKind, content: Content<'a>) -> Self {
        WideNumbers { kind, content, stored: vec![] }
    }

    /// Reads the next numbers. There has to be room for 7 more. Long ones go to this memory, until its next batch.
    pub fn read(&mut self, count: usize, to: &mut [Text], long: &mut BatchMemory, memory: &ReadMemory) {
        if count == 0 {
            return;
        }
        let all = count.next_multiple_of(ROWS_PER_STEP);
        assert!(to.len() >= all);
        let mut long = long.take(all * LONGEST, memory);
        if let Physical::FixedBytes(size) = self.kind.physical() {
            let (start, bytes) = packed(&mut self.content, count, size, &mut self.stored);
            let kernel = match self.kind {
                WideKind::Intervals => Decoder::Intervals,
                WideKind::Uuids => Decoder::Uuids,
                WideKind::Decimals(_) => Decoder::BigEndian { ty: ColumnType::Text, bytes },
            };
            unsafe { decode(kernel)(start, all / ROWS_PER_STEP, long, to.as_mut_ptr().cast()) };
            require(!matches!(self.kind, WideKind::Intervals) || to[..count].iter().all(|interval| interval.len() > 0), "an interval is too long");
        } else {
            to[..count].fill_with(|| self.content.read(|r| unsafe { large::to_text(wide(with_length(r)), &mut long) }));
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
