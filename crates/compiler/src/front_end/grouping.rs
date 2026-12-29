//! `ROLLUP`, `CUBE` and `GROUPING SETS`, which group the same rows several times:
//!
//! ```text
//! SELECT a, b, sum(x), grouping(b) FROM t GROUP BY ROLLUP (a, b)
//!
//! keys: a, b
//! sets: (a, b), (a), ()
//! ```
//!
//! The result has the groups of all sets. A key that a set doesn't have is null in its groups, and so that this can be told apart from a null in
//! the table, there's one more column: a number with a bit for each key, which is 1 if the set doesn't have it. The last key has the lowest bit.
//! `grouping` only looks at that.

use super::{
    expression::unnamed_arguments,
    intervals::grouped, key_columns,
    outside::names,
    star::{Star, has_aggregate},
    subqueries::{Context, Values, is_constant},
    tables::TableScope,
    types, unsupported,
    windows::has_window,
};
use crate::{
    Aggregate, Arithmetic, Bounds, Comparison, Error, Expr, ExprKind, Facts, JoinInput, JoinKind, JoinTree, KeySet, Origin, Plan, Query, Result, Schema, Side, Type,
    plan::{missing_keys, type_of_missing_keys},
};
use sqlparser::ast;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// How many sets a query can have. That's the limit in PostgreSQL as well.
const MOST_SETS: usize = 4096;

/// Which keys are missing is a number with a bit for each key, and there has to be some room for those that a subquery carries.
const MOST_KEYS: usize = 50;

/// The number of `grouping` has a bit for each of its arguments, and no sign.
const MOST_ARGUMENTS: usize = 31;

/// What's after `GROUP BY`.
pub struct GroupBy<'a> {
    /// The keys as they are written. The same one can come several times.
    pub keys: Vec<&'a ast::Expr>,
    /// Which of them each set has. Without `GROUP BY`, it's a single one without keys.
    sets: Vec<Vec<usize>>,
    pub is_there: bool,
    /// Whether it's `GROUP BY ALL`, so that the keys are from the result.
    pub is_all: bool,
    /// All columns of these are keys as well.
    pub stars: Vec<Star<'a>>,
}

impl<'a> GroupBy<'a> {
    pub fn new(select: &'a ast::Select) -> Result<Self> {
        let items = match &select.group_by {
            ast::GroupByExpr::Expressions(items, modifiers) if modifiers.is_empty() => items,
            ast::GroupByExpr::All(modifiers) if modifiers.is_empty() => return GroupBy::all(&select.projection),
            other => return unsupported(other),
        };
        let mut all = GroupBy { keys: vec![], sets: vec![vec![]], is_there: !items.is_empty(), is_all: false, stars: vec![] };
        for item in items {
            let sets = all.sets_of(item)?;
            check_count(all.sets.len() * sets.len())?;
            all.sets = all.sets.iter().flat_map(|first| sets.iter().map(|second| [&first[..], second].concat())).collect();
        }
        Ok(all)
    }

    /// `GROUP BY ALL`: everything in the result that has neither an aggregate nor a window function, also constants.
    fn all(items: &'a [ast::SelectItem]) -> Result<Self> {
        let (mut keys, mut stars, mut others) = (vec![], vec![], vec![]);
        for item in items {
            let (expr, alias) = match item {
                ast::SelectItem::UnnamedExpr(expr) => (expr, None),
                ast::SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.value.to_lowercase())),
                item => match Star::of(item)? {
                    Some(star) => {
                        stars.push(star);
                        continue;
                    }
                    None => return unsupported(item),
                },
            };
            // It can also use one of these by its name.
            let is_other = |name: &ast::Expr| matches!(name, ast::Expr::Identifier(name) if others.contains(&name.value.to_lowercase()));
            if has_aggregate(expr) || has_window(expr) || names(expr).iter().any(is_other) { others.extend(alias) } else { keys.push(expr) }
        }
        Ok(GroupBy { sets: vec![(0..keys.len()).collect()], keys, is_there: true, is_all: true, stars })
    }

    /// Whether there's a single group with all rows.
    pub fn is_total(&self) -> bool {
        self.stars.is_empty() && matches!(&self.sets[..], [set] if set.is_empty())
    }

    /// Whether one of the sets has a group even if there are no rows.
    pub fn has_total(&self) -> bool {
        self.stars.is_empty() && self.sets.iter().any(|set| set.is_empty())
    }

    /// The sets of a single item. All of them are combined with those of the other items.
    fn sets_of(&mut self, item: &'a ast::Expr) -> Result<Vec<Vec<usize>>> {
        Ok(match item {
            ast::Expr::Tuple(keys) => vec![self.add(keys)],
            ast::Expr::Rollup(parts) => self.rollup(parts.iter().map(|part| &part[..])),
            ast::Expr::Cube(parts) => self.cube(parts.iter().map(|part| &part[..]))?,
            ast::Expr::GroupingSets(sets) => {
                let mut all = vec![];
                for set in sets {
                    match nested(set)? {
                        Some(("rollup", parts)) => all.extend(self.rollup(parts.into_iter())),
                        Some((_, parts)) => all.extend(self.cube(parts.into_iter())?),
                        None => all.push(self.add(set)),
                    }
                }
                all
            }
            key => vec![self.add(std::slice::from_ref(key))],
        })
    }

    /// All of the parts, then all but the last one, and so on.
    fn rollup(&mut self, parts: impl Iterator<Item = &'a [ast::Expr]>) -> Vec<Vec<usize>> {
        let mut sets = vec![vec![]];
        for part in parts {
            let before = sets.last().expect("it has the empty one");
            sets.push([&before[..], &self.add(part)].concat());
        }
        sets.reverse();
        sets
    }

    /// Every combination of the parts.
    fn cube(&mut self, parts: impl Iterator<Item = &'a [ast::Expr]>) -> Result<Vec<Vec<usize>>> {
        let mut sets = vec![vec![]];
        for part in parts {
            check_count(2 * sets.len())?;
            let part = self.add(part);
            sets = sets.into_iter().flat_map(|set| [[&set[..], &part].concat(), set]).collect();
        }
        Ok(sets)
    }

    fn add(&mut self, keys: &'a [ast::Expr]) -> Vec<usize> {
        let first = self.keys.len();
        self.keys.extend(keys);
        (first..self.keys.len()).collect()
    }
}

fn check_count(sets: usize) -> Result<()> {
    if sets > MOST_SETS { unsupported(format!("more than {MOST_SETS} grouping sets")) } else { Ok(()) }
}

/// `ROLLUP (a, b)` or `CUBE (a, b)` within `GROUPING SETS`, which the parser takes for a function. Returns its name and its parts.
fn nested(set: &[ast::Expr]) -> Result<Option<(&'static str, Vec<&[ast::Expr]>)>> {
    let [item @ ast::Expr::Function(function)] = set else { return Ok(None) };
    let name = function.name.to_string();
    let Some(name) = ["rollup", "cube"].into_iter().find(|other| name.eq_ignore_ascii_case(other)) else { return Ok(None) };
    let arguments = unnamed_arguments(item, function)?.into_iter();
    Ok(Some((name, arguments.map(|part| if let ast::Expr::Tuple(keys) = part { &keys[..] } else { std::slice::from_ref(part) }).collect())))
}

/// If a key is a `CASE` with a different constant for each number that's possible, such as the name of a month, the number. That's the same groups, and names are only needed
/// for the results.
pub fn number_of_name(key: &Expr) -> Option<Expr> {
    let (mut number, mut cases, mut names, mut rest) = (None, BTreeSet::new(), HashSet::new(), key);
    while let ExprKind::Case { condition, then, otherwise } = &rest.kind {
        let ExprKind::Compare { op: Comparison::Eq, left, right } = &condition.kind else { return None };
        let (ExprKind::Constant(case), ExprKind::Constant(_) | ExprKind::Text(_)) = (&right.kind, &then.kind) else { return None };
        if left.ty.is_text() || number.is_some_and(|number| number != &**left) || !cases.insert(*case) || !names.insert(&**then) {
            return None;
        }
        number = Some(&**left);
        rest = otherwise;
    }
    let number = number.filter(|_| rest.kind == ExprKind::Null)?;
    // Whatever is in the table.
    let Bounds { min, max, .. } = number.bounds(&|_| Bounds::UNKNOWN);
    (max as i128 - (min as i128) < cases.len() as i128 && (min..=max).all(|case| cases.contains(&case))).then(|| number.clone())
}

/// A column of a struct that's written like this.
fn written_part(of: &ast::Expr, place: usize) -> ast::Expr {
    ast::Expr::Tuple(vec![of.clone(), ast::Expr::Identifier(ast::Ident::new(place.to_string()))])
}

/// The keys of all sets together.
pub struct Keys {
    /// They are the first columns of a group.
    pub exprs: Vec<Expr>,
    /// How each of them is written, see [`TableScope::with_places`].
    written: Vec<ast::Expr>,
    /// Those that are names for the numbers that are grouped instead, see [`number_of_name`].
    names_of_numbers: BTreeMap<usize, Expr>,
    /// The names after `GROUP BY`, and the keys that these are. They can be aliases of something in the result.
    names: Vec<(String, usize)>,
    /// Which keys each set has.
    sets: Vec<KeySet>,
    /// How many of the keys are for matching the groups of a subquery with the rows of the query around it. All sets have these, and they are the
    /// last ones.
    carried: usize,
}

impl Keys {
    /// `stars` are the columns of those in `GROUP BY ALL`. `resolve` says how a key is written, if that's an alias or a number, and what it stands for.
    pub fn new(group_by: &GroupBy, stars: Vec<Expr>, mut resolve: impl FnMut(&ast::Expr) -> Result<(ast::Expr, Expr)>) -> Result<Self> {
        let mut keys = Keys { exprs: vec![], written: vec![], names_of_numbers: BTreeMap::new(), names: vec![], sets: vec![], carried: 0 };
        let is_only_set = group_by.sets.len() == 1;
        // A struct has several ones.
        let mut numbers: Vec<Vec<usize>> = vec![];
        for key in &group_by.keys {
            let (written, expr) = resolve(key)?;
            let (is_composite, columns) = (expr.is_composite(), key_columns(expr.clone())?);
            // In a set without the struct, whether it's there is null as well, also if that's always true otherwise.
            let columns = if is_only_set { columns } else { expr.stored() };
            let of_column = |(place, column): (usize, Expr)| keys.add(if is_composite { written_part(&written, place) } else { written.clone() }, column, is_only_set);
            numbers.push(columns.into_iter().enumerate().map(of_column).collect());
            if let ast::Expr::Identifier(name) = key {
                keys.names.push((name.value.to_lowercase(), numbers[numbers.len() - 1][0]));
            }
        }
        if group_by.sets.len() > 1 && keys.exprs.len() > MOST_KEYS {
            return unsupported(format!("more than {MOST_KEYS} keys in `ROLLUP`, `CUBE` or `GROUPING SETS`"));
        }
        keys.sets = group_by.sets.iter().map(|set| set.iter().flat_map(|key| numbers[*key].iter().copied()).collect()).collect();
        for column in stars {
            for column in key_columns(column)? {
                let number = keys.add(ast::Expr::Tuple(vec![]), column, true);
                keys.sets[0].insert(number);
            }
        }
        Ok(keys)
    }

    /// Returns its number, which is the one of another key if that's the same.
    fn add(&mut self, written: ast::Expr, expr: Expr, is_only_set: bool) -> usize {
        // It can make a difference which one of two columns of a subquery is missing, although both are the same.
        let is_same = |number: &usize| *self.value(*number) == expr && (is_only_set || self.written[*number] == written);
        if let Some(known) = (0..self.exprs.len()).find(is_same) {
            return known;
        }
        let number = self.exprs.len();
        self.exprs.push(number_of_name(&expr).unwrap_or(expr.clone()));
        if self.exprs[number] != expr {
            self.names_of_numbers.insert(number, expr);
        }
        self.written.push(written);
        number
    }

    /// What it is for the query.
    fn value(&self, key: usize) -> &Expr {
        self.names_of_numbers.get(&key).unwrap_or(&self.exprs[key])
    }

    /// The same for a group.
    fn of_group(&self, key: usize) -> Expr {
        let of_group = |of: &Expr| (*of == self.exprs[key]).then(|| Expr::column(key, of.ty));
        self.value(key).replaced(&of_group)
    }

    /// Adds a key that a subquery carries, and returns its column.
    pub fn carry(&mut self, key: Expr) -> Expr {
        let ty = key.ty;
        // In other sets, one that's the same can be missing.
        let known = self.exprs.iter().position(|other| *other == key).filter(|_| self.sets.len() == 1);
        let number = known.unwrap_or_else(|| {
            self.written.push(ast::Expr::Tuple(vec![]));
            self.exprs.push(key);
            self.carried += 1;
            let number = self.exprs.len() - 1;
            self.sets.iter_mut().for_each(|set| _ = set.insert(number));
            number
        });
        Expr::column(number, ty)
    }

    /// The column of a key that is carried, given its value.
    pub fn carried(&self, value: &Expr) -> Option<Expr> {
        self.exprs.iter().position(|key| key == value).map(|number| Expr::column(number, value.ty))
    }

    /// The types of the columns that come before the aggregates.
    pub fn types(&self) -> Vec<Type> {
        let missing = (self.sets.len() > 1).then(|| self.missing().ty);
        self.exprs.iter().map(|key| key.ty).chain(missing).collect()
    }

    /// The column that says which keys are missing.
    fn missing(&self) -> Expr {
        Expr::column(self.exprs.len(), type_of_missing_keys(self.exprs.len()))
    }

    /// The column of the key that an expression is, given its value.
    pub fn find(&self, expr: &ast::Expr, value: &Expr, table: &TableScope) -> Option<Expr> {
        let ExprKind::Composite(columns) = &value.kind else { return self.find_column(&|| table.with_places(expr), value) };
        let is_only_set = self.sets.len() == 1;
        let found = columns.iter().enumerate().map(|(place, column)| {
            if is_only_set && is_constant(column) { Some(column.clone()) } else { self.find_column(&|| written_part(&table.with_places(expr), place), column) }
        });
        Some(Expr { ty: value.ty, kind: ExprKind::Composite(found.collect::<Option<_>>()?) })
    }

    /// The same for a single value, if `written` says how it's written.
    fn find_column(&self, written: &dyn Fn() -> ast::Expr, value: &Expr) -> Option<Expr> {
        let is_same = |number: &usize| self.value(*number) == value;
        let mut same = (0..self.exprs.len()).filter(is_same);
        let first = same.next()?;
        let number = if self.sets.len() == 1 || same.next().is_none() && !is_constant(value) {
            first
        } else {
            let written = written();
            let found = (first..self.exprs.len()).filter(is_same).find(|number| self.written[*number] == written);
            // A constant has nothing to do with a key that happens to be the same number.
            found.or((!is_constant(value)).then_some(first))?
        };
        Some(self.of_group(number))
    }

    /// The same for an expression that's written like a key.
    pub fn find_written(&self, expr: &ast::Expr, table: &TableScope) -> Option<Expr> {
        let written = table.with_places(expr);
        self.written.iter().position(|other| *other == written).map(|number| self.of_group(number))
    }

    /// Whether a key can be missing in some of the groups, so that it's null there.
    pub fn can_be_missing(&self) -> bool {
        self.sets.len() > 1
    }

    /// The number that `grouping` returns, which has a bit for each argument. These can also be aliases, as in DuckDB.
    pub fn grouping(&self, expr: &ast::Expr, function: &ast::Function, mut resolve: impl FnMut(&ast::Expr) -> Result<Option<Expr>>) -> Result<Expr> {
        let arguments = unnamed_arguments(expr, function)?;
        if arguments.is_empty() || arguments.len() > MOST_ARGUMENTS {
            return unsupported(format!("`grouping` with {} arguments", arguments.len()));
        }
        let number = |argument: &ast::Expr| match (resolve(argument), argument) {
            (Ok(Some(key)), _) => Ok(*key.column_numbers().first().expect("it's about a key")),
            (Ok(None), _) => Err(Error::NotGrouped(argument.to_string())),
            (Err(error @ Error::UnknownColumn(_)), ast::Expr::Identifier(name)) => {
                let known = self.names.iter().find(|(other, _)| name.value.eq_ignore_ascii_case(other));
                known.map(|(_, number)| *number).ok_or(error)
            }
            (Err(error), _) => Err(error),
        };
        let numbers = arguments.into_iter().map(number).collect::<Result<Vec<usize>>>()?;
        if self.sets.len() == 1 {
            return Ok(Expr::constant(0, Type::Int32));
        }
        let missing = self.missing();
        let power = |bits: usize| Expr::constant(1 << bits, missing.ty);
        let mut result: Option<Expr> = None;
        // The bits of keys that come after each other are next to each other.
        for part in numbers.chunk_by(|a, b| a + 1 == *b) {
            let bits_after = self.exprs.len() - 1 - part.last().expect("it isn't empty");
            let bits = types::arithmetic(Arithmetic::Divide, missing.clone(), power(bits_after))?;
            let bits = types::arithmetic(Arithmetic::Remainder, bits, power(part.len()))?;
            result = Some(match result {
                Some(before) => types::arithmetic(Arithmetic::Add, types::arithmetic(Arithmetic::Multiply, before, power(part.len()))?, bits)?,
                None => bits,
            });
        }
        types::cast(result.expect("there are some"), Type::Int32)
    }

    /// The groups of all sets, given the plan for the rows and the types of its columns. If the rows depend on some values that a subquery
    /// carries, `values` are these.
    pub fn groups(&self, rows: Plan, types: &[Type], aggregates: &[Aggregate], values: Option<&Values>, context: &Context) -> Plan {
        let groups = |rows: Plan, sets: Vec<KeySet>| grouped(context, rows, self.exprs.clone(), sets, aggregates.to_vec());
        if self.sets.len() == 1 {
            return groups(rows, vec![]);
        }
        let is_total = |set: &KeySet| values.is_some() && set.len() == self.carried;
        let (totals, others): (Vec<KeySet>, Vec<KeySet>) = self.sets.iter().cloned().partition(is_total);
        let Some(values) = values.filter(|_| !totals.is_empty()) else { return groups(rows, others) };
        // All of them read the same rows.
        let rows = if rows.is_about_table() { rows } else { context.stored(Query::of_all(rows, types)) };
        let types: Vec<Type> = self.types().into_iter().chain(aggregates.iter().map(|aggregate| aggregate.ty())).collect();
        let others = (!others.is_empty()).then(|| Query::of_all(groups(rows.clone(), others), &types));
        let totals = totals.iter().map(|set| self.total_for_each(set, rows.clone(), aggregates, values, context));
        let facts = Facts::unknown(types.iter().copied());
        let sides = others.into_iter().chain(totals).map(|query| Side::whole(Origin::Query(context.add(query)), facts.clone())).collect();
        Plan::Scan { origin: Origin::Union { sides, compared: None }, facts }
    }

    /// The groups of a set that has no keys but the values that a subquery carries. Each of the values has a group then, also if there are no
    /// rows for it:
    ///
    /// ```text
    /// values LEFT JOIN (SELECT k, count(*) FROM rows GROUP BY k) ON values.k = k
    /// ```
    fn total_for_each(&self, set: &KeySet, rows: Plan, aggregates: &[Aggregate], values: &Values, context: &Context) -> Query {
        let keys: Vec<Expr> = set.iter().map(|number| self.exprs[*number].clone()).collect();
        let types: Vec<Type> = keys.iter().map(|key| key.ty).chain(aggregates.iter().map(|aggregate| aggregate.ty())).collect();
        let groups = grouped(context, rows, keys, vec![], aggregates.to_vec());
        let groups = context.add(Query::of_all(groups, &types));
        let input = |query: usize, schema: Schema| JoinInput::Table { origin: Origin::Query(query), facts: schema.facts, keeps_order: false };
        let inputs = vec![input(values.query, values.schema()), input(groups, context.schema_of(groups))];
        // Some of the values may follow from the others.
        let (count, first) = (set.len(), values.types.len());
        let same = |(number, ty): (usize, &Type)| values.is_same(number, Expr::column(number, *ty), Expr::column(first + number, *ty));
        let on = types[..count].iter().enumerate().map(same).reduce(types::and);
        let tree = JoinTree::Other { kind: JoinKind::Left, left: Box::new(JoinTree::Table(0)), right: Box::new(JoinTree::Table(1)), on };

        let key = |(number, key): (usize, &Expr)| set.iter().position(|other| *other == number).map_or(Expr::null(key.ty), |position| Expr::column(position, key.ty));
        let aggregates = aggregates.iter().enumerate().map(|(number, aggregate)| {
            let value = Expr::column(first + count + number, aggregate.ty());
            // The count of nothing is 0, and all others are null.
            if aggregate.is_count() { types::first_present(vec![value, Expr::constant(0, aggregate.ty())]) } else { value }
        });
        let columns: Vec<Expr> = self.exprs.iter().enumerate().map(key).chain([missing_keys(self.exprs.len(), set)]).chain(aggregates).collect();
        let names = (0..columns.len()).map(|number| number.to_string()).collect();
        Query::new(Plan::Project { input: Box::new(Plan::Join { inputs, tree }), columns }, names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;
    use sqlparser::{dialect::DuckDbDialect, parser::Parser};

    /// The sets of a query, with their keys as they are written.
    fn sets(group_by: &str) -> String {
        let statement = Parser::parse_sql(&DuckDbDialect, &format!("SELECT 1 FROM t {group_by}")).unwrap().pop().unwrap();
        let ast::Statement::Query(query) = statement else { panic!() };
        let ast::SetExpr::Select(select) = *query.body else { panic!() };
        let GroupBy { keys, sets, .. } = GroupBy::new(&select).unwrap();
        let set = |set: &Vec<usize>| format!("({})", set.iter().map(|key| keys[*key].to_string()).collect::<Vec<_>>().join(" "));
        sets.iter().map(set).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn sets_of_all_kinds() {
        for (group_by, expected) in [
            ("", "()"),
            ("group by ()", "()"),
            ("group by a, b", "(a b)"),
            ("group by (a, b), c", "(a b c)"),
            ("group by rollup (a, b)", "(a b) (a) ()"),
            ("group by rollup ((a, b), c)", "(a b c) (a b) ()"),
            ("group by cube (a, b)", "(a b) (a) (b) ()"),
            ("group by grouping sets ((a, b), c, ())", "(a b) (c) ()"),
            ("group by grouping sets (rollup (a, (b, c)), cube (d), d)", "(a b c) (a) () (d) () (d)"),
            ("group by a, rollup (b), cube (c)", "(a b c) (a b) (a c) (a)"),
        ] {
            assert_eq!(sets(group_by), expected, "{group_by}");
        }
    }

    /// What the numbers of `grouping` are for each set.
    #[test]
    fn missing_keys() {
        let keys = |sets: &[&[usize]]| Keys {
            exprs: (0..3).map(|number| Expr::column(number, Type::Int64)).collect(),
            written: vec![],
            names_of_numbers: BTreeMap::new(),
            names: vec![],
            sets: sets.iter().map(|set| set.iter().copied().collect()).collect(),
            carried: 0,
        };
        assert_eq!(keys(&[&[0, 1, 2]]).types(), [Type::Int64; 3]);
        let keys = keys(&[&[0, 1, 2], &[1]]);
        assert_eq!(keys.types(), [Type::Int64, Type::Int64, Type::Int64, Type::Int32]);
        assert_eq!(keys.missing(), Expr::column(3, Type::Int32));
    }

    #[test]
    fn names_that_are_no_keys() {
        let error = |sql: &str| {
            let schema = Schema::unknown(["a", "b"].into_iter().map(|name| (name.to_string(), Type::Int32)));
            parse(sql, |_| Ok::<_, Error>(schema.clone())).unwrap_err()
        };
        for sql in ["select b from t group by rollup (a)", "select grouping(b) from t group by rollup (a)", "select grouping(a + 1) from t group by a"] {
            assert!(matches!(error(sql), Error::NotGrouped(_)), "{sql}: {:?}", error(sql));
        }
    }
}
