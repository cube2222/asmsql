//! Decimals with more than 18 digits, unless the statistics say that all of them fit in 64 bits. They become [texts](compiler::large), so this is a part of the reader for
//! texts.

use super::{
    column::{join, make_plain, packed, with_length},
    content::Content,
    metadata::{Encoding, Page, Physical, wide},
    strings::{BatchMemory, StringBuffers},
};
use crate::{
    kernels::decode,
    limit::{Buffer, ReadMemory},
};
use compiler::{ColumnType, Decoder, ROWS_PER_STEP, Text, large};

/// What a reader keeps from one page to the next, and for the next row group.
#[derive(Default)]
pub struct DecimalBuffers {
    /// The long ones of the dictionary.
    pub dictionary: BatchMemory,
    /// The current page, if it had another encoding, and what it takes to read that. The numbers of a batch are somewhere else, because it can have several pages.
    plain: Buffer<u8>,
    strings: StringBuffers,
}

/// The numbers of a page that haven't been read yet.
pub struct Decimals<'a> {
    physical: Physical,
    /// They're packed, or each one comes after its length.
    content: Content<'a>,
    /// Numbers that weren't all in one piece.
    stored: Vec<u8>,
}

impl<'a> Decimals<'a> {
    pub fn new(physical: Physical, page: &Page, mut content: Content<'a>, buffers: &mut DecimalBuffers, memory: &ReadMemory) -> Self {
        let DecimalBuffers { plain, strings, .. } = buffers;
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
        Decimals::plain(physical, content)
    }

    /// The same for a page that has them one after the other, such as a dictionary.
    pub fn plain(physical: Physical, content: Content<'a>) -> Self {
        Decimals { physical, content, stored: vec![] }
    }

    /// Reads the next numbers. There has to be room for 7 more. Long ones go to this memory, until its next batch.
    pub fn read(&mut self, count: usize, to: &mut [Text], long: &mut BatchMemory, memory: &ReadMemory) {
        if count == 0 {
            return;
        }
        let all = count.next_multiple_of(ROWS_PER_STEP);
        assert!(to.len() >= all);
        let mut long = long.take(all * large::LONGEST, memory);
        if let Physical::FixedBytes(size) = self.physical {
            let (start, bytes) = packed(&mut self.content, count, size, &mut self.stored);
            unsafe { decode(Decoder::BigEndian { ty: ColumnType::Text, bytes })(start, all / ROWS_PER_STEP, long, to.as_mut_ptr().cast()) };
        } else {
            to[..count].fill_with(|| self.content.read(|r| unsafe { large::to_text(wide(with_length(r)), &mut long) }));
        }
    }

    pub fn skip(&mut self, count: usize) {
        if let Physical::FixedBytes(size) = self.physical {
            self.content.skip_far(count * size);
        } else {
            (0..count).for_each(|_| self.content.read(|r| _ = with_length(r)));
        }
    }
}
