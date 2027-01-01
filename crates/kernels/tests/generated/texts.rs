//! Compares the kernels that find the texts of a page with the texts themselves.

use backend::{Kernel, Pool};
use extension::Bytes;
use kernels::{TEXT_DECODE_SLACK, generate::decode_text::{TextDecodeFn, TextDecoder, TextInput}};
use random::{Random, samples::strings};
use std::ptr::{null, null_mut};

/// Strings the way that a page can store them.
struct Stored {
    page: Vec<u8>,
    /// Where each string is.
    addresses: Vec<u8>,
    lengths: Vec<u32>,
    shared: Vec<u32>,
}

impl Stored {
    fn new(strings: &[Vec<u8>], decoder: TextDecoder, random: &mut Random) -> Self {
        let len = strings.iter().map(|text| text.len() + 4).sum::<usize>() + TEXT_DECODE_SLACK;
        let mut stored = Stored { page: Vec::with_capacity(len), addresses: vec![], lengths: vec![], shared: vec![] };
        let mut before = &[][..];
        for text in strings {
            // A page can leave out fewer bytes than possible.
            let same = before.iter().zip(text).take_while(|(a, b)| a == b).count();
            let shared = if decoder == TextDecoder::Shared { random.below(same + 1) } else { 0 };
            if decoder == TextDecoder::Plain {
                stored.page.extend((text.len() as u32).to_le_bytes());
            }
            stored.addresses.extend((stored.page.as_ptr_range().end as u64).to_le_bytes());
            stored.page.extend(&text[shared..]);
            stored.lengths.push((text.len() - shared) as u32);
            stored.shared.push(shared as u32);
            before = text;
        }
        stored.page.extend([(); TEXT_DECODE_SLACK].map(|()| random.next() as u8));
        stored
    }
}

/// If a page is broken, a string can claim to be longer than what's left of it. Kernels have to notice that before they read anything else.
#[test]
fn strings_that_are_too_long() {
    for decoder in [TextDecoder::Plain, TextDecoder::Lengths] {
        let code = decoder.generate();
        for seed in 0..100 {
            let mut random = Random(seed);
            let strings = strings(&mut random);
            let Stored { mut page, addresses, mut lengths, .. } = Stored::new(&strings, decoder, &mut random);
            let wrong = random.below(strings.len());
            let more = 1 + (random.next() >> (32 + random.below(32))) as u32;
            lengths[wrong] = lengths[wrong].saturating_add(more);
            if decoder == TextDecoder::Plain {
                let at = u64::from_le_bytes(addresses[wrong * 8..][..8].try_into().unwrap()) as usize - page.as_ptr() as usize - 4;
                page[at..at + 4].copy_from_slice(&lengths[wrong].to_le_bytes());
            }
            let end = page[..page.len() - TEXT_DECODE_SLACK].as_ptr_range().end;
            let mut texts = vec![Bytes::default(); strings.len()];
            let mut input = TextInput { next: page.as_ptr(), end, lengths: lengths.as_ptr(), shared: null(), before: null(), before_len: 0, buffer: null_mut() };
            let range = |start: usize, len: usize| start..start + len;
            let ranges = [
                range(&raw const input as usize, size_of::<TextInput>()),
                range(page.as_ptr() as usize, page.len()),
                range(lengths.as_ptr() as usize, 4 * lengths.len()),
                range(texts.as_ptr() as usize, size_of_val(&texts[..])),
                range(&raw const STATIC as usize - (16 << 20), 32 << 20),
            ];
            let result = unsafe { code.interpret(&[&raw mut input as u64, texts.len() as u64, texts.as_mut_ptr() as u64], &ranges) };
            // Together, they are longer than the page now. But if the lengths are between the strings, the next ones are read from other places, and can be shorter.
            let mut left = &page[..page.len() - TEXT_DECODE_SLACK];
            let is_too_long = decoder != TextDecoder::Plain || strings.iter().any(|_| match left.split_first_chunk().map(|(len, rest)| rest.split_at_checked(u32::from_le_bytes(*len) as usize)) {
                Some(Some((_, rest))) => {
                    left = rest;
                    false
                }
                _ => true,
            });
            assert_eq!(result, is_too_long as u64, "{decoder:?}, seed {seed}");
        }
    }
}

/// The same for a string that leaves out more bytes than there are in the one before.
#[test]
fn strings_that_share_too_much() {
    let code = TextDecoder::Shared.generate();
    for seed in 0..100 {
        let mut random = Random(seed);
        let strings = strings(&mut random);
        let Stored { page, lengths, mut shared, .. } = Stored::new(&strings, TextDecoder::Shared, &mut random);
        let wrong = random.below(strings.len());
        let len = if wrong == 0 { 0 } else { strings[wrong - 1].len() };
        shared[wrong] = (len as u32 + 1).saturating_add((random.next() >> (32 + random.below(32))) as u32);
        // As much as the strings before it need.
        let mut buffer = vec![0u8; strings[..wrong].iter().map(Vec::len).sum::<usize>() + TEXT_DECODE_SLACK];
        let mut texts = vec![Bytes::default(); strings.len()];
        let before = [0u8; TEXT_DECODE_SLACK];
        let mut input = TextInput { next: page.as_ptr(), end: null(), lengths: lengths.as_ptr(), shared: shared.as_ptr(), before: before.as_ptr(), before_len: 0, buffer: buffer.as_mut_ptr() };
        let range = |start: usize, len: usize| start..start + len;
        let ranges = [
            range(&raw const input as usize, size_of::<TextInput>()),
            range(page.as_ptr() as usize, page.len()),
            range(before.as_ptr() as usize, before.len()),
            range(buffer.as_ptr() as usize, buffer.len()),
            range(lengths.as_ptr() as usize, 4 * lengths.len()),
            range(shared.as_ptr() as usize, 4 * shared.len()),
            range(texts.as_ptr() as usize, size_of_val(&texts[..])),
            range(&raw const STATIC as usize - (16 << 20), 32 << 20),
        ];
        let result = unsafe { code.interpret(&[&raw mut input as u64, texts.len() as u64, texts.as_mut_ptr() as u64], &ranges) };
        assert_eq!(result, 1, "seed {seed}");
    }
}

/// The kernels' tables are static, so they are close to this.
static STATIC: u8 = 0;

#[test]
fn stored_strings() {
    for seed in 0..100 {
        let mut random = Random(seed);
        let strings = strings(&mut random);
        for decoder in TextDecoder::ALL {
            let code = decoder.generate();
            let kernel = Kernel::new(&code.allocate(Pool::ALL));
            let Stored { page, addresses, lengths, shared } = Stored::new(&strings, decoder, &mut random);
            let (input, end) = if decoder == TextDecoder::Addresses { (&addresses, addresses.len()) } else { (&page, page.len() - TEXT_DECODE_SLACK) };
            let (start, end) = (input.as_ptr(), input[..end].as_ptr_range().end);
            for interpret in [true, false] {
                let len = if decoder == TextDecoder::Shared { strings.iter().map(Vec::len).sum() } else { 0 };
                let mut buffer = vec![0x55u8; len + TEXT_DECODE_SLACK + 8];
                let mut texts = vec![Bytes::default(); strings.len() + 1];
                let mut input = TextInput { next: start, end, lengths: null(), shared: null(), before: page.as_ptr(), before_len: 0, buffer: buffer.as_mut_ptr() };
                let mut done = 0;
                while done < strings.len() {
                    let count = 1 + random.below(strings.len() - done);
                    (input.lengths, input.shared) = (lengths[done..].as_ptr(), shared[done..].as_ptr());
                    let out = texts[done..].as_mut_ptr();
                    if interpret {
                        let range = |start: usize, len: usize| start..start + len;
                        let ranges = [
                            range(&raw const input as usize, size_of::<TextInput>()),
                            range(page.as_ptr() as usize, page.len()),
                            range(addresses.as_ptr() as usize, addresses.len()),
                            range(input.lengths as usize, 4 * count),
                            range(input.shared as usize, 4 * count),
                            range(buffer.as_ptr() as usize, buffer.len() - 8),
                            range(out as usize, count * size_of::<Bytes>()),
                            range(&raw const STATIC as usize - (16 << 20), 32 << 20),
                        ];
                        assert_eq!(unsafe { code.interpret(&[&raw mut input as u64, count as u64, out as u64], &ranges) }, 0);
                    } else {
                        assert_eq!(unsafe { kernel.function::<TextDecodeFn>()(&mut input, count, out) }, 0);
                    }
                    done += count;
                    input.buffer = buffer.as_mut_ptr().wrapping_add(strings[..done].iter().map(Vec::len).sum());
                    input.before_len = strings[done - 1].len();
                    input.before = input.buffer.wrapping_sub(input.before_len);
                }
                assert_eq!(input.next, end, "{decoder:?}");
                assert!(texts[done] == Bytes::default() && buffer.ends_with(&[0x55; 8]), "{decoder:?} wrote too much");
                for (text, expected) in texts.iter().zip(&strings) {
                    assert_eq!(unsafe { text.bytes() }, expected, "{decoder:?}");
                    // Unused bytes have to be 0.
                    let same = Bytes::new(expected);
                    assert!(text.first == same.first && (text.has_address() || text.rest == same.rest), "{decoder:?}");
                }
            }
        }
    }
}
