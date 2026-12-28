//! The last step: from instructions with physical registers to bytes.

use crate::{
    func::Code,
    operand::{Label, Literal, Physical, Slot},
};

/// Where everything ends up, counted in instruction words from the start of the function.
pub struct Layout {
    /// The entry that is being encoded.
    at: u32,
    labels: Vec<u32>,
    literals: u32,
}

impl Layout {
    pub(crate) fn to_label(&self, label: Label) -> u32 {
        self.labels[label.0 as usize].wrapping_sub(self.at)
    }

    pub(crate) fn to_literal(&self, literal: Literal) -> u32 {
        self.literals + literal.0 * 4 - self.at
    }

    pub(crate) fn slot(&self, slot: Slot) -> u32 {
        slot.0
    }
}

impl Code<Physical> {
    /// `None` if it's too long.
    pub fn encode(&self) -> Option<Vec<u32>> {
        let mut layout = Layout { at: 0, labels: vec![0; self.positions.len()], literals: 0 };
        let mut end = 0;
        for block in &self.blocks {
            layout.labels[block.label.0 as usize] = end;
            end += block.insts.iter().map(|i| i.words()).sum::<u32>();
        }
        // Conditional branches and literals reach 2^18 words in both directions.
        if end + self.literals.len() as u32 * 4 >= 1 << 18 {
            return None;
        }

        let mut words = Vec::with_capacity(end as usize + 4 + self.literals.len() * 4);
        layout.literals = if self.literals.is_empty() { end } else { end.next_multiple_of(4) };
        for inst in self.blocks.iter().flat_map(|b| &b.insts) {
            layout.at = words.len() as u32;
            inst.encode(&layout, &mut words);
        }
        words.resize(layout.literals as usize, NOP);
        for literal in &self.literals {
            words.extend((0..4).map(|i| (literal >> (32 * i)) as u32));
        }
        Some(words)
    }
}

const NOP: u32 = 0xd503201f;
