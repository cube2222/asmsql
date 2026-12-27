//! Kernels for the texts of complete groups, on random pieces.

use backend::{Kernel, Pool};
use compiler::{
    Field, FieldType, Layout, Merge, TEXT_SLACK, Text, constants,
    pieces::{COPIES_AHEAD, Copy, CopyFn, FinishTexts, FinishTextsFn, Part, Texts, copy_pieces, joined, simple_piece},
};
use std::{ops::Range, ptr::null};

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
        z ^ z >> 31
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes(&mut self, most: usize) -> Vec<u8> {
        (0..self.below(most + 1)).map(|_| self.next() as u8).collect()
    }
}

fn range<T>(slice: &[T]) -> Range<usize> {
    let range = slice.as_ptr_range();
    range.start as usize..range.end as usize
}

/// Groups with a single piece get their text right away, and the slots of others are in the list. Nothing else changes.
#[test]
fn complete_groups() {
    for seed in 0..1000 {
        let random = &mut Random(seed);
        let field = |offset, ty, merge| Field { offset, ty, merge };
        let marker = [FieldType::Int64, FieldType::Unsigned32][random.below(2)];
        let layout = Layout {
            fields: vec![field(0, marker, Merge::Same), field(8, FieldType::Int64, Merge::Pieces), field(16, FieldType::Int64, Merge::Rest), field(24, FieldType::Int64, Merge::Rest)],
            keys: 1,
            texts: vec![],
            marker: 0,
            size: 32,
        };
        let separator = random.bytes(20);
        let mut memory: Vec<Box<[u64]>> = vec![];
        let mut slots: Vec<[u64; 4]> = vec![];
        let mut expected = vec![];
        for number in 0..random.below(40) {
            let mut piece = |before, random: &mut Random| {
                memory.push(simple_piece(before, random.next(), &random.bytes(30), &separator));
                memory.last().unwrap().as_ptr() as u64
            };
            let first = piece(null(), random);
            let (part, text) = match random.below(6) {
                0 => ([0; 3], None),
                1 => ([0, piece(first as *const _, random), 0], None),
                2 => {
                    memory.push(vec![0, first, 0, 0].into());
                    ([memory.last().unwrap().as_ptr() as u64, 0, 0], None)
                }
                3 => {
                    let bytes = random.bytes(12);
                    let text = Text::new(&bytes);
                    ([text.first, text.rest, 1 + random.next() / 2], Some(bytes))
                }
                _ => ([0, first, 0], unsafe { joined(Texts { part: Part { merged: null(), piece: first as *const _ }, only: 0 }, &separator) }),
            };
            // Slots without a group can have anything in them.
            let marker = if random.below(5) == 0 { 0 } else { 1 + number as u64 };
            slots.push([marker, part[0], part[1], part[2]]);
            expected.push((marker != 0 && part != [0; 3]).then_some(text));
        }
        let before = slots.clone();
        let function = FinishTexts::new(&layout, 1, separator.len()).generate().allocate(if random.below(2) == 0 { Pool::ALL } else { Pool::first(10) });
        let mut others = vec![0u64; slots.len() + 1];
        let (start, count) = (slots.as_mut_ptr() as u64, slots.len());
        if count == 0 {
            continue;
        }
        let found = if random.below(2) == 0 {
            let ranges: Vec<Range<usize>> = memory.iter().map(|piece| range(piece)).chain([range(&slots), range(&others)]).chain(constants()).collect();
            unsafe { function.interpret(&[start, count as u64, others.as_mut_ptr() as u64], &ranges) as usize }
        } else {
            unsafe { Kernel::new(&function).function::<FinishTextsFn>()(start as *const u8, count, others.as_mut_ptr().cast()) }
        };
        let mut expected_others = vec![];
        for (number, ((slot, before), expected)) in slots.iter().zip(&before).zip(expected).enumerate() {
            match expected {
                Some(Some(text)) => {
                    let new = Text { first: slot[1], rest: slot[2] };
                    assert_eq!((slot[0], unsafe { new.bytes() }, slot[3]), (before[0], &text[..], 1), "seed {seed}");
                    assert!(new.has_address() || new == Text::new(&text), "seed {seed}");
                }
                other => {
                    assert_eq!(slot, before, "seed {seed}");
                    expected_others.extend(other.map(|_| start + number as u64 * 32));
                }
            }
        }
        assert_eq!(others[..found], expected_others, "seed {seed}");
    }
}

#[test]
fn copies() {
    for seed in 0..500 {
        let random = &mut Random(seed);
        let texts: Vec<Vec<u8>> = (0..1 + random.below(30)).map(|_| {
            let most = [5, 40, 300][random.below(3)];
            [random.bytes(most), vec![0x33; TEXT_SLACK]].concat()
        }).collect();
        let len = |text: &Vec<u8>| text.len() - TEXT_SLACK;
        let mut result = vec![0x55u8; texts.iter().map(len).sum::<usize>() + TEXT_SLACK];
        let mut at = 0;
        let mut list: Vec<Copy> = texts.iter().map(|text| {
            at += len(text);
            Copy { from: text.as_ptr(), to: unsafe { result.as_mut_ptr().add(at - len(text)) }, len: len(text) }
        }).collect();
        list.extend([Copy::NONE; COPIES_AHEAD]);
        let function = copy_pieces().allocate(Pool::ALL);
        if random.below(2) == 0 {
            let ranges: Vec<Range<usize>> = texts.iter().map(|text| range(text)).chain([range(&result), range(&list)]).collect();
            unsafe { function.interpret(&[list.as_ptr() as u64, texts.len() as u64], &ranges) };
        } else {
            unsafe { Kernel::new(&function).function::<CopyFn>()(list.as_ptr(), texts.len()) };
        }
        assert_eq!(result[..at], texts.iter().flat_map(|text| text[..len(text)].to_vec()).collect::<Vec<u8>>(), "seed {seed}");
    }
}
