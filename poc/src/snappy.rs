//! Snappy decompressors to compare: the Rust `snap` crate, Google's C++ library, and our own.

use std::arch::aarch64::*;

/// Bytes past the end of the output that our decompressors may overwrite.
pub const SLACK: usize = 64;

unsafe extern "C" {
    fn snappy_uncompress(compressed: *const u8, len: usize, out: *mut u8, out_len: *mut usize) -> i32;
}

/// The output length at the start of a stream, and how many bytes it takes.
pub fn header(data: &[u8]) -> (usize, usize) {
    let mut r = crate::parquet::Reader::new(data);
    (r.varint() as usize, r.pos)
}

pub fn rust(data: &[u8], out: &mut [u8]) {
    let (len, _) = header(data);
    snap::raw::Decoder::new().decompress(data, &mut out[..len]).unwrap();
}

pub fn cpp(data: &[u8], out: &mut [u8]) {
    let mut len = out.len();
    assert_eq!(unsafe { snappy_uncompress(data.as_ptr(), data.len(), out.as_mut_ptr(), &mut len) }, 0);
}

/// Literals and copies in a stream.
pub fn count_elements(data: &[u8]) -> usize {
    let (mut at, mut n) = (header(data).1, 0);
    while at < data.len() {
        let tag = data[at] as usize;
        at += match tag & 3 {
            0 if tag >> 2 < 60 => 2 + (tag >> 2),
            0 => {
                let extra = (tag >> 2) - 59;
                let len = (0..extra).rev().fold(0, |v, i| v << 8 | data[at + 1 + i] as usize);
                2 + extra + len
            }
            1 => 2,
            2 => 3,
            _ => 5,
        };
        n += 1;
    }
    n
}

// ---- Our own decompressor ----

/// One page to decompress. `out` needs `SLACK` writable bytes after the page.
pub struct Job<'a> {
    pub data: &'a [u8],
    pub out: *mut u8,
}

#[derive(Clone, Copy)]
struct Stream {
    ip: *const u8,
    ip_end: *const u8,
    op: *mut u8,
    start: *mut u8,
    op_end: *mut u8,
}

/// What each tag byte means, so that a step needs few instructions.
///
/// Bits 0-7: output length. 8-15: how far to the next tag. 16-31: base offset. 32-47: mask for
/// the two bytes after the tag, which are added to the base offset.
static TAGS: [u64; 256] = {
    let mut table = [0; 256];
    let mut tag = 0;
    while tag < 256 {
        let long = (tag >> 2) + 1;
        let (len, next, base, mask) = match tag & 3 {
            // Pretends to have an offset that passes the checks in `step`.
            0 if long <= 60 => (long, long + 1, 64, 0),
            1 => ((tag >> 2 & 7) + 4, 2, tag >> 5 << 8, 0xff),
            2 => (long, 3, 0, 0xffff),
            // Offset 0 fails the checks, which leads to the slow path.
            _ => (1, 0, 0, 0),
        };
        table[tag as usize] = len | next << 8 | base << 16 | mask << 32;
        tag += 1;
    }
    table
};

/// For each offset below 16, the positions that repeat that many bytes 64 bytes long.
static REPEAT: [[u8; 64]; 16] = {
    let mut table = [[0; 64]; 16];
    let mut offset = 1;
    while offset < 16 {
        let mut i = 0;
        while i < 64 {
            table[offset][i] = (i % offset) as u8;
            i += 1;
        }
        offset += 1;
    }
    table
};

/// The most a fast step consumes and produces.
const MAX_IN: usize = 61;
const MAX_OUT: usize = 64;

impl Stream {
    fn new(job: &Job) -> Self {
        let (len, at) = header(job.data);
        let range = job.data[at..].as_ptr_range();
        Stream { ip: range.start, ip_end: range.end, op: job.out, start: job.out, op_end: job.out.wrapping_add(len) }
    }

    /// How many fast steps are certain to stay within the page.
    fn safe_steps(&self) -> usize {
        // A step also reads up to 64 bytes after the tag.
        let input = (self.ip_end as usize - self.ip as usize).saturating_sub(65 - MAX_IN) / MAX_IN;
        input.min((self.op_end as usize - self.op as usize) / MAX_OUT)
    }

    /// Decodes one element without unpredictable branches. Returns false, and does nothing, if
    /// it needs the slow path: long literals, 4-byte offsets and invalid offsets.
    #[inline(always)]
    unsafe fn step(&mut self, tags: *const u64) -> bool {
        unsafe {
            let tag = *self.ip as usize;
            let entry = *tags.add(tag);
            let next = (self.ip.add(1) as *const u16).read_unaligned() as u64;
            let len = (entry & 0xff) as usize;
            let offset = ((next & entry >> 32) + (entry >> 16 & 0xffff)) as usize;
            let done = self.op as usize - self.start as usize;
            if offset.wrapping_sub(1) >= done {
                return false;
            }
            let from = std::hint::select_unpredictable(tag & 3 == 0, self.ip.add(1), self.op.sub(offset) as *const u8);
            if offset < 16 {
                // Repeats a short pattern, as in columns with the same value many times in a row.
                let pattern = vld1q_u8(from);
                for i in 0..4 {
                    vst1q_u8(self.op.add(16 * i), vqtbl1q_u8(pattern, vld1q_u8(REPEAT[offset].as_ptr().add(16 * i))));
                }
            } else {
                // One vector after the other, so that a copy can continue into its own output.
                for i in 0..4 {
                    copy::<16>(from.add(16 * i), self.op.add(16 * i));
                }
            }
            self.ip = self.ip.add((entry >> 8 & 0xff) as usize);
            self.op = self.op.add(len);
            true
        }
    }

    /// Decodes any element, with all checks.
    #[inline(never)]
    fn slow(&mut self) {
        unsafe {
            let left = self.ip_end.offset_from_unsigned(self.ip);
            let data = std::slice::from_raw_parts(self.ip, left);
            let tag = data[0] as usize;
            let number = |bytes: usize| (0..bytes).rev().fold(0, |v, i| v << 8 | data[1 + i] as usize);
            let room = self.op_end.offset_from_unsigned(self.op);
            let (len, used);
            if tag & 3 == 0 {
                let extra = (tag >> 2).saturating_sub(59);
                len = if extra == 0 { tag >> 2 } else { number(extra) } + 1;
                let literal = &data[1 + extra..][..len];
                assert!(len <= room);
                std::ptr::copy_nonoverlapping(literal.as_ptr(), self.op, len);
                used = 1 + extra + len;
            } else {
                let offset;
                (len, offset, used) = match tag & 3 {
                    1 => ((tag >> 2 & 7) + 4, (tag >> 5) << 8 | number(1), 2),
                    2 => ((tag >> 2) + 1, number(2), 3),
                    _ => ((tag >> 2) + 1, number(4), 5),
                };
                assert!(offset > 0 && offset <= self.op.offset_from_unsigned(self.start) && len <= room);
                // Repeats the last `offset` bytes. Each round doubles how much can be copied at
                // once, until it's a whole vector. May write up to 16 bytes too many.
                let (mut to, end, mut distance) = (self.op, self.op.add(len), offset);
                while to < end {
                    copy::<16>(to.sub(distance), to);
                    to = to.add(distance.min(16));
                    if distance < 16 {
                        distance *= 2;
                    }
                }
            }
            self.ip = self.ip.add(used);
            self.op = self.op.add(len);
        }
    }

    fn finish(&mut self) {
        while self.ip < self.ip_end {
            for _ in 0..self.safe_steps() {
                if unsafe { !self.step(TAGS.as_ptr()) } {
                    break;
                }
            }
            if self.ip < self.ip_end {
                self.slow();
            }
        }
        assert_eq!(self.op, self.op_end, "corrupt Snappy data");
    }
}

#[inline(always)]
unsafe fn copy<const N: usize>(from: *const u8, to: *mut u8) {
    unsafe { (to as *mut [u8; N]).write_unaligned((from as *const [u8; N]).read_unaligned()) }
}

/// Runs `steps` steps of every stream, or until one needs its slow path, and returns which.
///
/// Works on copies of the positions that no other function sees, so that the compiler can keep
/// them in registers.
#[inline(never)]
unsafe fn run_fast<const N: usize>(streams: &mut [Stream; N], steps: usize) -> Option<usize> {
    let mut local = *streams;
    let tags = TAGS.as_ptr();
    let stuck = 'run: {
        for _ in 0..steps {
            for (i, s) in local.iter_mut().enumerate() {
                if unsafe { !s.step(tags) } {
                    break 'run Some(i);
                }
            }
        }
        None
    };
    for (stream, local) in streams.iter_mut().zip(local) {
        (stream.ip, stream.op) = (local.ip, local.op);
    }
    stuck
}

/// Decompresses all jobs on one core, three at a time as long as there are enough. Their steps are
/// interleaved, so that while one stream waits for the position of its next element, the others
/// make progress.
pub fn decompress(jobs: &[Job]) {
    interleaved::<3>(jobs);
}

/// Decompresses all jobs, up to `N` at a time.
pub fn interleaved<const N: usize>(jobs: &[Job]) {
    let mut jobs = jobs.iter().map(Stream::new);
    let mut running: Vec<Stream> = jobs.by_ref().take(N).collect();
    while !running.is_empty() {
        let steps = running.iter().map(|s| s.safe_steps()).min().unwrap();
        if steps > 0 {
            let stuck = unsafe {
                match &mut running[..] {
                    [a] => run_fast::<1>(std::array::from_mut(a), steps),
                    all if all.len() == 2 => run_fast::<2>(all.try_into().unwrap(), steps),
                    all if all.len() == 3 => run_fast::<3>(all.try_into().unwrap(), steps),
                    all if all.len() == 4 => run_fast::<4>(all.try_into().unwrap(), steps),
                    _ => unreachable!("at most 4 at a time"),
                }
            };
            if let Some(stuck) = stuck {
                running[stuck].slow();
            }
            continue;
        }
        // At least one stream is about to end. Replace it, or go on with fewer.
        running.retain_mut(|s| {
            let more = s.safe_steps() > 0;
            if !more {
                s.finish();
            }
            more
        });
        running.extend(jobs.by_ref().take(N - running.len()));
    }
}
