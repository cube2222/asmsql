//! Which requests to make for a set of ranges.
//!
//! Large ranges are split, because a single connection only gets about 100 MB/s from S3. Ranges that are
//! close together share a request. The sizes are measured in `docs/research/20261228-s3.md`.

use super::messages::Connection;
use std::{collections::VecDeque, io, ops::Range};

/// The most bytes to read with one request.
pub const PART: usize = 2 << 20;

/// Reading this many bytes that nobody needs costs less than another request.
const GAP: u64 = 128 << 10;

/// A request for a range, and where its bytes go.
pub struct Part<'a> {
    /// What's left of the range.
    pub range: Range<u64>,
    /// Where the rest of the range goes, in order.
    targets: VecDeque<Target<'a>>,
}

enum Target<'a> {
    /// This many bytes aren't needed.
    Gap(usize),
    Buffer(&'a mut [u8]),
}

impl Target<'_> {
    fn len(&self) -> usize {
        match self {
            Target::Gap(len) => *len,
            Target::Buffer(buffer) => buffer.len(),
        }
    }
}

impl<'a> Part<'a> {
    /// Reads what's left of the range. It can continue after an error.
    pub async fn fill(&mut self, connection: &mut Connection) -> io::Result<()> {
        let mut unused = [0; 8 << 10];
        while !self.range.is_empty() {
            let n = connection.read(self.next(&mut unused)).await?;
            self.advance(n);
        }
        Ok(())
    }

    /// The same with bytes that are there already. These have to be the whole rest.
    pub fn fill_from(&mut self, mut bytes: &[u8]) {
        let mut unused = [0; 8 << 10];
        while !self.range.is_empty() {
            let target = self.next(&mut unused);
            let n = target.len().min(bytes.len());
            target[..n].copy_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            self.advance(n);
        }
    }

    /// Where the next bytes go. It's empty once there are none left. Bytes that aren't needed go into
    /// `unused`, as far as they fit.
    fn next<'b>(&'b mut self, unused: &'b mut [u8]) -> &'b mut [u8] {
        match self.targets.front_mut() {
            None => &mut [],
            Some(Target::Gap(len)) => {
                let len = unused.len().min(*len);
                &mut unused[..len]
            }
            Some(Target::Buffer(buffer)) => buffer,
        }
    }

    /// Notes that the first `n` bytes of `next` are filled.
    fn advance(&mut self, n: usize) {
        self.range.start += n as u64;
        let target = self.targets.pop_front().expect("there are bytes left");
        let left = target.len() - n;
        if left > 0 {
            self.targets.push_front(match target {
                Target::Gap(_) => Target::Gap(left),
                Target::Buffer(buffer) => Target::Buffer(&mut buffer[n..]),
            });
        }
    }

    /// Adds a range after the current end, if it's close enough and the request doesn't get too large.
    fn add(&mut self, start: u64, buffer: &'a mut [u8]) -> Result<(), &'a mut [u8]> {
        let end = start + buffer.len() as u64;
        let gap = start.checked_sub(self.range.end);
        let Some(gap) = gap.filter(|gap| *gap <= GAP && end - self.range.start <= PART as u64) else {
            return Err(buffer);
        };
        if gap > 0 {
            self.targets.push_back(Target::Gap(gap as usize));
        }
        self.targets.push_back(Target::Buffer(buffer));
        self.range.end = end;
        Ok(())
    }
}

/// Each range is given by its start and a buffer of its length.
pub fn plan<'a>(ranges: impl IntoIterator<Item = (u64, &'a mut [u8])>) -> Vec<Part<'a>> {
    let mut ranges: Vec<_> = ranges.into_iter().filter(|(_, buffer)| !buffer.is_empty()).collect();
    ranges.sort_by_key(|(start, _)| *start);
    let mut parts: Vec<Part> = vec![];
    for (mut start, buffer) in ranges {
        // Equal parts, so that there's no tiny one at the end.
        let len = buffer.len().div_ceil(buffer.len().div_ceil(PART));
        for buffer in buffer.chunks_mut(len) {
            let len = buffer.len() as u64;
            let rest = match parts.last_mut() {
                Some(last) => last.add(start, buffer),
                None => Err(buffer),
            };
            if let Err(buffer) = rest {
                parts.push(Part { range: start..start + len, targets: [Target::Buffer(buffer)].into() });
            }
            start += len;
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads ranges from a file, `step` bytes at once, and returns the requests. All ranges are given by
    /// their start and end.
    fn read(ranges: &[(u64, u64)], step: usize) -> Vec<(u64, u64)> {
        let byte = |at: u64| (at * 31 % 251) as u8;
        let mut buffers: Vec<Vec<u8>> = ranges.iter().map(|(start, end)| vec![0; (end - start) as usize]).collect();
        let parts = plan(ranges.iter().map(|(start, _)| *start).zip(buffers.iter_mut().map(|b| &mut b[..])));
        let requests = parts.iter().map(|part| (part.range.start, part.range.end)).collect();
        for mut part in parts {
            let mut unused = [0; 1000];
            while !part.range.is_empty() {
                let start = part.range.start;
                let target = part.next(&mut unused);
                let n = target.len().min(step);
                target[..n].iter_mut().zip(start..).for_each(|(b, at)| *b = byte(at));
                part.advance(n);
            }
            assert!(part.next(&mut unused).is_empty());
        }
        for ((start, end), buffer) in ranges.iter().zip(&buffers) {
            assert!((*start..*end).map(byte).eq(buffer.iter().copied()), "{start}..{end}");
        }
        requests
    }

    #[test]
    fn merges_and_splits() {
        let part = PART as u64;
        for step in [997, usize::MAX] {
            assert_eq!(read(&[], step), []);
            assert_eq!(read(&[(5, 5)], step), []);
            // Close together, in any order.
            assert_eq!(read(&[(500, 600), (0, 100), (100, 200)], step), [(0, 600)]);
            assert_eq!(read(&[(0, 100), (100 + GAP, 200 + GAP)], step), [(0, 200 + GAP)]);
            assert_eq!(read(&[(0, 100), (101 + GAP, 200 + GAP)], step), [(0, 100), (101 + GAP, 200 + GAP)]);
            // Too large together.
            assert_eq!(read(&[(0, part - 100), (part, part + 100)], step), [(0, part - 100), (part, part + 100)]);
            // Too large on its own.
            assert_eq!(read(&[(10, part + 10)], step), [(10, part + 10)]);
            assert_eq!(read(&[(10, part + 11)], step), [(10, part / 2 + 11), (part / 2 + 11, part + 11)]);
        }
    }
}
