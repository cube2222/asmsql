//! Finds out where the last 32 KB of a part come from, before anybody knows what comes before the part. That's all that the next one needs to go on.
//!
//! It goes through all tokens, but with 16 bits for each byte: either the byte itself, or its place in the 32 KB before the part. Only the last 32 KB of that are kept, so it all happens in
//! the CPU's cache.

use super::{COPIED_AT_ONCE, Run};
use crate::kernels::deflate_tracer;
use compiler::deflate::{LONGEST_TOKEN, TRACE_SLACK, Token, Tracing, WINDOW};

/// Says that it's a place, and not a byte.
const BEFORE: u16 = 1 << 15;

/// How many there's room for. Once it's full, the last ones move to the start.
const ROOM: usize = WINDOW + 2 * COPIED_AT_ONCE * LONGEST_TOKEN + TRACE_SLACK;

pub struct Traced {
    bytes: Box<[u16]>,
    /// How many of them are from the current file. Without a start in this part, those before it have to be added.
    own: usize,
    has_start: bool,
}

impl Traced {
    /// Fills in what was before the part, of which so many bytes are from the same file. Returns that for the next one.
    pub fn resolve(&self, before: &[u8], own: usize) -> (Box<[u8]>, usize) {
        let before: &[u8; WINDOW] = before.try_into().expect("it's always as long");
        let byte = |from: &u16| {
            let other = before[(from & !BEFORE) as usize];
            if from & BEFORE == 0 { *from as u8 } else { other }
        };
        (self.bytes.iter().map(byte).collect(), if self.has_start { self.own } else { WINDOW.min(self.own + own) })
    }
}

/// `input` has the bytes that weren't compressed, and `buffer` is only here to be used again.
pub fn trace(runs: &[Run], tokens: &[Token], input: &[u8], buffer: &mut Vec<u16>) -> Traced {
    buffer.resize(ROOM, 0);
    buffer[..WINDOW].iter_mut().zip(BEFORE..=u16::MAX).for_each(|(to, place)| *to = place);
    let mut at = WINDOW;
    // How many bytes of the current file there were before the start of the buffer, or fewer by the window.
    let (mut before, mut has_start) = (0, false);
    let mut has_long_copies = false;
    for run in runs {
        match *run {
            Run::Tokens { first, stride, count } => {
                for done in (0..count).step_by(COPIED_AT_ONCE) {
                    let next = (count - done).min(COPIED_AT_ONCE);
                    if at + next * LONGEST_TOKEN + TRACE_SLACK > ROOM {
                        buffer.copy_within(at - WINDOW..at, 0);
                        before += at - WINDOW;
                        at = WINDOW;
                    }
                    assert!(first + (done + next - 1) * stride < tokens.len());
                    let start = buffer.as_mut_ptr();
                    let mut tracing = unsafe { Tracing { tokens: tokens.as_ptr().add(first + done * stride), output: start.add(at) } };
                    unsafe { deflate_tracer(has_long_copies)(&mut tracing, next, stride * size_of::<Token>()) };
                    let after = (tracing.output.addr() - start.addr()) / 2;
                    has_long_copies = after - at > 14 * next;
                    at = after;
                }
            }
            Run::Stored(ref range) => {
                let bytes = &input[range.clone()];
                // Whatever is further away isn't needed.
                let last = &bytes[bytes.len().saturating_sub(WINDOW)..];
                buffer.copy_within(at + last.len() - WINDOW..at, 0);
                before += at + bytes.len() - WINDOW;
                at = WINDOW;
                buffer[WINDOW - last.len()..WINDOW].iter_mut().zip(last).for_each(|(to, byte)| *to = *byte as u16);
            }
            Run::Start => {
                (before, has_start) = (0, true);
                buffer.copy_within(at - WINDOW..at, 0);
                at = WINDOW;
            }
            Run::End(_) => {}
        }
    }
    Traced { bytes: buffer[at - WINDOW..at].into(), own: WINDOW.min(before + at - WINDOW), has_start }
}
