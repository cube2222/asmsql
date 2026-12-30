//! Generates the kernel that finds values in JSON.
//!
//! For each object on the way, it looks at 64 bytes at once. A few numbers say where the quotes and brackets are, and which of them are in
//! strings. So it only has to go through the places that matter:
//!
//! ```text
//! {"id": 5, "text": "{ \"key\" }", "tags": [{"key": 7}], "key": {"x": 1}, "other": 2}
//! ·········································^^·········^^·^··························      for `key`
//! ```
//!
//! These are brackets, and strings that are as long as the key. Brackets say how deep it is, and keys only count in the object itself.
//! For a position in an array, it's commas instead of keys.
//!
//! Several functions of the same text can share a kernel. Then each object is only searched once for all of their keys, and the results of
//! a text are next to each other in memory, in a record.
//!
//! Nothing is certain about the text. If it isn't JSON, any result is fine, but the kernel never looks further than [`TEXT_SLACK`] bytes
//! after its end. Keys that are written in an unusual way, and strings with something invalid, go to the simple version.
//!
//! The same kernel can also start right in a line of a file, where nobody has looked for the end of the value yet. Then it stops as soon as
//! it has everything, but it also notices what's wrong up to there, with the [same checks](Checker) as for whole values.
//!
//! [`TEXT_SLACK`]: super::super::TEXT_SLACK

use super::{Form, JsonFunction, MISSING, Shape, Step, truth::{Checks, Held}, collect::{self, Notes}, condition::Filter, convert, items::Output, parse::plain_kind, string::escaped};
use crate::{
    Bytes, TextWork, Type,
    lines::{
        json::{
            self,
            nested::{Checker, count, look_back_all},
            tokens::{BLOCK, Block, Reader, any, bits, is, load, without_escaped},
        },
        others_before,
    },
    text::{TextVars, address, length, text_at},
};
use backend::{B16, BitRange, Builder, Cond, D, Function, Label, Mask, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of, ops::Range, sync::{Arc, LazyLock}};

/// More than any array has values.
pub const MANY: u64 = 1 << 62;

/// The most functions that can share a kernel. Instructions can't reach more results.
pub const MOST_TOGETHER: usize = 32;

/// Some JSON in a line of a file. It starts with a value, and there can be anything after that.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InLine {
    pub start: *const u8,
    /// Where the line ends. If there's no value, that's the same as the start.
    pub end: *const u8,
}

/// See [`TextFn`](super::super::TextFn). Stops at a text that it can't do. With several functions, each result is a string with their results.
/// If the texts are `in_lines`, it gets [`InLine`] instead of texts, and also stops at those that are broken.
pub fn kernel(functions: &[JsonFunction], in_lines: bool) -> Function {
    if let [function] = functions && function.is_alone() {
        return collect::kernel(function, in_lines);
    }
    let mut texts = Texts::new(functions.len(), in_lines);
    texts.follow(&Node::new(functions));
    texts.into_function()
}

/// What to do with a value.
#[derive(Default)]
pub struct Node<'a> {
    /// What it becomes, each with the number of the function.
    forms: Vec<(Form, usize)>,
    /// What to do with the values in it.
    pub keys: Vec<(&'a str, Node<'a>)>,
    positions: Vec<(i64, Node<'a>)>,
    all: Vec<(Shape, Node<'a>)>,
    /// What to do with it, or with each value of an array, if a condition is true. The checks for that are among the rest.
    filtered: Vec<(&'a Filter, Node<'a>)>,
    /// What a condition needs to know about it, by the numbers of its [checks](super::truth).
    checks: Vec<usize>,
    /// Whether that's about values in it. Then an array stands for its own ones.
    pub unwraps: bool,
}

impl<'a> Node<'a> {
    /// For the whole text.
    pub fn new(functions: &'a [JsonFunction]) -> Node<'a> {
        let mut root = Node::default();
        for (number, JsonFunction { path, form }) in functions.iter().enumerate() {
            let mut node = &mut root;
            for step in &**path {
                node = match step {
                    Step::Key(key) => child(&mut node.keys, &**key),
                    Step::Position(position) => child(&mut node.positions, *position),
                    Step::Values(shape) => child(&mut node.all, *shape),
                    Step::Filter(filter) => {
                        let known = node.filtered.iter().position(|(other, _)| **other == **filter);
                        let at = known.unwrap_or_else(|| {
                            node.filtered.push((filter, Node::with_checks(filter)));
                            node.filtered.len() - 1
                        });
                        &mut node.filtered[at].1
                    }
                    Step::Everything => unreachable!("only the simple version does this"),
                };
            }
            node.forms.push((*form, number));
        }
        root
    }

    fn with_checks(filter: &'a Filter) -> Node<'a> {
        let mut root = Node { unwraps: true, ..Node::default() };
        for (number, (keys, _)) in filter.checks().expect("others have no kernel").all.iter().enumerate() {
            let mut node = &mut root;
            for step in keys {
                let Step::Key(key) = step else { unreachable!("there are only keys") };
                node.unwraps = true;
                node = child(&mut node.keys, &**key);
            }
            node.checks.push(number);
        }
        root
    }

    /// If that's all there is to do.
    pub fn only_form(&self) -> Option<(Form, usize)> {
        let Node { forms, keys, positions, all, filtered, checks, unwraps: _ } = self;
        if let ([form], [], [], [], [], []) = (&forms[..], &keys[..], &positions[..], &all[..], &filtered[..], &checks[..]) { Some(*form) } else { None }
    }

    /// Whether it's only about the values of some keys.
    fn has_only_keys(&self) -> bool {
        let Node { forms, keys, positions, all, filtered, checks, unwraps: _ } = self;
        !keys.is_empty() && forms.is_empty() && positions.is_empty() && all.is_empty() && filtered.is_empty() && checks.is_empty()
    }

    /// What the value itself becomes, if it's needed.
    pub fn own_form(&self) -> Option<Form> {
        // There's only a single function if a path has a condition.
        self.forms.first().map(|(form, _)| *form)
    }
}

fn child<'n, 'a, K: PartialEq>(children: &'n mut Vec<(K, Node<'a>)>, step: K) -> &'n mut Node<'a> {
    let known = children.iter().position(|(other, _)| *other == step);
    let at = known.unwrap_or_else(|| {
        children.push((step, Node::default()));
        children.len() - 1
    });
    &mut children[at].1
}

/// A kernel that goes from text to text.
pub struct Texts {
    pub f: Builder,
    input: Var<P>,
    left: Var<X>,
    out: Var<P>,
    pub work: Var<P>,
    /// Where new strings go.
    pub strings: Var<P>,
    /// How many results each text has, and where the ones of the current text go.
    count: usize,
    pub results: Var<P>,
    /// Where the result of the current value goes.
    to: Var<P>,
    /// Where it is in the text, and where that ends.
    pub at: Var<P>,
    pub end: Var<P>,
    /// For values themselves: where they can end in the current block, whether the next byte is escaped, and some other place.
    ends: Var<X>,
    is_escaped: Var<X>,
    place: Var<P>,
    /// If the path leads to several values, those that were found.
    pub notes: Option<Notes>,
    /// The object around the current value, if its quotes are known. They say where a string ends.
    pub around: Option<Level>,
    /// If each value that's found becomes a row, where that goes. And where the latest value ends, with its quotes, if something needs to know that.
    pub output: Option<Output>,
    pub after: Option<Var<P>>,
    /// The condition that all checks are about, and their results so far.
    pub checks: Option<(Arc<Checks>, Var<X>)>,
    /// If the value that a path leads to only counts if a condition is true, where that value is.
    pub held: Option<Held>,
    /// If one value is enough, where to go on after the first one.
    pub enough: Option<Label>,

    /// Goes on after the current value, also if there is none.
    pub missing: Label,
    /// The simple version has to do this text.
    pub unusual: Label,
    pub in_lines: bool,
    next: Label,
    advance: Label,
    done: Label,
}

/// What it takes to go through an object or an array. Those inside of it that have to be searched as well have one of their own.
#[derive(Clone, Copy)]
pub struct Level {
    /// The current 64 bytes.
    pub at: Var<P>,
    /// All bits are set if the last block ended in a string, and 1 if the next byte is escaped.
    in_string: Var<X>,
    is_escaped: Var<X>,
    /// How many brackets are open.
    pub depth: Var<X>,
    /// Where these are in the block. First everywhere, and then only outside of strings.
    pub opening: Var<X>,
    pub closing: Var<X>,
    quotes: Var<X>,
    /// First all commas, and then only those that could be the goal, or keys that could be.
    pub others: Var<X>,
    /// What wasn't looked at yet, and the current place.
    pub places: Var<X>,
    pub place: Var<P>,
    /// How many commas are missing, or a bit for each key that is.
    pub remaining: Var<X>,
    /// Whether there was a backslash since the start of the object, and where that is.
    pub has_escapes: Var<X>,
    pub start: Var<P>,
}

impl Level {
    pub fn new(f: &mut Builder) -> Level {
        let [in_string, is_escaped, depth, opening, closing, quotes, others, places, remaining, has_escapes]: [Var<X>; 10] = from_fn(|_| f.uninitialized());
        let [at, place, start]: [Var<P>; 3] = from_fn(|_| f.uninitialized());
        Level { at, in_string, is_escaped, depth, opening, closing, quotes, others, places, place, remaining, has_escapes, start }
    }
}

/// What to look for in an object or an array. Everything ends at the bracket that closes it.
#[derive(Clone, Copy)]
pub enum Goal<'a> {
    /// Keys with these lengths, as they are written in the text.
    Keys(&'a [usize]),
    /// Keys with a length that's only known when it runs, which is at most 60.
    Key(Var<X>),
    /// All strings. Whoever looks at them finds out which ones are keys.
    Strings,
    Comma,
    /// Only the last bracket.
    End,
}

/// The strings that could be a key with one of these lengths, given where strings start, all quotes, and all commas and closing brackets. The next
/// quote has to come right after the key, unless it's in the next block. If there's a comma or a bracket after that, it's a value.
fn keys(f: &mut Builder, starts: Val<X>, quotes: Val<X>, ends: Val<X>, goal: Goal) -> Val<X> {
    let after_values = f.lsr_x(ends, 1);
    let quotes = f.bic_x(quotes, after_values);
    let lens = match goal {
        Goal::Keys(lens) => lens,
        Goal::Key(len) => {
            let distance = f.add_x_imm(len, 1);
            let next = f.lsr_x_by(quotes, distance);
            let (last, ones) = (f.constant::<X>(BLOCK as u64), f.constant::<X>(u64::MAX));
            let known = f.sub_x(last, distance);
            let unknown = f.lsl_x_by(ones, known);
            let ends = f.orr_x(next, unknown);
            return f.and_x(starts, ends);
        }
        _ => return starts,
    };
    let ends = lens.iter().map(|len| match len + 1 {
        distance @ ..BLOCK => {
            let next = f.lsr_x(quotes, distance);
            let unknown = f.constant::<X>(u64::MAX << (BLOCK - distance));
            f.orr_x(next, unknown)
        }
        _ => f.constant::<X>(u64::MAX),
    });
    let ends: Vec<Val<X>> = ends.collect();
    let ends = ends.into_iter().reduce(|a, b| f.orr_x(a, b)).expect("there's a key");
    f.and_x(starts, ends)
}

impl Texts {
    /// Starts with the next text, at its first value.
    pub fn new(count: usize, in_lines: bool) -> Texts {
        assert!((1..=MOST_TOGETHER).contains(&count));
        let mut f = Builder::new();
        let (input, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
        let strings = f.ldr_p(work, offset_of!(TextWork, strings));
        let strings = f.variable(strings);
        let [unusual, advance, done] = from_fn(|_| f.label());
        f.branch_zero(left, done);

        let next = f.place_here();
        let (first, rest) = f.ldp_x(input, 0);
        let (first, rest) = (f.variable(first), f.variable(rest));
        let (start, end) = if in_lines {
            (address(&mut f, first), address(&mut f, rest))
        } else {
            let start = TextVars { first, rest, place: input }.start(&mut f);
            let len = length(&mut f, first);
            (start, f.add_p(start, len))
        };
        let (at, end) = (f.variable(start), f.variable(end));
        let results = if count == 1 {
            out
        } else {
            let record = f.variable(strings.fixed());
            let after = f.add_bytes(record, count * size_of::<Bytes>());
            f.set(strings, after);
            record
        };
        // If nothing is found, it stays like this.
        let (zero, nowhere) = (f.constant::<X>(0), f.constant::<X>(MISSING));
        (0..count).for_each(|number| f.stp_x(zero, nowhere, results, number * size_of::<Bytes>()));
        let (to, ends, is_escaped, place) = (f.uninitialized(), f.uninitialized(), f.uninitialized(), f.uninitialized());
        let mut texts = Texts { f, input, left, out, work, strings, count, results, to, at, end, ends, is_escaped, place, notes: None, around: None, output: None, after: None, checks: None, held: None, enough: None, missing: advance, unusual, in_lines, next, advance, done };
        if in_lines {
            let len = texts.f.distance(end, at);
            texts.f.branch_zero(len, advance);
        } else {
            texts.skip_spaces();
        }
        texts
    }

    /// For a kernel that decides itself which value comes next. `results` is where the ones of a value start, and `missing` where it goes on without any.
    pub fn within(mut f: Builder, [work, strings, results, at, end]: [Var<P>; 5], count: usize, [missing, unusual]: [Label; 2]) -> Texts {
        let (to, ends, is_escaped, place) = (f.uninitialized(), f.uninitialized(), f.uninitialized(), f.uninitialized());
        // These are only for texts that come one after the other.
        let (input, left, out) = (f.uninitialized(), f.uninitialized(), f.uninitialized());
        Texts { f, input, left, out, work, strings, count, results, to, at, end, ends, is_escaped, place, notes: None, around: None, output: None, after: None, checks: None, held: None, enough: None, missing, unusual, in_lines: false, next: missing, advance: missing, done: missing }
    }

    pub fn into_function(self) -> Function {
        let Texts { mut f, input, left, out, work, strings, count, results, .. } = self;
        f.place(self.advance);
        if count > 1 {
            // Nobody looks at its first bytes.
            let (len, zero) = (f.constant::<X>((count * size_of::<Bytes>()) as u64), f.constant::<P>(0));
            let address = f.distance(results, zero);
            f.stp_x(len, address, out, 0);
        }
        for pointer in [input, out] {
            let after = f.add_p_imm(pointer, size_of::<Bytes>());
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, self.next);
        f.str_p(strings, work, offset_of!(TextWork, strings));
        f.place(self.done);
        let nothing = f.mov_x_imm(0);
        f.ret(nothing);

        f.place(self.unusual);
        if count > 1 {
            f.set(strings, results.fixed());
        }
        f.str_p(strings, work, offset_of!(TextWork, strings));
        let left = f.get(left);
        f.ret(left);
        f.finish()
    }

    /// Writes both numbers of a result, and goes on.
    pub fn write(&mut self, [first, second]: [Val<X>; 2]) {
        self.f.stp_x(first, second, self.to, 0);
        self.f.jump(self.missing);
    }

    /// The next value is for this function.
    pub fn set_result(&mut self, number: usize) {
        let to = self.f.add_p_imm(self.results, number * size_of::<Bytes>());
        self.f.set(self.to, to);
    }

    /// Does everything with the value that starts here.
    pub fn follow(&mut self, node: &Node) {
        enum Part<'n, 'a> {
            Form(Form, usize),
            Keys,
            Position(i64, &'n Node<'a>),
            All(Shape, &'n Node<'a>),
            Filtered(&'a Filter, &'n Node<'a>),
            Check(usize),
        }
        let forms = node.forms.iter().map(|(form, number)| Part::Form(*form, *number));
        let positions = node.positions.iter().map(|(position, node)| Part::Position(*position, node));
        let all = node.all.iter().map(|(shape, node)| Part::All(*shape, node));
        let filtered = node.filtered.iter().map(|(filter, node)| Part::Filtered(filter, node));
        let checks = node.checks.iter().map(|number| Part::Check(*number));
        let parts: Vec<Part> = forms.chain(checks).chain((!node.keys.is_empty()).then_some(Part::Keys)).chain(positions).chain(all).chain(filtered).collect();
        let start = (parts.len() > 1).then(|| self.f.variable(self.at.fixed()));
        let outer = self.missing;
        for (i, part) in parts.into_iter().enumerate() {
            let after = self.f.label();
            self.missing = after;
            if let Some(start) = start.filter(|_| i > 0) {
                self.f.set(self.at, start.fixed());
            }
            match part {
                Part::Form(form, number) => {
                    self.set_result(number);
                    self.make(form);
                }
                // These have a faster way to go through objects.
                Part::All(Shape::Array, node) if let [(filter, node)] = &node.filtered[..] => self.matching(filter, node),
                Part::All(Shape::Array, node) if node.has_only_keys() => {
                    self.enter_items();
                    self.each_item(node, |_| {}, |_| {});
                }
                Part::All(shape, node) => self.values(shape, node),
                Part::Filtered(filter, node) if filter.of_items => {
                    // A value that isn't an array could match itself, but that's rare.
                    let (is_array, byte) = (self.f.label(), self.f.ldrb(self.at, 0));
                    self.f.branch_x_imm(byte, Cond::Eq, b'[' as usize, is_array);
                    self.f.jump(self.unusual);
                    self.f.place(is_array);
                    self.matching(filter, node);
                }
                Part::Filtered(filter, node) => self.holds(filter, node),
                Part::Check(number) => self.check(number),
                Part::Keys => {
                    if node.unwraps {
                        self.leave_out_arrays();
                    }
                    self.keys(&node.keys);
                }
                Part::Position(position, node) => {
                    self.enter_array(position);
                    self.skip_spaces();
                    self.follow(node);
                }
            }
            self.f.place(after);
        }
        self.missing = outer;
    }

    /// Writes what the value that starts here becomes.
    fn make(&mut self, form: Form) {
        let result = match form {
            _ if let Some(held) = self.held => {
                let [from, to] = self.range_or_unusual(form);
                self.f.set(held.from, from.fixed());
                self.f.set(held.to, to.fixed());
                self.f.jump(self.missing);
                return;
            }
            _ if self.notes.is_some() => {
                self.note(form);
                self.f.jump(self.missing);
                return;
            }
            _ if let Some(output) = self.output => return self.add_row(output, form),
            Form::Cast(ty) => return convert::convert(self, ty),
            Form::Whole => return convert::convert(self, Type::Int64),
            Form::Json | Form::Text => self.value(form),
            Form::Kind => self.kind(),
            Form::PlainKind => self.plain_kind(),
            Form::Length => self.count_values(),
            Form::Is(shape) => self.has_shape(shape),
            Form::Keys(shape) => self.list_of_keys(shape),
            Form::Some | Form::Holds => unreachable!("these are about conditions"),
        };
        self.write(result);
    }

    /// Where to go on if the text ends before the value that's needed does. That's only a problem if nobody has checked the text before.
    fn cut_off(&self) -> Label {
        if self.in_lines { self.unusual } else { self.missing }
    }

    /// Goes to the next byte that isn't a space.
    pub fn skip_spaces(&mut self) {
        let cut_off = self.cut_off();
        let f = &mut self.f;
        let visible = f.label();
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Above, b' ' as usize, visible);
        let was_rare = f.set_rare(true);
        let next = f.place_here();
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, cut_off);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::BelowEq, b' ' as usize, next);
        f.set_rare(was_rare);
        f.place(visible);
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, cut_off);
    }

    /// Goes behind the first byte of a value, if it's this bracket.
    pub fn enter(&mut self, bracket: u8) {
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, bracket as usize, self.missing);
        let inside = f.add_p_imm(self.at, 1);
        f.set(self.at, inside);
    }

    /// Does everything with the values of these keys, if an object starts here.
    fn keys(&mut self, keys: &[(&str, Node)]) {
        self.enter(b'{');
        let (done, ended, level) = (self.missing, self.f.label(), Level::new(&mut self.f));
        self.start_object(&level, keys.len());
        self.each_key(&level, keys, ended, Some(done));
        self.missing = done;
        self.f.place(ended);
        self.look_for_escaped_keys(&level, keys);
    }

    /// Before the first key of an object, of which so many are needed.
    pub fn start_object(&mut self, level: &Level, keys: usize) {
        let f = &mut self.f;
        let zero = f.mov_x_imm(0);
        f.set(level.has_escapes, zero);
        f.set(level.start, self.at.fixed());
        let all = f.constant::<X>((1 << keys) - 1);
        f.set(level.remaining, all);
    }

    /// Goes through an object, and does everything with the values of these keys. Once it has all of them, it jumps to `done`. Without that, it also goes through the rest. At the
    /// end of the object, it jumps to `ended`. Returns where to go on after changing the [places](Level::places).
    pub fn each_key(&mut self, level: &Level, keys: &[(&str, Node)], ended: Label, done: Option<Label>) -> Label {
        let several = keys.len() > 1;
        // How they are usually written.
        let written: Vec<Vec<u8>> = keys.iter().map(|(key, _)| escaped(key.as_bytes())).collect();
        let mut lens: Vec<usize> = written.iter().map(|key| key.len()).collect();
        lens.sort();
        lens.dedup();
        let next_place = self.search(level, Goal::Keys(&lens), ended);
        let (outer, around) = (self.missing, self.around);
        // In a line, nobody keeps the quotes.
        self.around = (!self.in_lines).then_some(*level);

        // Where it goes on after each value.
        let go_on = |texts: &mut Texts| match done {
            Some(done) => {
                if several {
                    texts.f.branch_not_zero(level.remaining, next_place);
                }
                texts.f.jump(done);
            }
            None => texts.f.jump(next_place),
        };
        // What several values become is only there once.
        let mut shared: Vec<(Form, Label)> = vec![];
        self.f.branch_x_imm(level.depth, Cond::Ne, 1, next_place);
        for (i, ((_, node), key)) in keys.iter().zip(&written).enumerate() {
            let other = self.f.label();
            self.compare_key(level, key, other, next_place);
            if several || done.is_none() {
                // If a key comes twice, the first one counts.
                let f = &mut self.f;
                let bit = f.ubfx_x(level.remaining, BitRange { start: i as u32, len: 1 });
                f.branch_zero(bit, next_place);
                let bit = f.constant::<X>(1 << i);
                let others = f.bic_x(level.remaining, bit);
                f.set(level.remaining, others);
            }
            if let Some((form, number)) = node.only_form() {
                self.set_result(number);
                let known = shared.iter().find(|(other, _)| *other == form).map(|(_, label)| *label);
                let make = known.unwrap_or_else(|| {
                    shared.push((form, self.f.label()));
                    shared.last().expect("it was just added").1
                });
                self.f.jump(make);
            } else {
                let after = self.f.label();
                self.missing = after;
                self.skip_spaces();
                self.follow(node);
                self.f.place(after);
                go_on(self);
            }
            self.f.place(other);
        }
        self.f.jump(next_place);
        for (form, make) in shared {
            let after = self.f.label();
            self.missing = after;
            self.f.place(make);
            self.skip_spaces();
            self.make(form);
            self.f.place(after);
            go_on(self);
        }
        (self.missing, self.around) = (outer, around);
        next_place
    }

    /// At the end of an object that doesn't have all keys, goes on if none of them can be written in another way.
    pub fn look_for_escaped_keys(&mut self, level: &Level, keys: &[(&str, Node)]) {
        let f = &mut self.f;
        f.branch_zero(level.has_escapes, self.missing);
        // The only other way to write a character is with `\u`, and `\u0` if it's ASCII. A slash can also have a backslash.
        if keys.iter().any(|(key, _)| key.contains('/')) {
            f.jump(self.unusual);
            return;
        }
        self.look_for(level, if keys.iter().all(|(key, _)| key.is_ascii()) { b"\\u0" } else { b"\\u" });
    }

    /// Goes to the simple version if these bytes are anywhere between the start of an object and the current place, and otherwise on.
    pub fn look_for(&mut self, level: &Level, bytes: &[u8]) {
        let f = &mut self.f;
        let was_rare = f.set_rare(true);
        let block = f.place_here();
        let left = f.distance(level.place, level.start);
        f.branch_x_imm(left, Cond::Le, 0, self.missing);
        let hits = bytes.iter().enumerate().map(|(i, byte)| {
            let from = f.add_p_imm(level.start, i);
            let bytes = load(f, from);
            is(f, bytes, *byte)
        });
        let hits: Vec<Block> = hits.collect();
        let hits = hits.into_iter().reduce(|a, b| from_fn(|i| f.and(a[i], b[i]))).unwrap();
        // What comes after the object doesn't matter. In a file, that's other lines.
        let (hits, inside) = (bits(f, hits), first_bits(f, left));
        let some = f.and_x(hits, inside);
        f.branch_not_zero(some, self.unusual);
        let after = f.add_p_imm(level.start, BLOCK);
        f.set(level.start, after);
        f.jump(block);
        f.set_rare(was_rare);
    }

    /// Goes to the value at this position, if an array starts here.
    fn enter_array(&mut self, position: i64) {
        self.enter(b'[');
        self.skip_spaces();
        let missing = self.missing;
        let level = Level::new(&mut self.f);
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b']' as usize, missing);
        let found = f.label();
        match position {
            0 => {}
            1.. => {
                let commas = f.constant::<X>(position as u64);
                f.set(level.remaining, commas);
                self.skip_commas(&level);
            }
            _ => {
                // It counts all values first.
                let counted = f.label();
                f.set(level.start, self.at.fixed());
                self.count_commas(&level, counted);
                let f = &mut self.f;
                f.place(counted);
                f.set(self.at, level.start.fixed());
                let many = f.constant::<X>(MANY);
                let commas = f.sub_x(many, level.remaining);
                // The last one has all commas before it.
                let back = f.constant::<X>(position.unsigned_abs() - 1);
                let before = f.sub_x(commas, back);
                f.set(level.remaining, before);
                f.branch_x_imm(before, Cond::Lt, 0, missing);
                f.branch_zero(before, found);
                self.skip_commas(&level);
            }
        }
        self.f.place(found);
    }

    /// Goes behind as many commas as are missing. There has to be at least one.
    pub fn skip_commas(&mut self, level: &Level) {
        let next_place = self.search(level, Goal::Comma, self.missing);
        let f = &mut self.f;
        f.branch_x_imm(level.depth, Cond::Ne, 1, next_place);
        let fewer = f.sub_x_imm(level.remaining, 1);
        f.set(level.remaining, fewer);
        f.branch_not_zero(fewer, next_place);
        let after = f.add_p_imm(level.place, 1);
        f.set(self.at, after);
    }

    /// Subtracts the number of all commas from [`MANY`], and jumps to `counted`.
    pub fn count_commas(&mut self, level: &Level, counted: Label) {
        let many = self.f.constant::<X>(MANY);
        self.f.set(level.remaining, many);
        let next_place = self.search(level, Goal::Comma, counted);
        let f = &mut self.f;
        f.branch_x_imm(level.depth, Cond::Ne, 1, next_place);
        let fewer = f.sub_x_imm(level.remaining, 1);
        f.set(level.remaining, fewer);
        f.jump(next_place);
    }

    /// Goes through an object or an array from behind its first bracket. At the last one, it jumps to `ended`.
    ///
    /// What comes after this gets every place that could be one of the goals. Then it has to jump to the label that this returns, unless
    /// that's enough. For [`Goal::End`], there are no such places.
    pub fn search(&mut self, level: &Level, goal: Goal, ended: Label) -> Label {
        let ([block, found, each, next_place, next_block], cut_off) = (from_fn(|_| self.f.label()), self.cut_off());
        let f = &mut self.f;
        // Blocks with backslashes, or in which something looks wrong.
        let is_unusual = f.label();
        let candidate = match goal {
            Goal::Keys(_) | Goal::Key(_) | Goal::Strings => Some((b'"', f.label())),
            Goal::Comma => Some((b',', f.label())),
            Goal::End => None,
        };
        // In a line, this finds everything in a block that may be broken, together with what looks wrong there.
        let checker = self.in_lines.then(|| {
            let reader = Reader::new(f).noting_escapes(level.has_escapes);
            (Checker::new(f, reader), f.uninitialized::<X>())
        });
        let one = f.mov_x_imm(1);
        f.set(level.depth, one);
        f.set(level.at, self.at.fixed());
        if let Some((checker, _)) = checker {
            checker.start(f);
        } else {
            let zero = f.mov_x_imm(0);
            f.set(level.in_string, zero);
            f.set(level.is_escaped, zero);
        }

        f.place(block);
        let left = f.distance(self.end, level.at);
        f.branch_x_imm(left, Cond::Le, 0, cut_off);
        match checker {
            Some((checker, wrong)) => {
                self.find_checked(level, checker, wrong, goal, false);
                self.f.branch_not_zero(wrong, is_unusual);
            }
            None => self.find_quotes(level, goal, is_unusual),
        }
        self.f.place(found);
        if checker.is_none() {
            self.find_fast(level, goal);
        }

        let f = &mut self.f;
        // As long as this block can't be the one that matters, only the number of its brackets counts.
        if matches!(goal, Goal::End) {
            let closed = count(f, level.closing.fixed());
            f.branch_x(closed, Cond::AboveEq, level.depth, each);
        } else {
            f.branch_x_imm(level.depth, Cond::Eq, 1, each);
            let closed = count(f, level.closing.fixed());
            let closed = f.add_x_imm(closed, 1);
            f.branch_x(closed, Cond::AboveEq, level.depth, each);
        }
        let (opened, closed) = (count(f, level.opening.fixed()), count(f, level.closing.fixed()));
        let deeper = f.add_x(level.depth, opened);
        let deeper = f.sub_x(deeper, closed);
        f.set(level.depth, deeper);
        f.jump(next_block);

        f.place(each);
        let brackets = f.orr_x(level.opening, level.closing);
        if matches!(goal, Goal::End) {
            f.set(level.places, brackets);
        } else {
            let all = f.orr_x(brackets, level.others);
            f.set(level.places, all);
        }
        if matches!(goal, Goal::Comma) {
            // Without any brackets, there's no need to look at each comma.
            f.branch_not_zero(brackets, next_place);
            let commas = count(f, level.others.fixed());
            f.branch_x(commas, Cond::AboveEq, level.remaining, next_place);
            let fewer = f.sub_x(level.remaining, commas);
            f.set(level.remaining, fewer);
            f.jump(next_block);
        }

        f.place(next_place);
        f.branch_zero(level.places, next_block);
        let first = f.trailing_zeros_x(level.places);
        let place = f.add_p(level.at, first);
        f.set(level.place, place);
        let others = f.sub_x_imm(level.places, 1);
        let others = f.and_x(level.places, others);
        f.set(level.places, others);
        let byte = f.ldrb(place, 0);
        if let Some((goal, found)) = candidate {
            f.branch_x_imm(byte, Cond::Eq, goal as usize, found);
        }
        // This bit is only set in the brackets that open something.
        let opens = f.ubfx_x(byte, BitRange { start: 1, len: 1 });
        let deeper = f.add_x_lsl(level.depth, opens, 1);
        let deeper = f.sub_x_imm(deeper, 1);
        f.set(level.depth, deeper);
        f.branch_not_zero(deeper, next_place);
        f.jump(ended);

        f.place(next_block);
        let after = f.add_p_imm(level.at, BLOCK);
        f.set(level.at, after);
        f.jump(block);

        let was_rare = f.set_rare(true);
        if let Some((checker, wrong)) = checker {
            self.find_checked(level, checker, wrong, goal, true);
            let f = &mut self.f;
            f.branch_zero(wrong, found);
            f.place(is_unusual);
            look_back_all(f, level.at, wrong, self.unusual);
            f.jump(found);
            checker.skip_text(f, level.at, block);
        } else {
            f.place(is_unusual);
            let bytes = load(f, level.at.fixed());
            let slashes = is(f, bytes, b'\\');
            let slashes = bits(f, slashes);
            let quotes = without_escaped(f, level.quotes.fixed(), slashes, level.is_escaped);
            f.set(level.quotes, quotes);
            let one = f.mov_x_imm(1);
            f.set(level.has_escapes, one);
            f.jump(found);
        }
        self.f.set_rare(was_rare);
        if let Some((_, found)) = candidate {
            self.f.place(found);
        }
        next_place
    }

    /// Finds the brackets, quotes and commas of a block, wherever they are. Goes to `has_slashes` if quotes could be escaped.
    fn find_quotes(&mut self, level: &Level, goal: Goal, has_slashes: Label) {
        let f = &mut self.f;
        let bytes = load(f, level.at.fixed());
        // The brackets of both kinds only differ in this bit.
        let bit = f.constant::<B16>([b'[' ^ b'{'; 16]);
        let folded = bytes.map(|bytes| f.orr(bytes, bit));
        for (from, byte, to) in [(folded, b'{', level.opening), (folded, b'}', level.closing), (bytes, b'"', level.quotes)] {
            let hits = is(f, from, byte);
            let hits = bits(f, hits);
            f.set(to, hits);
        }
        if !matches!(goal, Goal::End) {
            let hits = is(f, bytes, b',');
            let hits = bits(f, hits);
            f.set(level.others, hits);
        }
        let slashes = is(f, bytes, b'\\');
        let slashes = any(f, slashes);
        let slashes = f.orr_x(slashes, level.is_escaped);
        f.branch_not_zero(slashes, has_slashes);
    }

    /// Leaves out what's in strings, and finds what could be the goal.
    fn find_fast(&mut self, level: &Level, goal: Goal) {
        let f = &mut self.f;
        // An odd number of quotes up to here means that it's in a string.
        let ones = f.constant::<D>(u64::MAX);
        let odd = f.fmov_d_x(level.quotes);
        let odd = f.pmull_1q(odd, ones);
        let odd = f.fmov_x_d(odd.cast());
        let in_strings = f.eor_x(odd, level.in_string);
        let last = f.asr_x(in_strings, 63);
        f.set(level.in_string, last);
        let inside = self.inside(level);
        let f = &mut self.f;
        let outside = f.bic_x(inside, in_strings);
        let closing = f.get(level.closing);
        for of in [level.opening, level.closing] {
            let hits = f.and_x(of, outside);
            f.set(of, hits);
        }
        let others = match goal {
            Goal::Keys(_) | Goal::Key(_) | Goal::Strings => {
                let starts = f.and_x(level.quotes, in_strings);
                let starts = f.and_x(starts, inside);
                let ends = f.orr_x(level.others, closing);
                keys(f, starts, level.quotes.fixed(), ends, goal)
            }
            Goal::Comma => f.and_x(level.others, outside),
            Goal::End => return,
        };
        f.set(level.others, others);
    }

    /// Does all of this in a block of a line, and also finds what may be wrong with it. See [`Reader::tokens`] for `escapes`.
    fn find_checked(&mut self, level: &Level, checker: Checker, wrong: Var<X>, goal: Goal, escapes: bool) {
        let tokens = checker.tokens(&mut self.f, level.at, escapes);
        let inside = self.inside(level);
        let f = &mut self.f;
        let others = match goal {
            Goal::Keys(_) | Goal::Key(_) | Goal::Strings => Some(keys(f, tokens.strings, tokens.quotes, tokens.ends, goal)),
            Goal::Comma => Some(f.bic_x(tokens.ends, tokens.closing)),
            Goal::End => None,
        };
        let all = [(tokens.opening, level.opening), (tokens.closing, level.closing), (tokens.wrong, wrong)];
        for (hits, to) in all.into_iter().chain(others.map(|others| (others, level.others))) {
            let hits = f.and_x(hits, inside);
            f.set(to, hits);
        }
    }

    /// The bits of the block that are part of the text.
    fn inside(&mut self, level: &Level) -> Val<X> {
        let f = &mut self.f;
        let left = f.distance(self.end, level.at);
        first_bits(f, left)
    }

    /// Goes behind the colon if the string at the current place is this key. If it's another one, it jumps to `other`, and if it's not a key at
    /// all, to `next_place`.
    fn compare_key(&mut self, level: &Level, key: &[u8], other: Label, next_place: Label) {
        let f = &mut self.f;
        // Both quotes and a colon also have to be there.
        let (left, least) = (f.distance(self.end, level.place), f.constant::<X>(key.len() as u64 + 3));
        f.branch_x(left, Cond::Lt, least, other);
        let different = differs(f, level.place, &[b"\"", key, b"\""].concat());
        f.branch_not_zero(different, other);
        let after = f.add_bytes(level.place, key.len() + 2);
        f.set(self.at, after);
        self.enter_value(next_place);
    }

    /// The same for a key that's only known when it runs, given where it starts and how long it is.
    pub fn compare_with(&mut self, level: &Level, key: Var<P>, len: Var<X>, next_place: Label) {
        let f = &mut self.f;
        let (left, least) = (f.distance(self.end, level.place), f.add_x_imm(len, 3));
        f.branch_x(left, Cond::Lt, least, next_place);
        let inside = f.add_p_imm(level.place, 1);
        let inside = f.variable(inside);
        same_bytes(f, inside, key, len, next_place);
        let quote = f.add_p(inside, len);
        let quote = f.variable(quote);
        let byte = f.ldrb(quote, 0);
        f.branch_x_imm(byte, Cond::Ne, b'"' as usize, next_place);
        let after = f.add_p_imm(quote, 1);
        f.set(self.at, after);
        self.enter_value(next_place);
    }

    /// Goes behind the colon after a key, or to `next_place` if there's none.
    fn enter_value(&mut self, next_place: Label) {
        let f = &mut self.f;
        let found = f.label();
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b':' as usize, found);

        // There can be spaces in between.
        let was_rare = f.set_rare(true);
        let next = f.place_here();
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, next_place);
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b':' as usize, found);
        f.branch_x_imm(byte, Cond::Above, b' ' as usize, next_place);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        f.jump(next);
        f.set_rare(was_rare);
        f.place(found);
        let value = f.add_p_imm(self.at, 1);
        f.set(self.at, value);
    }

    /// Both numbers of the value that starts here, as text.
    pub fn value(&mut self, form: Form) -> [Val<X>; 2] {
        let [from, to] = self.range(form);
        let f = &mut self.f;
        let len = f.distance(to, from);
        text_at(f, len, from.fixed())
    }

    /// Where the value that starts here starts and ends.
    pub fn range(&mut self, form: Form) -> [Var<P>; 2] {
        let [is_string, write] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let (from, to): (Var<P>, Var<P>) = (f.variable(self.at.fixed()), f.uninitialized());
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b'"' as usize, is_string);
        self.other_value(byte, form, [from, to], write);
        self.f.place(is_string);
        self.string(form == Form::Json, [from, to]);
        self.f.place(write);
        [from, to]
    }

    /// The same for a value of a list. As text, null isn't one, and only the simple version writes lists with nulls.
    pub fn range_or_unusual(&mut self, form: Form) -> [Var<P>; 2] {
        let missing = std::mem::replace(&mut self.missing, self.unusual);
        let range = self.range(form);
        self.missing = missing;
        range
    }

    /// Does the checks that are about the value that starts here itself.
    pub fn check_here(&mut self, node: &Node) {
        if node.checks.is_empty() {
            return;
        }
        let (start, missing) = (self.f.variable(self.at.fixed()), self.missing);
        for number in &node.checks {
            let after = self.f.label();
            self.missing = after;
            self.check(*number);
            self.f.place(after);
            self.f.set(self.at, start.fixed());
        }
        self.missing = missing;
    }

    /// Does all checks of a condition, for the value that starts here and those in it.
    pub fn follow_checks(&mut self, node: &Node) {
        self.check_here(node);
        if !node.keys.is_empty() {
            self.leave_out_arrays();
            self.keys(&node.keys);
        }
    }

    /// Finds the end of a value that isn't a string, given its first byte.
    fn other_value(&mut self, byte: Val<X>, form: Form, [from, to]: [Var<P>; 2], write: Label) {
        let [is_nested, found] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let bit = f.constant::<X>((b'[' ^ b'{') as u64);
        let folded = f.orr_x(byte, bit);
        f.branch_x_imm(folded, Cond::Eq, b'{' as usize, is_nested);

        // A number or a word ends before a comma, a closing bracket or a space.
        let next = f.place_here();
        let bytes = f.ldr_q(self.at, 0).cast();
        let [bit, visible, comma, closing] = [b'[' ^ b'{', b' ' + 1, b',', b'}'].map(|byte| f.constant::<B16>([byte; 16]));
        let folded = f.orr(bytes, bit);
        let (spaces, commas, closings) = (f.cmhi_16b(visible, bytes), f.cmeq_16b(bytes, comma), f.cmeq_16b(folded, closing));
        let ends: Val<B16> = f.orr(spaces, commas);
        let ends: Val<B16> = f.orr(ends, closings);
        let ends = f.shrn_8b(ends.cast(), 4);
        let ends = f.fmov_x_d(ends);
        f.set(self.ends, ends);
        f.branch_not_zero(ends, found);
        let after = f.add_p_imm(self.at, 16);
        f.set(self.at, after);
        let left = f.distance(self.end, after);
        f.branch_x_imm(left, Cond::Gt, 0, next);
        f.place(found);
        // Without an end, this is at least the one of the text.
        let first = f.trailing_zeros_x(self.ends);
        let first = f.lsr_x(first, 2);
        let left = f.distance(self.end, self.at);
        let first = f.select_x(first, Cond::Lt, left, first, left);
        let end = f.add_p(self.at, first);
        f.set(to, end);
        self.note_end(end);
        let f = &mut self.f;
        let len = f.distance(end, from);
        f.branch_zero(len, self.missing);
        if form == Form::Text {
            let (word, null) = (f.ldur_w(from, 0), f.constant::<X>(u32::from_le_bytes(*b"null") as u64));
            f.branch_x(word, Cond::Eq, null, self.missing);
        }
        f.jump(write);

        f.place(is_nested);
        let end = self.end_of_nested();
        self.f.set(to, end);
        self.note_end(end);
        self.f.jump(write);
    }

    /// Where the array or object ends that starts here.
    pub fn end_of_nested(&mut self) -> Val<P> {
        let (level, ended) = (Level::new(&mut self.f), self.f.label());
        let inside = self.f.add_p_imm(self.at, 1);
        self.f.set(self.at, inside);
        self.search(&level, Goal::End, ended);
        self.f.place(ended);
        self.f.add_p_imm(level.place, 1)
    }

    /// If the next value comes after this one, that's where it ends.
    fn note_end(&mut self, end: Val<P>) {
        for after in [self.notes.map(|notes| notes.end), self.after].into_iter().flatten() {
            self.f.set(after, end);
        }
    }

    /// Makes a row of the value that starts here. As text, null isn't one, but it still has a row.
    pub fn add_row(&mut self, output: Output, form: Form) {
        let is_null = self.f.label();
        let missing = std::mem::replace(&mut self.missing, is_null);
        let [from, to] = self.range(form);
        let len = self.f.distance(to, from);
        let text = text_at(&mut self.f, len, from.fixed());
        output.add(&mut self.f, Some(text));
        self.f.jump(missing);
        self.f.place(is_null);
        if form == Form::Text {
            output.add_null(&mut self.f);
        }
        self.f.jump(missing);
        self.missing = missing;
    }

    /// Finds the end of a string. Without its quotes, it's what it stands for, which can be a new string.
    fn string(&mut self, has_quotes: bool, [from, to]: [Var<P>; 2]) {
        let ([ended, escaped, found, done], cut_off) = (from_fn(|_| self.f.label()), self.cut_off());
        if let Some(level) = self.around {
            self.string_in_block(&level, has_quotes, [from, to], done);
        }
        let f = &mut self.f;
        let inside = f.add_p_imm(self.at, 1);
        f.set(self.at, inside);
        if !has_quotes {
            f.set(from, inside);
        }
        let next = f.place_here();
        let bytes = load(f, self.at.fixed());
        let (quotes, slashes) = (is(f, bytes, b'"'), is(f, bytes, b'\\'));
        let ends = from_fn(|i| f.orr(quotes[i], slashes[i]));
        let ends = bits(f, ends);
        f.set(self.ends, ends);
        f.branch_not_zero(ends, ended);
        let after = f.add_p_imm(self.at, BLOCK);
        f.set(self.at, after);
        let left = f.distance(self.end, after);
        f.branch_x_imm(left, Cond::Gt, 0, next);
        f.jump(cut_off);
        f.place(ended);
        let first = f.trailing_zeros_x(self.ends);
        let end = f.add_p(self.at, first);
        let left = f.distance(self.end, end);
        f.branch_x_imm(left, Cond::Le, 0, cut_off);
        let byte = f.ldrb(end, 0);
        let after = f.add_p_imm(end, has_quotes as usize);
        f.set(to, after);
        let after = f.add_p_imm(end, 1);
        self.note_end(after);
        let f = &mut self.f;
        f.branch_x_imm(byte, Cond::Eq, b'"' as usize, done);

        // Where it really ends, starting with the block that has the first backslash.
        let zero = f.mov_x_imm(0);
        f.set(self.is_escaped, zero);
        f.place(escaped);
        let bytes = load(f, self.at.fixed());
        let (quotes, slashes) = (is(f, bytes, b'"'), is(f, bytes, b'\\'));
        let (quotes, slashes) = (bits(f, quotes), bits(f, slashes));
        let quotes = without_escaped(f, quotes, slashes, self.is_escaped);
        f.set(self.ends, quotes);
        f.branch_not_zero(quotes, found);
        let after = f.add_p_imm(self.at, BLOCK);
        f.set(self.at, after);
        let left = f.distance(self.end, after);
        f.branch_x_imm(left, Cond::Gt, 0, escaped);
        f.jump(cut_off);
        f.place(found);
        let first = f.trailing_zeros_x(self.ends);
        let end = f.add_p(self.at, first);
        let left = f.distance(self.end, end);
        f.branch_x_imm(left, Cond::Le, 0, cut_off);
        let after = f.add_p_imm(end, 1);
        self.note_end(after);
        let f = &mut self.f;
        if has_quotes {
            let after = f.add_p_imm(end, 1);
            f.set(to, after);
        } else {
            // Now it's certain that there's a last quote.
            f.set(self.place, end);
            f.set(self.at, from.fixed());
            f.set(to, self.strings.fixed());
            json::unescape_string(f, false, self.at, to, self.unusual);
            let left = f.distance(self.place, self.at);
            f.branch_not_zero(left, self.unusual);
            f.set(from, self.strings.fixed());
            f.set(self.strings, to.fixed());
        }
        f.place(done);
    }

    /// If the whole string is in the current block of the object around it, and there's no backslash in that object so far, finds its end without looking at any byte, and jumps
    /// to `done`.
    fn string_in_block(&mut self, level: &Level, has_quotes: bool, [from, to]: [Var<P>; 2], done: Label) {
        let f = &mut self.f;
        let elsewhere = f.label();
        let place = f.distance(self.at, level.at);
        f.branch_x_imm(place, Cond::AboveEq, BLOCK - 1, elsewhere);
        f.branch_not_zero(level.has_escapes, elsewhere);
        let quotes = f.lsr_x_by(level.quotes, place);
        let quotes = f.lsr_x(quotes, 1);
        let quotes = f.variable(quotes);
        f.branch_zero(quotes, elsewhere);
        let len = f.trailing_zeros_x(quotes);
        let inside = f.add_p_imm(self.at, 1);
        let end = f.add_p(inside, len);
        // If the text isn't JSON, it can end before that.
        let left = f.distance(self.end, end);
        f.branch_x_imm(left, Cond::Le, 0, elsewhere);
        if !has_quotes {
            f.set(from, inside);
        }
        let after = f.add_p_imm(end, has_quotes as usize);
        f.set(to, after);
        let after = f.add_p_imm(end, 1);
        self.note_end(after);
        self.f.jump(done);
        self.f.place(elsewhere);
    }

    /// How many values the array that starts here has, or 0 if it's something else.
    fn count_values(&mut self) -> [Val<X>; 2] {
        let [write, ended] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let zero = f.mov_x_imm(0);
        let count = f.variable(zero);
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, b'[' as usize, write);
        let inside = f.add_p_imm(self.at, 1);
        f.set(self.at, inside);
        self.skip_spaces();
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b']' as usize, write);
        let level = Level::new(f);
        self.count_commas(&level, ended);
        let f = &mut self.f;
        f.place(ended);
        let many = f.constant::<X>(MANY + 1);
        let values = f.sub_x(many, level.remaining);
        f.set(count, values);
        f.place(write);
        [f.get(count), f.mov_x_imm(0)]
    }

    /// 1 if a value with this shape starts here.
    fn has_shape(&mut self, shape: Shape) -> [Val<X>; 2] {
        let (found, f) = (self.f.label(), &mut self.f);
        let byte = f.ldrb(self.at, 0);
        for bracket in [b'[', b'{'].into_iter().filter(|bracket| shape.starts_with(*bracket)) {
            f.branch_x_imm(byte, Cond::Eq, bracket as usize, found);
        }
        f.branch_x_imm(byte, Cond::Eq, b'n' as usize, self.missing);
        // The simple version says what's wrong.
        f.jump(self.unusual);
        f.place(found);
        [f.mov_x_imm(1), f.mov_x_imm(0)]
    }

    /// The name of the kind of value that starts here, without any difference between numbers.
    fn plain_kind(&mut self) -> [Val<X>; 2] {
        let f = &mut self.f;
        let (kinds, names) = (f.constant::<P>(KIND_OF.as_ptr() as u64), f.constant::<P>(PLAIN_KINDS.as_ptr() as u64));
        let byte = f.ldrb(self.at, 0);
        let kind = f.ldrb_at(kinds, byte);
        f.branch_zero(kind, self.missing);
        let name = f.add_p_scaled(names, kind, 4);
        let (first, rest) = f.ldp_x(name, 0);
        [first, rest]
    }

    /// The name of the kind of value that starts here.
    fn kind(&mut self) -> [Val<X>; 2] {
        let write = self.f.label();
        let f = &mut self.f;
        let kinds = f.constant::<P>(KIND_OF.as_ptr() as u64);
        let byte = f.ldrb(self.at, 0);
        let kind = f.ldrb_at(kinds, byte);
        let kind = f.variable(kind);
        f.branch_zero(kind, self.missing);
        f.branch_x_imm(kind, Cond::Below, NEGATIVE as usize, write);

        // A number with a point or an exponent is a float, and so is one that doesn't fit in 64 bits, but that isn't usual.
        let is_negative = f.compare_x_imm(byte, Cond::Eq, b'-' as usize);
        let start = f.add_p(self.at, is_negative);
        let (bytes, zeros) = (f.ldr_q(start, 0), f.constant::<B16>([b'0'; 16]));
        let digits = f.sub_16b(bytes.cast(), zeros);
        let others = others_before(f, digits, self.end, start, 0);
        f.branch_zero(others, self.unusual);
        let count = f.trailing_zeros_x(others);
        let count = f.lsr_x(count, 2);
        let (after, bit) = (f.ldrb_at(start, count), f.constant::<X>(0x20));
        let small = f.orr_x(after, bit);
        let (is_point, is_exponent) = (f.compare_x_imm(after, Cond::Eq, b'.' as usize), f.compare_x_imm(small, Cond::Eq, b'e' as usize));
        let is_float = f.orr_x(is_point, is_exponent);
        let left = f.distance(self.end, start);
        let is_inside = f.compare_x(count, Cond::Below, left);
        let is_float = f.and_x(is_float, is_inside);
        let (zero, float) = (f.constant::<X>(0), f.constant::<X>(FLOAT));
        let kind_of_number = f.select_x(is_float, Cond::Ne, zero, float, kind.fixed());
        f.set(kind, kind_of_number);
        f.place(write);
        let names = f.constant::<P>(KINDS.as_ptr() as u64);
        let name = f.add_p_scaled(names, kind, 4);
        let (first, rest) = f.ldp_x(name, 0);
        [first, rest]
    }
}

/// The kinds of values, by their first byte. They are the numbers of their names in [`KINDS`].
static KIND_OF: [u8; 256] = {
    let mut table = [0; 256];
    let kinds = [(b'n', 1), (b't', 2), (b'f', 2), (b'"', 3), (b'[', 4), (b'{', 5), (b'-', NEGATIVE)];
    let mut i = 0;
    while i < kinds.len() {
        table[kinds[i].0 as usize] = kinds[i].1;
        i += 1;
    }
    let mut digit = b'0';
    while digit <= b'9' {
        table[digit as usize] = NUMBER;
        digit += 1;
    }
    table
};
const NEGATIVE: u8 = 6;
const NUMBER: u8 = 7;

/// Names of types in DuckDB. All of them are short enough to be part of the two numbers of a text.
static KINDS: LazyLock<[Bytes; 9]> = LazyLock::new(|| ["", "NULL", "BOOLEAN", "VARCHAR", "ARRAY", "OBJECT", "BIGINT", "UBIGINT", "DOUBLE"].map(|name| Bytes::new(name.as_bytes())));
const FLOAT: u64 = 8;

/// The same for [`Form::PlainKind`].
static PLAIN_KINDS: LazyLock<[Bytes; 8]> = LazyLock::new(|| [b' ', b'n', b't', b'"', b'[', b'{', b'-', b'0'].map(|first| Bytes::new(plain_kind(first).as_bytes())));

/// What the kernel for [`Form::Kind`] reads.
pub fn memory() -> Vec<Range<usize>> {
    let (kinds, names, plain) = (KIND_OF.as_ptr_range(), KINDS.as_ptr_range(), PLAIN_KINDS.as_ptr_range());
    vec![kinds.start as usize..kinds.end as usize, names.start as usize..names.end as usize, plain.start as usize..plain.end as usize]
}

/// As many bits as there are bytes left, which has to be at least one, and at most all 64 of a block.
pub fn first_bits(f: &mut Builder, left: Val<X>) -> Val<X> {
    let (all, ones) = (f.constant::<X>(BLOCK as u64), f.constant::<X>(u64::MAX));
    let others = f.sub_or_zero_x(all, left);
    f.lsr_x_by(ones, others)
}

/// Not 0 if these bytes aren't at a place. There are at least two of them.
pub fn differs(f: &mut Builder, place: Var<P>, wanted: &[u8]) -> Val<X> {
    let word = |from: usize, len: usize| wanted[from..from + len].iter().rev().fold(0, |word, byte| word << 8 | *byte as u64);
    let len = wanted.len();
    if len <= 8 {
        let bytes = f.ldur_x(place, 0);
        let same = f.constant::<X>(word(0, len));
        let different = f.eor_x(bytes, same);
        return if len == 8 { different } else { f.and_x_imm(different, Mask(BitRange { start: 0, len: 8 * len as u32 })) };
    }
    // The last ones overlap with those before.
    if len <= 16 {
        let [a, b] = [0, len - 8].map(|from| {
            let (bytes, same) = (f.ldur_x(place, from), f.constant::<X>(word(from, 8)));
            f.eor_x(bytes, same)
        });
        return f.orr_x(a, b);
    }
    let mut all: Option<Val<B16>> = None;
    for from in (0..len - 16).step_by(16).chain([len - 16]) {
        let at = f.add_bytes(place, from);
        let (bytes, same) = (f.ldr_q(at, 0), f.constant::<B16>(from_fn(|i| wanted[from + i])));
        let bits = f.eor(bytes.cast(), same);
        all = Some(all.map_or(bits, |all| f.orr(all, bits)));
    }
    any_bits(f, all.expect("it isn't empty"))
}

/// Jumps to `other` if so many bytes at these places aren't the same.
pub fn same_bytes(f: &mut Builder, a: Var<P>, b: Var<P>, len: Var<X>, other: Label) {
    let ([a, b], left, same) = ([a, b].map(|place| f.variable(place.fixed())), f.variable(len.fixed()), f.label());
    let next = f.place_here();
    let [x, y] = [a, b].map(|place| f.ldr_q(place, 0));
    let different = f.eor(x.cast::<B16>(), y.cast());
    let different = f.cmtst_16b(different, different);
    let some = any_nibbles(f, different, left.fixed());
    f.branch_not_zero(some, other);
    f.branch_x_imm(left, Cond::BelowEq, 16, same);
    for place in [a, b] {
        let after = f.add_p_imm(place, 16);
        f.set(place, after);
    }
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.jump(next);
    f.place(same);
}

/// Not 0 if there's a hit in the first bytes, of which there are so many. All 16 count if there are more.
pub fn any_nibbles(f: &mut Builder, hits: Val<B16>, left: Val<X>) -> Val<X> {
    let hits = f.nibbles_16b(hits);
    let hits = f.fmov_x_d(hits);
    let (bits, ones, zero, most) = (f.lsl_x(left, 2), f.constant::<X>(u64::MAX), f.constant::<X>(0), f.constant::<X>(16));
    let after = f.lsl_x_by(ones, bits);
    let after = f.select_x(left, Cond::AboveEq, most, zero, after);
    f.bic_x(hits, after)
}

pub fn any_bits(f: &mut Builder, bytes: Val<B16>) -> Val<X> {
    let (low, high) = (f.fmov_x_d(bytes.cast()), f.umov_x_high(bytes.cast()));
    f.orr_x(low, high)
}

