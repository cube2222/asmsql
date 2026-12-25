//! The values of a page as a stream of bytes, whether they are compressed or not.

use super::thrift::Reader;
use crate::snappy::{Piece, Pieces, SLACK};
use std::slice::from_raw_parts;

/// Bytes that must be readable after a page. The pipeline reads up to the end of a step, and so does
/// Snappy, by 64 bytes.
pub const PADDING: usize = 64;

/// The most bytes that can be asked for at once. That's enough for all headers, and for 8 packed values.
pub const MOST: usize = 64;

/// Where the end of one piece and the start of the next are put together, if something needs both. It's
/// at the start of the buffer.
const JOINT: usize = 2 * MOST + PADDING;

pub struct Content<'a> {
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
        Content { at: data.as_ptr(), left: data.len(), literal: &[], pieces: None, joint: std::ptr::null_mut() }
    }

    /// See [`Pieces::new`] for `first_step`.
    ///
    /// # Safety
    /// The buffer must not be used for anything else while the content is.
    pub unsafe fn snappy(data: &'a [u8], uncompressed_len: usize, first_step: usize, buffer: &mut Vec<u8>) -> Self {
        let len = JOINT + uncompressed_len + SLACK;
        if buffer.len() < len {
            buffer.resize(len, 0);
        }
        let joint = buffer.as_mut_ptr();
        let pieces = unsafe { Pieces::new(data, joint.add(JOINT), first_step) };
        Content { at: joint, left: 0, literal: &[], pieces: Some(pieces), joint }
    }

    /// The next bytes, at least `n` of them unless the content ends before. `PADDING` more are readable.
    /// They are valid until the next call.
    pub fn peek(&mut self, n: usize) -> &[u8] {
        debug_assert!(n <= MOST);
        while self.left < n && self.next_piece() {}
        unsafe { from_raw_parts(self.at, self.left) }
    }

    /// Moves on by `n` bytes, which have to be in what `peek` returned.
    pub fn skip(&mut self, n: usize) {
        self.left -= n;
        self.at = self.at.wrapping_add(n);
    }

    /// Moves on by `n` bytes, which must exist, in as many pieces as it takes.
    pub fn skip_far(&mut self, mut n: usize) {
        while n > 0 {
            let now = self.peek(1).len().min(n);
            debug_assert!(now > 0, "the content ends too early");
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

    /// All that's left, in one piece. The buffer is only used if it isn't already.
    pub fn rest(mut self, buffer: &mut Vec<u8>) -> &'a [u8] {
        if self.pieces.is_none() {
            return unsafe { from_raw_parts(self.at, self.left) };
        }
        buffer.clear();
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
        match self.pieces.as_mut().and_then(Pieces::next) {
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

    /// Copies the next bytes, which must exist.
    pub fn copy_to(&mut self, mut out: &mut [u8]) {
        while !out.is_empty() {
            let bytes = self.peek(1);
            debug_assert!(!bytes.is_empty(), "the content ends too early");
            let n = bytes.len().min(out.len());
            let (now, later) = out.split_at_mut(n);
            now.copy_from_slice(&bytes[..n]);
            out = later;
            self.skip(n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snappy::tests::{Guarded, Random, random_page};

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
        let mut buffer = vec![];
        for _ in 0..1000 {
            let (page, output) = random_page(&mut random);
            let (_guard, page) = Guarded::at_end(&page, PADDING);
            let first_step = [100, 5000, usize::MAX][random.below(3)];
            check(unsafe { Content::snappy(page, output.len(), first_step, &mut buffer) }, &output, &mut random);
            let (_guard, output) = Guarded::at_end(&output, PADDING);
            check(Content::uncompressed(output), output, &mut random);
        }
    }
}
