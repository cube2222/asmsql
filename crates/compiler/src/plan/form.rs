//! What everything that works with plans relies on. A rule that breaks it would cause a wrong result somewhere else.

use super::{JoinInput, Plan, Type, type_of_missing_keys};
use crate::{Expr, ExprKind, Facts, Origin, Side};

impl Plan {
    /// Checks that its operators come in the usual order, over its tables:
    ///
    /// ```text
    /// [Filter] [Aggregate [Filter]]... [Window [Filter] | Sort] [Limit] Project
    /// ```
    ///
    /// After a join, there's no filter, because its conditions are a part of the tree. All expressions have to be about columns that are there, and are stored
    /// like that. Returns what's wrong if that's not the case.
    pub fn check(&self) -> Result<(), String> {
        let operators = self.operators();
        let Some((Plan::Project { .. }, below)) = operators.split_last() else { return Err("it doesn't pick columns at the end".into()) };
        let mut below = below.iter().peekable();
        let mut take = |is_it: fn(&Plan) -> bool| below.next_if(|operator| is_it(operator)).is_some();
        let is_filter = |operator: &Plan| matches!(operator, Plan::Filter { .. });
        if !matches!(self.source(), Plan::Join { .. }) {
            take(is_filter);
        }
        while take(|operator| matches!(operator, Plan::Aggregate { .. })) {
            take(is_filter);
        }
        if take(|operator| matches!(operator, Plan::Window { .. })) {
            take(is_filter);
        } else {
            take(|operator| matches!(operator, Plan::Sort { .. }));
        }
        take(|operator| matches!(operator, Plan::Limit { .. }));
        if let Some(operator) = below.next() {
            return Err(format!("this can't come here: {operator:?}"));
        }
        self.checked_types().map(|_| ())
    }

    /// The types of its columns, if all expressions below are about what's there.
    fn checked_types(&self) -> Result<Vec<Type>, String> {
        let own: Vec<Type> = match self {
            Plan::Scan { origin, facts } => {
                check_sides(origin, facts)?;
                types_of(facts)
            }
            Plan::Join { inputs, .. } => {
                inputs.iter().try_for_each(|input| if let JoinInput::Table { origin, facts, .. } = input { check_sides(origin, facts) } else { Ok(()) })?;
                inputs.iter().flat_map(JoinInput::types).collect()
            }
            _ => self.input().expect("everything else has one").checked_types()?,
        };
        self.own_exprs().into_iter().try_for_each(|expr| check_columns(expr, &own))?;
        Ok(match self {
            Plan::Aggregate { keys, sets, aggregates, .. } => {
                let missing = (!sets.is_empty()).then(|| type_of_missing_keys(keys.len()));
                keys.iter().map(|key| key.ty).chain(missing).chain(aggregates.iter().map(|aggregate| aggregate.ty())).collect()
            }
            Plan::Window { kept, functions, .. } => kept.iter().map(|expr| expr.ty).chain(functions.iter().map(|function| function.ty())).collect(),
            Plan::Project { columns, .. } => columns.iter().map(|column| column.ty).collect(),
            _ => own,
        })
    }
}

fn types_of(facts: &Facts) -> Vec<Type> {
    facts.columns.iter().map(|column| column.ty).collect()
}

/// The same column can be read as text and as JSON.
fn check_columns(expr: &Expr, types: &[Type]) -> Result<(), String> {
    let is_wrong = |part: &Expr| matches!(part.kind, ExprKind::Column(number) if types.get(number).is_none_or(|ty| ty.stored() != part.ty.stored()));
    match expr.find(is_wrong).first() {
        Some(column) => Err(format!("{column:?} isn't there, only {types:?}")),
        None => Ok(()),
    }
}

/// All tables that are read as a single one have the same columns, and the values of lists come after those of the rows below.
fn check_sides(origin: &Origin, facts: &Facts) -> Result<(), String> {
    let all = types_of(facts);
    match origin {
        Origin::Union { sides, .. } => sides.iter().try_for_each(|side| check_side(side, &all)),
        Origin::Unnested(of) => {
            let (types, rows) = (of.types(), of.side.columns.len());
            let is_same = |(a, b): (&Type, &Type)| a.stored() == b.stored();
            if types.len() != all.len() || !types[rows..].iter().zip(&all[rows..]).all(is_same) {
                return Err(format!("the values of lists are {:?}, and not {all:?}", &types[rows..]));
            }
            of.lists.iter().try_for_each(|list| check_columns(list, &types_of(&of.side.facts)))?;
            check_side(&of.side, &all[..rows])
        }
        Origin::Chosen(chosen) => check_sides(&chosen.of, facts),
        _ => Ok(()),
    }
}

fn check_side(side: &Side, all: &[Type]) -> Result<(), String> {
    let own = types_of(&side.facts);
    side.columns.iter().chain(&side.filter).try_for_each(|expr| check_columns(expr, &own))?;
    // Those that nobody needs are null, of any type.
    let fits = |(column, ty): (&Expr, &Type)| column.kind == ExprKind::Null || column.ty.stored() == ty.stored();
    if side.columns.len() != all.len() || !side.columns.iter().zip(all).all(fits) {
        return Err(format!("a side has {:?}, and not {all:?}", side.columns.iter().map(|column| column.ty).collect::<Vec<_>>()));
    }
    check_sides(&side.origin, &side.facts)
}
