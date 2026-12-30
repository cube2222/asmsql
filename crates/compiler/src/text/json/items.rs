//! Makes a row of each value in the arrays of some texts, together with everything that's needed of it. So nothing is looked at twice:
//!
//! ```text
//! row 0: [{"sku": "a", "n": 1}, {"sku": "b", "n": 2}]    row 1: [{"n": 3}]
//!
//! rows 0 0 1, and for `sku` and `n`: a 1 | b 2 | - 3
//! ```
//!
//! For objects, it stays in the same 64 bytes from one to the next, see [`find`](super::find): a few numbers say where all brackets, quotes and keys are, and those of the
//! next object are among them. As for [lists](crate::unnest), it stops when there are as many rows as wanted, and goes on from there the next time.
//!
//! Values that are written in an unusual way are left to the [simple version](ItemsState::do_unusual), one by one.

use super::{Form, Found, JsonFunction, MISSING, Shape, Step, find::{Level, Node, Texts}, parse::{first_value, value_at}};
use crate::{
    Expr, ExprKind, Text, TextFunction, TextWork,
    text::{TextVars, length, parse, text_at},
};
use backend::{Builder, Cond, Function, Label, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of, ops::Range, sync::Arc};

/// What the rows are.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JsonItems {
    /// One for each value of the array. There's a record for each of them with these functions of it, whose paths have to start with a key. And if something needs them, the
    /// values themselves.
    All { functions: Arc<[JsonFunction]>, with_items: bool },
    /// One for each value that these keys lead to from a value of the array, as JSON or as text. All others have no row.
    Found { keys: Arc<[Step]>, form: Form },
}

/// An array in JSON that a list is made from.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonArray {
    pub json: Expr,
    /// What the values of the list are: those that these keys lead to from the values of the array, in this form.
    pub keys: Arc<[Step]>,
    pub form: Form,
    /// Whether it's an error if it isn't an array. If not, the list is empty or null.
    pub fails: bool,
}

impl JsonArray {
    /// `None` if the list is made in any other way.
    pub fn of(list: &Expr) -> Option<JsonArray> {
        // What has to be true for the list, or false.
        let (is_there, is_not, values) = match &list.kind {
            ExprKind::Case { condition, then, otherwise } if otherwise.kind == ExprKind::Null && list.as_json().is_none() => (Some(&**condition), None, &**then),
            ExprKind::Case { condition, then, otherwise } if then.kind == ExprKind::Null => (None, Some(&**condition), &**otherwise),
            _ => (None, None, list),
        };
        let (function, json) = match (&values.kind, values.as_json()) {
            (_, Some(found)) => found,
            (ExprKind::OfText { function: TextFunction::Json(function), value }, _) => (function, &**value),
            _ => return None,
        };
        let start = function.path.iter().position(|step| *step == Step::Values(Shape::Array))?;
        let (path, keys) = (&function.path[..start], &function.path[start + 1..]);
        // Before that, it has to lead to a single value.
        if path.iter().any(Step::is_several) || !matches!(function.form, Form::Json | Form::Text) || !keys.iter().all(|step| matches!(step, Step::Key(_))) {
            return None;
        }
        let is_array = JsonFunction { path: path.into(), form: Form::Is(Shape::Array) };
        // A null has no values anyway.
        let fails = match (is_there, is_not) {
            (None, None) => false,
            (None, Some(is_null)) if *is_null == json.clone().is_null() => false,
            (Some(is_present), None) if *is_present == json.clone().is_present() => false,
            (Some(condition), None) if *condition == Expr::json(is_array.clone(), json.clone()) => true,
            (Some(condition), None) if *condition == Expr::json_or_null(is_array, json.clone()) => false,
            _ => return None,
        };
        let json = if path.is_empty() { json.clone() } else { Expr::json(JsonFunction { path: path.into(), form: Form::Json }, json.clone()) };
        Some(JsonArray { json, keys: keys.into(), form: function.form, fails })
    }
}

/// Where the kernel is, and what it writes. All of these have room for as many rows as wanted.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ItemsState {
    /// The JSON of each row. It must be possible to read [`TEXT_SLACK`](crate::TEXT_SLACK) bytes after the last one.
    pub texts: *const Text,
    pub rows: usize,
    /// The next row, and where the next value of its array starts. That's null if nobody has looked at it yet.
    pub row: usize,
    pub at: *const u8,
    /// How many rows there's room for.
    pub most: usize,
    /// The row that each value is from.
    pub parents: *mut u32,
    /// The values, or those that were found. If one is null, but should be text, it's [`MISSING`], and `has_nulls` isn't 0.
    pub items: *mut Text,
    /// For each value, the results of all functions.
    pub records: *mut Text,
    pub has_nulls: u64,
    /// Where new strings go.
    pub work: TextWork,
}

/// Returns how many rows it wrote. If there's room for more, it's either done, or the next value is unusual.
pub type ItemsFn = unsafe extern "C" fn(*mut ItemsState) -> usize;

/// In a kernel, where the next row goes.
#[derive(Clone, Copy)]
pub struct Output {
    row: Var<X>,
    room: Var<X>,
    parents: Var<P>,
    items: Var<P>,
    has_nulls: Var<X>,
}

impl Output {
    /// Adds a row, with the value itself if it's needed. The caller has made sure that there's room.
    pub fn add(self, f: &mut Builder, item: Option<[Val<X>; 2]>) {
        f.str_w(self.row, self.parents, 0);
        let after = f.add_p_imm(self.parents, 4);
        f.set(self.parents, after);
        if let Some([first, rest]) = item {
            f.stp_x(first, rest, self.items, 0);
            let after = f.add_p_imm(self.items, size_of::<Text>());
            f.set(self.items, after);
        }
        let fewer = f.sub_x_imm(self.room, 1);
        f.set(self.room, fewer);
    }

    /// The same for null.
    pub fn add_null(self, f: &mut Builder) {
        let one = f.mov_x_imm(1);
        f.set(self.has_nulls, one);
        let nothing = [f.constant::<X>(0), f.constant::<X>(MISSING)];
        self.add(f, Some(nothing));
    }
}

impl JsonItems {
    /// How many functions there can be at once.
    pub const MOST: usize = super::MOST_TOGETHER;

    fn functions(&self) -> &[JsonFunction] {
        if let JsonItems::All { functions, .. } = self { functions } else { &[] }
    }

    /// How many bytes new strings can take, for `most` values from texts that have so many bytes together.
    pub fn strings(&self, len: usize, most: usize) -> usize {
        let of_function = |form: Form| match form {
            // If something can't be converted, the message is longer than most values.
            Form::Cast(_) | Form::Is(_) => 3 * len.min(most * parse::MOST_SHOWN) + most * parse::AROUND,
            _ => len + most * super::LONGEST_NAME,
        };
        self.functions().iter().map(|function| of_function(function.form)).sum::<usize>().max(len) + super::SLACK
    }

    /// The memory that the kernel reads apart from its state and everything that this refers to.
    pub fn memory(&self) -> Vec<Range<usize>> {
        self.functions().iter().flat_map(JsonFunction::memory).chain(JsonFunction { path: [].into(), form: Form::Text }.memory()).collect()
    }
}

pub fn kernel(items: &JsonItems) -> Function {
    let mut f = Builder::new();
    let state = f.parameter::<P>();
    let load_p = |f: &mut Builder, offset: usize| {
        let pointer = f.ldr_p(state, offset);
        f.variable(pointer)
    };
    let load_x = |f: &mut Builder, offset: usize| {
        let number = f.ldr_x(state, offset);
        f.variable(number)
    };
    let (texts, rows) = (load_p(&mut f, offset_of!(ItemsState, texts)), load_x(&mut f, offset_of!(ItemsState, rows)));
    let output = Output {
        row: load_x(&mut f, offset_of!(ItemsState, row)),
        room: load_x(&mut f, offset_of!(ItemsState, most)),
        parents: load_p(&mut f, offset_of!(ItemsState, parents)),
        items: load_p(&mut f, offset_of!(ItemsState, items)),
        has_nulls: load_x(&mut f, offset_of!(ItemsState, has_nulls)),
    };
    let (records, resume) = (load_p(&mut f, offset_of!(ItemsState, records)), load_p(&mut f, offset_of!(ItemsState, at)));
    let work = f.add_p_imm(state, offset_of!(ItemsState, work));
    let work = f.variable(work);
    let strings = f.ldr_p(work, offset_of!(TextWork, strings));
    let strings = f.variable(strings);
    let [at, end, start, strings_before]: [Var<P>; 4] = from_fn(|_| f.uninitialized());
    let [next_row, row_done, is_unusual, resumed, first, item, stop, done] = from_fn(|_| f.label());

    f.place(next_row);
    f.branch_x(output.row, Cond::AboveEq, rows, done);
    let place = f.add_p_scaled(texts, output.row, size_of::<Text>().ilog2() as usize);
    let place = f.variable(place);
    let (first_number, rest) = f.ldp_x(place, 0);
    let (first_number, rest) = (f.variable(first_number), f.variable(rest));
    let from = TextVars { first: first_number, rest, place }.start(&mut f);
    let len = length(&mut f, first_number);
    f.set(at, from);
    let to = f.add_p(from, len);
    f.set(end, to);
    let zero = f.constant::<P>(0);
    let known = f.distance(resume, zero);
    f.branch_not_zero(known, resumed);

    let mut code = Code { count: items.functions().len(), output, start, strings_before, texts: Texts::within(f, [work, strings, records, at, end], items.functions().len(), [row_done, is_unusual]) };
    // Without anything in it, it stands for a null.
    code.set_start(None);
    let left = code.texts.f.distance(end, at);
    code.texts.f.branch_zero(left, row_done);
    code.texts.skip_spaces();
    code.texts.missing = is_unusual;
    code.texts.enter(b'[');
    code.texts.missing = row_done;
    code.texts.skip_spaces();
    let byte = code.texts.f.ldrb(at, 0);
    code.texts.f.branch_x_imm(byte, Cond::Eq, b']' as usize, row_done);
    code.texts.f.jump(first);

    let f = &mut code.texts.f;
    f.place(resumed);
    f.set(at, resume.fixed());
    let zero = f.constant::<P>(0);
    f.set(resume, zero);
    f.place(first);
    f.place(item);
    code.set_start(Some(at));
    code.texts.f.branch_zero(output.room, stop);
    match items {
        JsonItems::All { functions, with_items } => code.all(&Node::new(functions), *with_items, item, stop),
        JsonItems::Found { keys, form } => code.found(&Node::new(&[JsonFunction { path: keys.clone(), form: *form }]), item, stop),
    }

    let Code { texts: Texts { mut f, .. }, .. } = code;
    f.place(row_done);
    let after = f.add_x_imm(output.row, 1);
    f.set(output.row, after);
    f.jump(next_row);

    f.place(done);
    let zero = f.constant::<P>(0);
    f.set(start, zero);
    f.set(strings_before, strings.fixed());
    f.place(is_unusual);
    f.place(stop);
    f.str_p(start, state, offset_of!(ItemsState, at));
    f.str_x(output.row, state, offset_of!(ItemsState, row));
    f.str_x(output.has_nulls, state, offset_of!(ItemsState, has_nulls));
    // The simple version does everything about an unusual value again.
    f.str_p(strings_before, work, offset_of!(TextWork, strings));
    let most = f.ldr_x(state, offset_of!(ItemsState, most));
    let written = f.sub_x(most, output.room);
    f.ret(written);
    f.finish()
}

struct Code {
    texts: Texts,
    output: Output,
    /// Where the current value starts, or null if it isn't one of an array. And where new strings went before it.
    start: Var<P>,
    strings_before: Var<P>,
    /// How many functions there are.
    count: usize,
}

impl Code {
    fn set_start(&mut self, at: Option<Var<P>>) {
        let f = &mut self.texts.f;
        let start = at.map_or_else(|| f.constant::<P>(0), Var::fixed);
        f.set(self.start, start);
        f.set(self.strings_before, self.texts.strings.fixed());
    }

    /// Without any results so far.
    fn start_record(&mut self) {
        let f = &mut self.texts.f;
        let (zero, nowhere) = (f.constant::<X>(0), f.constant::<X>(MISSING));
        (0..self.count).for_each(|number| f.stp_x(zero, nowhere, self.texts.results, number * size_of::<Text>()));
    }

    /// Adds the row of a value of the array, which ends here.
    fn add(&mut self, with_item: bool) {
        let f = &mut self.texts.f;
        let item = with_item.then(|| {
            let len = f.distance(self.texts.at, self.start);
            text_at(f, len, self.start.fixed())
        });
        self.output.add(f, item);
        if self.count > 0 {
            let after = f.add_bytes(self.texts.results, self.count * size_of::<Text>());
            f.set(self.texts.results, after);
        }
    }

    /// Goes from the end of a value to the start of the next one, or to the next row.
    fn to_next(&mut self) {
        let row_done = self.texts.missing;
        self.texts.skip_spaces();
        let byte = self.texts.f.ldrb(self.texts.at, 0);
        self.texts.f.branch_x_imm(byte, Cond::Ne, b',' as usize, row_done);
        self.texts.go_on(1);
        self.texts.skip_spaces();
    }

    /// Everything from the start of a value on, for [`JsonItems::All`]. Goes on at `item` with the next value, unless there's a faster way, or at `stop` if there's no room.
    fn all(&mut self, node: &Node, with_items: bool, item: Label, stop: Label) {
        let other = self.texts.f.label();
        self.start_record();
        if !node.keys.is_empty() {
            let [ended, is_complete] = from_fn(|_| self.texts.f.label());
            let byte = self.texts.f.ldrb(self.texts.at, 0);
            self.texts.f.branch_x_imm(byte, Cond::Ne, b'{' as usize, other);
            self.texts.go_on(1);
            let level = Level::new(&mut self.texts.f);
            self.texts.start_object(&level, node.keys.len());
            let next_place = self.texts.each_key(&level, &node.keys, ended, None);

            self.end_object(&level, node, ended, is_complete);
            self.add(with_items);
            self.to_next();
            self.next_object(&level, node.keys.len(), next_place, item, stop);
        }
        self.texts.f.place(other);
        self.skip_other();
        self.add(with_items);
        self.to_next();
        self.texts.f.jump(item);
    }

    /// If another object starts here, and still in the current block, everything about it is known already. For all others, this goes to `item`.
    fn next_object(&mut self, level: &Level, keys: usize, next_place: Label, item: Label, stop: Label) {
        self.set_start(Some(self.texts.at));
        self.texts.f.branch_zero(self.output.room, stop);
        let f = &mut self.texts.f;
        let byte = f.ldrb(self.texts.at, 0);
        f.branch_x_imm(byte, Cond::Ne, b'{' as usize, item);
        let place = f.distance(self.texts.at, level.at);
        f.branch_x_imm(place, Cond::AboveEq, 64, item);
        // Behind the bracket. The places before it are done.
        let before = f.constant::<X>(u64::MAX - 1);
        let after = f.lsl_x_by(before, place);
        let places = f.orr_x(level.opening, level.closing);
        let places = f.orr_x(places, level.others);
        let places = f.and_x(places, after);
        f.set(level.places, places);
        let (one, all) = (f.mov_x_imm(1), f.constant::<X>((1 << keys) - 1));
        f.set(level.depth, one);
        f.set(level.remaining, all);
        f.set(level.start, self.texts.at.fixed());
        self.start_record();
        self.texts.f.jump(next_place);
    }

    /// The same for [`JsonItems::Found`].
    fn found(&mut self, node: &Node, item: Label, stop: Label) {
        if let Some((form, _)) = node.only_form() {
            // The rows are the values themselves.
            let (after, next) = (self.texts.f.uninitialized(), self.texts.f.label());
            let row_done = std::mem::replace(&mut self.texts.missing, next);
            (self.texts.output, self.texts.after) = (Some(self.output), Some(after));
            // If the text is broken, and the value never ends, nothing comes after it.
            self.texts.f.set(after, self.texts.end.fixed());
            self.texts.add_row(self.output, form);
            (self.texts.output, self.texts.after, self.texts.missing) = (None, None, row_done);
            self.texts.f.place(next);
            self.texts.f.set(self.texts.at, after.fixed());
            self.to_next();
            return self.texts.f.jump(item);
        }
        let [other, ended, is_complete] = from_fn(|_| self.texts.f.label());
        let byte = self.texts.f.ldrb(self.texts.at, 0);
        self.texts.f.branch_x_imm(byte, Cond::Ne, b'{' as usize, other);
        self.texts.go_on(1);
        let level = Level::new(&mut self.texts.f);
        self.texts.start_object(&level, node.keys.len());
        self.texts.output = Some(self.output);
        let next_place = self.texts.each_key(&level, &node.keys, ended, None);
        self.texts.output = None;
        self.end_object(&level, node, ended, is_complete);
        self.to_next();
        self.next_object(&level, node.keys.len(), next_place, item, stop);
        self.texts.f.place(other);
        self.skip_other();
        self.to_next();
        self.texts.f.jump(item);
    }

    /// Goes behind an object that ends here. If it doesn't have all keys, they may be written in another way.
    fn end_object(&mut self, level: &Level, node: &Node, ended: Label, is_complete: Label) {
        let f = &mut self.texts.f;
        f.place(ended);
        let after = f.add_p_imm(level.place, 1);
        f.set(self.texts.at, after);
        f.branch_zero(level.remaining, is_complete);
        let row_done = std::mem::replace(&mut self.texts.missing, is_complete);
        self.texts.look_for_escaped_keys(level, &node.keys);
        self.texts.missing = row_done;
        self.texts.f.place(is_complete);
    }

    /// Goes behind a value that isn't an object.
    fn skip_other(&mut self) {
        let [_, end] = self.texts.range(Form::Json);
        self.texts.f.set(self.texts.at, end.fixed());
    }
}

/// Fills as many rows as there's room for, or fewer if these were the last ones. Returns how many there are. If it `fails`, something that isn't an array is an
/// [error](super::super::error_at), and otherwise, it has no values.
///
/// # Safety
/// The kernel has to be the one of these items, and everything that the state refers to has to be there.
pub unsafe fn run(items: &JsonItems, fails: bool, kernel: ItemsFn, state: &mut ItemsState) -> Result<usize, Vec<u8>> {
    let ItemsState { most, parents, items: values, records, .. } = *state;
    let count = items.functions().len();
    let mut written = 0;
    loop {
        // Without any functions, there are no records, and without any items, no items.
        (state.most, state.parents, state.items, state.records) = (most - written, parents.wrapping_add(written), values.wrapping_add(written), records.wrapping_add(written * count));
        written += unsafe { kernel(state) };
        if written == most || state.row == state.rows {
            (state.most, state.parents, state.items, state.records) = (most, parents, values, records);
            return Ok(written);
        }
        (state.parents, state.items, state.records) = (parents.wrapping_add(written), values.wrapping_add(written), records.wrapping_add(written * count));
        written += unsafe { do_unusual(items, fails, state)? } as usize;
    }
}

/// Does the next value, or the next row if nothing of it was done yet. Returns whether that's a row.
unsafe fn do_unusual(items: &JsonItems, fails: bool, state: &mut ItemsState) -> Result<bool, Vec<u8>> {
    let text = unsafe { (*state.texts.add(state.row)).bytes() };
    if state.at.is_null() {
        state.row += 1;
        // A null has no values.
        return if fails && let Found::Wrong(error) = (JsonFunction { path: [].into(), form: Form::Is(Shape::Array) }).apply(text) { Err(error) } else { Ok(false) };
    }
    let start = state.at.addr() - text.as_ptr().addr();
    let row = state.row as u32;
    let (mut next, mut has_row) = (None, false);
    if let Some((value, rest)) = text.get(start..).and_then(first_value) {
        next = rest.trim_ascii_start().strip_prefix(b",").map(<[u8]>::trim_ascii_start).filter(|next| !next.is_empty());
        let item = match items {
            JsonItems::All { functions, with_items } => {
                for (number, function) in functions.iter().enumerate() {
                    function.find_unusual(&Text::new(value), unsafe { state.records.add(number) }, &mut state.work);
                }
                has_row = true;
                with_items.then(|| Text::new(value))
            }
            JsonItems::Found { keys, form } => value_at(value, keys).map(|found| {
                has_row = true;
                state.has_nulls |= (*form == Form::Text && found == b"null") as u64;
                let mut result = Text::default();
                (JsonFunction { path: [].into(), form: *form }).find_unusual(&Text::new(found), &mut result, &mut state.work);
                result
            }),
        };
        if let Some(item) = item {
            unsafe { state.items.write(item) };
        }
        if has_row {
            unsafe { state.parents.write(row) };
        }
    }
    match next {
        Some(next) => state.at = next.as_ptr(),
        None => (state.row, state.at) = (state.row + 1, std::ptr::null()),
    }
    Ok(has_row)
}
