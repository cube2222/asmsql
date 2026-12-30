//! Finds out which part of the rows each one belongs to if some keys are strings. The splitters between the parts are a
//! tree: each place in it compares one word of a row, or the next bytes of a string. Whatever all splitters below
//! that have in common is only compared once.

use super::{Loop, Place, SortState, add_one, number, pointer, string_word, texts::{StringVars, ahead, find_difference, prefetch}};
use crate::{Bytes, KeyText, Order};
use backend::{Cond, Function, P, X};
use std::{mem::offset_of, ops::Range, ptr::null};

/// A place in the tree of splitters. All splitters below it are the same in everything that was compared before.
#[repr(C)]
#[derive(Debug)]
pub struct SplitNode {
    /// Where the word or the string is in a row, in bytes.
    pub at: u64,
    /// For a string: which of its bytes are the same in all splitters, and where one of these strings is. Rows whose
    /// string is smaller or larger there go to one of the next two. The bytes before that are known to be the same.
    pub is_text: u64,
    pub from: u64,
    pub to: u64,
    pub same: *const u8,
    pub smaller: u64,
    pub larger: u64,
    /// See [`SortState::flip`].
    pub flip: u64,
    /// The bits of a word that count.
    pub mask: u64,
    /// The words that splitters have here, or the [`string_word`]s at `to`. In order, and all of them are different.
    pub words: *const u64,
    pub count: u64,
    /// Where rows go: those before the first word, those with that word, those between it and the second one, and so on.
    /// This is a pointer to another node or, if it's less than [`MOST_PARTS`], the number of a part, plus how many there are.
    pub children: *const u64,
    /// Whether it comes after the first word and its string.
    pub is_later: u64,
}

/// Where rows go that start with this word and this string, given its two numbers. That's a child of a node. Strings with an
/// address are only found if it's the same one.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct KnownText {
    pub word: u64,
    pub text: Bytes,
    pub child: u64,
}

impl KnownText {
    pub const NONE: KnownText = KnownText { word: 0, text: Bytes::UNKNOWN, child: 0 };
}

pub const KNOWN_TEXTS: usize = 1 << 9;

const HASH_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// No pointer is as small as that.
pub const MOST_PARTS: u64 = 1 << 16;

/// Splitters between parts, in a form for [`Sorter::AssignTexts`](super::Sorter::AssignTexts).
pub struct SplitTree {
    /// They have the addresses of each other, and of the slices.
    nodes: Vec<Box<SplitNode>>,
    slices: Vec<Box<[u64]>>,
    root: *const SplitNode,
    /// For each part, from where on its rows have to be compared, because everything before that is the same. `None` if all of
    /// them have the same key.
    pub parts: Vec<Option<Place>>,
}

// Nothing in there changes.
unsafe impl Send for SplitTree {}
unsafe impl Sync for SplitTree {}

impl SplitTree {
    /// Takes rows in order. All of them, and those that will be compared with them, are the same before this place.
    ///
    /// Between two splitters, there's a part for the rows in between. The rows around a splitter also have a part, as soon as
    /// they can be told apart from other splitters. If the same key comes several times, there are probably many rows with it,
    /// and only these are in that part.
    ///
    /// # Safety
    /// The strings of these rows have to exist for as long as the tree is used.
    pub unsafe fn new(order: &Order, place: Place, splitters: &[&[i64]]) -> SplitTree {
        let same = splitters.chunk_by(|a, b| unsafe { order.compare(place, a, b) }.is_eq());
        let splitters: Vec<Splitter> = same.enumerate().map(|(i, same)| Splitter { row: same[0], part: 2 * i + 1, is_frequent: same.len() > 1 }).collect();
        let mut builder = TreeBuilder { order, parts: vec![Some(place); 2 * splitters.len() + 1], nodes: vec![], slices: vec![] };
        let root = builder.node(&splitters, place);
        let TreeBuilder { nodes, slices, parts, .. } = builder;
        SplitTree { nodes, slices, root, parts }
    }

    /// See [`SortState::root`].
    pub fn root(&self) -> *const SplitNode {
        self.root
    }

    /// The memory of the tree itself.
    pub fn memory(&self) -> Vec<Range<usize>> {
        let nodes = self.nodes.iter().map(|node| (&raw const **node as usize, size_of::<SplitNode>()));
        let slices = self.slices.iter().map(|slice| (slice.as_ptr() as usize, size_of_val(&**slice)));
        nodes.chain(slices).map(|(start, len)| start..start + len).collect()
    }
}

struct Splitter<'a> {
    row: &'a [i64],
    /// The part around it. The ones for smaller and larger rows are next to that.
    part: usize,
    is_frequent: bool,
}

struct TreeBuilder<'a> {
    order: &'a Order,
    parts: Vec<Option<Place>>,
    nodes: Vec<Box<SplitNode>>,
    slices: Vec<Box<[u64]>>,
}

impl TreeBuilder<'_> {
    /// See [`SplitNode::children`].
    fn part(&self, number: usize) -> u64 {
        (self.parts.len() + number) as u64
    }

    fn slice(&mut self, numbers: Vec<u64>) -> *const u64 {
        self.slices.push(numbers.into());
        self.slices.last().unwrap().as_ptr()
    }

    /// Where rows go that are the same as all of these splitters up to this place.
    fn child(&mut self, splitters: &[Splitter], place: Option<Place>) -> u64 {
        match (splitters, place) {
            (_, Some(place)) if splitters.len() > 1 || splitters[0].is_frequent => self.node(splitters, place) as u64,
            ([only], _) => {
                self.parts[only.part] = place;
                self.part(only.part)
            }
            _ => unreachable!("all splitters are different"),
        }
    }

    fn node(&mut self, splitters: &[Splitter], place: Place) -> *const SplitNode {
        let (first, last) = (&splitters[0], &splitters[splitters.len() - 1]);
        let [smaller, larger] = [first.part - 1, last.part + 1].map(|part| self.part(part));
        let is_later = !matches!(place, Place::START | Place::Text { number: 0, .. }) as u64;
        let mut node =
            SplitNode { at: 0, is_text: 0, from: 0, to: 0, same: null(), smaller, larger, flip: 0, mask: 0, words: null(), count: 0, children: null(), is_later };
        // From where on rows between two of the splitters have to be compared.
        let mut between = place;
        let word_of: Box<dyn Fn(&Splitter) -> u64> = match place {
            Place::Word(word) => {
                (node.at, node.mask) = (word as u64 * 8, self.order.mask(word));
                Box::new(move |splitter| splitter.row[word] as u64 & node.mask)
            }
            Place::Text { number, depth } => {
                let KeyText { at, descending, .. } = self.order.texts[number];
                let string = move |splitter: &Splitter| Bytes { first: splitter.row[at] as u64, rest: splitter.row[at + 1] as u64 };
                // They are in order, so what these two have in common is the same in all of them.
                let ends = [string(first), string(last)];
                let [a, b] = ends.each_ref().map(|text| unsafe { text.bytes() });
                let to = a.iter().zip(b).take_while(|(a, b)| a == b).count();
                between = Place::Text { number, depth: to };
                let flip = if descending { u64::MAX } else { 0 };
                if descending {
                    std::mem::swap(&mut node.smaller, &mut node.larger);
                }
                // Short strings are part of the row.
                let same = if ends[0].has_address() { a.as_ptr() } else { unsafe { first.row.as_ptr().add(at).cast::<u8>().add(4) } };
                node = SplitNode { at: at as u64 * 8, is_text: 1, from: depth as u64, to: to as u64, same, flip, ..node };
                Box::new(move |splitter| {
                    let text = string(splitter);
                    string_word(unsafe { text.bytes() }, to) ^ flip
                })
            }
        };
        let (mut words, mut children) = (vec![], vec![self.part(first.part - 1)]);
        for same in splitters.chunk_by(|a, b| word_of(a) == word_of(b)) {
            let (word, last) = (word_of(&same[0]), &same[same.len() - 1]);
            if !words.is_empty() {
                self.parts[same[0].part - 1] = Some(between);
            }
            words.push(word);
            children.push(self.child(same, self.order.after_word(between, word)));
            children.push(self.part(last.part + 1));
        }
        node.count = words.len() as u64;
        // A row that's larger than all of them is also compared with what comes after that, which must not be its word.
        words.push(words[words.len() - 1]);
        (node.words, node.children) = (self.slice(words), self.slice(children));
        self.nodes.push(node.into());
        &raw const **self.nodes.last().unwrap()
    }
}

/// `first` is where the string of the first word starts, and whether the same ones come again.
pub fn assign_texts(words: usize, first: Option<(usize, bool)>) -> Function {
    let (mut l, (root, parts, counts)) = Loop::new(|f, state| {
        let root = pointer(f, state, offset_of!(SortState, root));
        (root, pointer(f, state, offset_of!(SortState, parts)), pointer(f, state, offset_of!(SortState, counts)))
    });
    let f = &mut l.f;
    if let Some((at, _)) = first {
        let row = ahead(f, l.row, l.left, words * 8);
        let place = f.add_bytes(row, at * 8);
        let start = f.constant::<X>(0);
        prefetch(f, place, start);
    }
    let node = f.get(root);
    let node = f.variable(node);
    let (word, child) = (f.uninitialized::<X>(), f.uninitialized::<X>());
    let (look, is_word, search, smaller, larger, found, is_known) = (f.label(), f.label(), f.label(), f.label(), f.label(), f.label(), f.label());
    let known = first.filter(|(_, repeats)| *repeats).map(|(at, _)| {
        let place = f.add_bytes(l.row, at * 8);
        let (start, (first, rest)) = (f.ldr_x(l.row, 0), f.ldp_x(place, 0));
        let row = [start, first, rest].map(|number| f.variable(number));
        let multiplier = f.constant::<X>(HASH_MULTIPLIER);
        let hash = f.eor_x(row[0], row[1]);
        let hash = f.mul_x(hash, multiplier);
        let hash = f.eor_x(hash, row[2]);
        let hash = f.mul_x(hash, multiplier);
        let number = f.lsr_x(hash, 64 - KNOWN_TEXTS.ilog2() as usize);
        let all = f.ldr_p(l.state, offset_of!(SortState, known));
        let unused = f.add_bytes(all, KNOWN_TEXTS * size_of::<KnownText>());
        let unused = f.variable(unused);
        let number = f.lsl_x(number, 1);
        let slot = f.add_p_scaled(all, number, 4);
        let slot = f.variable(slot);
        let ((a, b), (c, next)) = (f.ldp_x(slot, 0), f.ldp_x(slot, 16));
        f.set(child, next);
        let bits = [a, b, c].into_iter().zip(row).map(|(theirs, ours)| f.eor_x(theirs, ours)).collect::<Vec<_>>();
        let different = f.orr_x(bits[0], bits[1]);
        let different = f.orr_x(different, bits[2]);
        f.branch_zero(different, is_known);
        (row, slot, unused)
    });
    f.place(look);
    let place = number(f, node, offset_of!(SplitNode, at));
    let is_text = f.ldr_x(node, offset_of!(SplitNode, is_text));
    f.branch_zero(is_text, is_word);
    let string = StringVars::load(f, l.row, place);
    let to = number(f, node, offset_of!(SplitNode, to));
    let other = StringVars { start: pointer(f, node, offset_of!(SplitNode, same)), len: to };
    let at = number(f, node, offset_of!(SplitNode, from));
    // Only looks at bytes that all splitters have.
    let end = f.select_x(string.len, Cond::Below, to, string.len, to);
    let end = f.variable(end);
    let is_same = f.label();
    find_difference(f, [string.start, other.start], at, end);
    f.branch_x(at, Cond::Eq, to, is_same);
    f.branch_x(at, Cond::Eq, string.len, smaller);
    let bytes = [string, other].map(|text| f.ldrb_at(text.start, at));
    f.branch_x(bytes[0], Cond::Below, bytes[1], smaller);
    f.jump(larger);
    f.place(is_same);
    let next = string.word(f, to);
    let flip = f.ldr_x(node, offset_of!(SplitNode, flip));
    let next = f.eor_x(next, flip);
    f.set(word, next);
    f.jump(search);
    f.place(is_word);
    let place = f.add_p(l.row, place);
    let next = f.ldr_x(place, 0);
    let mask = f.ldr_x(node, offset_of!(SplitNode, mask));
    let next = f.and_x(next, mask);
    f.set(word, next);

    // The first word that isn't smaller, by halving what's left.
    f.place(search);
    let first = pointer(f, node, offset_of!(SplitNode, words));
    let base = f.get(first);
    let base = f.variable(base);
    let left = number(f, node, offset_of!(SplitNode, count));
    let (halve, last) = (f.label(), f.label());
    f.place(halve);
    f.branch_x_imm(left, Cond::BelowEq, 1, last);
    let half = f.lsr_x(left, 1);
    let after = f.add_p_scaled(base, half, 3);
    let before = f.sub_p_imm(after, 8);
    let before = f.ldr_x(before, 0);
    let next = f.select_p(before, Cond::Below, word, after, base);
    f.set(base, next);
    let fewer = f.sub_x(left, half);
    f.set(left, fewer);
    f.jump(halve);
    f.place(last);
    let other = f.ldr_x(base, 0);
    let after = f.add_p_imm(base, 8);
    let place = f.select_p(other, Cond::Below, word, after, base);
    let other = f.ldr_x(place, 0);
    let is_same = f.compare_x(other, Cond::Eq, word);
    let number = f.distance(place, first);
    let number = f.lsr_x(number, 2);
    let number = f.add_x(number, is_same);
    let children = f.ldr_p(node, offset_of!(SplitNode, children));
    let next = f.ldr_x_at(children, number);
    f.set(child, next);
    f.jump(found);

    f.place(smaller);
    let next = f.ldr_x(node, offset_of!(SplitNode, smaller));
    f.set(child, next);
    f.jump(found);
    f.place(larger);
    let next = f.ldr_x(node, offset_of!(SplitNode, larger));
    f.set(child, next);
    f.place(found);
    let zero = f.constant::<P>(0);
    let next = f.add_p(zero, child);
    f.set(node, next);
    let most = f.constant::<X>(MOST_PARTS);
    if let Some((row, slot, unused)) = known {
        // Everything so far only depended on the first word and its string.
        let is_part = f.label();
        f.branch_x(child, Cond::Below, most, is_part);
        let is_later = f.ldr_x(node, offset_of!(SplitNode, is_later));
        f.branch_zero(is_later, look);
        f.place(is_part);
        f.stp_x(row[0], row[1], slot, 0);
        f.stp_x(row[2], child, slot, 16);
        f.set(slot, unused.fixed());
        let done = f.label();
        f.branch_x(child, Cond::Below, most, done);
        f.jump(look);
        // The slot must stay as it is.
        f.place(is_known);
        f.set(slot, unused.fixed());
        let next = f.add_p(zero, child);
        f.set(node, next);
        f.branch_x(child, Cond::AboveEq, most, look);
        f.place(done);
    } else {
        f.place(is_known);
        f.branch_x(child, Cond::AboveEq, most, look);
    }
    f.strh(child.fixed(), parts, 0);
    let next = f.add_p_imm(parts, 2);
    f.set(parts, next);
    add_one(f, counts, child.fixed());
    l.next(words);
    l.finish()
}
