//! What is kept for each group while going through its rows.

use super::{Query, Table};
use crate::{Aggregate, Error, Expr, Field, FieldType, Layout, Result};

/// A number that is kept for each group. Two parts of a group are merged by adding up all of them.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Rows,
    /// How many values aren't null.
    Values(Expr),
    Sum(Expr),
    /// The sum of the low and the high halves of the values, for a sum that might not fit in 64 bits.
    /// They are always next to each other.
    Low(Expr),
    High(Expr),
}

/// What is kept for each group, and where it is in memory.
pub struct Stored {
    pub layout: Layout,
    /// The first field, unless it's not needed. It says which keys are null, and is never 0.
    pub tagged: bool,
    /// The fields after the keys.
    pub states: Vec<State>,
}

impl Stored {
    /// For queries without keys. All rows are in one group, whose fields all have 64 bits, and which can
    /// be empty.
    pub fn total(query: &Query, table: &Table) -> Stored {
        let mut states = States::default();
        for aggregate in query.aggregates {
            match aggregate {
                Aggregate::CountRows => states.add(State::Rows),
                Aggregate::Sum(expr) => {
                    states.add(if table.bounds(expr).nullable { State::Values(expr.clone()) } else { State::Rows });
                    states.add_halves(expr);
                }
            }
        }
        let states = states.0;
        let fields = (0..1 + states.len()).map(|i| Field { offset: i * 8, ty: FieldType::Int64 }).collect::<Vec<_>>();
        let size = fields.len() * 8;
        Stored { layout: Layout { fields, keys: 1, marker: 0, size }, tagged: true, states }
    }

    /// For queries with keys. Uses as little memory as the table's statistics allow.
    pub fn grouped(query: &Query, table: &Table) -> Result<Stored> {
        let rows = table.schema.rows;
        let small = rows <= u32::MAX as usize;
        let mut states = States::default();
        for aggregate in query.aggregates {
            match aggregate {
                Aggregate::CountRows => states.add(State::Rows),
                Aggregate::Sum(expr) => {
                    let bounds = table.bounds(expr);
                    if bounds.nullable {
                        states.add(State::Values(expr.clone()));
                    }
                    let fits = |value: i64| i64::try_from(value as i128 * rows as i128).is_ok();
                    if fits(bounds.min) && fits(bounds.max) {
                        states.add(State::Sum(expr.clone()));
                    } else if small {
                        states.add_halves(expr);
                    } else {
                        return Err(Error::Unsupported("grouping more than 2^32 rows, if a sum might not fit in 64 bits".into()));
                    }
                }
            }
        }
        let states = states.0;

        let nullable = query.keys.iter().filter(|key| table.bounds(key).nullable).count();
        if nullable > 31 {
            return Err(Error::Unsupported("grouping by more than 31 columns that can be null".into()));
        }
        let rows_at = states.iter().position(|s| *s == State::Rows);
        let tagged = nullable > 0 || rows_at.is_none();
        let mut types = vec![];
        types.extend(tagged.then_some(FieldType::Unsigned32));
        types.extend(query.keys.iter().map(|key| FieldType::from(key.ty.stored())));
        let keys = types.len();
        types.extend(states.iter().map(|state| match state {
            State::Rows | State::Values(_) if small => FieldType::Unsigned32,
            _ => FieldType::Int64,
        }));
        let marker = if tagged { 0 } else { keys + rows_at.unwrap() };
        let (fields, size) = place(types);
        Ok(Stored { layout: Layout { fields, keys, marker, size }, tagged, states })
    }

    /// The field with a number, if it's kept.
    pub fn field(&self, state: &State) -> Option<usize> {
        self.states.iter().position(|s| s == state).map(|at| self.layout.keys + at)
    }
}

/// The large fields go first, so that there are no gaps. Also returns the size of all of them.
fn place(types: Vec<FieldType>) -> (Vec<Field>, usize) {
    let mut fields: Vec<Field> = types.into_iter().map(|ty| Field { offset: 0, ty }).collect();
    let mut end = 0;
    for width in [8, 4] {
        for field in fields.iter_mut().filter(|f| f.ty.width() == width) {
            field.offset = end;
            end += width;
        }
    }
    let largest = fields.iter().map(|f| f.ty.width()).max().unwrap();
    (fields, end.next_multiple_of(largest))
}

#[derive(Default)]
struct States(Vec<State>);

impl States {
    fn add(&mut self, state: State) {
        if !self.0.contains(&state) {
            self.0.push(state);
        }
    }

    fn add_halves(&mut self, expr: &Expr) {
        self.add(State::Low(expr.clone()));
        self.add(State::High(expr.clone()));
    }
}
