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

use super::{Form, Found, JsonFunction, MISSING, Shape, Step, find::{Node, Texts}, parse::{first_value, value_at}};
use crate::{
    Bytes, Expr, ExprKind, TextFunction, TextWork,
    text::{TextVars, length, parse, text_at},
};
use backend::{Builder, Cond, Function, P, Val, Var, X};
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
    pub texts: *const Bytes,
    pub rows: usize,
    /// The next row, and where the next value of its array starts. That's null if nobody has looked at it yet.
    pub row: usize,
    pub at: *const u8,
    /// How many rows there's room for.
    pub most: usize,
    /// The row that each value is from.
    pub parents: *mut u32,
    /// The values, or those that were found. If one is null, but should be text, it's [`MISSING`], and `has_nulls` isn't 0.
    pub items: *mut Bytes,
    /// For each value, the results of all functions.
    pub records: *mut Bytes,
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
            let after = f.add_p_imm(self.items, size_of::<Bytes>());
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
    let [next_row, row_done, resumed, first, stop, done] = from_fn(|_| f.label());

    f.place(next_row);
    f.branch_x(output.row, Cond::AboveEq, rows, done);
    let place = f.add_p_scaled(texts, output.row, size_of::<Bytes>().ilog2() as usize);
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

    let mut walk = Texts::within(f, [work, strings, records, at, end], items.functions().len(), [row_done, stop]);
    let f = &mut walk.f;
    // If it's unusual before the first value, nobody has looked at this row yet.
    let zero = f.constant::<P>(0);
    f.set(start, zero);
    f.set(strings_before, strings.fixed());
    // Without anything in it, it stands for a null.
    let left = f.distance(end, at);
    f.branch_zero(left, row_done);
    walk.skip_spaces();
    walk.missing = stop;
    walk.enter(b'[');
    walk.missing = row_done;
    walk.skip_spaces();
    let f = &mut walk.f;
    let byte = f.ldrb(at, 0);
    f.branch_x_imm(byte, Cond::Eq, b']' as usize, row_done);
    f.jump(first);

    f.place(resumed);
    f.set(at, resume.fixed());
    let zero = f.constant::<P>(0);
    f.set(resume, zero);
    f.place(first);
    let (count, start_value) = (items.functions().len(), |texts: &mut Texts| {
        texts.f.set(start, at.fixed());
        texts.f.set(strings_before, strings.fixed());
        texts.f.branch_zero(output.room, stop);
    });
    match items {
        JsonItems::All { functions, with_items } => {
            let at_start = |texts: &mut Texts| {
                start_value(texts);
                // Without any results so far.
                let (zero, nowhere) = (texts.f.constant::<X>(0), texts.f.constant::<X>(MISSING));
                (0..count).for_each(|number| texts.f.stp_x(zero, nowhere, records, number * size_of::<Bytes>()));
            };
            let at_end = |texts: &mut Texts| {
                let f = &mut texts.f;
                let item = with_items.then(|| {
                    let len = f.distance(at, start);
                    text_at(f, len, start.fixed())
                });
                output.add(f, item);
                if count > 0 {
                    let after = f.add_bytes(records, count * size_of::<Bytes>());
                    f.set(records, after);
                }
            };
            walk.each_item(&Node::new(functions), at_start, at_end);
        }
        // The rows are the values themselves.
        JsonItems::Found { keys, form } if keys.is_empty() => {
            let (next, after) = (walk.f.place_here(), walk.f.uninitialized());
            start_value(&mut walk);
            let added = walk.f.label();
            // If the text is broken, and the value never ends, nothing comes after it.
            walk.f.set(after, end.fixed());
            (walk.missing, walk.after) = (added, Some(after));
            walk.add_row(output, *form);
            walk.missing = row_done;
            walk.f.place(added);
            walk.f.set(at, after.fixed());
            walk.to_next();
            walk.f.jump(next);
        }
        JsonItems::Found { keys, form } => {
            walk.output = Some(output);
            walk.each_item(&Node::new(&[JsonFunction { path: keys.clone(), form: *form }]), start_value, |_| {});
        }
    }

    let mut f = walk.f;
    f.place(row_done);
    let after = f.add_x_imm(output.row, 1);
    f.set(output.row, after);
    f.jump(next_row);

    f.place(done);
    let zero = f.constant::<P>(0);
    f.set(start, zero);
    f.set(strings_before, strings.fixed());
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
                    function.find_unusual(&Bytes::new(value), unsafe { state.records.add(number) }, &mut state.work);
                }
                has_row = true;
                with_items.then(|| Bytes::new(value))
            }
            JsonItems::Found { keys, form } => value_at(value, keys).map(|found| {
                has_row = true;
                state.has_nulls |= (*form == Form::Text && found == b"null") as u64;
                let mut result = Bytes::default();
                (JsonFunction { path: [].into(), form: *form }).find_unusual(&Bytes::new(found), &mut result, &mut state.work);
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
