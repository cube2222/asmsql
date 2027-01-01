//! The texts within lists, and which of them a query asks for, as in `list_contains(tags, 'x')`. If they are codes, that's only found out once for each entry of the dictionary.

use super::text::TextReader;
use extension::{BATCH, Buffer, Bytes, ColumnType, ReadMemory, SHORT_TEXT, TextValues, Texts};
use ::kernels::pick::{ROOM, pick_at};
use std::{slice::from_raw_parts, sync::Arc};

#[derive(Default)]
pub struct ItemBuffers {
    /// Those of a chunk, if the page has codes.
    texts: Vec<Bytes>,
    marks: Vec<MarkBuffers>,
}

/// 1 for each text that's the wanted one, and 0 for the others.
#[derive(Default)]
struct MarkBuffers {
    /// For the entries of the dictionary.
    entries: Buffer<u32>,
    /// For the texts of a chunk.
    chunk: Vec<u32>,
}

/// A text that the query asks for.
struct Asked<'a> {
    text: Arc<[u8]>,
    /// The number of the dictionary, whether its entries are marked, and how many of them were looked at without that.
    dictionary: u64,
    has_entries: bool,
    looked_at: usize,
    buffers: &'a mut MarkBuffers,
}

pub struct ItemTexts<'a> {
    pub reader: TextReader<'a>,
    asked: Vec<Asked<'a>>,
    picked: &'a mut Vec<Bytes>,
    memory: &'a ReadMemory<'a>,
}

impl<'a> ItemTexts<'a> {
    pub fn new(reader: TextReader<'a>, asked: Vec<Arc<[u8]>>, ItemBuffers { texts, marks }: &'a mut ItemBuffers, memory: &'a ReadMemory<'a>) -> Self {
        marks.resize_with(asked.len(), MarkBuffers::default);
        let asked = asked.into_iter().zip(marks).map(|(text, buffers)| Asked { text, dictionary: 0, has_entries: false, looked_at: 0, buffers }).collect();
        ItemTexts { reader, asked, picked: texts, memory }
    }

    /// What was loaded last, without the nulls. They stay there until the next call, or until something else is loaded.
    pub fn texts(&mut self) -> *const u8 {
        let Texts { values, count, .. } = self.reader.texts();
        match values {
            TextValues::Texts(texts) => texts.cast(),
            TextValues::Codes(codes, dictionary) => {
                assert!(count <= BATCH);
                self.picked.resize(ROOM, Bytes::default());
                unsafe { pick_at(ColumnType::Text, dictionary.entries.cast(), codes, count, self.picked.as_mut_ptr().cast()) };
                self.picked.as_ptr().cast()
            }
        }
    }

    /// For each of the same texts, 1 if it's the one with this number that the query asks for, or 0, with 32 bits.
    pub fn marks(&mut self, number: usize) -> *const u8 {
        let Texts { values, count, .. } = self.reader.texts();
        let Asked { text, dictionary: last, has_entries, looked_at, buffers: MarkBuffers { entries: marks, chunk } } = &mut self.asked[number];
        assert!(count <= BATCH);
        chunk.resize(ROOM, 0);
        match values {
            TextValues::Texts(texts) => mark(unsafe { from_raw_parts(texts, count) }.iter(), text, chunk),
            TextValues::Codes(codes, dictionary) => {
                if *last != dictionary.number {
                    (*last, *has_entries, *looked_at) = (dictionary.number, false, 0);
                }
                *looked_at += count;
                let entries = unsafe { from_raw_parts(dictionary.entries, dictionary.count) };
                // If it's large and few texts are needed, it's not worth looking at all of it.
                if !*has_entries && *looked_at < dictionary.count {
                    let codes = unsafe { from_raw_parts(codes, count) };
                    mark(codes.iter().map(|code| &entries[*code as usize]), text, chunk);
                    return chunk.as_ptr().cast();
                }
                if !std::mem::replace(has_entries, true) {
                    marks.make_room(dictionary.count, self.memory);
                    marks.resize(dictionary.count, 0);
                    mark(entries.iter(), text, marks);
                }
                unsafe { pick_at(ColumnType::Int32, marks.as_ptr().cast(), codes, count, chunk.as_mut_ptr().cast()) };
            }
        }
        chunk.as_ptr().cast()
    }
}

/// Most texts already differ in their length or their first 4 bytes.
fn mark<'t>(texts: impl Iterator<Item = &'t Bytes>, wanted: &[u8], marks: &mut [u32]) {
    let Bytes { first, rest } = Bytes::new(wanted);
    if wanted.len() <= SHORT_TEXT {
        // Then all of it is in these two numbers.
        return texts.zip(marks).for_each(|(text, mark)| *mark = (text.first == first) as u32 & (text.rest == rest) as u32);
    }
    texts.zip(marks).for_each(|(text, mark)| *mark = (text.first == first && unsafe { text.bytes() } == wanted) as u32);
}
