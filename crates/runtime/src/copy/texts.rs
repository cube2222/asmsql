//! Many texts, one right after the other, and numbers for the different ones.

use std::ops::Range;

#[derive(Clone, Debug, Default)]
pub struct Texts {
    pub bytes: Vec<u8>,
    /// Where each of them ends.
    pub ends: Vec<usize>,
}

impl Texts {
    pub fn push(&mut self, text: &[u8]) {
        self.bytes.extend_from_slice(text);
        self.ends.push(self.bytes.len());
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn memory(&self) -> usize {
        self.bytes.capacity() + 8 * self.ends.capacity()
    }

    /// Where one of them starts. For the number after the last one, that's the end.
    pub fn start(&self, number: usize) -> usize {
        if number == 0 { 0 } else { self.ends[number - 1] }
    }

    /// How many bytes some of them have.
    pub fn size(&self, numbers: Range<usize>) -> usize {
        self.start(numbers.end) - self.start(numbers.start)
    }

    pub fn get(&self, number: usize) -> &[u8] {
        &self.bytes[self.start(number)..self.ends[number]]
    }

    /// Whether each of them is valid UTF-8. That's the case if all together are, and none of them starts in the middle of a character.
    pub fn are_valid(&self) -> bool {
        let is_middle = |start: &usize| self.bytes.get(*start).is_some_and(|byte| byte & 0xc0 == 0x80);
        std::str::from_utf8(&self.bytes).is_ok() && !self.ends.iter().any(is_middle)
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.ends.iter().map(move |end| {
            let text = &self.bytes[start..*end];
            start = *end;
            text
        })
    }
}

/// Different texts, and which number each of them has.
#[derive(Clone, Debug, Default)]
pub struct Numbered {
    pub texts: Texts,
    hashes: Vec<u64>,
    /// The number of a text and a part of its hash, so that others are hardly ever compared.
    slots: Vec<(u32, u32)>,
}

impl Numbered {
    /// The number of a text, which may be a new one.
    pub fn number(&mut self, text: &[u8]) -> u32 {
        if 2 * self.hashes.len() >= self.slots.len() {
            self.grow();
        }
        let hash = hash(text);
        let mut at = self.first_slot(hash);
        loop {
            let (number, part) = self.slots[at];
            if number == u32::MAX {
                let number = self.hashes.len() as u32;
                self.slots[at] = (number, hash as u32);
                self.hashes.push(hash);
                self.texts.push(text);
                return number;
            }
            if part == hash as u32 && self.texts.get(number as usize) == text {
                return number;
            }
            at = (at + 1) & (self.slots.len() - 1);
        }
    }

    fn first_slot(&self, hash: u64) -> usize {
        (hash >> (64 - self.slots.len().trailing_zeros())) as usize
    }

    fn grow(&mut self) {
        self.slots = vec![(u32::MAX, 0); (4 * self.slots.len()).max(64)];
        for (number, hash) in self.hashes.iter().enumerate() {
            let mut at = self.first_slot(*hash);
            while self.slots[at].0 != u32::MAX {
                at = (at + 1) & (self.slots.len() - 1);
            }
            self.slots[at] = (number as u32, *hash as u32);
        }
    }
}

/// Any number that depends on all bytes. The first bits choose a slot.
fn hash(text: &[u8]) -> u64 {
    let mix = |hash: u64, word: u64| {
        let product = (hash ^ word) as u128 * 0x9e37_79b9_7f4a_7c15;
        product as u64 ^ (product >> 64) as u64
    };
    let (words, rest) = text.as_chunks::<8>();
    let hash = words.iter().fold(text.len() as u64 ^ 0x2545_f491_4f6c_dd1d, |hash, word| mix(hash, u64::from_le_bytes(*word)));
    let last = rest.iter().rev().fold(0, |word, byte| word << 8 | *byte as u64);
    mix(mix(hash, last), 0)
}
