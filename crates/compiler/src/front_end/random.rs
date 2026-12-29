//! `random()`, `uuid()`, and samples of a table.
//!
//! There's no generator. A random number is calculated from the number of the row, the number of the call, and a seed for the whole statement:
//!
//! ```text
//! SELECT random(), random() FROM t        →  SELECT numbered random(1), numbered random(2) FROM t
//! ```
//!
//! So it's an expression like any other. All copies of a call return the same, wherever the optimizer moves them, and also if some rows are read twice.
//!
//! Tables have a [column](crate::Schema::numbers_rows) with a number for each row. A pair of a join has those of both sides, and a group has its keys. Subqueries in `FROM` pass the
//! numbers of their own rows on in one more column, but only if a random number around them needs it:
//!
//! ```text
//! SELECT random() FROM (SELECT x FROM t LIMIT 5) AS q
//! SELECT numbered random(1) FROM (SELECT x, number of the row(0) FROM t LIMIT 5) AS q
//! ```
//!
//! In the result of `DISTINCT` and `UNION`, no two rows are the same, so all of their columns together tell them apart.
//!
//! If a subquery depends on the rows around it, it runs again for each of them, so the numbers of these are a part of it as well. They have a [name](name_of_row) like any other
//! column from outside. In `(SELECT name FROM names WHERE t.x = t.x ORDER BY random() LIMIT 1)`, that's what makes a difference.
//!
//! A sample is a subquery: `t TABLESAMPLE 10%` is `(SELECT * FROM t WHERE random() < 0.1) AS t`.

use super::{
    expression::{Scope, integer},
    statement::{TableNames, parsed},
    subqueries::id,
    types::{self, float, float_calculation}, unsigned, unsupported,
    walk::{walk, walk_mut},
};
use crate::{Arithmetic, Expr, Result, RowFunction, SubqueryId, Type, random_bits};
use sqlparser::{
    ast::{self, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectNamePart, SelectItem, SetExpr, SetOperator, SetQuantifier, TableAlias, TableFactor, Visitor, VisitorMut},
    keywords::Keyword,
    tokenizer::{Location, Token, TokenWithSpan},
};
use std::{collections::{HashMap, HashSet}, hash::{BuildHasher, RandomState}, ops::ControlFlow};

/// All of these functions.
const FUNCTIONS: [&str; 4] = ["random", "uuid", "gen_random_uuid", "uuidv4"];

/// What comes before the name of one once it has a number.
const NUMBERED: &str = "numbered ";

/// A function without any row of its own, and the column that a subquery passes it on with. The argument tells the sides of a `UNION ALL` apart.
pub const ROW: &str = "number of the row";

// ---- Calls get numbers ----

/// Gives a number to each call, before anything makes copies of it. Returns the last seed that `setseed` sets, if there is one.
///
/// If something in `GROUP BY` or `ORDER BY` is written like an item of the `SELECT`, it's the same call. So `SELECT random() FROM t ORDER BY random()` is sorted, as in PostgreSQL and
/// DuckDB.
pub fn number_calls(query: &mut ast::Query) -> Option<f64> {
    let mut calls = Calls::default();
    _ = walk_mut(query, &mut calls);
    calls.seed
}

#[derive(Default)]
struct Calls {
    count: usize,
    seed: Option<f64>,
}

/// The name of a function that has nothing after its brackets.
fn name_of(function: &ast::Function) -> Option<&str> {
    match &function.name.0[..] {
        [ObjectNamePart::Identifier(name)] if name.quote_style.is_none() && function.over.is_none() => Some(&name.value),
        _ => None,
    }
}

fn is_call(function: &ast::Function, name: &str) -> bool {
    name_of(function).is_some_and(|own| own.eq_ignore_ascii_case(name))
}

/// Whether this is what one of the functions is called.
fn is_function(name: &str) -> bool {
    FUNCTIONS.iter().any(|function| function.eq_ignore_ascii_case(name))
}

/// The arguments of a function, if they're all there is within its brackets.
fn arguments(function: &ast::Function) -> Option<&[FunctionArg]> {
    if let FunctionArguments::List(list) = &function.args && list.clauses.is_empty() { Some(&list.args) } else { None }
}

/// Whether it's a call that has no number yet.
fn is_original(expr: &ast::Expr) -> bool {
    let ast::Expr::Function(function) = expr else { return false };
    name_of(function).is_some_and(is_function) && arguments(function).is_some_and(<[_]>::is_empty)
}

/// Whether it's one that has a number, so that it makes something random from the current row.
pub fn is_numbered(expr: &ast::Expr) -> bool {
    matches!(expr, ast::Expr::Function(function) if name_of(function).is_some_and(|name| name.starts_with(NUMBERED)))
}

/// The number of the current row, see [`row`].
pub fn current_row() -> ast::Expr {
    call(ROW, [number(0)])
}

/// For texts that people see.
pub fn without_numbers(text: String) -> String {
    let mut parts = text.split(NUMBERED);
    let mut result = parts.next().unwrap_or_default().to_string();
    for part in parts {
        match (part.split_once('('), part.split_once(')')) {
            (Some((name, _)), Some((_, rest))) if is_function(name) => result += &format!("{name}(){rest}"),
            // It's something else that starts like that.
            _ => result += &format!("{NUMBERED}{part}"),
        }
    }
    result
}

/// Gives other numbers to the calls in a copy of an expression that isn't the first one.
pub fn as_other_calls(expr: &mut ast::Expr, copy: usize) {
    struct Change(usize);
    impl VisitorMut for Change {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
            if is_numbered(expr)
                && let ast::Expr::Function(function) = expr
                && let FunctionArguments::List(list) = &mut function.args
                && let [FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))] = &mut list.args[..]
            {
                *argument = number(integer(argument).expect("it was added as a number") + ((self.0 as i128) << 32));
            }
            ControlFlow::Continue(())
        }
    }
    if copy > 0 {
        _ = walk_mut(expr, &mut Change(copy));
    }
}

fn number(value: impl ToString) -> ast::Expr {
    ast::Expr::value(ast::Value::Number(value.to_string(), false))
}

/// A call of one of the functions here.
fn call(name: &str, arguments: impl IntoIterator<Item = ast::Expr>) -> ast::Expr {
    let args = arguments.into_iter().map(|argument| FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))).collect();
    ast::Expr::Function(ast::Function {
        name: vec![Ident::new(name)].into(),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(ast::FunctionArgumentList { duplicate_treatment: None, args, clauses: vec![] }),
        within_group: vec![],
        filter: None,
        null_treatment: None,
        over: None,
    })
}

/// Whether there's a call anywhere in it.
fn has_call(part: &impl ast::Visit) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if is_original(expr) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    walk(part, &mut Find).is_break()
}

impl VisitorMut for Calls {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
        let SetExpr::Select(select) = &mut *query.body else { return ControlFlow::Continue(()) };
        let mut known: Vec<(String, ast::Expr)> = vec![];
        for item in select.projection.iter_mut().filter(|item| has_call(*item)) {
            let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) = item else { continue };
            let written = expr.to_string();
            _ = walk_mut(expr, self);
            known.push((written, expr.clone()));
        }
        if known.is_empty() {
            return ControlFlow::Continue(());
        }
        let as_in_items = |key: &mut ast::Expr| {
            if has_call(key) && let Some((_, expr)) = known.iter().find(|(written, _)| *written == key.to_string()) {
                *key = expr.clone();
            }
        };
        if let ast::GroupByExpr::Expressions(keys, _) = &mut select.group_by {
            keys.iter_mut().for_each(as_in_items);
        }
        if let Some(ast::Distinct::On(keys)) = &mut select.distinct {
            keys.iter_mut().for_each(as_in_items);
        }
        if let Some(ast::OrderBy { kind: ast::OrderByKind::Expressions(keys), .. }) = &mut query.order_by {
            keys.iter_mut().map(|key| &mut key.expr).for_each(as_in_items);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
        let is_original = is_original(expr);
        let ast::Expr::Function(function) = &*expr else { return ControlFlow::Continue(()) };
        if is_original {
            self.count += 1;
            *expr = call(&format!("{NUMBERED}{}", function.name), [number(self.count)]);
        } else if is_call(function, "setseed") && let Some([FunctionArg::Unnamed(FunctionArgExpr::Expr(value))]) = arguments(function) {
            self.seed = constant(value).or(self.seed);
        }
        ControlFlow::Continue(())
    }
}

// ---- Views ----

/// Copies of views. As in the other engines, one with a random number has other rows each time it's used, unlike a name from `WITH`. So each use needs a view of its own.
pub struct Copies<'a> {
    /// The views with random numbers, by their names in lowercase.
    views: HashMap<&'a str, &'a ast::Query>,
    /// Those that something has used already.
    used: HashSet<&'a str>,
    count: usize,
}

/// One of them.
pub struct CopyOfView<'a> {
    pub name: String,
    pub of: &'a str,
    pub query: ast::Query,
}

impl<'a> Copies<'a> {
    /// More of them would only be possible with views that use others twice, many times over. From then on, they share one.
    const MOST: usize = 1000;

    /// Copies are as if they were written this many lines later, because everything in a statement needs a place of its own.
    const LINES: u64 = 1_000_000;

    /// Given all views that a statement needs, each of them after those that it uses, with their names in lowercase and the tables that they use.
    pub fn new(views: impl Iterator<Item = (&'a str, &'a ast::Query, &'a [String])>) -> Self {
        let mut random: HashMap<&str, &ast::Query> = HashMap::new();
        for (name, query, tables) in views {
            if has_call(query) || has_sample(query) || tables.iter().any(|table| random.contains_key(&table[..])) {
                random.insert(name, query);
            }
        }
        Copies { views: random, used: HashSet::new(), count: 0 }
    }

    /// Makes sure that the query uses views that nothing else uses. Returns the new ones, in the order in which they need each other.
    pub fn separate(&mut self, query: &mut ast::Query) -> Vec<CopyOfView<'a>> {
        struct Separate<'c, 'a> {
            copies: &'c mut Copies<'a>,
            new: Vec<CopyOfView<'a>>,
        }
        impl VisitorMut for Separate<'_, '_> {
            type Break = ();

            fn pre_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
                let TableFactor::Table { name, alias, args: None, .. } = table else { return ControlFlow::Continue(()) };
                let [ObjectNamePart::Identifier(name)] = &mut name.0[..] else { return ControlFlow::Continue(()) };
                let Some((of, query)) = self.copies.views.get_key_value(&name.value.to_lowercase()[..]).map(|(of, query)| (*of, *query)) else { return ControlFlow::Continue(()) };
                if self.copies.used.insert(of) || self.copies.count == Copies::MOST {
                    return ControlFlow::Continue(());
                }
                self.copies.count += 1;
                let new_name = format!("{of} (copy {})", self.copies.count);
                let mut query = query.clone();
                _ = walk_mut(&mut query, &mut Later(self.copies.count as u64 * Copies::LINES));
                self.new.extend(self.copies.separate(&mut query));
                self.new.push(CopyOfView { name: new_name.clone(), of, query });
                alias.get_or_insert_with(|| TableAlias { explicit: true, name: name.clone(), columns: vec![], at: None });
                *name = Ident { quote_style: Some('"'), value: new_name, ..name.clone() };
                ControlFlow::Continue(())
            }
        }
        // If a name from `WITH` hides a view, it's not worth it to find out what each use means.
        if self.views.is_empty() || self.hides_any(query) {
            return vec![];
        }
        let mut separate = Separate { copies: self, new: vec![] };
        _ = walk_mut(query, &mut separate);
        separate.new
    }

    fn hides_any(&self, query: &ast::Query) -> bool {
        struct Find<'c, 'a>(&'c Copies<'a>);
        impl Visitor for Find<'_, '_> {
            type Break = ();

            fn pre_visit_query(&mut self, query: &ast::Query) -> ControlFlow<()> {
                let is_view = |named: &ast::Cte| self.0.views.contains_key(&named.alias.name.value.to_lowercase()[..]);
                if query.with.iter().flat_map(|with| &with.cte_tables).any(is_view) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            }
        }
        walk(query, &mut Find(self)).is_break()
    }
}

/// Moves everything this many lines down.
struct Later(u64);

impl VisitorMut for Later {
    type Break = ();

    fn pre_visit_select(&mut self, select: &mut ast::Select) -> ControlFlow<()> {
        select.select_token.0.span.start.line += self.0;
        ControlFlow::Continue(())
    }

    fn pre_visit_ident(&mut self, name: &mut Ident) -> ControlFlow<()> {
        name.span.start.line += self.0;
        ControlFlow::Continue(())
    }
}

fn has_sample(query: &ast::Query) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_table_factor(&mut self, table: &TableFactor) -> ControlFlow<()> {
            let is_sample = matches!(table, TableFactor::Table { sample: Some(_), .. } | TableFactor::Derived { sample: Some(_), .. });
            if is_sample { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    walk(query, &mut Find).is_break()
}

// ---- Rows get numbers ----

/// Makes sure that the rows of all tables that a random number is about have something that tells them apart. `new_place` returns one that nothing else has.
pub fn number_rows(query: &mut ast::Query, new_place: &mut dyn FnMut() -> Location) {
    if !needs_rows(query) {
        return;
    }
    let mut named = HashSet::new();
    loop {
        let mut rows = Rows { subqueries: TableNames::subqueries_in(query), named, used: HashSet::new(), has_changed: false, new_place };
        _ = walk_mut(query, &mut rows);
        // What's in `WITH` comes before its uses, so it only gets its column in the next round.
        if !rows.has_changed && rows.used.is_subset(&rows.named) {
            return;
        }
        named = rows.used;
    }
}

/// Whether there's a random number in it, or a row that something around it needs. It can also be in a subquery, because that may depend on the rows here.
pub fn needs_rows(part: &impl ast::Visit) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if is_numbered(expr) || matches!(expr, ast::Expr::Function(function) if is_call(function, ROW)) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    walk(part, &mut Find).is_break()
}

struct Rows<'a> {
    /// The subqueries from `WITH` that names in `FROM` stand for, by the places of these. In a recursion, that can also be the one around it. Then each round makes new numbers from
    /// those of the round before.
    subqueries: HashMap<Location, SubqueryId>,
    /// Those of them whose rows need numbers, as far as that was known before.
    named: HashSet<SubqueryId>,
    /// All of these that were found so far.
    used: HashSet<SubqueryId>,
    has_changed: bool,
    new_place: &'a mut dyn FnMut() -> Location,
}

fn row_of(side: usize) -> SelectItem {
    SelectItem::ExprWithAlias { expr: call(ROW, [number(side)]), alias: Ident::with_quote('"', ROW) }
}

impl VisitorMut for Rows<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
        for ast::Cte { query, .. } in query.with.iter_mut().flat_map(|with| &mut with.cte_tables) {
            if self.named.contains(&id(query)) {
                self.pass_on(query);
            }
        }
        if let SetExpr::Select(select) = &mut *query.body && (needs_rows(&**select) || needs_rows(&query.order_by)) {
            for ast::TableWithJoins { relation, joins } in &mut select.from {
                self.number_table(relation);
                joins.iter_mut().for_each(|join| self.number_table(&mut join.relation));
            }
        }
        ControlFlow::Continue(())
    }
}

impl Rows<'_> {
    fn number_table(&mut self, table: &mut TableFactor) {
        match table {
            TableFactor::Table { name, .. } => {
                if let [ObjectNamePart::Identifier(name)] = &name.0[..] && let Some(subquery) = self.subqueries.get(&name.span.start) {
                    self.used.insert(*subquery);
                }
            }
            TableFactor::Derived { subquery, .. } => self.pass_on(subquery),
            // The places of the values are a column as well, which isn't a part of `*`.
            TableFactor::UNNEST { with_ordinality: false, with_offset, .. } => *with_offset = true,
            TableFactor::NestedJoin { table_with_joins, .. } => {
                self.number_table(&mut table_with_joins.relation);
                table_with_joins.joins.iter_mut().for_each(|join| self.number_table(&mut join.relation));
            }
            _ => {}
        }
    }

    /// Adds a column with a number for each row to the result of a subquery, unless its other columns already tell them apart.
    fn pass_on(&mut self, query: &mut ast::Query) {
        match &mut *query.body {
            SetExpr::Select(select) if has_different_rows(select) || has_row(select) => {}
            SetExpr::Select(select) => {
                select.projection.push(row_of(0));
                self.has_changed = true;
            }
            SetExpr::SetOperation { op: SetOperator::Union, set_quantifier: SetQuantifier::All | SetQuantifier::AllByName, .. } => {
                let mut sides = 0;
                self.pass_on_sides(&mut query.body, &mut sides);
            }
            SetExpr::SetOperation { set_quantifier: SetQuantifier::All | SetQuantifier::AllByName, .. } | SetExpr::Values(_) => {
                let count = parsed("SELECT row_number() OVER ()");
                let SetExpr::Select(count) = *count.body else { unreachable!("it's a `SELECT`") };
                let Some(SelectItem::UnnamedExpr(expr)) = count.projection.into_iter().next() else { unreachable!("it has one item") };
                self.wrap(query, SelectItem::ExprWithAlias { expr, alias: Ident::with_quote('"', ROW) });
            }
            _ => {}
        }
    }

    /// Each side of a `UNION ALL` needs the column.
    fn pass_on_sides(&mut self, side: &mut SetExpr, sides: &mut usize) {
        match side {
            SetExpr::SetOperation { op: SetOperator::Union, set_quantifier: SetQuantifier::All | SetQuantifier::AllByName, left, right } => {
                self.pass_on_sides(left, sides);
                self.pass_on_sides(right, sides);
            }
            SetExpr::Query(query) => {
                *sides += 1;
                match &mut *query.body {
                    SetExpr::Select(select) if has_row(select) => {}
                    SetExpr::Select(select) if !has_different_rows(select) => {
                        select.projection.push(row_of(*sides));
                        self.has_changed = true;
                    }
                    _ => self.wrap(query, row_of(*sides)),
                }
            }
            _ => unreachable!("all sides are queries by now"),
        }
    }

    /// Turns a query into `SELECT *, ... FROM (query)`.
    fn wrap(&mut self, query: &mut ast::Query, item: SelectItem) {
        let mut all = parsed("SELECT * FROM (SELECT 1)");
        let SetExpr::Select(select) = &mut *all.body else { unreachable!("it's a `SELECT`") };
        select.select_token.0.span.start = (self.new_place)();
        select.projection.push(item);
        let TableFactor::Derived { subquery, .. } = &mut select.from[0].relation else { unreachable!("it's a subquery") };
        std::mem::swap(&mut **subquery, query);
        *query = *all;
        self.has_changed = true;
    }
}

/// Whether no two rows of the result can be the same.
fn has_different_rows(select: &ast::Select) -> bool {
    matches!(select.distinct, Some(ast::Distinct::Distinct)) || matches!(select.group_by, ast::GroupByExpr::All(_))
}

/// Whether the column was added already.
fn has_row(select: &ast::Select) -> bool {
    matches!(select.projection.last(), Some(SelectItem::ExprWithAlias { alias, .. }) if alias.value == ROW)
}

// ---- Seeds ----

/// One that nobody can know before.
pub fn any_seed() -> i64 {
    // Each of these starts with other numbers from the system.
    RandomState::new().hash_one(0) as i64
}

/// The seed of a statement, given the one before it, and what `setseed` says in there.
pub fn next_seed(last: i64, set: Option<f64>) -> i64 {
    set.map_or(random_bits(last, 1), |seed| random_bits(seed.to_bits() as i64, 0))
}

// ---- What the functions return ----

/// Whether this has added the function.
pub fn is_internal(name: &str) -> bool {
    name == ROW || name.starts_with(NUMBERED)
}

/// The value of such a function.
pub fn value(name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let mut row = row(scope)?;
    if name != ROW && let Some(outer) = scope.outer_row()? {
        row = with(row, outer);
    }
    let argument = |number: usize| integer(&arguments[number]).expect("it was added as a number") as i64;
    if name == ROW {
        return Ok(match argument(0) {
            0 => row,
            side => bits(row, side),
        });
    }
    let seed = arguments.get(1).map_or(scope.around().context.seed, |_| argument(1));
    if name != format!("{NUMBERED}random") {
        // Nothing else has these numbers.
        let halves = [argument(0), !argument(0)].map(|half| bits(row.clone(), random_bits(half, seed)));
        return Ok(Expr::of_row(RowFunction::Uuid, halves.into()));
    }
    // A float has room for 53 bits, so all of them are equally far apart.
    let bits = types::calculation(Arithmetic::And, bits(row, random_bits(argument(0), seed)), types::long((1 << f64::MANTISSA_DIGITS) - 1), Type::Int64);
    Ok(float_calculation(Arithmetic::Multiply, types::cast(bits, Type::Float64)?, float(1.0 / (1_u64 << f64::MANTISSA_DIGITS) as f64, Type::Float64)))
}

/// A number that only depends on some values, if there are any.
pub fn number_for(values: Vec<Expr>) -> Result<Vec<Expr>> {
    if values.is_empty() { Ok(vec![]) } else { Ok(vec![unsigned::bits(types::hash(values)?)]) }
}

fn bits(of: Expr, key: i64) -> Expr {
    types::constant(&of).map_or_else(|| of.random(key), |number| types::long(random_bits(number, key)))
}

/// A number for the current row. No other one has the same, or only so rarely that nobody notices. Without any rows, it's 0.
pub fn row(scope: &mut dyn Scope) -> Result<Expr> {
    let place = scope.around().level.and_then(|level| level.place());
    let parts = scope.rows()?.into_iter().chain(place);
    // An outer join may have no row of a table.
    let parts = parts.map(|part| types::first_present(vec![part, types::long(-1)]));
    Ok(parts.reduce(with).unwrap_or(types::long(0)))
}

/// A number for a pair of rows, given those of both.
fn with(row: Expr, other: Expr) -> Expr {
    types::calculation(Arithmetic::Xor, bits(row, 0), other, Type::Int64)
}

/// What subqueries call the row of the query around them. Nobody can write that, because quotes are a part of the name then.
pub fn name_of_row() -> ast::Expr {
    ast::Expr::Identifier(Ident::new(ROW))
}

pub fn is_row(name: &ast::Expr) -> bool {
    matches!(name, ast::Expr::Identifier(name) if name.quote_style.is_none() && name.value == ROW)
}

/// What that name stands for: the current row, together with the one around it if this depends on that as well.
pub fn any_row(scope: &mut dyn Scope) -> Result<Expr> {
    let own = row(scope)?;
    Ok(match scope.outer_row()? {
        Some(outer) => with(own, outer),
        None => own,
    })
}

/// The value of a constant number.
fn constant(number: &ast::Expr) -> Option<f64> {
    match number {
        ast::Expr::Nested(inner) => constant(inner),
        ast::Expr::UnaryOp { op: ast::UnaryOperator::Minus, expr } => Some(-constant(expr)?),
        ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Number(digits, false), .. }) => digits.parse().ok(),
        _ => None,
    }
}

/// `setseed`. The statement has the seed already, so it only has to be a possible one.
pub fn set_seed(expr: &ast::Expr, value: &ast::Expr) -> Result<Expr> {
    match constant(value) {
        Some(-1.0..=1.0) => Ok(Expr::null(Type::Int32)),
        Some(_) => unsupported(format!("`{expr}`, because a seed is a number from -1 to 1")),
        None => unsupported(format!("`{expr}`, because a seed has to be a constant number")),
    }
}

// ---- Samples ----

/// Writes `TABLESAMPLE 10%` as `TABLESAMPLE 10 PERCENT`, and `RESERVOIR (10 ROWS)` as `(10 ROWS)`, which is all that the parser knows.
pub fn with_simple_samples(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let is_word = |token: &Token, keyword: &str| matches!(token, Token::Word(word) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(keyword));
    let mut result: Vec<TokenWithSpan> = Vec::with_capacity(tokens.len());
    let mut in_sample = false;
    for token in tokens {
        match &token.token {
            Token::Word(word) if word.keyword == Keyword::TABLESAMPLE => in_sample = true,
            word if in_sample && is_word(word, "reservoir") => continue,
            Token::Mod if in_sample => {
                result.push(TokenWithSpan::new(Token::make_keyword("PERCENT"), token.span));
                in_sample = false;
                continue;
            }
            Token::Whitespace(_) | Token::LParen | Token::Number(..) => {}
            Token::Word(word) if matches!(word.keyword, Keyword::BERNOULLI | Keyword::SYSTEM) => {}
            _ => in_sample = false,
        }
        result.push(token);
    }
    result
}

/// Turns samples of tables into subqueries.
pub fn samples_as_subqueries(query: &mut ast::Query, new_place: &mut dyn FnMut() -> Location) -> Result<()> {
    struct Samples<'a> {
        new_place: &'a mut dyn FnMut() -> Location,
        result: Result<()>,
    }
    impl VisitorMut for Samples<'_> {
        type Break = ();

        fn post_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
            let (TableFactor::Table { sample, .. } | TableFactor::Derived { sample, .. }) = table else { return ControlFlow::Continue(()) };
            let Some(ast::TableSampleKind::AfterTableAlias(sample) | ast::TableSampleKind::BeforeTableAlias(sample)) = sample.take() else { return ControlFlow::Continue(()) };
            self.result = as_subquery(table, &sample, (self.new_place)());
            if self.result.is_err() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    let mut samples = Samples { new_place, result: Ok(()) };
    _ = walk_mut(query, &mut samples);
    samples.result
}

/// As in PostgreSQL, a number after `BERNOULLI` or `SYSTEM` is a percentage. Without one of them, it's a number of rows, as in DuckDB. Both of them look at each row on its own.
fn as_subquery(table: &mut TableFactor, sample: &ast::TableSample, place: Location) -> Result<()> {
    let ast::TableSample { modifier: ast::TableSampleModifier::TableSample, name, quantity: Some(ast::TableSampleQuantity { value, unit, .. }), seed, bucket: None, offset: None } = sample else {
        return unsupported(sample);
    };
    let has_method = match name {
        None => false,
        Some(ast::TableSampleMethod::Bernoulli | ast::TableSampleMethod::System) => true,
        Some(_) => return unsupported(sample),
    };
    // All calls with the same seed return the same.
    let random = match seed {
        Some(ast::TableSampleSeed { value, .. }) => match constant(&ast::Expr::Value(value.clone())) {
            Some(seed) => call(&format!("{NUMBERED}random"), [number(0), number(seed.to_bits() as i64)]),
            None => return unsupported(sample),
        },
        None => call("random", []),
    };
    let is_percentage = unit.as_ref().map_or(has_method, |unit| *unit == ast::TableSampleUnit::Percent);
    let mut subquery = if is_percentage {
        let Some(percentage @ 0.0..=100.0) = constant(value) else { return unsupported(format!("`{sample}`, because a percentage is a number from 0 to 100")) };
        let mut subquery = parsed("SELECT * FROM t WHERE true");
        let SetExpr::Select(select) = &mut *subquery.body else { unreachable!("it's a `SELECT`") };
        select.selection = Some(ast::Expr::BinaryOp { left: Box::new(random), op: ast::BinaryOperator::Lt, right: Box::new(number(percentage / 100.0)) });
        subquery
    } else {
        let mut subquery = parsed("SELECT * FROM t ORDER BY true LIMIT 1");
        let Some(ast::OrderBy { kind: ast::OrderByKind::Expressions(keys), .. }) = &mut subquery.order_by else { unreachable!("it's sorted") };
        keys[0].expr = random;
        subquery.limit_clause = Some(ast::LimitClause::LimitOffset { limit: Some(value.clone()), offset: None, limit_by: vec![] });
        subquery
    };
    let SetExpr::Select(select) = &mut *subquery.body else { unreachable!("it's a `SELECT`") };
    select.select_token.0.span.start = place;
    let own_name = |name: &ast::ObjectName| {
        let name = name.0.last().and_then(|part| part.as_ident()).map(|name| &name.value[..]).unwrap_or_default();
        // The same as for the table itself.
        let file = name.rsplit('/').next().and_then(|file| file.split('.').next()).unwrap_or(name);
        TableAlias { explicit: true, name: Ident::with_quote('"', file), columns: vec![], at: None }
    };
    let alias = match table {
        TableFactor::Table { name, alias, .. } => Some(alias.take().unwrap_or_else(|| own_name(name))),
        TableFactor::Derived { alias, .. } => alias.take(),
        _ => None,
    };
    std::mem::swap(&mut select.from[0].relation, table);
    *table = TableFactor::Derived { lateral: false, subquery, alias, sample: None };
    Ok(())
}
