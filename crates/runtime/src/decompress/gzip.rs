//! Files with gzip, as [RFC 1952](https://www.rfc-editor.org/rfc/rfc1952) describes them. There can be several streams after each other, and all of them count.

use super::{Input, Output, inflate::{Inflate, LONGEST, WINDOW}};
use crate::{broken::{broken, require}, compress::deflate::Checksum};

#[derive(Default)]
pub struct Gzip {
    place: Place,
    inflate: Inflate,
    checksum: Checksum,
    /// Whether there was a stream already.
    has_one: bool,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Place {
    #[default]
    BeforeStream,
    InStream,
    /// Before the checksum and the size.
    AfterStream,
}

const BROKEN: &str = "the data in gzip is broken";

impl Gzip {
    pub fn start(&mut self) {
        (self.place, self.has_one) = (Place::BeforeStream, false);
    }

    /// Adds about `most` bytes to the output, or as many as the input has.
    pub fn next(&mut self, input: &mut Input, output: &mut Output, most: usize) {
        output.start(WINDOW, most + LONGEST + Inflate::SLACK);
        let end = output.at + most;
        while output.at < end {
            match self.place {
                Place::BeforeStream => {
                    if self.has_one && input.rest().iter().all(|byte| *byte == 0) {
                        // Some programs fill up a file with zeros.
                        input.at = input.end;
                        return;
                    }
                    let Some(len) = header(input) else { return };
                    input.at += len;
                    self.inflate.start();
                    (self.place, self.checksum, self.has_one) = (Place::InStream, Checksum::default(), true);
                }
                Place::InStream => {
                    let before = output.at;
                    let is_done = self.inflate.run(input, output, end, self.checksum.size);
                    self.checksum.add(&output.bytes[before..output.at]);
                    if !is_done {
                        return;
                    }
                    self.place = Place::AfterStream;
                }
                Place::AfterStream => {
                    let Some(end) = input.take(8) else { return };
                    let number = |at: usize| u32::from_le_bytes(end[at..at + 4].try_into().expect("these are 4 bytes"));
                    require((number(0), number(4)) == (self.checksum.value, self.checksum.size as u32), "the checksum of the data in gzip is wrong");
                    self.place = Place::BeforeStream;
                }
            }
        }
    }
}

/// How long the header at the start of the input is. `None` if it isn't complete yet.
fn header(input: &Input) -> Option<usize> {
    let bytes = input.rest();
    let len = || {
        let flags = *bytes.get(3)?;
        require(bytes[..3] == [0x1f, 0x8b, 8] && flags & 0xe0 == 0, BROKEN);
        let mut len = 10;
        if flags & 4 != 0 {
            len += 2 + u16::from_le_bytes([*bytes.get(len)?, *bytes.get(len + 1)?]) as usize;
        }
        // The name of the file, and a comment.
        for flag in [8, 16] {
            if flags & flag != 0 {
                len += bytes.get(len..)?.iter().position(|byte| *byte == 0)? + 1;
            }
        }
        len += if flags & 2 != 0 { 2 } else { 0 };
        (len <= bytes.len()).then_some(len)
    };
    let len = len();
    if len.is_none() && input.is_last {
        broken(super::TOO_SHORT);
    }
    len
}
