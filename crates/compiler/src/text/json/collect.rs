//! What the [kernel](super::find) does if a path leads to several values, or for all keys of an object. The result is a [list](crate::lists):
//!
//! ```text
//! [{"b": 1}, {"b": 23}, 7]    $[*].b
//!        ^          ^^         finds the values, and notes where each one is and how long
//! 2 | 13 15 | 1 23             writes them behind each other, now that it's known how many there are
//! ```

use super::{Form, JsonFunction, Shape, truth::Held, condition::Filter, find::{Node, Texts}};
use crate::{
    TextWork,
    text::{WorkSize, new::NewString},
};
use backend::{Builder, Cond, Function, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// How a [list](crate::lists) starts, and what it has for each value before their bytes.
const LIST_START: usize = 4;
const LIST_ENTRY: usize = 4;

/// What it takes to note where a value is.
const NOTE: usize = 16;

/// How much can be written after the last new string.
const SLACK: usize = 64;

/// The most memory for texts with these lengths.
pub fn work_size(function: &JsonFunction, lens: impl Iterator<Item = usize>) -> WorkSize {
    // Each value takes at least two bytes with its comma or bracket. In the list, that's its entry, whether it's null, and its own bytes. If it was escaped, it also takes
    // some before that. The places of an array are the only keys that aren't in the text.
    let of_byte = if let Form::Keys(Shape::Either) = function.form { 8 } else { 6 };
    let mut size = WorkSize { strings: SLACK, ..WorkSize::default() };
    for len in lens {
        size.strings += of_byte * len + 2 * NOTE;
        size.stack = size.stack.max((len / 2 + 1) * NOTE);
    }
    size
}

/// Where the values are that were found so far.
#[derive(Clone, Copy)]
pub struct Notes {
    first: Var<P>,
    next: Var<P>,
    /// Where the latest value ends, with its quotes.
    pub end: Var<P>,
}

/// For a function that makes a list. See [`find::kernel`](super::find::kernel).
pub fn kernel(function: &JsonFunction, in_lines: bool) -> Function {
    if function.has_no_kernel() {
        return for_none();
    }
    let mut texts = Texts::new(1, in_lines);
    texts.set_result(0);
    let node = Node::new(std::slice::from_ref(function));
    if in_lines {
        texts.check_line();
    }
    if !function.has_several() || function.form == Form::Holds {
        texts.follow(&node);
        return texts.into_function();
    }
    if function.form == Form::Some {
        let (none, found) = (texts.f.label(), texts.f.label());
        texts.enough = Some(found);
        let advance = std::mem::replace(&mut texts.missing, none);
        texts.follow(&node);
        texts.missing = advance;
        for (label, is_there) in [(none, 0), (found, 1)] {
            texts.f.place(label);
            let result = [is_there, 0].map(|number| texts.f.constant::<X>(number));
            texts.write(result);
        }
        return texts.into_function();
    }
    let (notes, found) = (Notes::new(&mut texts), texts.f.label());
    texts.notes = Some(notes);
    let advance = std::mem::replace(&mut texts.missing, found);
    texts.follow(&node);
    texts.f.place(found);
    texts.missing = advance;
    let list = notes.list(&mut texts);
    texts.write(list);
    texts.into_function()
}

/// Leaves all texts to the simple version.
fn for_none() -> Function {
    let mut f = Builder::new();
    let (_, left, _, _) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    f.ret(left);
    f.finish()
}

impl Notes {
    fn new(texts: &mut Texts) -> Notes {
        let first = texts.f.ldr_p(texts.work, offset_of!(TextWork, stack));
        Notes { first: texts.f.variable(first), next: texts.f.variable(first), end: texts.f.uninitialized() }
    }

    fn add(self, f: &mut Builder, from: Val<P>, to: Val<P>) {
        let len = f.distance(to, from);
        let zero = f.constant::<P>(0);
        let from = f.distance(from, zero);
        f.stp_x(from, len, self.next, 0);
        let next = f.add_p_imm(self.next, NOTE);
        f.set(self.next, next);
    }

    /// Both numbers of the list of all values.
    fn list(self, texts: &mut Texts) -> [Val<X>; 2] {
        let (strings, f) = (texts.strings, &mut texts.f);
        let bytes = f.distance(self.next, self.first);
        let count = f.lsr_x(bytes, NOTE.ilog2() as usize);
        f.str_w(count, strings, 0);
        let new = NewString::new(f, strings);
        let entry = f.add_p_imm(strings, LIST_START);
        let entry = f.variable(entry);
        let entries = f.lsl_x(count, LIST_ENTRY.ilog2() as usize);
        let before = f.add_x_imm(entries, LIST_START);
        new.skip(f, before);
        let (note, done) = (f.variable(self.first.fixed()), f.label());
        let next = f.place_here();
        let left = f.distance(self.next, note);
        f.branch_zero(left, done);
        let (from, len) = (f.ldr_p(note, 0), f.ldr_x(note, 8));
        new.append(f, from, len);
        let end = f.distance(new.end, strings);
        f.str_w(end, entry, 0);
        for (pointer, by) in [(note, NOTE), (entry, LIST_ENTRY)] {
            let after = f.add_p_imm(pointer, by);
            f.set(pointer, after);
        }
        f.jump(next);
        f.place(done);
        new.finish(f)
    }
}

/// What happens with each part of an array or an object.
enum Each<'n, 'a> {
    Value(&'n Node<'a>),
    /// Notes the key, and skips the value.
    Key,
}

impl Texts {
    /// Makes sure that everything in the value that starts here is right, which is in the line of a file. After this, it's the same as any other text.
    fn check_line(&mut self) {
        let (start, is_simple) = (self.f.variable(self.at.fixed()), self.f.label());
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        let bit = f.constant::<X>((b'[' ^ b'{') as u64);
        let folded = f.orr_x(byte, bit);
        f.branch_x_imm(folded, Cond::Ne, b'{' as usize, is_simple);
        let end = self.end_of_nested();
        self.f.set(self.end, end);
        self.f.set(self.at, start.fixed());
        self.f.place(is_simple);
        self.in_lines = false;
    }

    /// Does everything with all values of an array or an object, if one with this shape starts here. After that, it goes on as if there was none.
    pub fn values(&mut self, shape: Shape, node: &Node) {
        self.parts(shape, Each::Value(node));
    }

    /// Both numbers of the list of keys of the object that starts here.
    pub fn list_of_keys(&mut self, shape: Shape) -> [Val<X>; 2] {
        if shape == Shape::Either {
            // The places aren't in the text.
            let byte = self.f.ldrb(self.at, 0);
            self.f.branch_x_imm(byte, Cond::Eq, b'[' as usize, self.unusual);
        }
        let (notes, found) = (Notes::new(self), self.f.label());
        self.notes = Some(notes);
        let missing = std::mem::replace(&mut self.missing, found);
        self.parts(Shape::Object, Each::Key);
        self.f.place(found);
        (self.missing, self.notes) = (missing, None);
        notes.list(self)
    }

    /// Notes the value that starts here.
    pub fn note(&mut self, form: Form) {
        let [from, to] = self.range_or_unusual(form);
        self.note_range([from, to]);
    }

    fn note_range(&mut self, [from, to]: [Var<P>; 2]) {
        self.notes.expect("the path leads to several values").add(&mut self.f, from.fixed(), to.fixed());
    }

    /// Does everything with those values of an array for which a condition is true, if one starts here. After that, it goes on as if there was none.
    pub fn matching(&mut self, filter: &Filter, node: &Node) {
        self.enter_items();
        let (before, held_before) = (self.use_checks(filter), self.held);
        let (start, held) = (self.f.uninitialized(), Held::new(&mut self.f));
        let (at, form) = (self.at, node.own_form());
        // If the values themselves are needed, they are found at the end.
        self.held = form.is_none().then_some(held);
        let at_start = |texts: &mut Texts| {
            texts.f.set(start, at.fixed());
            texts.start_checks();
            if form.is_none() {
                let nothing = texts.f.constant::<P>(0);
                texts.f.set(held.from, nothing);
            }
        };
        let at_end = |texts: &mut Texts| {
            let next = texts.f.label();
            let is_true = texts.outcome(true);
            texts.f.branch_zero(is_true, next);
            if form.is_none() {
                let nothing = texts.f.constant::<P>(0);
                let is_there = texts.f.distance(held.from, nothing);
                texts.f.branch_zero(is_there, next);
            }
            match (texts.enough, form) {
                (Some(enough), _) => texts.f.jump(enough),
                (None, None) => texts.note_range([held.from, held.to]),
                (None, Some(Form::Json)) => texts.note_range([start, at]),
                (None, Some(form)) => {
                    // This finds its end once more, but only for those that match.
                    let end = texts.f.variable(at.fixed());
                    texts.f.set(at, start.fixed());
                    texts.note(form);
                    texts.f.set(at, end.fixed());
                }
            }
            texts.f.place(next);
        };
        self.each_item(node, at_start, at_end);
        (self.checks, self.held) = (before, held_before);
    }

    fn parts(&mut self, shape: Shape, each: Each) {
        let (missing, notes) = (self.missing, self.notes.expect("the values are noted"));
        let [inside, value] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let bracket = f.ldrb(self.at, 0);
        let bracket = f.variable(bracket);
        for one in [b'[', b'{'].into_iter().filter(|one| shape.starts_with(*one)) {
            f.branch_x_imm(bracket, Cond::Eq, one as usize, inside);
        }
        f.jump(missing);
        f.place(inside);
        self.go_on(1);
        self.skip_spaces();
        let byte = self.f.ldrb(self.at, 0);
        // It's the same distance for both kinds.
        let closing = self.f.add_x_imm(bracket, (b']' - b'[') as usize);
        self.f.branch_x(byte, Cond::Eq, closing, missing);

        let next = self.f.place_here();
        if shape == Shape::Either {
            self.f.branch_x_imm(bracket, Cond::Eq, b'[' as usize, value);
        }
        if shape != Shape::Array {
            let byte = self.f.ldrb(self.at, 0);
            self.f.branch_x_imm(byte, Cond::Ne, b'"' as usize, missing);
            match each {
                Each::Key => self.note(Form::Text),
                Each::Value(_) => self.skip(),
            }
            self.f.set(self.at, notes.end.fixed());
            self.skip_spaces();
            let byte = self.f.ldrb(self.at, 0);
            self.f.branch_x_imm(byte, Cond::Ne, b':' as usize, missing);
            self.go_on(1);
            self.skip_spaces();
        }
        self.f.place(value);
        match each {
            Each::Key => self.skip(),
            Each::Value(node) if let Some((form, _)) = node.only_form() => self.note(form),
            Each::Value(node) => {
                let (start, after) = (self.f.variable(self.at.fixed()), self.f.label());
                self.skip();
                // The values in it are noted as well.
                let end = self.f.variable(notes.end.fixed());
                self.f.set(self.at, start.fixed());
                self.missing = after;
                self.follow(node);
                self.missing = missing;
                self.f.place(after);
                self.f.set(notes.end, end.fixed());
            }
        }
        self.f.set(self.at, notes.end.fixed());
        self.skip_spaces();
        let byte = self.f.ldrb(self.at, 0);
        self.f.branch_x_imm(byte, Cond::Ne, b',' as usize, missing);
        self.go_on(1);
        self.skip_spaces();
        self.f.jump(next);
    }

    /// Finds the end of the value that starts here.
    fn skip(&mut self) {
        self.range(Form::Json);
    }

    pub fn go_on(&mut self, bytes: usize) {
        let after = self.f.add_p_imm(self.at, bytes);
        self.f.set(self.at, after);
    }
}
