//! What a scan wants of files, for [their readers](Wanted), and what it makes of that. It's the same for all files where the columns have the same types.

use crate::{
    batch::{is_large, stored_columns},
    skipping::best_rows,
};
use backend::Kernel;
use compiler::{Comparison, PipelineColumn, Scan, TextFunction, Type, lists::{ConstantItem, ListKind}};
use extension::{Hints, ListPart, ListQuestion, ListValue, Needs, TextPattern, Wanted, WantedColumn};
use std::sync::OnceLock;

pub struct InFiles {
    pub wanted: Wanted,
    /// For each of these columns, what's made of it: the columns of the query, by number.
    pub outputs: Vec<Vec<usize>>,
    /// Which of the wanted columns each column of the query is made of, and which of its outputs it is. The others aren't in the files, or are calculated from others.
    pub places: Vec<Option<(usize, usize)>>,
    /// Which of its [patterns](Needs::patterns) a column of the query is about, if it only says whether a text of the files matches one.
    pub patterns: Vec<Option<usize>>,
    /// The kernels for functions of JSON that's still [unread](extension::Unread), by column of the query.
    pub of_unread: Vec<OnceLock<Kernel>>,
}

impl InFiles {
    /// Given the types of all columns that the files have.
    pub fn new(scan: &Scan, types: &[Type]) -> InFiles {
        let filtered = scan.read_by_filters();
        let (mut columns, mut all) = (vec![], vec![]);
        for (number, outputs) in stored_columns(&scan.columns) {
            let Some(ty) = types.get(number) else { continue };
            let of = || outputs.iter().map(|output| &scan.columns[*output]);
            let ty = match *ty {
                Type::Decimal { digits, scale } if is_large(*ty, of()) => Type::LargeDecimal { digits, scale },
                ty => ty,
            };
            let needs = Needs { is_for_filters: outputs.iter().any(|output| filtered.contains(output)), ..needs(of()) };
            columns.push(WantedColumn { number, ty, needs });
            all.push(outputs);
        }
        let mut places = vec![None; scan.columns.len()];
        for (number, outputs) in all.iter().enumerate() {
            outputs.iter().enumerate().for_each(|(output, column)| places[*column] = Some((number, output)));
        }
        assert!(scan.enough.is_none() || !scan.is_filtered, "nobody knows how many rows pass a filter");
        let hints = Hints {
            conditions: scan.conditions.clone(),
            text_conditions: scan.text_conditions.clone(),
            key_conditions: scan.key_conditions.clone(),
            text_key_conditions: scan.text_key_conditions.clone(),
            null_conditions: scan.null_conditions.clone(),
            enough: scan.enough,
            best: scan.best_first.as_ref().map(|best| best_rows(best, scan.is_filtered)),
            can_end_early: scan.can_end_early,
        };
        let mut patterns = vec![None; scan.columns.len()];
        for (column, outputs) in columns.iter_mut().zip(&all) {
            for output in outputs {
                if let Some(pattern) = pattern(&scan.columns[*output]) {
                    patterns[*output] = Some(column.needs.patterns.len());
                    column.needs.patterns.push(pattern);
                }
            }
        }
        InFiles { wanted: Wanted { columns, hints }, outputs: all, places, patterns, of_unread: scan.columns.iter().map(|_| OnceLock::new()).collect() }
    }

    /// Whether a column is needed as it is in the file, and nothing else is calculated from the same one. `columns` are those of the query.
    pub fn is_plain(&self, columns: &[PipelineColumn], number: usize) -> bool {
        matches!(self.outputs[number][..], [column] if columns[column].function.is_none())
    }

    /// The columns of the query that need something of this one itself, and not of what another one makes of it. They are in the order of its [questions](Needs::questions).
    pub fn asks(&self, columns: &[PipelineColumn], number: usize) -> impl Iterator<Item = usize> {
        self.outputs[number].iter().copied().filter(|output| columns[*output].of.is_none())
    }

    /// Whether a query only needs values within some JSON. Then it doesn't have to be read as a whole.
    pub fn is_within_json(&self, columns: &[PipelineColumn], number: usize) -> bool {
        self.asks(columns, number).all(|output| columns[output].function.as_ref().is_some_and(|function| function.in_json().is_some()))
    }
}

/// What some functions of the same column need of it.
fn needs<'c>(outputs: impl Iterator<Item = &'c PipelineColumn> + Clone) -> Needs {
    let only_parts = outputs.clone().all(|column| matches!(column.function, Some(TextFunction::IntervalPart { .. })));
    let part = |column: &PipelineColumn| match &column.function {
        Some(TextFunction::List(function)) if column.of.is_none() => function.needs(),
        _ => ListPart::All,
    };
    let lists = outputs.clone().map(part).reduce(ListPart::and).expect("something reads the column");
    // The others are functions of these.
    let questions = outputs.filter(|column| column.of.is_none()).map(question).collect::<Option<_>>().unwrap_or_default();
    Needs { only_parts, lists, questions, ..Needs::ALL }
}

/// The pattern that a column of the query compares a text of the files with, if a format can do that as well.
fn pattern(column: &PipelineColumn) -> Option<TextPattern> {
    let Some(TextFunction::Like(pattern)) = column.function.as_ref().filter(|_| column.of.is_none()) else { return None };
    let parts = pattern.texts()?.into_iter().map(Into::into).collect();
    Some(TextPattern { parts })
}

/// What a column of the query asks about lists, if that's all.
pub fn question(column: &PipelineColumn) -> Option<ListQuestion> {
    let Some(TextFunction::List(function)) = &column.function else { return None };
    let value = |item: &ConstantItem| match item {
        ConstantItem::Number(number) => ListValue::Number(*number),
        ConstantItem::Bytes(text) => ListValue::Text(text.bytes().into()),
    };
    Some(match &function.kind {
        ListKind::Length => ListQuestion::Length,
        ListKind::HasNulls => ListQuestion::HasNulls,
        ListKind::Any(Comparison::Eq, item) if function.can_find(item) => ListQuestion::Has(value(item)),
        ListKind::Position(item) if function.can_find(item) => ListQuestion::PlaceOf(value(item)),
        ListKind::Get(place) => ListQuestion::At(*place),
        ListKind::Has(place) => ListQuestion::IsAt(*place),
        ListKind::Numbers => ListQuestion::Numbers,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, Schema};
    use compiler::Pipelines;

    /// What a query wants of the columns `a`, a list of numbers, `t`, a list of texts, `i`, an interval, `x`, and `v`, a vector.
    fn wanted(sql: &str) -> Vec<WantedColumn> {
        let types = [("a", Type::list(Type::Int64)), ("t", Type::list(Type::Text)), ("i", Type::Interval(compiler::IntervalKind::Parts)), ("x", Type::Int64), ("v", Type::list(Type::Float32))];
        let schema = Schema::unknown(types.map(|(name, ty)| (name.to_string(), ty)));
        let query = compiler::parse(sql, |_| Ok::<_, Error>(schema.clone())).unwrap();
        InFiles::new(&Pipelines::new(&query.plan, compiler::Hashing::default()).unwrap().scan, &types.map(|(_, ty)| ty)).wanted.columns
    }

    #[test]
    fn only_what_is_needed_of_lists() {
        use ListQuestion::*;
        let of = |sql: &str| {
            let [WantedColumn { needs, .. }] = &wanted(sql)[..] else { panic!("{sql} is about one column") };
            (needs.lists, needs.questions.clone())
        };
        assert_eq!(of("SELECT a FROM t"), (ListPart::All, vec![]));
        assert_eq!(of("SELECT len(a) FROM t"), (ListPart::Count, vec![Length]));
        let (part, questions) = of("SELECT a[2], len(a) FROM t");
        assert!(part == ListPart::All && questions.contains(&At(2)) && questions.contains(&Length));
        assert_eq!(of("SELECT a[3], a[1] FROM t").0, ListPart::First(3));
        assert_eq!(of("SELECT a[-2] FROM t").0, ListPart::Last(2));
        assert_eq!(of("SELECT count(*) FROM t WHERE 5 = ANY(a)").1, [Has(ListValue::Number(5))]);
        assert_eq!(of("SELECT list_position(t, 'x') FROM t").1, [PlaceOf(ListValue::Text(b"x"[..].into()))]);
        // Functions of answers aren't questions of their own, and others need the whole list.
        assert!(of("SELECT upper(t[1]) FROM t").1.contains(&At(1)));
        assert_eq!(of("SELECT list_sort(a), a[1] FROM t"), (ListPart::All, vec![]));
        // Distances only need the numbers, unless something else needs the list.
        for function in ["list_distance(v, [1, 2.5])", "list_dot_product(v, v)", "list_cosine_distance([1.2e-05, 2], v)", "v::FLOAT[2] <-> [1, 2.5]", "v::vector(2) <=> '[1, 2.5]'", "TRY_CAST(v AS FLOAT[2]) <#> [1, 2.5]::FLOAT[2]"] {
            for sql in ["SELECT {} FROM t", "SELECT max({}) FROM t", "SELECT 1 FROM t WHERE {} < 0.5", "SELECT 1 FROM t ORDER BY {} LIMIT 10"] {
                let sql = sql.replace("{}", function);
                assert!(ListQuestion::are_about_vectors(&of(&sql).1), "{sql} asks for {:?}", of(&sql).1);
            }
        }
        assert_eq!(of("SELECT v FROM t ORDER BY list_distance(v, [1, 2.5]) LIMIT 10").1, []);
    }

    #[test]
    fn patterns_for_the_format() {
        let of = |sql: &str| {
            let columns = InFiles::new(&Pipelines::new(&compiler::parse(sql, |_| Ok::<_, Error>(Schema::unknown([("s".to_string(), Type::Text)]))).unwrap().plan, compiler::Hashing::default()).unwrap().scan, &[Type::Text]).wanted.columns;
            let [WantedColumn { needs, .. }] = &columns[..] else { panic!("{sql} is about one column") };
            let mut patterns: Vec<String> = needs.patterns.iter().map(|TextPattern { parts }| parts.iter().map(|part| String::from_utf8_lossy(part)).collect::<Vec<_>>().join("|")).collect();
            patterns.sort();
            patterns
        };
        assert_eq!(of("SELECT s FROM t WHERE s LIKE '%x%' OR s NOT LIKE 'a%b%%c'"), ["a|b|c", "|x|"]);
        assert_eq!(of("SELECT s LIKE '%x\\%%', contains(s, 'y'), starts_with(s, 'z') FROM t"), ["z|", "|x%|", "|y|"]);
        // Comparisons, what only the engine knows, and functions of other functions.
        assert_eq!(of("SELECT s LIKE 'x', s LIKE '%_x%', s ILIKE '%x%', upper(s) LIKE '%X%' FROM t"), Vec::<String>::new());
    }

    #[test]
    fn filters_and_intervals() {
        let columns = wanted("SELECT extract(month FROM i), len(a) FROM t WHERE x > 5");
        let of = |number: usize| &columns.iter().find(|column| column.number == number).expect("it's needed").needs;
        assert_eq!([0, 2, 3].map(|number| (of(number).is_for_filters, of(number).only_parts)), [(false, false), (false, true), (true, false)]);
        assert!(!wanted("SELECT i, extract(month FROM i) FROM t")[0].needs.only_parts);
    }
}
