//! The values of a page as a stream of bytes, whether they are compressed or not.

use super::{
    metadata::{Codec, Page},
    thrift::Reader,
};
use crate::{broken::require, decompress, limit::{Buffer, Counted, ReadMemory}, snappy, zstd};
use compiler::{DECODE_SLACK, LARGEST_GROUP, ROWS_PER_STEP};
use std::slice::{from_raw_parts, from_raw_parts_mut};

/// Bytes that must be readable after a page. The pipeline reads up to the end of a step, and kernels that decode values always take 8 of
/// them. Snappy and zstd need 64 bytes.
pub const PADDING: usize = 192;
const _: () = assert!(LARGEST_GROUP + DECODE_SLACK <= PADDING && ROWS_PER_STEP * 8 <= PADDING);

/// The most bytes that can be asked for at once. That's enough for all headers, and for 8 packed values.
pub const MOST: usize = 64;

/// About how much to decompress at first if probably only the start of a page is needed. After that, it's as much as there is already, so
/// there are only a few steps. If all of it is needed in the end, that takes up to 4% longer than without them.
pub const FIRST_STEP: usize = 32 << 10;

/// Where the end of one piece and the start of the next are put together, if something needs both. It's
/// at the start of the buffer.
const JOINT: usize = 2 * MOST + PADDING;

/// Bytes after the end of the output that can be overwritten while decompressing it.
const SLACK: usize = if snappy::SLACK > zstd::SLACK { snappy::SLACK } else { zstd::SLACK };
const _: () = assert!(SLACK >= PADDING);

/// Memory for the content of a page. It's reused for others, but they never see what's left of earlier ones.
///
/// ```text
/// joint | zeros | output | slack
/// ```
///
/// If a page is broken, copies can refer to something before its start. Kernels don't check that for Snappy, but there it can't be further
/// away than the zeros, which nothing ever overwrites.
#[derive(Default)]
pub struct PageBuffer {
    bytes: Vec<u8>,
    counted: Counted,
}

impl PageBuffer {
    const OUTPUT: usize = JOINT + snappy::HISTORY;

    /// Where the output goes, with room for this many bytes and the slack.
    pub fn reserve(&mut self, len: usize, memory: &ReadMemory) -> *mut u8 {
        let mut needed = Self::OUTPUT + len + SLACK;
        let is_enough = needed <= self.bytes.len();
        if !is_enough {
            // If pages get larger and larger, this shouldn't happen for each of them.
            needed = needed.max(2 * self.bytes.len());
        }
        self.counted.grow_to(needed, memory);
        if !is_enough {
            // Nothing has to be copied.
            self.bytes = vec![0; needed];
        }
        self.bytes.as_mut_ptr().wrapping_add(Self::OUTPUT)
    }

    pub fn end(&self) -> *const u8 {
        self.bytes.as_ptr_range().end
    }
}


/// Part of a page after decompressing it.
pub enum Piece<'a> {
    /// It wasn't compressed, so it's still in the page.
    InPlace(&'a [u8]),
    /// It comes right after all earlier output, and is valid as long as the buffer isn't used for another
    /// page.
    Buffered(&'a [u8]),
}

enum Pieces<'a> {
    Snappy(snappy::Pieces<'a>),
    Zstd(zstd::Pieces<'a>),
}

impl<'a> Iterator for Pieces<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        match self {
            Pieces::Snappy(pieces) => pieces.next(),
            Pieces::Zstd(pieces) => pieces.next(),
        }
    }
}

pub struct Content<'a> {
    /// How many bytes it has, including those that were read already.
    len: usize,
    /// What's left of the current piece.
    at: *const u8,
    left: usize,
    /// What comes after it, if the current piece ends with a joint. The joint's last `MOST` bytes are the
    /// first ones of this.
    literal: &'a [u8],
    /// The pieces that follow, if the page is compressed.
    pieces: Option<Pieces<'a>>,
    joint: *mut u8,
}

impl<'a> Content<'a> {
    pub fn uncompressed(data: &'a [u8]) -> Self {
        Content { len: data.len(), at: data.as_ptr(), left: data.len(), literal: &[], pieces: None, joint: std::ptr::null_mut() }
    }

    /// How many bytes it has, including those that were read already. Nothing in it can be larger than that.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `first_step` is about how much to decompress at first, see [`FIRST_STEP`].
    ///
    /// # Safety
    /// The buffer must not be used for anything else while the content is.
    pub unsafe fn in_steps(page: &Page<'a>, first_step: usize, buffer: &mut PageBuffer, memory: &ReadMemory) -> Self {
        let codec = match page.codec {
            None => return Self::uncompressed(page.data),
            // It's rare, so it's only done in one go.
            Some(Codec::Gzip) => return unsafe { Self::whole(page, buffer, memory) },
            Some(codec) => codec,
        };
        let len = page.uncompressed_len;
        check_size(codec, page.data.len(), len);
        let out = buffer.reserve(len, memory);
        if codec == Codec::Zstd && first_step < len {
            // It gets a decoder of its own.
            buffer.counted.grow_to(PageBuffer::OUTPUT + 2 * len + SLACK, memory);
        } else {
            count_decoder(codec, len, memory);
        }
        let pieces = unsafe {
            match codec {
                Codec::Snappy => Pieces::Snappy(snappy::Pieces::new(page.data, out, len, first_step)),
                Codec::Gzip => unreachable!("it's done above"),
                Codec::Zstd => Pieces::Zstd(zstd::Pieces::new(page.around(), out, len, first_step)),
            }
        };
        let joint = buffer.bytes.as_mut_ptr();
        Content { len, at: joint, left: 0, literal: &[], pieces: Some(pieces), joint }
    }

    /// The same, but in one piece.
    ///
    /// # Safety
    /// The same as for [`Self::in_steps`].
    pub unsafe fn whole(page: &Page<'a>, buffer: &mut PageBuffer, memory: &ReadMemory) -> Self {
        unsafe { Self::with_room(page, 0, buffer, memory) }
    }

    /// The same, but the buffer has some more bytes after the content.
    ///
    /// # Safety
    /// The same as for [`Self::in_steps`].
    pub unsafe fn with_room(page: &Page<'a>, room: usize, buffer: &mut PageBuffer, memory: &ReadMemory) -> Self {
        let Some(codec) = page.codec else { return Self::uncompressed(page.data) };
        let len = page.uncompressed_len;
        check_size(codec, page.data.len(), len);
        let out = buffer.reserve(len + room, memory);
        count_decoder(codec, len, memory);
        unsafe {
            match codec {
                Codec::Snappy => snappy::decompress(page.data, out, len),
                Codec::Gzip => decompress::gzip_page(page.data, from_raw_parts_mut(out, len), memory),
                Codec::Zstd => zstd::decompress(page.around(), out, len),
            }
        }
        Self::uncompressed(finished(out, len))
    }

    /// The next bytes, at least `n` of them unless the content ends before. `PADDING` more are readable.
    /// They are valid until the next call.
    pub fn peek(&mut self, n: usize) -> &[u8] {
        debug_assert!(n <= MOST);
        while self.left < n && self.next_piece() {}
        unsafe { from_raw_parts(self.at, self.left) }
    }

    /// Moves on by `n` bytes, which have to be in what `peek` returned.
    #[inline(always)]
    pub fn skip(&mut self, n: usize) {
        require(n <= self.left, TOO_SHORT);
        self.left -= n;
        self.at = self.at.wrapping_add(n);
    }

    /// Moves on by `n` bytes, in as many pieces as it takes.
    pub fn skip_far(&mut self, mut n: usize) {
        while n > 0 {
            let now = self.peek(1).len().min(n);
            require(now > 0, TOO_SHORT);
            self.skip(now);
            n -= now;
        }
    }

    /// How many bytes can be taken at once. This can be 0 before the end, but not twice in a row if something was copied.
    pub fn in_one_piece(&mut self) -> usize {
        // The rest of a joint is also in the literal after it.
        if self.left == 0 || self.is_joint() && !self.literal.is_empty() && self.left <= MOST {
            self.next_piece();
        }
        if self.is_joint() { 0 } else { self.left }
    }

    /// Whether everything that's left is in one piece.
    pub fn is_last_piece(&self) -> bool {
        self.literal.is_empty() && self.pieces.is_none()
    }

    /// Where the bytes are that can be taken.
    pub fn start(&self) -> *const u8 {
        self.at
    }

    fn is_joint(&self) -> bool {
        (self.joint..self.joint.wrapping_add(JOINT)).contains(&self.at.cast_mut())
    }

    /// Moves on by up to as many bytes as there are in one piece, and returns them. Unlike the result of `peek`, they are
    /// valid for as long as the page and its buffer aren't used for anything else.
    pub fn take(&mut self, n: usize) -> &'a [u8] {
        assert!(n <= self.in_one_piece());
        let bytes = unsafe { from_raw_parts(self.at, n) };
        self.skip(n);
        bytes
    }

    /// All that's left, which has to be [in one piece](Self::whole) already.
    pub fn all(self) -> &'a [u8] {
        assert!(self.is_last_piece());
        unsafe { from_raw_parts(self.at, self.left) }
    }

    /// All that's left, in one piece. The buffer is only used if it isn't already.
    pub fn rest(mut self, buffer: &mut Buffer<u8>, memory: &ReadMemory) -> &'a [u8] {
        if self.pieces.is_none() {
            return unsafe { from_raw_parts(self.at, self.left) };
        }
        buffer.clear();
        buffer.make_room(self.len + PADDING, memory);
        while !self.peek(1).is_empty() {
            buffer.extend_from_slice(self.peek(1));
            self.skip(self.left);
        }
        let len = buffer.len();
        buffer.resize(len + PADDING, 0);
        unsafe { from_raw_parts(buffer.as_ptr(), len) }
    }

    fn next_piece(&mut self) -> bool {
        if !self.literal.is_empty() {
            // What's left of the joint comes from the literal as well.
            let literal = std::mem::take(&mut self.literal);
            let from = MOST - self.left;
            (self.at, self.left) = (literal[from..].as_ptr(), literal.len() - from);
            return true;
        }
        match self.pieces.as_mut().and_then(Iterator::next) {
            None => return false,
            Some(Piece::InPlace(literal)) if self.left == 0 => (self.at, self.left) = (literal.as_ptr(), literal.len()),
            Some(Piece::InPlace(literal)) => unsafe {
                self.joint.copy_from(self.at, self.left);
                self.joint.add(self.left).copy_from_nonoverlapping(literal.as_ptr(), MOST);
                self.at = self.joint;
                self.left += MOST;
                self.literal = literal;
            },
            // It has everything that came before as well.
            Some(Piece::Buffered(bytes)) => (self.at, self.left) = (bytes.as_ptr().wrapping_sub(self.left), bytes.len() + self.left),
        }
        true
    }

    /// Reads from the current piece. It has at least `MOST` more bytes, unless the content ends before.
    pub fn read<T>(&mut self, read: impl FnOnce(&mut Reader) -> T) -> T {
        let mut reader = Reader::new(self.peek(MOST));
        let value = read(&mut reader);
        let len = reader.pos;
        self.skip(len);
        value
    }

    /// Copies the next bytes.
    pub fn copy_to(&mut self, mut out: &mut [u8]) {
        while !out.is_empty() {
            let bytes = self.peek(1);
            require(!bytes.is_empty(), TOO_SHORT);
            let n = bytes.len().min(out.len());
            let (now, later) = out.split_at_mut(n);
            now.copy_from_slice(&bytes[..n]);
            out = later;
            self.skip(n);
        }
    }
}

/// The output of a page once all of it is there. Kernels have written something after its end, but may not find anything there that isn't from
/// the page.
pub fn finished<'a>(out: *mut u8, len: usize) -> &'a [u8] {
    unsafe {
        out.add(len).write_bytes(0, PADDING);
        from_raw_parts(out, len)
    }
}

/// How much memory a page needs is up to its header, so that has to be possible with what's there. Copies in Snappy have up to 64 bytes and take 3,
/// those in gzip have up to 258 and take 2 bits, and blocks in zstd have up to 128 KB and take 4.
pub fn check_size(codec: Codec, compressed: usize, uncompressed: usize) {
    let most = match codec {
        Codec::Snappy => compressed * 64 / 3,
        Codec::Gzip => compressed * decompress::MOST_IN_GZIP,
        Codec::Zstd => (compressed / 4) << 17,
    };
    require(uncompressed <= most, "a page is larger than it can be");
}

/// The decoder for zstd puts literals together, which can be as many as there are bytes in the page.
pub fn count_decoder(codec: Codec, uncompressed: usize, memory: &ReadMemory) {
    if codec == Codec::Zstd {
        memory.count_decoder(uncompressed);
    }
}

const TOO_SHORT: &str = "a page has less in it than it should";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        limit::unlimited,
        parquet::metadata::{Encoding, PageKind},
        snappy::tests::{Guarded, Random, random_page},
        zstd::tests::compress,
    };

    /// Goes through the content in steps of random sizes.
    fn check(mut content: Content, expected: &[u8], random: &mut Random) {
        let (mut at, mut taken) = (0, vec![]);
        while at < expected.len() {
            let left = expected.len() - at;
            let len = random.below(3000).min(left);
            if random.below(4) == 0 {
                let mut bytes = vec![0; len];
                content.copy_to(&mut bytes);
                assert!(bytes == expected[at..at + len]);
                at += len;
            } else if random.below(4) == 0 {
                let len = len.min(content.in_one_piece());
                taken.push((content.take(len), at));
                at += len;
            } else if random.below(20) == 0 {
                content.skip_far(len);
                at += len;
            } else {
                let n = random.below(MOST + 1);
                let bytes = content.peek(n);
                assert!(bytes.len() >= n.min(left) && *bytes == expected[at..at + bytes.len()]);
                // The padding has to be readable.
                std::hint::black_box(unsafe { bytes.as_ptr().add(bytes.len()).cast::<[u8; PADDING]>().read_unaligned() });
                let most = [n, 1000, usize::MAX][random.below(3)].min(bytes.len());
                let skip = random.below(most + 1);
                content.skip(skip);
                at += skip;
            }
        }
        assert!(content.peek(1).is_empty());
        // These have to stay as they are.
        assert!(taken.iter().all(|(bytes, at)| **bytes == expected[*at..at + bytes.len()]));
    }

    #[test]
    fn random_steps() {
        let mut random = Random(2);
        let (mut buffer, unlimited) = (PageBuffer::default(), unlimited());
        for _ in 0..1000 {
            let (page, output) = random_page(&mut random);
            let zstd = compress(&output, &mut |n| random.below(n));
            let gzip = crate::compress::tests::gzip(&output);
            for (codec, page) in [(Some(Codec::Snappy), page), (Some(Codec::Gzip), gzip), (Some(Codec::Zstd), zstd)] {
                let (_guard, page) = Guarded::at_end(&page, PADDING);
                let first_step = [100, 5000, usize::MAX][random.below(3)];
                let page = Page { kind: PageKind::V1(Encoding::Plain), repetition: &[], values: 0, data: page, before: 0, after: 0, codec, uncompressed_len: output.len(), is_sampled: false };
                check(unsafe { Content::in_steps(&page, first_step, &mut buffer, unlimited) }, &output, &mut random);
                check(unsafe { Content::whole(&page, &mut buffer, unlimited) }, &output, &mut random);
            }
            let (_guard, output) = Guarded::at_end(&output, PADDING);
            check(Content::uncompressed(output), output, &mut random);
        }
    }
}
