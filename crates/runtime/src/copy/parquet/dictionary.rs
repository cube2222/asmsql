//! Finds the different values of a column, so that a file only has to say which one each row has.

use super::super::texts::{Numbered, Texts};

/// The different values in the order in which they first come, and for each value, the number of its own one.
pub struct Dictionary<V> {
    pub values: V,
    pub codes: Vec<u32>,
}

/// Stands for an empty slot.
const NONE: u32 = u32::MAX;

/// Any two of them that are different are hardly ever next to each other in a table.
const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// If the values are that close to each other, a table can have a slot for each number in between.
const CLOSE: u64 = 1 << 16;

/// `None` if there are more different ones than `most`. `range` has the smallest and the largest value.
pub fn of_numbers<T: Copy + PartialEq + Into<i64>>(numbers: &[T], (min, max): (i64, i64), most: usize) -> Option<Dictionary<Vec<T>>> {
    let distance = max.wrapping_sub(min) as u64;
    let is_close = distance < CLOSE.min(numbers.len() as u64);
    let bits = (2 * most.max(1)).next_power_of_two().trailing_zeros().max(1);
    let mut slots = vec![NONE; if is_close { distance as usize + 1 } else { 1 << bits }];
    let (mut values, mut codes): (Vec<T>, Vec<u32>) = (vec![], Vec::with_capacity(numbers.len()));
    if is_close {
        for number in numbers {
            let slot = &mut slots[(*number).into().wrapping_sub(min) as usize];
            if *slot == NONE {
                *slot = values.len() as u32;
                values.push(*number);
            }
            codes.push(*slot);
        }
        return (values.len() <= most).then_some(Dictionary { values, codes });
    }
    let mask = slots.len() - 1;
    for number in numbers {
        let mut at = ((*number).into() as u64).wrapping_mul(MULTIPLIER) as usize >> (64 - bits);
        let code = loop {
            let slot = slots[at];
            if slot == NONE {
                if values.len() == most {
                    return None;
                }
                slots[at] = values.len() as u32;
                values.push(*number);
                break slots[at];
            }
            if values[slot as usize] == *number {
                break slot;
            }
            at = (at + 1) & mask;
        };
        codes.push(code);
    }
    Some(Dictionary { values, codes })
}

/// The same for texts, if the different ones also have at most so many bytes together.
pub fn of_texts(texts: &Texts, most: usize, most_bytes: usize) -> Option<Dictionary<Texts>> {
    let (mut all, mut codes) = (Numbered::default(), Vec::with_capacity(texts.len()));
    for text in texts.iter() {
        codes.push(all.number(text));
        if all.texts.len() > most || all.texts.bytes.len() > most_bytes {
            return None;
        }
    }
    Some(Dictionary { values: all.texts, codes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_stand_for_the_values() {
        let mut state = 9;
        for round in 0..300 {
            let mut next = |below: u64| random::next(&mut state) % below;
            let (count, different, shift) = (next(3000) as usize, 1 + next(800), [0, 30, 40][round % 3]);
            let numbers: Vec<i64> = (0..count).map(|_| (next(different) as i64 - 5) << shift).collect();
            let (min, max) = (numbers.iter().min().copied().unwrap_or(0), numbers.iter().max().copied().unwrap_or(0));
            let all: std::collections::HashSet<i64> = numbers.iter().copied().collect();
            for most in [all.len(), all.len() + 100, all.len().saturating_sub(1)] {
                match of_numbers(&numbers, (min, max), most) {
                    Some(Dictionary { values, codes }) => {
                        assert!(values.len() == all.len() && all.len() <= most);
                        assert!(codes.iter().map(|code| values[*code as usize]).eq(numbers.iter().copied()));
                    }
                    None => assert!(all.len() > most),
                }
            }
            let mut texts = Texts::default();
            numbers.iter().for_each(|number| texts.push(&number.to_string().as_bytes().repeat((number & 3) as usize)));
            let all: std::collections::HashSet<&[u8]> = texts.iter().collect();
            let Dictionary { values, codes } = of_texts(&texts, all.len(), 1 << 20).unwrap();
            let values: Vec<&[u8]> = values.iter().collect();
            assert!(values.len() == all.len() && codes.iter().map(|code| values[*code as usize]).eq(texts.iter()));
            assert!(all.is_empty() || of_texts(&texts, all.len() - 1, 1 << 20).is_none());
        }
    }
}
