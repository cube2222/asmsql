//! Finds the texts that match `LIKE '%x%'` without decoding them.
//!
//! A code of OnPair stands for up to 16 bytes, and a writer can split texts at any place. But wherever a text has `x`, exactly one of its tokens covers a certain byte of it. So it's enough to look for the
//! tokens that can do that:
//!
//! ```text
//! '%express%', and its byte `x`      [ furi][ously][ ex][pre][ss pac][kages]
//!                                                   ^^^
//! tokens with an `x` that fit        [ ex], [ express], [ex], [xp], [x], ... but not [ax] or [xi]
//! ```
//!
//! For each one that's found, the tokens before and after it are compared with the rest of `x`. The byte is the one whose tokens are the rarest.

use crate::kernels::{SearchTables, Tokens};
use extension::TextPattern;
use std::sync::OnceLock;

/// A pattern of a query, and which byte of it to look for. The first piece decides that for all others.
pub struct Pattern {
    pub of: TextPattern,
    choice: OnceLock<Option<usize>>,
}

/// Longer parts aren't searched for.
const LONGEST: usize = 200;

/// How many codes are looked at for the choice of the byte.
pub const SAMPLE: usize = 1024;

/// If more than one code in so many would be found, texts are decoded instead.
const RARE: usize = 8;

impl Pattern {
    pub fn new(of: TextPattern) -> Self {
        Pattern { of, choice: OnceLock::new() }
    }

    /// What texts have to contain, if that's all.
    pub fn within(&self) -> Option<&[u8]> {
        let [first, part, last] = &self.of.parts[..] else { return None };
        (first.is_empty() && last.is_empty() && (1..=LONGEST).contains(&part.len())).then_some(part)
    }

    /// Which byte of the part to look for, given some codes. `None` if too many tokens have any of them.
    fn choice(&self, part: &[u8], tokens: &Tokens, codes: &[u16]) -> Option<usize> {
        *self.choice.get_or_init(|| {
            let mut sorted = codes[..codes.len().min(SAMPLE)].to_vec();
            sorted.sort_unstable();
            let mut found = vec![0; part.len()];
            for same in sorted.chunk_by(|a, b| a == b) {
                let token = tokens.get(same[0]);
                (0..part.len()).filter(|byte| around(token, part, *byte).ways > 0).for_each(|byte| found[byte] += same.len());
            }
            let (byte, count) = found.into_iter().enumerate().min_by_key(|(_, count)| *count)?;
            (count * RARE <= sorted.len()).then_some(byte)
        })
    }
}

/// How a token can cover the byte.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Around {
    /// 0 if it can't, and 2 if there are several places.
    ways: u8,
    /// How many bytes of the part have to come before the token.
    before: u8,
    /// From which one on they have to come after it.
    after: u8,
}

fn around(token: &[u8], part: &[u8], byte: usize) -> Around {
    let mut all = Around::default();
    for at in (0..token.len()).filter(|at| token[*at] == part[byte]) {
        // Where the token and the part start, counted from the one that starts first.
        let (of_token, of_part) = (byte.saturating_sub(at), at.saturating_sub(byte));
        let len = (token.len() - of_part).min(part.len() - of_token);
        if token[of_part..][..len] != part[of_token..][..len] {
            continue;
        }
        let one = Around { ways: 1, before: of_token as u8, after: (of_token + len) as u8 };
        if one.before == 0 && one.after as usize == part.len() {
            // It has all of it, so nothing else matters.
            return one;
        }
        all = if all.ways == 0 { one } else { Around { ways: 2, ..all } };
    }
    all
}

/// Memory for a search, which can be used again.
#[derive(Default)]
pub struct SearchSpace {
    masks: Vec<u64>,
    places: Vec<u32>,
}

/// What to look for in the codes of one dictionary.
pub struct Search {
    /// With 16 more bytes.
    part: Vec<u8>,
    tables: SearchTables,
    /// For each code.
    around: Vec<Around>,
}

impl Search {
    /// `None` if it's better to decode the texts. `codes` are some of them.
    pub fn new(pattern: &Pattern, tokens: &Tokens, codes: &[u16]) -> Option<Self> {
        let part = pattern.within()?;
        let byte = pattern.choice(part, tokens, codes)?;
        let mut around_all = vec![Around::default(); tokens.len()];
        let mut wanted = vec![];
        for code in tokens.with(part[byte]) {
            let around = around(tokens.get(code), part, byte);
            if around.ways > 0 {
                around_all[code as usize] = around;
                wanted.push(code);
            }
        }
        Some(Search { part: [part, &[0; 16]].concat(), tables: SearchTables::new(&wanted, tokens.len()), around: around_all })
    }

    /// How many bytes it takes.
    pub fn size(tokens: usize) -> usize {
        tokens * size_of::<Around>()
    }

    /// Looks for the byte in some codes. Returns whether it's anywhere.
    pub fn look(&self, codes: &mut Vec<u16>, space: &mut SearchSpace) -> bool {
        self.tables.search(codes, &mut space.masks);
        self.find_places(codes, &space.masks, &mut space.places);
        !space.places.is_empty()
    }

    /// Writes 1 for each text that has the part, and 0 for all others, once somebody has [looked](Self::look) at the codes of all of them. The texts start at `starts`, minus the first of these, and the
    /// last start is where the last text ends.
    pub fn find(&self, tokens: &Tokens, codes: &[u16], starts: &[i64], SearchSpace { places, .. }: &SearchSpace, out: &mut [i32]) {
        out.fill(0);
        // Where each text ends.
        let (first, ends) = (starts[0], &starts[1..]);
        let (mut row, mut done) = (0, first);
        for at in places.iter() {
            let place = first + *at as i64;
            if place < done {
                continue;
            }
            while ends.get(row).is_some_and(|end| *end <= place) {
                row += 1;
            }
            let Some(end) = ends.get(row) else { return };
            let text = (starts[row] - first).max(0) as usize..(*end - first) as usize;
            let at = *at as usize;
            if self.is_there(tokens, codes, text, at, self.around[codes[at] as usize]) {
                out[row] = 1;
                done = *end;
            }
        }
    }

    /// Where the wanted codes are, given the masks from the tables. They are at random places, so there's hardly any branch that depends on that.
    fn find_places(&self, codes: &[u16], masks: &[u64], places: &mut Vec<u32>) {
        places.clear();
        let mut count = 0;
        for (group, mask) in masks.iter().enumerate() {
            // Four bits for each code.
            let mut left = mask & 0x1111_1111_1111_1111;
            if places.len() < count + 16 {
                places.resize(2 * count + 1024, 0);
            }
            let mut add = |left: &mut u64| {
                places[count] = (16 * group) as u32 + left.trailing_zeros() / 4;
                count += (*left != 0) as usize;
                *left &= left.wrapping_sub(1);
            };
            add(&mut left);
            add(&mut left);
            while left != 0 {
                add(&mut left);
            }
        }
        // Others can be among them, and the zeros after the last code.
        let mut kept = 0;
        for i in 0..count {
            let at = places[i];
            places[kept] = at;
            kept += codes.get(at as usize).is_some_and(|code| self.around.get(*code as usize).is_some_and(|around| around.ways > 0)) as usize;
        }
        places.truncate(kept);
    }

    /// Whether the text with these codes has the part, given a code in it that covers the byte.
    fn is_there(&self, tokens: &Tokens, codes: &[u16], text: std::ops::Range<usize>, at: usize, around: Around) -> bool {
        let part = &self.part[..self.part.len() - 16];
        if around.ways > 1 {
            // That's rare: a token such as `aba` for `%ab%`.
            let bytes: Vec<u8> = codes.get(text).unwrap_or_default().iter().flat_map(|code| tokens.get(*code)).copied().collect();
            return bytes.windows(part.len()).any(|bytes| bytes == part);
        }
        let wanted = |from: usize| u128::from_le_bytes(self.part[from..from + 16].try_into().expect("it has 16 bytes"));
        let is_same = |a: u128, b: u128, len: usize| (a ^ b).checked_shl(128 - 8 * len as u32).unwrap_or(0) == 0;
        let (mut from, mut code) = (around.after as usize, at + 1);
        while from < part.len() {
            let Some((token, len)) = codes.get(code).filter(|_| code < text.end).map(|code| tokens.whole(*code)) else { return false };
            let len = len.min(part.len() - from);
            if !is_same(token, wanted(from), len) {
                return false;
            }
            (from, code) = (from + len, code + 1);
        }
        let (mut to, mut code) = (around.before as usize, at);
        while to > 0 {
            if code <= text.start {
                return false;
            }
            code -= 1;
            let (token, all) = tokens.whole(codes[code]);
            let len = all.min(to);
            if !is_same(token >> (8 * (all - len)), wanted(to - len), len) {
                return false;
            }
            to -= len;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(part: &[u8]) -> Pattern {
        Pattern::new(TextPattern { parts: vec![b""[..].into(), part.into(), b""[..].into()] })
    }

    fn tokens(all: &[Vec<u8>]) -> Tokens {
        let starts: Vec<usize> = (0..=all.len()).map(|count| all[..count].iter().map(|token| token.len()).sum()).collect();
        Tokens::new(&all.concat(), &starts)
    }

    #[test]
    fn how_a_token_covers_a_byte() {
        let of = |token: &str, byte: usize| { let Around { ways, before, after } = around(token.as_bytes(), b"express", byte); (ways, before, after) };
        assert_eq!([of(" ex", 1), of("express", 1), of("xp", 1), of("an express train", 1), of("s", 6)], [(1, 0, 2), (1, 0, 7), (1, 1, 3), (1, 0, 7), (1, 6, 7)]);
        assert_eq!([of("ax", 1), of("exi", 1), of("s", 1), of("", 1)], [(0, 0, 0); 4]);
        // Either of the last two letters.
        assert_eq!((of("s", 5), of("ss", 5), of("ess", 5)), ((1, 5, 6), (1, 5, 7), (1, 4, 7)));
        assert_eq!(around(b"aba", b"bab", 1).ways, 2);
        // One of them has everything.
        assert_eq!(around(b"abab", b"ab", 0), Around { ways: 1, before: 0, after: 2 });
    }

    /// Texts and tokens of only two letters, so that tokens fit in many ways, and what comes next to a text would often belong to a match.
    #[test]
    fn random_codes() {
        let mut state = 1;
        let mut below = |n: usize| random::next(&mut state) as usize % n;
        let (mut found, mut searched) = (0, 0);
        for round in 0..3000 {
            let count = if round % 100 == 0 { 5000 } else { 1 + below(60) };
            let longest = [2, 6, 16][below(3)];
            let all: Vec<Vec<u8>> = (0..count).map(|_| (0..1 + below(longest)).map(|_| b"aab"[below(3)]).collect()).collect();
            let tokens = tokens(&all);
            let texts = 1 + below(200);
            let lengths: Vec<usize> = (0..texts).map(|_| below(8)).collect();
            let first = below(1000) as i64;
            let starts: Vec<i64> = (0..=texts).map(|row| first + lengths[..row].iter().sum::<usize>() as i64).collect();
            let codes: Vec<u16> = (0..lengths.iter().sum()).map(|_| below(count) as u16).collect();
            let part: Vec<u8> = (0..1 + below(9)).map(|_| b"aab"[below(3)]).collect();
            // Any byte of the part has to find the same texts, also if there are far too many codes for it.
            let pattern = pattern(&part);
            pattern.choice.set(Some(below(part.len()))).unwrap();
            let search = Search::new(&pattern, &tokens, &codes).unwrap();
            let mut own = vec![7; texts];
            let (mut codes_of_all, mut space) = (codes.clone(), SearchSpace::default());
            search.look(&mut codes_of_all, &mut space);
            search.find(&tokens, &codes_of_all, &starts, &space, &mut own);
            for row in 0..texts {
                let text: Vec<u8> = codes[(starts[row] - first) as usize..(starts[row + 1] - first) as usize].iter().flat_map(|code| all[*code as usize].clone()).collect();
                assert_eq!(own[row], pattern.of.matches(&text) as i32, "round {round}, row {row}: {:?} in {:?}", String::from_utf8_lossy(&part), String::from_utf8_lossy(&text));
                (found, searched) = (found + own[row], searched + 1);
            }
        }
        println!("{found} of {searched} texts match");
        assert!(found > 1000 && searched - found > 1000);
    }

    #[test]
    fn only_rare_bytes_are_searched_for() {
        let tokens = tokens(&(b'a'..=b'z').map(|letter| vec![letter]).collect::<Vec<_>>());
        let codes: Vec<u16> = (0..SAMPLE as u16 * 2).map(|i| if i % 20 == 0 { 23 } else { i % 3 }).collect();
        let choice = |part: &[u8]| pattern(part).choice(part, &tokens, &codes);
        // `x` comes in one of 20, and `z` never.
        assert_eq!([choice(b"axb"), choice(b"abz"), choice(b"abc"), choice(b"a")], [Some(1), Some(2), None, None]);
        assert_eq!(pattern(b"q").choice(b"q", &tokens, &[]), Some(0));
    }
}
