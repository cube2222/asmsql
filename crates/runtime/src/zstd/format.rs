//! Finds the blocks of a page. Everything here follows [RFC 8878](https://datatracker.ietf.org/doc/html/rfc8878).

pub struct Block<'a> {
    pub kind: BlockKind,
    /// What's in the page. That's a single byte if it's repeated.
    pub data: &'a [u8],
    /// The size of the output, unless it's compressed.
    pub len: usize,
    /// Whether nothing before it matters anymore.
    pub is_first: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlockKind {
    Stored,
    Repeated,
    Compressed,
}

/// The blocks of all frames. There's usually one frame, and most blocks have 128 KB.
#[derive(Clone)]
pub struct Blocks<'a> {
    /// What comes after the last block.
    rest: &'a [u8],
    is_in_frame: bool,
    has_checksum: bool,
}

impl<'a> Blocks<'a> {
    pub fn new(page: &'a [u8]) -> Self {
        Blocks { rest: page, is_in_frame: false, has_checksum: false }
    }

    fn take(&mut self, len: usize) -> &'a [u8] {
        let (taken, rest) = self.rest.split_at(len);
        self.rest = rest;
        taken
    }

    /// Goes to the first block of the next frame. Returns false if there is none.
    fn next_frame(&mut self) -> bool {
        loop {
            if self.rest.is_empty() {
                return false;
            }
            let magic = number(self.take(4));
            if magic == 0xfd2f_b528 {
                break;
            }
            assert_eq!(magic >> 4, 0x0184_d2a5, "corrupt zstd data");
            // Something for other programs.
            let len = number(self.take(4));
            self.take(len);
        }
        let descriptor = self.take(1)[0];
        self.has_checksum = descriptor >> 2 & 1 == 1;
        assert_eq!(descriptor & 3, 0, "the zstd data needs a dictionary");
        // The size of the window, and of the output. We know the latter already, and all of it stays in memory.
        let has_window = descriptor >> 5 & 1 == 0;
        let size_len = match descriptor >> 6 {
            0 => !has_window as usize,
            code => 1 << code,
        };
        self.take(has_window as usize + size_len);
        self.is_in_frame = true;
        true
    }
}

impl<'a> Iterator for Blocks<'a> {
    type Item = Block<'a>;

    fn next(&mut self) -> Option<Block<'a>> {
        let is_first = !self.is_in_frame;
        if is_first && !self.next_frame() {
            return None;
        }
        let header = number(self.take(3));
        let len = header >> 3;
        let kind = match header >> 1 & 3 {
            0 => BlockKind::Stored,
            1 => BlockKind::Repeated,
            2 => BlockKind::Compressed,
            _ => panic!("corrupt zstd data"),
        };
        let data = self.take(if kind == BlockKind::Repeated { 1 } else { len });
        if header & 1 == 1 {
            self.is_in_frame = false;
            // Nobody else checks it either, because Parquet has checksums of its own.
            self.take(if self.has_checksum { 4 } else { 0 });
        }
        Some(Block { kind, data, len, is_first })
    }
}

/// How the literals of a compressed block are stored.
pub enum Literals<'a> {
    Stored(&'a [u8]),
    Repeated(u8, usize),
    /// With Huffman codes, in one or four streams.
    Coded { data: &'a [u8], len: usize, has_codes: bool, has_four: bool },
}

/// Splits a compressed block into its literals and its sequences.
pub fn literals(data: &[u8]) -> (Literals<'_>, &[u8]) {
    let header = data[..data.len().min(5)].iter().rev().fold(0, |all, byte| all << 8 | *byte as usize);
    let format = header >> 2 & 3;
    match header & 3 {
        kind @ 0..2 => {
            let (size, len) = match format {
                0 | 2 => (1, header >> 3 & 0x1f),
                1 => (2, header >> 4 & 0xfff),
                _ => (3, header >> 4 & 0xf_ffff),
            };
            let (literals, rest) = data[size..].split_at(if kind == 0 { len } else { 1 });
            (if kind == 0 { Literals::Stored(literals) } else { Literals::Repeated(literals[0], len) }, rest)
        }
        kind => {
            // Both lengths have as many bits.
            let (size, bits) = [(3, 10), (3, 10), (4, 14), (5, 18)][format];
            let mask = (1 << bits) - 1;
            let (literals, rest) = data[size..].split_at(header >> (4 + bits) & mask);
            (Literals::Coded { data: literals, len: header >> 4 & mask, has_codes: kind == 2, has_four: format > 0 }, rest)
        }
    }
}

/// How many sequences a block has, and what comes after that.
pub fn sequence_count(data: &[u8]) -> (usize, &[u8]) {
    match data[0] as usize {
        255 => (0x7f00 + number(&data[1..3]), &data[3..]),
        high @ 128.. => ((high - 128) << 8 | data[1] as usize, &data[2..]),
        count => (count, &data[1..]),
    }
}

/// The lowest byte comes first.
fn number(bytes: &[u8]) -> usize {
    bytes.iter().rev().fold(0, |all, byte| all << 8 | *byte as usize)
}
