//! Pipelines as lists of loops, as plain data, with a slow interpreter.
//!
//! This tests whether awkward queries can be expressed this way at all. A code generator would
//! emit machine code for the same lists. See `tests/loops.rs` for the queries.

use std::{collections::HashMap, fmt, rc::Rc};

/// A value that exists during one step of a loop, with one lane per row.
pub type Val = &'static str;
pub type Name = &'static str;

/// What a pipeline does with each batch of input rows, in order.
pub enum Op {
    Loop(Loop),
    /// Runs `body` until the buffer is empty.
    Repeat { until_empty: Name, body: Vec<Op> },
    /// Claims rows of a `LIMIT` for a whole buffer at once. Cuts the buffer down to what's left,
    /// and stops the pipeline once nothing is.
    Claim { limit: Name, buffer: Name },
    /// Grows a hash table if a whole batch of new keys might not fit.
    MakeRoom { table: Name },
}

pub struct Loop {
    pub input: Input,
    pub rows_per_step: usize,
    pub steps: Vec<Step>,
}

pub enum Input {
    Batch,
    /// Consumes everything in the buffer.
    Buffer(Name),
}

pub enum Step {
    /// The number of the row within the table.
    RowNumber(Val),
    /// A column at the current row, or at the row number in `at`.
    Column { out: Val, column: Name, at: Option<Val> },
    /// A field of the input buffer.
    Field { out: Val, field: usize },
    Const { out: Val, value: Cell },
    /// Can only fail for rows that are active and, if given, set in `only`.
    Binary { out: Val, op: Bin, a: Val, b: Val, only: Option<Val> },
    Like { out: Val, value: Val, needle: Name },
    Select { out: Val, mask: Val, yes: Val, no: Val },
    /// Deactivates the rows that aren't set in the mask.
    Keep(Val),
    /// Goes to the next step if no row is active.
    SkipIfNone,
    /// Appends the active rows, without gaps.
    Append { buffer: Name, fields: Vec<Val> },
    /// Inserts into a join table. Entries with the same hash form a chain.
    Insert { table: Name, key: Val, payload: Val },
    /// The first entry of the chain for a key, or -1.
    ChainHead { out: Val, table: Name, key: Val },
    ChainEntry { key: Val, payload: Val, next: Val, table: Name, entry: Val },
    /// Counts the row in its group.
    CountGroup { table: Name, key: Val },
    Sum { into: Name, value: Val },
    Count { into: Name },
    /// Adds the active rows to the query's output.
    Output(Vec<Val>),
}

#[derive(Clone, Copy, Debug)]
pub enum Bin { Add, Mul, Div, Lt, Eq, Ne, Ge }

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Cell { Int(i64), Bool(bool), Str(Rc<str>) }

impl Cell {
    pub fn int(&self) -> i64 {
        let Cell::Int(v) = self else { panic!("{self:?} is not an integer") };
        *v
    }
    fn bool(&self) -> bool {
        let Cell::Bool(v) = self else { panic!("{self:?} is not a boolean") };
        *v
    }
    fn str(&self) -> &str {
        let Cell::Str(v) = self else { panic!("{self:?} is not a string") };
        v
    }
}

pub type Table = HashMap<Name, Vec<Cell>>;

const BATCH: usize = 64;

/// Everything that outlives a batch.
#[derive(Default)]
pub struct State {
    buffers: HashMap<Name, Vec<Vec<Cell>>>,
    pub sums: HashMap<Name, i64>,
    pub groups: HashMap<Name, HashMap<Cell, i64>>,
    /// Free slots left in each group table, to check that `MakeRoom` isn't forgotten.
    room: HashMap<Name, usize>,
    joins: HashMap<Name, JoinTable>,
    pub limits: HashMap<Name, usize>,
    pub output: Vec<Vec<Cell>>,
    pub batches: usize,
    done: bool,
}

#[derive(Default)]
struct JoinTable {
    heads: HashMap<i64, i64>,
    /// Key, payload and next entry.
    entries: Vec<(i64, i64, i64)>,
}

/// Few enough buckets that chains also contain other keys.
fn bucket(key: i64) -> i64 {
    key.rem_euclid(16)
}

impl State {
    /// Runs a pipeline over a whole table.
    pub fn run(&mut self, ops: &[Op], table: &Table) -> Result<(), String> {
        let rows = table.values().next().unwrap().len();
        self.done = false;
        for start in (0..rows).step_by(BATCH) {
            if self.done {
                break;
            }
            self.batches += 1;
            self.ops(ops, table, start..rows.min(start + BATCH))?;
            assert!(self.buffers.values().all(|b| b.is_empty()), "a buffer has rows left after its batch");
        }
        Ok(())
    }

    fn ops(&mut self, ops: &[Op], table: &Table, batch: std::ops::Range<usize>) -> Result<(), String> {
        for op in ops {
            match op {
                Op::Loop(l) => self.run_loop(l, table, batch.clone())?,
                Op::Repeat { until_empty, body } => {
                    while !self.buffers.entry(until_empty).or_default().is_empty() {
                        self.ops(body, table, batch.clone())?;
                    }
                }
                Op::Claim { limit, buffer } => {
                    let (left, buffer) = (self.limits.get_mut(limit).unwrap(), self.buffers.entry(buffer).or_default());
                    buffer.truncate(*left);
                    *left -= buffer.len();
                    self.done |= *left == 0;
                }
                Op::MakeRoom { table } => {
                    self.room.insert(table, BATCH);
                }
            }
        }
        Ok(())
    }

    fn run_loop(&mut self, l: &Loop, table: &Table, batch: std::ops::Range<usize>) -> Result<(), String> {
        let input = match l.input {
            Input::Batch => None,
            Input::Buffer(name) => Some(std::mem::take(self.buffers.entry(name).or_default())),
        };
        let rows = input.as_ref().map_or(batch.len(), Vec::len);
        for start in (0..rows).step_by(l.rows_per_step) {
            let lanes: Vec<usize> = (start..rows.min(start + l.rows_per_step)).collect();
            self.step(&l.steps, table, batch.start, input.as_deref(), &lanes)?;
        }
        Ok(())
    }

    fn step(&mut self, steps: &[Step], table: &Table, first_row: usize, input: Option<&[Vec<Cell>]>, lanes: &[usize]) -> Result<(), String> {
        let mut vals: HashMap<Val, Vec<Cell>> = HashMap::new();
        let mut active = vec![true; lanes.len()];
        let on = |active: &[bool]| (0..active.len()).filter(|&i| active[i]).collect::<Vec<_>>();
        for step in steps {
            // Lanes that aren't active hold garbage in machine code, so nothing may depend on them.
            let garbage = Cell::Int(i64::MIN);
            match step {
                Step::RowNumber(out) => {
                    assert!(input.is_none());
                    vals.insert(out, lanes.iter().map(|i| Cell::Int((first_row + i) as i64)).collect());
                }
                Step::Column { out, column, at } => {
                    let column = &table[column];
                    let cells = (0..lanes.len()).map(|i| match at {
                        None => {
                            assert!(input.is_none(), "rows from a buffer have no current row");
                            column[first_row + lanes[i]].clone()
                        }
                        Some(at) if active[i] => column[vals[at][i].int() as usize].clone(),
                        Some(_) => garbage.clone(),
                    });
                    let cells = cells.collect();
                    vals.insert(out, cells);
                }
                Step::Field { out, field } => {
                    vals.insert(out, lanes.iter().map(|&i| input.unwrap()[i][*field].clone()).collect());
                }
                Step::Const { out, value } => {
                    vals.insert(out, vec![value.clone(); lanes.len()]);
                }
                Step::Binary { out, op, a, b, only } => {
                    let mut cells = vec![garbage; lanes.len()];
                    for i in on(&active) {
                        if only.is_none_or(|m| vals[m][i].bool()) {
                            cells[i] = op.apply(&vals[a][i], &vals[b][i])?;
                        }
                    }
                    vals.insert(out, cells);
                }
                Step::Like { out, value, needle } => {
                    let mut cells = vec![garbage; lanes.len()];
                    on(&active).into_iter().for_each(|i| cells[i] = Cell::Bool(vals[value][i].str().contains(needle)));
                    vals.insert(out, cells);
                }
                Step::Select { out, mask, yes, no } => {
                    let mut cells = vec![garbage; lanes.len()];
                    on(&active).into_iter().for_each(|i| cells[i] = vals[if vals[mask][i].bool() { yes } else { no }][i].clone());
                    vals.insert(out, cells);
                }
                Step::Keep(mask) => {
                    for i in on(&active) {
                        active[i] = vals[mask][i].bool();
                    }
                }
                Step::SkipIfNone => {
                    if on(&active).is_empty() {
                        return Ok(());
                    }
                }
                Step::Append { buffer, fields } => {
                    let buffer = self.buffers.entry(buffer).or_default();
                    for i in on(&active) {
                        buffer.push(fields.iter().map(|f| vals[f][i].clone()).collect());
                    }
                    assert!(buffer.len() <= BATCH, "buffers only have room for one batch");
                }
                Step::Insert { table, key, payload } => {
                    let table = self.joins.entry(table).or_default();
                    for i in on(&active) {
                        let key = vals[key][i].int();
                        let next = table.heads.insert(bucket(key), table.entries.len() as i64).unwrap_or(-1);
                        table.entries.push((key, vals[payload][i].int(), next));
                    }
                }
                Step::ChainHead { out, table, key } => {
                    let table = &self.joins[table];
                    let mut cells = vec![garbage; lanes.len()];
                    for i in on(&active) {
                        cells[i] = Cell::Int(*table.heads.get(&bucket(vals[key][i].int())).unwrap_or(&-1));
                    }
                    vals.insert(out, cells);
                }
                Step::ChainEntry { key, payload, next, table, entry } => {
                    let table = &self.joins[table];
                    let mut cells = [(); 3].map(|_| vec![garbage.clone(); lanes.len()]);
                    for i in on(&active) {
                        let (k, p, n) = table.entries[vals[entry][i].int() as usize];
                        [cells[0][i], cells[1][i], cells[2][i]] = [k, p, n].map(Cell::Int);
                    }
                    for (name, cells) in [key, payload, next].into_iter().zip(cells) {
                        vals.insert(name, cells);
                    }
                }
                Step::CountGroup { table, key } => {
                    let room = self.room.get_mut(table).expect("MakeRoom is missing");
                    let groups = self.groups.entry(table).or_default();
                    for i in on(&active) {
                        *groups.entry(vals[key][i].clone()).or_insert_with(|| {
                            *room = room.checked_sub(1).expect("the table is full");
                            0
                        }) += 1;
                    }
                }
                Step::Sum { into, value } => {
                    *self.sums.entry(into).or_default() += on(&active).into_iter().map(|i| vals[value][i].int()).sum::<i64>();
                }
                Step::Count { into } => *self.sums.entry(into).or_default() += on(&active).len() as i64,
                Step::Output(fields) => {
                    for i in on(&active) {
                        self.output.push(fields.iter().map(|f| vals[f][i].clone()).collect());
                    }
                }
            }
        }
        Ok(())
    }
}

impl Bin {
    fn apply(self, a: &Cell, b: &Cell) -> Result<Cell, String> {
        Ok(match self {
            Bin::Add => Cell::Int(a.int() + b.int()),
            Bin::Mul => Cell::Int(a.int() * b.int()),
            Bin::Div if b.int() == 0 => return Err("division by zero".into()),
            Bin::Div => Cell::Int(a.int() / b.int()),
            Bin::Lt => Cell::Bool(a.int() < b.int()),
            Bin::Ge => Cell::Bool(a.int() >= b.int()),
            Bin::Eq => Cell::Bool(a == b),
            Bin::Ne => Cell::Bool(a != b),
        })
    }
}

// ---- Printing ----

pub struct Listing<'a>(pub &'a [Op]);

impl fmt::Display for Listing<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        print(f, self.0, 0)
    }
}

fn print(f: &mut fmt::Formatter, ops: &[Op], depth: usize) -> fmt::Result {
    let pad = "  ".repeat(depth);
    for op in ops {
        match op {
            Op::Loop(l) => {
                let input = match l.input {
                    Input::Batch => "batch".to_string(),
                    Input::Buffer(b) => format!("buffer {b}"),
                };
                writeln!(f, "{pad}loop over {input}, {} rows per step", l.rows_per_step)?;
                for step in &l.steps {
                    writeln!(f, "{pad}  {step}")?;
                }
            }
            Op::Repeat { until_empty, body } => {
                writeln!(f, "{pad}repeat until {until_empty} is empty")?;
                print(f, body, depth + 1)?;
            }
            Op::Claim { limit, buffer } => writeln!(f, "{pad}claim {limit} for {buffer}")?,
            Op::MakeRoom { table } => writeln!(f, "{pad}make room in {table}")?,
        }
    }
    Ok(())
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Step::RowNumber(out) => write!(f, "{out} = row number"),
            Step::Column { out, column, at: None } => write!(f, "{out} = column {column}"),
            Step::Column { out, column, at: Some(at) } => write!(f, "{out} = column {column} at {at}"),
            Step::Field { out, field } => write!(f, "{out} = field {field}"),
            Step::Const { out, value } => write!(f, "{out} = {value:?}"),
            Step::Binary { out, op, a, b, only } => {
                write!(f, "{out} = {op:?} {a}, {b}")?;
                only.map_or(Ok(()), |m| write!(f, " only where {m}"))
            }
            Step::Like { out, value, needle } => write!(f, "{out} = {value} contains '{needle}'"),
            Step::Select { out, mask, yes, no } => write!(f, "{out} = if {mask} then {yes} else {no}"),
            Step::Keep(mask) => write!(f, "keep {mask}"),
            Step::SkipIfNone => write!(f, "skip if none"),
            Step::Append { buffer, fields } => write!(f, "append {} to {buffer}", fields.join(", ")),
            Step::Insert { table, key, payload } => write!(f, "insert {key} -> {payload} into {table}"),
            Step::ChainHead { out, table, key } => write!(f, "{out} = first entry for {key} in {table}"),
            Step::ChainEntry { key, payload, next, table, entry } => write!(f, "{key}, {payload}, {next} = entry {entry} of {table}"),
            Step::CountGroup { table, key } => write!(f, "count {key} in {table}"),
            Step::Sum { into, value } => write!(f, "{into} += {value}"),
            Step::Count { into } => write!(f, "{into} += 1"),
            Step::Output(fields) => write!(f, "output {}", fields.join(", ")),
        }
    }
}
