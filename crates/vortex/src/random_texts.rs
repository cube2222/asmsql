//! Texts in random encodings, as in [`random_chains`](crate::random_chains).

use crate::{
    array::{Array, Encoding},
    conditions::Conditions,
    numbers::Space,
    packed::Patches,
    patterns::Pattern,
    random_chains::{Unlimited, Writer},
    text_columns::{Given, Rows, Sources, TextColumn, TextEntries, TextSpace, WORTH_IT, WantedTexts},
    texts::{Codes, Pairs, Plain, Views},
    types::{DType, Kind, Number},
    values::{Content, Room, Text, Values},
};
use extension::{BATCH, Bytes, TextCondition, TextPattern, TextRange, reading};
use std::collections::HashMap;

/// `None` is null.
type Texts = Vec<Option<Vec<u8>>>;

fn ty() -> DType {
    DType::new(Kind::Text)
}

/// Puts a text together from the longest entries that fit, and says which these are. `None` if there's none for one of its bytes.
fn split(text: &[u8], entries: &HashMap<&[u8], usize>, longest: usize) -> Vec<Result<usize, u8>> {
    let (mut at, mut codes) = (0, vec![]);
    while at < text.len() {
        match (1..=longest.min(text.len() - at)).rev().find_map(|len| entries.get(&text[at..at + len]).map(|code| (*code, len))) {
            Some((code, len)) => {
                codes.push(Ok(code));
                at += len;
            }
            None => {
                codes.push(Err(text[at]));
                at += 1;
            }
        }
    }
    codes
}

impl<'a> Writer<'a> {
    /// Texts of all lengths that matter somewhere. Many of them have the same parts.
    pub fn some_texts(&mut self, count: usize, with_nulls: bool) -> Texts {
        let letters = [3, 26, 256][self.below(3)];
        let longest = [6, 14, 40, 300][self.below(4)];
        let parts: Vec<Vec<u8>> = (0..1 + self.below(40)).map(|_| (0..1 + self.below(12)).map(|_| if letters == 256 { self.below(256) as u8 } else { b'a' + self.below(letters) as u8 }).collect()).collect();
        let mut text = || {
            if with_nulls && self.one_in(10) {
                return None;
            }
            let len = [0, self.below(20), self.below(longest)][self.below(3)];
            let mut text = vec![];
            while text.len() < len {
                let part = self.below(parts.len());
                if self.one_in(6) { text.push(self.below(256) as u8) } else { text.extend(&parts[part]) }
            }
            text.truncate(len);
            Some(text)
        };
        (0..count).map(|_| text()).collect()
    }

    /// Numbers that nothing has to be known about, in any encoding.
    pub fn sizes(&mut self, sizes: impl Iterator<Item = usize>) -> Box<Array<'a>> {
        let sizes: Vec<i128> = sizes.map(|size| size as i128).collect();
        let (number, depth) = ([Number::I32, Number::U32][self.below(2)], self.below(3));
        Box::new(self.numbers(number, &sizes, depth))
    }

    /// Texts right after each other, whatever they are made of.
    fn together(&mut self, texts: &[Vec<u8>]) -> Plain<'a> {
        // There can be others before them.
        let before = self.below(30);
        let mut all = vec![7; before];
        let ends: Vec<i128> = [before as i128].into_iter().chain(texts.iter().map(|text| { all.extend(text); all.len() as i128 })).collect();
        let depth = self.below(3);
        Plain { bytes: self.buffer(&all), starts: self.places(&ends, depth, 0) }
    }

    /// Some parts of these texts.
    fn parts_of(&mut self, texts: &[Vec<u8>], count: usize, longest: usize) -> Vec<Vec<u8>> {
        let mut parts: Vec<Vec<u8>> = vec![];
        for _ in 0..count {
            let text = &texts[self.below(texts.len())];
            let start = self.below(text.len() + 1);
            parts.push(text[start..text.len().min(start + 1 + self.below(longest))].to_vec());
        }
        parts.retain(|part| !part.is_empty());
        parts.sort();
        parts.dedup();
        parts
    }

    pub fn texts(&mut self, texts: &Texts, depth: usize) -> Array<'a> {
        let (len, ty) = (texts.len(), ty());
        let has_nulls = texts.contains(&None);
        let plain: Vec<Vec<u8>> = texts.iter().map(|text| text.clone().unwrap_or_default()).collect();
        let lengths = plain.iter().map(|text| text.len());
        let what = if len == 0 { 0 } else { self.below(if depth == 0 { 4 } else { 7 }) };
        let mut array = match what {
            0 => {
                self.names.push("plain");
                Encoding::Texts { texts: self.together(&plain), valid: None }
            }
            1 => {
                self.names.push("views");
                let mut buffers = vec![vec![]; 1 + self.below(3)];
                let mut views = vec![];
                for text in &plain {
                    views.extend((text.len() as u32).to_le_bytes());
                    if text.len() <= 12 {
                        views.extend(text);
                        views.resize(views.len().next_multiple_of(16), 0);
                    } else {
                        let number = self.below(buffers.len());
                        views.extend(&text[..4]);
                        views.extend([number, buffers[number].len()].iter().flat_map(|n| (*n as u32).to_le_bytes()));
                        buffers[number].extend(text);
                    }
                }
                if let Some(row) = texts.iter().position(|text| text.is_none()) {
                    // That can be anything.
                    views[16 * row..][..16].fill(0xee);
                }
                let buffers = buffers.iter().map(|buffer| self.buffer(buffer)).collect();
                Encoding::Views { views: Views { views: self.buffer(&views), buffers }, valid: None }
            }
            2 => {
                self.names.push("fsst");
                let count = [10, 254][self.below(2)];
                let mut symbols = self.parts_of(&plain, count, 8);
                symbols.truncate(255);
                let entries = symbols.iter().enumerate().map(|(code, symbol)| (&symbol[..], code)).collect();
                let codes: Vec<Vec<u8>> = plain.iter().map(|text| split(text, &entries, 8).into_iter().flat_map(|code| match code {
                    Ok(code) => vec![code as u8],
                    Err(byte) => vec![255, byte],
                }).collect()).collect();
                let bytes: Vec<u8> = symbols.iter().flat_map(|symbol| [&symbol[..], &[9; 8][symbol.len()..]].concat()).collect();
                let lengths_of_symbols: Vec<u8> = symbols.iter().map(|symbol| symbol.len() as u8).collect();
                let codes = Codes::new(self.buffer(&bytes), self.buffer(&lengths_of_symbols), self.together(&codes));
                Encoding::Codes { codes, lengths: self.sizes(lengths), valid: None }
            }
            3 => {
                self.names.push("onpair");
                let count = [10, 1000, 12_000][self.below(3)];
                let mut tokens = self.parts_of(&plain, count, 16);
                tokens.extend((0..=255).map(|byte| vec![byte]));
                tokens.sort();
                tokens.dedup();
                let entries = tokens.iter().enumerate().map(|(code, token)| (&token[..], code)).collect();
                let codes: Vec<Vec<usize>> = plain.iter().map(|text| split(text, &entries, 16).into_iter().map(|code| code.expect("each byte has a token")).collect()).collect();
                // Codes that belong to other texts.
                let before = self.below(2000);
                let mut ends = vec![before as i128];
                codes.iter().for_each(|codes| ends.push(ends[ends.len() - 1] + codes.len() as i128));
                let all: Vec<i128> = std::iter::repeat_n(1, before).chain(codes.iter().flatten().map(|code| *code as i128)).collect();
                let [depth, depth_of_starts] = [1 + self.below(2), self.below(3)];
                let codes = Box::new(self.numbers(Number::U16, &all, depth));
                let starts = self.places(&ends, depth_of_starts, 0);
                let pairs = Pairs { tokens: self.together(&tokens), starts, codes };
                Encoding::Pairs { pairs, lengths: self.sizes(lengths), valid: None }
            }
            4 => {
                self.names.push("dictionary");
                let mut different = texts.clone();
                different.sort();
                different.dedup();
                let codes = texts.iter().map(|text| different.binary_search(text).unwrap());
                let codes = self.sizes(codes);
                return Array::new(len, ty, Encoding::Dictionary { codes, values: Box::new(self.texts(&different, depth - 1)) });
            }
            5 => {
                self.names.push("runs");
                let ends: Vec<usize> = (1..len).filter(|i| texts[*i] != texts[i - 1]).chain([len]).collect();
                let each: Texts = ends.iter().map(|end| texts[end - 1].clone()).collect();
                let offset = self.below(50);
                let ends: Vec<i128> = ends.iter().map(|end| (end + offset) as i128).collect();
                let ends = self.places(&ends, 1, len + offset);
                return Array::new(len, ty, Encoding::Runs { ends, offset, values: Box::new(self.texts(&each, depth - 1)) });
            }
            _ => {
                self.names.push("sparse");
                let fill = &texts[self.below(len)];
                let places: Vec<i128> = (0..len).filter(|row| texts[*row] != *fill).map(|row| row as i128).collect();
                let others: Texts = places.iter().map(|row| texts[*row as usize].clone()).collect();
                let of_fill = fill.clone().map_or(&[][..], |fill| self.buffer(&fill));
                let fill = Values { content: Content::Texts(vec![Text::InFile(of_fill)]), valid: fill.is_none().then(|| vec![false]) };
                let patches = Patches { positions: self.places(&places, 1, 0), offset: 0, values: Box::new(self.texts(&others, depth - 1)) };
                return Array::new(len, ty, Encoding::Sparse { fill, patches });
            }
        };
        if has_nulls {
            let ty = DType::new(Kind::Boolean);
            let mut bits = vec![0u8; len.div_ceil(8)];
            texts.iter().enumerate().for_each(|(i, text)| bits[i / 8] |= (text.is_some() as u8) << (i % 8));
            let nulls = Encoding::Bits { bytes: self.buffer(&bits), offset: 0, valid: None };
            let (Encoding::Texts { valid, .. } | Encoding::Views { valid, .. } | Encoding::Codes { valid, .. } | Encoding::Pairs { valid, .. }) = &mut array else { unreachable!("the others are done") };
            *valid = Some(Box::new(Array::new(len, ty, nulls)));
        }
        Array::new(len, ty, array)
    }
}

/// The address has to be one within what was decoded, or within the file, and nothing here can check that. The tests with broken files do.
#[allow(unsafe_code)]
pub fn bytes_of(text: &Bytes) -> Vec<u8> {
    unsafe { text.bytes() }.to_vec()
}

fn check(seed: u64) -> Vec<&'static str> {
    let make = |segment| {
        let mut writer = Writer::new(seed, segment);
        let (few, many) = (1 + writer.below(300), 1 + writer.below(6000));
        let (count, repeats) = ([few, many][writer.below(2)], writer.below(3));
        let with_nulls = writer.one_in(2);
        let mut texts = writer.some_texts(count, with_nulls);
        match repeats {
            // Each of a few comes several times, here and there or next to each other.
            0 => texts = (0..count).map(|_| texts[writer.below(count.min(200))].clone()).collect(),
            1 => (1..count).for_each(|row| if !writer.one_in(5) { texts[row] = texts[row - 1].clone() }),
            _ => {}
        }
        let array = writer.texts(&texts, 2);
        (writer, array, texts)
    };
    let mut segment = make(&[]).0.bytes;
    // As if it was read by the engine.
    segment.resize(segment.len() + extension::TEXT_SLACK, 0);
    let (mut writer, array, texts) = make(&segment);
    let (len, room) = (array.len, Room::new(&Unlimited));

    let some: Vec<usize> = (0..300).map(|_| writer.below(len)).collect();
    let simple = array.decode(&some, &room);
    let Content::Texts(simple_texts) = &simple.content else { unreachable!("these are texts") };
    for (i, row) in some.iter().enumerate() {
        assert_eq!(simple.is_valid(i).then(|| simple_texts[i].bytes().to_vec()), texts[*row], "seed {seed}, the simple decoder, row {row}, {:?}", writer.names);
    }

    // Conditions can only look at texts that are there once for many rows.
    let wanted = texts[writer.below(len)].clone();
    // Parts of texts that are there, which can be a bit different, and all of them can be anywhere in a text.
    let patterns: Vec<Pattern> = (0..3).map(|_| {
        let text = texts[writer.below(len)].clone().unwrap_or_default();
        let start = writer.below(text.len() + 1);
        let mut part = text[start..(start + 1 + writer.below(12)).min(text.len())].to_vec();
        if part.is_empty() || writer.one_in(4) {
            part.push(b"ab"[writer.below(2)]);
        }
        Pattern::new(TextPattern { parts: vec![b""[..].into(), part.into(), b""[..].into()] })
    }).collect();
    let is_wanted = |text: &[u8]| Some(text) == wanted.as_deref();
    let conditions = wanted.as_ref().map(|text| TextCondition { column: 0, range: TextRange::only(text), negated: false });
    let lengths = Conditions { texts: conditions.as_slice(), ..Conditions::default() }.lengths(0);
    let wanted_texts = WantedTexts { can_match: &is_wanted, lengths: lengths.as_ref(), patterns: patterns.len() };
    let Some(column) = TextColumn::of(&array, Given { segment: &segment, room: &room, wanted: wanted_texts, lasts: false }) else {
        writer.names.push("no fast way");
        return writer.names;
    };
    assert!(wanted.is_none() || column.can_match(), "seed {seed}, there's a row that matches, {:?}", writer.names);
    // As the entries of a dictionary that's needed for longer than the bytes of the segment: they have their own copy of everything.
    let given = Given { segment: &segment, room: &room, wanted: WantedTexts { can_match: &|_| true, lengths: None, patterns: patterns.len() }, lasts: true };
    let entries = TextEntries::new(None, TextColumn::of(&array, given).expect("it had a fast way before"), len, None, given);
    let of_segment = segment.as_ptr_range();
    for (row, text) in texts.iter().enumerate() {
        let entry = entries.get(row, &segment);
        assert_eq!(bytes_of(&entry), text.clone().unwrap_or_default(), "seed {seed}, entry {row}, {:?}", writer.names);
        assert!(!entry.has_address() || !of_segment.contains(&(entry.rest as *const u8)), "seed {seed}, entry {row} is still in the segment, {:?}", writer.names);
    }
    let mut space = TextSpace::default();
    for start in (0..len).step_by(BATCH) {
        let rows = start..len.min(start + BATCH);
        let Some(found) = column.matching(&segment, rows.clone(), wanted_texts, &mut (rows.len() / WORTH_IT), &mut space, &room) else { continue };
        writer.names.push("lengths");
        // Nulls can be among them.
        let found: Vec<usize> = found.into_iter().map(|row| start + row as usize).filter(|row| texts[*row].is_some()).collect();
        assert_eq!(found, rows.filter(|row| texts[*row] == wanted).collect::<Vec<_>>(), "seed {seed}, texts that match, {:?}", writer.names);
    }
    for (number, pattern) in patterns.iter().enumerate() {
        for start in (0..len).step_by(BATCH - 700) {
            let rows = start..len.min(start + BATCH);
            let mut out = vec![7; rows.len()];
            if column.find_matches(Sources { segment: &segment, of_entries: &segment }, rows.clone(), (number, pattern), None, &mut space, &room, &mut out) {
                writer.names.push(if column.has_codes() { "patterns in entries" } else { "patterns" });
                for (row, found) in rows.zip(out).filter(|(row, _)| texts[*row].is_some()) {
                    let text = texts[row].as_ref().expect("it isn't null");
                    assert_eq!(found, pattern.of.matches(text) as i32, "seed {seed}, row {row}: {:?} in {:?}, {:?}", pattern.within(), String::from_utf8_lossy(text), writer.names);
                }
            }
        }
    }
    for _ in 0..4 {
        // Two parts of a batch from anywhere, all of their rows or only some.
        space.clear();
        let mut expected = vec![];
        for _ in 0..2 {
            let start = [0, writer.below(len + 1)][writer.below(2)];
            let all = start..start + [BATCH / 2, writer.below(BATCH / 2)][writer.below(2)].min(len - start);
            let one_in = [0, 2, 50][writer.below(3)];
            let some: Option<Vec<u32>> = (one_in > 0).then(|| (0..all.len() as u32).filter(|_| writer.one_in(one_in)).collect());
            let rows = Rows { all: all.clone(), some: some.as_deref() };
            let mut codes = Space::default();
            if let Some(entries) = column.codes(&segment, &rows, &mut codes) {
                writer.names.push("codes");
                assert!(codes.numbers()[..rows.len()].iter().all(|code| (*code as usize) < entries.dictionary(&segment).count.max(1)));
            }
            let sources = Sources { segment: &segment, of_entries: &segment };
            if column.entries().is_some_and(|entries| entries.count > 0) && writer.one_in(2) {
                writer.names.push("one by one");
                column.write_few(sources, &rows, &mut space, &room);
            } else {
                column.write(sources, &rows, &mut space, &room);
            }
            expected.extend(some.unwrap_or_else(|| (0..all.len() as u32).collect()).into_iter().map(|row| all.start + row as usize));
        }
        assert_eq!(space.texts.len(), expected.len());
        for (text, row) in space.texts.iter().zip(expected) {
            assert_eq!(column.valid.is_set(&segment, row), texts[row].is_some(), "seed {seed}, row {row}, {:?}", writer.names);
            if let Some(expected) = &texts[row] {
                assert_eq!(bytes_of(text), *expected, "seed {seed}, row {row}, {:?}", writer.names);
                assert_eq!(*text, Bytes { rest: if text.has_address() { text.rest } else { Bytes::new(expected).rest }, ..Bytes::new(expected) }, "seed {seed}, there are zeros after a short text");
            }
        }
    }
    writer.names
}

#[test]
fn texts_with_random_encodings() {
    let check = |seed| reading(|| format!("seed {seed}"), || Ok(check(seed))).unwrap_or_else(|error| panic!("{error}"));
    let mut names: Vec<_> = random::seeds("TEXT_SEED", "TEXTS", 1000).flat_map(check).collect();
    println!("{} have no fast way", names.iter().filter(|name| **name == "no fast way").count());
    names.sort_unstable();
    names.dedup();
    names.retain(|name| ["codes", "dictionary", "fsst", "lengths", "one by one", "onpair", "patterns", "patterns in entries", "plain", "runs", "sparse", "views"].contains(name));
    assert_eq!(names.len(), 12, "{names:?}");
}
