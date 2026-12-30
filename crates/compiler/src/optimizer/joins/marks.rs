//! Makes the joins simpler that say whether there's a match, as in `x IN (SELECT ...) OR x IS NULL`.
//!
//! - **If null is as good as false,** nobody has to find out whether `x IN (SELECT y ...)` is false or null. Otherwise, that takes two more joins: for whether `x` is null, and
//!   for whether any `y` is. It's the case in every condition, as long as there's only `AND`, `OR` and `CASE` around it.
//! - **If it's only about the right side of an outer join,** it's looked up before that:
//!
//!   ```text
//!   SELECT ... FROM a LEFT JOIN b ON a.k = b.k WHERE b.x IN (SELECT y FROM c) OR b.x IS NULL
//!
//!   before: all rows of a and b  →  those with a match in c, as a column
//!   after:  the rows of b with that column  →  a with these
//!   ```
//!
//!   Rows from the outer join would have to be stored for that, because nothing else can come after it. And then, there can be far more of them than anybody needs.

use super::split::Split;
use crate::{Expr, ExprKind, JoinKind, JoinTree, Plan, Type, optimizer::Planner, plan::{Numbering, conditions_of}};
use std::collections::BTreeSet;

impl Planner<'_> {
    /// Looks up matches before outer joins. See the start of this file.
    pub(in crate::optimizer) fn mark_early(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let (Plan::Join { inputs, tree }, None) = (plan.source(), &self.states[number].connections) else { return false };
        let numbering = Numbering::new(inputs);
        let mut moved = vec![];
        // If a match is needed, it's a semi join by now, and those can remove rows.
        let (split, tree) = Split::new(inputs, tree);
        let tree = tree.with_early_marks(&numbering, &mut moved);
        if moved.is_empty() {
            return false;
        }
        let moved: BTreeSet<usize> = moved.into_iter().map(|input| numbering.columns_of(input).start).collect();
        // Rows without a match in the outer join have none here either.
        let change = |expr: &Expr| expr.with_columns(&|number| {
            let column = Expr::column(number, numbering.type_of(number));
            if moved.contains(&number) { Expr::case(column.clone().is_null(), Expr::constant(0, Type::Boolean), column) } else { column }
        });
        let tables = Plan::Join { inputs: inputs.clone(), tree: tree.changed(&|input| input, &change) };
        // Conditions may have decided about some columns.
        let plan = plan.over_tables(tables, &|expr| change(&expr.with_columns(&|column| split.column(column))));
        self.set_plan(number, plan);
        true
    }
}

impl Plan {
    /// The same with a [`JoinKind::Mark`] in place of each [`JoinKind::In`] where null is as good as false. `None` if there are none.
    pub(super) fn with_plain_marks(&self) -> Option<Plan> {
        let Plan::Join { inputs, tree } = self.source() else { return None };
        let numbering = Numbering::new(inputs);
        let above = self.operators();
        let first = above.iter().position(|operator| operator.has_own_columns()).map_or(above.len(), |first| first + 1);
        let values: Vec<&Expr> = above[..first].iter().flat_map(|operator| operator.own_exprs()).chain(tree.values()).collect();
        let is_plain = |input: usize| {
            let column = numbering.columns_of(input).start;
            values.iter().all(|value| value.needs_only_truth(column, false)) && tree.conditions().into_iter().all(|condition| condition.needs_only_truth(column, true))
        };
        let new = tree.with_plain_marks(&is_plain);
        (new != *tree).then(|| self.over_tables(Plan::Join { inputs: inputs.clone(), tree: new }, &Expr::clone))
    }
}

impl Expr {
    /// Whether it makes no difference if a column with a boolean is null or false. `is_condition` says whether the same goes for this expression.
    fn needs_only_truth(&self, column: usize, is_condition: bool) -> bool {
        match &self.kind {
            ExprKind::Column(number) => *number != column || is_condition,
            ExprKind::And(parts) | ExprKind::Or(parts) => parts.iter().all(|part| part.needs_only_truth(column, is_condition)),
            ExprKind::Case { condition, then, otherwise } => condition.needs_only_truth(column, true) && [then, otherwise].iter().all(|value| value.needs_only_truth(column, is_condition)),
            _ => self.parts().into_iter().all(|part| part.needs_only_truth(column, false)),
        }
    }
}

/// A join that says whether there's a match, without its left side.
struct Mark {
    kind: JoinKind,
    right: JoinTree,
    on: Option<Expr>,
    /// What it needs of its left side.
    needed: BTreeSet<usize>,
}

impl Mark {
    fn over(self, left: JoinTree) -> JoinTree {
        JoinTree::Other { kind: self.kind, left: Box::new(left), right: Box::new(self.right), on: self.on }
    }
}

impl JoinTree {
    /// Of all joins.
    fn conditions(&self) -> Vec<&Expr> {
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, on } => parts.iter().flat_map(JoinTree::conditions).chain(on).collect(),
            JoinTree::Other { left, right, on, .. } => [left, right].into_iter().flat_map(|side| side.conditions()).chain(on).collect(),
        }
    }

    /// What joins need apart from their conditions.
    fn values(&self) -> Vec<&Expr> {
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(JoinTree::values).collect(),
            JoinTree::Other { kind, left, right, .. } => [left, right].into_iter().flat_map(|side| side.values()).chain(kind.values()).collect(),
        }
    }

    fn with_plain_marks(&self, is_plain: &dyn Fn(usize) -> bool) -> JoinTree {
        match self {
            JoinTree::Table(_) => self.clone(),
            JoinTree::Inner { parts, on } => JoinTree::Inner { parts: parts.iter().map(|part| part.with_plain_marks(is_plain)).collect(), on: on.clone() },
            JoinTree::Other { kind, left, right, on } => {
                let [left, right] = [left, right].map(|side| Box::new(side.with_plain_marks(is_plain)));
                let is_plain = matches!(kind, JoinKind::In(input, _) if is_plain(*input));
                let (kind, on) = if is_plain { kind.clone().as_mark(on.clone()) } else { (kind.clone(), on.clone()) };
                JoinTree::Other { kind, left, right, on }
            }
        }
    }

    /// The same with all marks before an outer join that are only about its right side. Adds these to `moved`.
    fn with_early_marks(self, numbering: &Numbering, moved: &mut Vec<usize>) -> JoinTree {
        match self {
            JoinTree::Table(_) => self,
            JoinTree::Inner { parts, on } => JoinTree::Inner { parts: parts.into_iter().map(|part| part.with_early_marks(numbering, moved)).collect(), on },
            JoinTree::Other { kind, left, right, on } => {
                let [left, right] = [left, right].map(|side| side.with_early_marks(numbering, moved));
                let JoinKind::Mark(input) = kind else { return JoinTree::Other { kind, left: Box::new(left), right: Box::new(right), on } };
                let own: BTreeSet<usize> = right.columns_with_marks(numbering);
                let needed = conditions_of(&on).iter().flat_map(|condition| condition.column_numbers()).filter(|column| !own.contains(column)).collect();
                match left.with_mark(Mark { kind, right, on, needed }, numbering) {
                    Ok(tree) => {
                        moved.push(input);
                        tree
                    }
                    Err((left, mark)) => mark.over(left),
                }
            }
        }
    }

    fn columns_with_marks(&self, numbering: &Numbering) -> BTreeSet<usize> {
        self.tables().into_iter().chain(self.marks()).flat_map(|input| numbering.columns_of(input)).collect()
    }

    /// Puts a mark on the right side of an outer join. Gives both back if that's not possible.
    fn with_mark(self, mark: Mark, numbering: &Numbering) -> Result<JoinTree, (JoinTree, Mark)> {
        match self {
            JoinTree::Inner { mut parts, on } => {
                let Some(position) = parts.iter().position(|part| mark.needed.is_subset(&part.columns_with_marks(numbering))) else { return Err((JoinTree::Inner { parts, on }, mark)) };
                let part = std::mem::take(&mut parts[position]);
                let (part, back) = match part.with_mark(mark, numbering) {
                    Ok(part) => (part, None),
                    Err((part, mark)) => (part, Some(mark)),
                };
                parts[position] = part;
                let tree = JoinTree::Inner { parts, on };
                match back {
                    None => Ok(tree),
                    Some(mark) => Err((tree, mark)),
                }
            }
            JoinTree::Other { kind, left, right, on } => {
                let is_about = |side: &JoinTree| !mark.needed.is_empty() && mark.needed.is_subset(&side.columns_with_marks(numbering));
                // Without a row on the right side, there mustn't be a match.
                let is_never_without = conditions_of(&mark.on).iter().any(|condition| condition.is_strict() && !condition.column_numbers().is_disjoint(&mark.needed));
                let is_outer = matches!(kind, JoinKind::Left | JoinKind::Single);
                if is_outer && is_about(&right) && is_never_without {
                    return Ok(JoinTree::Other { kind, left, right: Box::new(mark.over(*right)), on });
                }
                let is_left = matches!(kind, JoinKind::Left | JoinKind::Single | JoinKind::Mark(_) | JoinKind::In(..) | JoinKind::Semi | JoinKind::Anti);
                if !is_left || !is_about(&left) {
                    return Err((JoinTree::Other { kind, left, right, on }, mark));
                }
                match left.with_mark(mark, numbering) {
                    Ok(left) => Ok(JoinTree::Other { kind, left: Box::new(left), right, on }),
                    Err((left, mark)) => Err((JoinTree::Other { kind, left: Box::new(left), right, on }, mark)),
                }
            }
            tree => Err((tree, mark)),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{JoinKind, JoinTree, Plan, optimizer::tests::program};

    /// How the tables of a statement are joined, by their numbers. Joins that say whether there's a match are `has`, or `in` if null is something else than false.
    fn joined(sql: &str) -> String {
        fn shape(tree: &JoinTree) -> String {
            match tree {
                JoinTree::Table(number) => number.to_string(),
                JoinTree::Inner { parts, .. } if parts.len() == 1 => shape(&parts[0]),
                JoinTree::Inner { parts, .. } => format!("({})", parts.iter().map(shape).collect::<Vec<_>>().join(" ")),
                JoinTree::Other { kind, left, right, .. } => {
                    let name = match kind {
                        JoinKind::Left => "left",
                        JoinKind::Mark(_) => "has",
                        JoinKind::In(..) => "in",
                        _ => "other",
                    };
                    format!("({} {name} {})", shape(left), shape(right))
                }
            }
        }
        let program = program(sql);
        if let Plan::Join { tree, .. } = program.queries[program.root].plan.source() { shape(tree) } else { "no join".into() }
    }

    #[test]
    fn null_is_as_good_as_false() {
        assert_eq!(joined("SELECT k FROM a WHERE x IN (SELECT x FROM b) OR x IS NULL"), "(0 has 1)");
        assert_eq!(joined("SELECT k FROM a WHERE k = 3 OR x IN (SELECT x FROM b) AND k < 5"), "(0 has 1)");
        assert_eq!(joined("SELECT CASE WHEN x IN (SELECT x FROM b) THEN 1 ELSE 2 END FROM a"), "(0 has 1)");
        // Here, it isn't.
        assert_eq!(joined("SELECT x IN (SELECT x FROM b) FROM a"), "(((0 has 1) has 3) has 5)");
        assert_eq!(joined("SELECT k FROM a WHERE (x IN (SELECT x FROM b)) IS NULL OR k = 5"), "(((0 has 1) has 3) has 5)");
    }

    #[test]
    fn matches_before_outer_joins() {
        let from = "SELECT a.k, b.x FROM a LEFT JOIN b ON a.k = b.k";
        assert_eq!(joined(&format!("{from} WHERE b.x IN (SELECT x FROM c) OR b.x IS NULL")), "(0 left (1 has 2))");
        assert_eq!(joined(&format!("{from} WHERE EXISTS (SELECT * FROM c WHERE c.k = b.k AND c.x < b.x) OR b.x IS NULL")), "(0 left (1 has 2))");
        assert_eq!(joined(&format!("{from} JOIN d ON d.k = a.k WHERE b.x IN (SELECT x FROM c) OR b.x IS NULL")), "((0 left (1 has 3)) 2)");
        // It's about the left side or both, or it can also be true without a row on the right one.
        let stays = |condition: &str| assert_ne!(joined(&format!("{from} WHERE {condition} OR b.x IS NULL")), "(0 left (1 has 2))", "{condition}");
        // Or there has to be a match, and then it removes rows.
        assert_ne!(joined(&format!("{from} WHERE EXISTS (SELECT * FROM c WHERE c.k = b.k AND c.x = 5)")), "(0 left (1 has 2))");
        stays("a.x IN (SELECT x FROM c)");
        stays("EXISTS (SELECT * FROM c WHERE c.k = b.k AND c.x = a.x)");
        stays("EXISTS (SELECT * FROM c WHERE c.k = coalesce(b.k, 1))");
    }
}
