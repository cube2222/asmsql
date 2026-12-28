//! Looks for a match through the table that has the key for it:
//!
//! ```text
//! SELECT ... FROM a LEFT JOIN v ON a.l = v.l WHERE EXISTS (SELECT * FROM t WHERE t.n = v.n)
//!
//! before: each row of `a` finds its row of `v`, and then looks for its key in `t`
//! after:  a SEMI JOIN (v SEMI JOIN t ON t.n = v.n) ON a.l = v.l
//! ```
//!
//! Then only the rows of `v` with a match have to be stored, which are often few. That's what `EXISTS` and `IN` over a list become, where `v` has the different lists with
//! their [numbers](crate::front_end::numbers).

use super::{Planner, duplicates::{Join, all, columns_in}, joins::equal_sides};
use crate::{Expr, ExprKind, JoinKind, JoinTree, plan::conditions_of};
use std::collections::BTreeSet;

/// Says whether each row has at most one match in a table.
type IsSingle<'a> = dyn Fn(&JoinTree, &[Expr]) -> bool + 'a;

impl Planner<'_> {
    pub(super) fn look_through_keys(&mut self, number: usize) -> bool {
        self.change_tree(number, |planner, join| join.tree.through_keys(join, &join.used, &BTreeSet::new(), &|right, on| planner.has_one_match(join, right, on)))
    }
}

impl JoinTree {
    /// `used` are the columns that something further out needs, and those in `wanted` have to be true there. `None` if nothing changes.
    fn through_keys(&self, join: &Join, used: &BTreeSet<usize>, wanted: &BTreeSet<usize>, is_single: &IsSingle) -> Option<JoinTree> {
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => {
                let used = used | &columns_in(on);
                let columns = conditions_of(on).into_iter().filter_map(|condition| if let ExprKind::Column(column) = condition.kind { Some(column) } else { None });
                let wanted = wanted | &columns.collect();
                let new: Vec<Option<JoinTree>> = parts.iter().map(|part| part.through_keys(join, &used, &wanted, is_single)).collect();
                let is_changed = new.iter().any(Option::is_some);
                is_changed.then(|| JoinTree::Inner { parts: new.into_iter().zip(parts).map(|(new, part)| new.unwrap_or_else(|| part.clone())).collect(), on: on.clone() })
            }
            JoinTree::Other { kind, left, right, on } => {
                let only_matches = match kind {
                    JoinKind::Semi | JoinKind::Anti | JoinKind::Mark(_) => Some((kind.clone(), on.clone())),
                    // If it has to be true, null is as good as false. Then the value is one more condition.
                    JoinKind::In(input, value) if wanted.contains(&join.numbering.columns_of(*input).start) => {
                        Some((JoinKind::Mark(*input), all(conditions_of(on).into_iter().chain([value.clone()]).collect())))
                    }
                    _ => None,
                };
                if let Some((kind, on)) = only_matches
                    && let Some((left, right, on)) = through_key(join, used, [left, right], &on, is_single)
                {
                    return Some(JoinTree::Other { kind, left: Box::new(left), right: Box::new(right), on });
                }
                let value = if let JoinKind::In(_, value) = kind { Some(value) } else { None };
                let used = used | &columns_in(on.iter().chain(value));
                // Some rows only have the right side.
                let nothing = BTreeSet::new();
                let wanted = if *kind == JoinKind::Full { &nothing } else { wanted };
                let [new_left, new_right] = [(left, wanted), (right, &nothing)].map(|(side, wanted)| side.through_keys(join, &used, wanted, is_single));
                if new_left.is_none() && new_right.is_none() {
                    return None;
                }
                let [left, right] = [(new_left, left), (new_right, right)].map(|(new, old)| Box::new(new.unwrap_or_else(|| (**old).clone())));
                Some(JoinTree::Other { kind: kind.clone(), left, right, on: on.clone() })
            }
        }
    }

    /// The same without the outer join that adds a table, and what connected that. `None` if something else needs its columns.
    fn without_looked_up(&self, table: usize, columns: &BTreeSet<usize>, is_single: &IsSingle) -> Option<(JoinTree, Vec<Expr>)> {
        let is_free = |exprs: &BTreeSet<usize>| exprs.is_disjoint(columns);
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => {
                let (part, (new, keys)) = parts.iter().enumerate().find_map(|(number, part)| Some((number, part.without_looked_up(table, columns, is_single)?)))?;
                let mut parts = parts.clone();
                parts[part] = new;
                is_free(&columns_in(on)).then(|| (JoinTree::Inner { parts, on: on.clone() }, keys))
            }
            JoinTree::Other { kind: JoinKind::Left, left, right, on } if **right == JoinTree::Table(table) => {
                let keys = conditions_of(on);
                (!keys.is_empty() && is_single(right, &keys)).then(|| ((**left).clone(), keys))
            }
            // Some rows only have the right side.
            JoinTree::Other { kind: JoinKind::Full, .. } => None,
            JoinTree::Other { kind, left, right, on } => {
                let value = if let JoinKind::In(_, value) = kind { Some(value) } else { None };
                let (left, keys) = left.without_looked_up(table, columns, is_single)?;
                is_free(&columns_in(on.iter().chain(value))).then(|| (JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: on.clone() }, keys))
            }
        }
    }
}

/// Both sides of such a join, and its condition, if the right side is only connected with a table that was looked up for that.
fn through_key(join: &Join, used: &BTreeSet<usize>, [left, right]: [&JoinTree; 2], on: &Option<Expr>, is_single: &IsSingle) -> Option<(JoinTree, JoinTree, Option<Expr>)> {
    let of_right = join.columns_of(right);
    let (links, others): (Vec<Expr>, Vec<Expr>) = conditions_of(on).into_iter().partition(|condition| !condition.column_numbers().is_disjoint(&of_right));
    let connecting = &columns_in(&links) - &of_right;
    let table = join.numbering.owner(*connecting.first()?);
    let columns = join.columns_of(&JoinTree::Table(table));
    // Without a row of that table, there can't be a match.
    let is_key = |[a, b]: &[Expr; 2]| [(a, b), (b, a)].iter().any(|(own, other)| columns.is_superset(&own.column_numbers()) && !own.columns().is_empty() && of_right.is_superset(&other.column_numbers()));
    let has_key = links.iter().flat_map(equal_sides).any(|sides| is_key(&sides));
    if !has_key || !connecting.is_subset(&columns) || !used.is_disjoint(&columns) || !columns_in(&others).is_disjoint(&columns) {
        return None;
    }
    let (left, keys) = left.without_looked_up(table, &columns, is_single)?;
    let right = JoinTree::Other { kind: JoinKind::Semi, left: Box::new(JoinTree::Table(table)), right: Box::new(right.clone()), on: all(links) };
    Some((left, right, all(keys.into_iter().chain(others).collect())))
}

#[cfg(test)]
mod tests {
    use crate::{JoinKind, JoinTree, Plan, optimizer::tests::program};

    /// How the tables of a statement are joined, by their numbers.
    fn joined(sql: &str) -> String {
        fn shape(tree: &JoinTree) -> String {
            match tree {
                JoinTree::Table(number) => number.to_string(),
                JoinTree::Inner { parts, .. } if parts.len() == 1 => shape(&parts[0]),
                JoinTree::Inner { parts, .. } => format!("({})", parts.iter().map(shape).collect::<Vec<_>>().join(" ")),
                JoinTree::Other { kind, left, right, .. } => format!("({} {} {})", shape(left), if *kind == JoinKind::Left { "left" } else { "match" }, shape(right)),
            }
        }
        let program = program(sql);
        if let Plan::Join { tree, .. } = program.queries[program.root].plan.source() { shape(tree) } else { "no join".into() }
    }

    #[test]
    fn keys_that_only_look_for_a_match() {
        let v = "(SELECT k, max(x) AS n FROM b GROUP BY k) AS v";
        assert_eq!(joined(&format!("SELECT a.x FROM a LEFT JOIN {v} ON a.k = v.k WHERE EXISTS (SELECT * FROM c WHERE c.k = v.n)")), "(0 match (1 match 2))");
        assert_eq!(joined(&format!("SELECT a.x FROM a LEFT JOIN {v} ON a.k = v.k WHERE NOT EXISTS (SELECT * FROM c WHERE c.k = v.n AND c.x > 5)")), "(0 match (1 match 2))");
        assert_eq!(joined(&format!("SELECT a.x FROM a LEFT JOIN {v} ON a.k = v.k WHERE 7 IN (SELECT x FROM c WHERE c.k = v.n)")), "(0 match (1 match 2))");
        // Here, null isn't the same as false.
        assert_ne!(joined(&format!("SELECT a.x FROM a LEFT JOIN {v} ON a.k = v.k WHERE 7 NOT IN (SELECT x FROM c WHERE c.k = v.n)")), "(0 match (1 match 2))");
        // Something else needs it as well.
        assert_eq!(joined(&format!("SELECT a.x, v.n FROM a LEFT JOIN {v} ON a.k = v.k WHERE EXISTS (SELECT * FROM c WHERE c.k = v.n)")), "((0 left 1) match 2)");
        assert_ne!(joined(&format!("SELECT a.x FROM a LEFT JOIN {v} ON a.k = v.k WHERE EXISTS (SELECT * FROM c WHERE c.k = v.n AND c.x > a.x)")), "(0 match (1 match 2))");
        // A row can have several of its rows, and then it also comes several times.
        assert_ne!(joined("SELECT a.x FROM a LEFT JOIN b AS v ON a.k = v.k WHERE EXISTS (SELECT * FROM c WHERE c.k = v.x)"), "(0 match (1 match 2))");
    }
}
