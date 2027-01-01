//! Writes numbers with any number of bits, the lowest ones first.

#[derive(Default)]
pub struct BitWriter {
    pub bytes: Vec<u8>,
    bits: u64,
    count: u32,
}

impl BitWriter {
    /// Goes on after some bytes.
    pub fn after(bytes: Vec<u8>) -> Self {
        BitWriter { bytes, bits: 0, count: 0 }
    }

    /// Adds the lowest bits of a number, of which all others are 0. At most 56 fit before the next [`flush`](Self::flush).
    #[inline(always)]
    pub fn add(&mut self, number: u64, count: u32) {
        debug_assert!(count == 64 || number >> count == 0);
        self.bits |= number << self.count;
        self.count += count;
        debug_assert!(self.count <= 63, "it has to be flushed before");
    }

    /// Makes room for 56 more.
    #[inline(always)]
    pub fn flush(&mut self) {
        self.bytes.extend_from_slice(&self.bits.to_le_bytes());
        let whole = (self.count / 8) as usize;
        self.bytes.truncate(self.bytes.len() - 8 + whole);
        self.bits >>= whole * 8;
        self.count %= 8;
    }

    /// Fills the last byte up with zeros.
    pub fn align(&mut self) {
        self.flush();
        if self.count > 0 {
            self.bytes.push(self.bits as u8);
        }
        (self.bits, self.count) = (0, 0);
    }

    /// Ends a stream that's read from its end: a 1 says where that is.
    pub fn finish_backwards(mut self) -> Vec<u8> {
        self.flush();
        self.add(1, 1);
        self.align();
        self.bytes
    }
}
