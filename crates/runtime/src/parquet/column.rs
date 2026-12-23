//! Reads a column in batches: decompresses its pages, and runs the generated kernels on them.

use super::{
    metadata::{Encoding, Page, PageKind},
    runs::{Levels, Run, Runs},
    thrift::Reader,
};
use crate::{ColumnType, Error, Result, kernels::decode, sink::BATCH, snappy};
use compiler::{ColumnBatch, DECODE_SLACK, Decoder, DeltaState, MAX_CODE_WIDTH, ROWS_PER_STEP};
use std::{iter::Peekable, vec::IntoIter};

/// Bytes that must be readable after encoded values. The pipeline reads up to the end of a step.
/// So does Snappy, by 64 bytes.
pub const PADDING: usize = {
    let step = ROWS_PER_STEP * 8;
    assert!(step == 64 && DECODE_SLACK <= step && step <= snappy::SLACK);
    step
};

/// Buffers for reading one column, which are reused for all morsels.
#[derive(Default)]
pub struct Buffers {
    dictionary: Vec<u8>,
    page: Vec<u8>,
    /// The values of a batch, without gaps for nulls.
    values: Vec<u8>,
    /// The values of a batch at their rows.
    expanded: Vec<u8>,
    valid: Vec<u8>,
}

pub struct ColumnReader<'a> {
    ty: ColumnType,
    optional: bool,
    /// The pages after `open`.
    pages: Peekable<IntoIter<Page<'a>>>,
    open: Option<OpenPage<'a>>,
    dictionary: &'a [u8],
    page_buffer: &'a mut Vec<u8>,
    values: &'a mut Vec<u8>,
    expanded: &'a mut Vec<u8>,
    valid: &'a mut Vec<u8>,
}

/// A page that is decompressed.
struct OpenPage<'a> {
    /// Rows that haven't been read yet.
    rows: usize,
    levels: Option<Levels<'a>>,
    values: Values<'a>,
}

/// Decompresses a page into a buffer, unless it isn't compressed, and returns its content. At least
/// `PADDING` bytes after it are readable.
///
/// # Safety
/// The buffer must not be changed while the result is used.
unsafe fn decompress<'a>(page: &Page<'a>, buffer: &mut Vec<u8>) -> &'a [u8] {
    if !page.snappy {
        return page.data;
    }
    let len = page.uncompressed_len;
    if buffer.len() < len + snappy::SLACK {
        buffer.resize(len + snappy::SLACK, 0);
    }
    unsafe {
        snappy::decompress(page.data, buffer.as_mut_ptr());
        std::slice::from_raw_parts(buffer.as_ptr(), len)
    }
}

impl<'a> ColumnReader<'a> {
    pub fn new(ty: ColumnType, optional: bool, pages: Vec<Page<'a>>, buffers: &'a mut Buffers) -> Self {
        let Buffers { dictionary, page: page_buffer, values, expanded, valid } = buffers;
        values.resize((BATCH + 8) * 8 + PADDING, 0);
        expanded.resize(BATCH * 8 + PADDING, 0);
        valid.resize(BATCH / 8 + 8, 0);

        let mut pages = pages.into_iter().peekable();
        if let Some(page) = pages.next_if(|page| matches!(page.kind, PageKind::Dictionary)) {
            let content = unsafe { decompress(&page, dictionary) };
            if !page.snappy {
                dictionary.clear();
                dictionary.extend_from_slice(content);
            }
            // The kernels also look up whatever comes after the last code, though nothing uses the
            // result. So all codes of the same width need an entry.
            let entries = (page.values + 1).next_power_of_two();
            dictionary.resize((entries * ty.width()).max(dictionary.len()), 0);
        }
        ColumnReader { ty, optional, pages, open: None, dictionary, page_buffer, values, expanded, valid }
    }

    /// Opens the next page. The one before must be done, as its buffer is reused.
    fn next_page(&mut self) -> Result<OpenPage<'a>> {
        let page = self.pages.next().expect("the pages have as many rows as the row group");
        let mut content = unsafe { decompress(&page, self.page_buffer) };
        let (encoding, levels) = match page.kind {
            PageKind::V1(encoding) if self.optional => {
                let (len, rest) = content.split_first_chunk().unwrap();
                let (levels, rest) = rest.split_at(u32::from_le_bytes(*len) as usize);
                content = rest;
                (encoding, Some(levels))
            }
            PageKind::V1(encoding) => (encoding, None),
            PageKind::V2(encoding, levels) => (encoding, self.optional.then_some(levels)),
            PageKind::Dictionary => unreachable!("only the first page can be a dictionary"),
        };
        let encoded = match encoding {
            Encoding::Plain => Encoded::Plain { next: content.as_ptr() },
            // Pages with only nulls can be empty.
            _ if content.is_empty() => Encoded::Plain { next: content.as_ptr() },
            Encoding::Dictionary => {
                let width = content[0] as usize;
                if width > MAX_CODE_WIDTH || self.ty.width() << width > self.dictionary.len() {
                    return Err(Error::File(format!("{width}-bit codes are too wide for the dictionary")));
                }
                let runs = Runs::new(&content[1..], width);
                let run = Run::Repeated { value: 0, count: 0 };
                Encoded::Dictionary { runs, run, width, entries: self.dictionary.as_ptr() }
            }
            Encoding::Delta => Encoded::Delta(Delta::new(content)),
        };
        let values = Values { ty: self.ty, encoded, extra: [0; 64], extra_start: 0, extra_end: 0 };
        Ok(OpenPage { rows: page.values, levels: levels.map(Levels::new), values })
    }

    /// The next `rows` rows. The result is valid until the next call.
    pub fn read(&mut self, rows: usize) -> Result<ColumnBatch> {
        let width = self.ty.width();
        let (mut done, mut present) = (0, 0);
        // Where the values are. That's usually in the buffer, but plain ones can stay in the page.
        let mut start = self.values.as_ptr();
        if self.optional {
            self.valid.fill(0);
        }
        while done < rows {
            let page = match &mut self.open {
                Some(page) if page.rows > 0 => page,
                _ => {
                    let page = self.next_page()?;
                    self.open.insert(page)
                }
            };
            let n = page.rows.min(rows - done);
            let count = page.levels.as_mut().map_or(n, |levels| levels.read(self.valid, done, n));
            if n == rows && let Encoded::Plain { next } = &mut page.values.encoded {
                start = *next;
                *next = unsafe { next.add(count * width) };
            } else {
                page.values.read(count, &mut self.values[present * width..]);
            }
            page.rows -= n;
            done += n;
            present += count;
        }
        if present == rows {
            return Ok(ColumnBatch { values: start, valid: std::ptr::null() });
        }
        if present > 0 {
            let groups = rows.div_ceil(8);
            let expand = Decoder::Expand { ty: self.ty };
            unsafe { decode(expand)(start, groups, self.valid.as_mut_ptr(), self.expanded.as_mut_ptr()) };
        }
        Ok(ColumnBatch { values: self.expanded.as_ptr(), valid: self.valid.as_ptr() })
    }
}

/// The values of a page that haven't been read yet.
struct Values<'a> {
    ty: ColumnType,
    encoded: Encoded<'a>,
    /// Values that were decoded, but not asked for yet, because kernels always decode 8 at once.
    /// The positions are in bytes.
    extra: [u8; 64],
    extra_start: usize,
    extra_end: usize,
}

enum Encoded<'a> {
    Plain { next: *const u8 },
    Dictionary { runs: Runs<'a>, run: Run<'a>, width: usize, entries: *const u8 },
    Delta(Delta<'a>),
}

impl Values<'_> {
    /// Writes the next `count` values. `out` needs room for 7 more.
    fn read(&mut self, count: usize, out: &mut [u8]) {
        let width = self.ty.width();
        assert!(out.len() >= (count + 7) * width);
        let end = count * width;
        // All positions are in bytes.
        let mut at = end.min(self.extra_end - self.extra_start);
        out[..at].copy_from_slice(&self.extra[self.extra_start..self.extra_start + at]);
        self.extra_start += at;
        if at == end {
            // There may be more left for the next call.
            return;
        }

        while at < end {
            let left = (end - at) / width;
            let to = out[at..].as_mut_ptr();
            let groups = left.div_ceil(8);
            match &mut self.encoded {
                Encoded::Plain { next } => unsafe {
                    next.copy_to_nonoverlapping(to, end - at);
                    *next = next.add(end - at);
                    return;
                },
                Encoded::Dictionary { runs, run, width: code_width, entries } => match run {
                    Run::Repeated { count: 0, .. } | Run::Packed { count: 0, .. } => {
                        *run = runs.next().expect("there are codes for all values");
                    }
                    Run::Repeated { value, count } => {
                        let n = left.min(*count);
                        let entry = unsafe { std::slice::from_raw_parts(entries.add(*value * width), width) };
                        fill(&mut out[at..at + n * width], entry);
                        *count -= n;
                        at += n * width;
                    }
                    Run::Packed { data, count } => {
                        let groups = groups.min(*count / 8);
                        let kernel = decode(Decoder::Dictionary { ty: self.ty, width: *code_width });
                        unsafe { kernel(data.as_ptr(), groups, entries.cast_mut(), to) };
                        *data = &data[data.len().min(groups * *code_width)..];
                        *count -= groups * 8;
                        at += groups * 8 * width;
                    }
                },
                Encoded::Delta(delta) => {
                    let decoded = delta.read(self.ty, groups, to);
                    at += decoded * width;
                }
            }
        }
        let extra = &out[end..at];
        self.extra[..extra.len()].copy_from_slice(extra);
        (self.extra_start, self.extra_end) = (0, extra.len());
    }
}

fn fill(out: &mut [u8], value: &[u8]) {
    match value {
        [a, b, c, d] => out.as_chunks_mut::<4>().0.fill([*a, *b, *c, *d]),
        _ => out.as_chunks_mut::<8>().0.fill(value.try_into().unwrap()),
    }
}

/// Delta-packed values: a header, then blocks of differences, whose miniblocks each have their own
/// bit width.
struct Delta<'a> {
    reader: Reader<'a>,
    state: DeltaState,
    miniblock_len: usize,
    miniblocks: usize,
    /// Differences in miniblocks that haven't started yet.
    differences: usize,
    /// The widths of the block's miniblocks that haven't started yet.
    widths: &'a [u8],
    /// The current miniblock: its width, the data that's left, and how many differences that is.
    width: usize,
    data: &'a [u8],
    left: usize,
}

impl<'a> Delta<'a> {
    fn new(data: &'a [u8]) -> Self {
        let mut reader = Reader::new(data);
        let block_len = reader.varint() as usize;
        let miniblocks = reader.varint() as usize;
        let values = reader.varint() as usize;
        let state = DeltaState { next: reader.zigzag(), min_delta: 0 };
        Delta {
            reader,
            state,
            miniblock_len: block_len / miniblocks,
            miniblocks,
            differences: values.saturating_sub(1),
            widths: &[],
            width: 0,
            data: &[],
            left: 0,
        }
    }

    /// Writes up to `groups` groups of 8 values, and returns how many values it was.
    fn read(&mut self, ty: ColumnType, groups: usize, out: *mut u8) -> usize {
        if self.left == 0 {
            if self.differences == 0 {
                // Nothing comes after the last value, so it isn't followed by a difference.
                unsafe { out.copy_from_nonoverlapping(self.state.next.to_le_bytes().as_ptr(), ty.width()) };
                return 1;
            }
            self.next_miniblock();
        }
        let groups = groups.min(self.left / 8);
        let kernel = decode(Decoder::Delta { ty, width: self.width });
        unsafe { kernel(self.data.as_ptr(), groups, (&raw mut self.state).cast(), out) };
        self.data = &self.data[self.data.len().min(groups * self.width)..];
        self.left -= groups * 8;
        groups * 8
    }

    fn next_miniblock(&mut self) {
        if self.widths.is_empty() {
            self.state.min_delta = self.reader.zigzag();
            self.widths = self.reader.bytes(self.miniblocks);
        }
        let (width, widths) = self.widths.split_first().unwrap();
        (self.width, self.widths) = (*width as usize, widths);
        // The last miniblock may be cut short.
        let len = (self.miniblock_len / 8 * self.width).min(self.reader.data.len() - self.reader.pos);
        self.data = self.reader.bytes(len);
        self.left = self.miniblock_len;
        self.differences = self.differences.saturating_sub(self.miniblock_len);
    }
}
