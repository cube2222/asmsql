//! Runs random pipelines in the slow interpreter for loops, in the one for instructions, which also
//! checks all memory accesses, and as machine code.

use backend::{Kernel, Pool};
use compiler::*;
use std::{collections::BTreeMap, ops::Range};

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
        z ^ z >> 31
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }

    /// Between the column's smallest and largest value.
    fn value(&mut self, column: &Column) -> i64 {
        match self.below(4) {
            _ if column.max < 100 => self.below(10) as i64 - 5,
            _ if column.ty == Type::Float && self.below(2) == 0 => self.pick(&FLOATS).to_bits() as i64,
            0 => self.below(10) as i64 - 5,
            1 => self.pick(&[column.min, column.min + 1, column.max - 1, column.max]),
            _ => self.next() as i64 >> if column.ty.stored() == ColumnType::Int32 { 32 } else { 0 },
        }
    }
}

/// The last one is the NaN whose bits are the closest to those of negative infinity.
const FLOATS: [f64; 11] = [
    0.0, -0.0, 1.5, -1.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN, f64::MIN, f64::MIN_POSITIVE,
    f64::from_bits(0xfff0_0000_0000_0001),
];

const OPS: [Comparison; 6] =
    [Comparison::Eq, Comparison::Ne, Comparison::Lt, Comparison::Le, Comparison::Gt, Comparison::Ge];

fn schema(random: &mut Random) -> Schema {
    let columns = (0..1 + random.below(6)).map(|i| {
        let ty = random.pick(&[Type::Int32, Type::Int64]);
        let mut column = Column::new(format!("c{i}"), ty, random.below(2) == 0);
        if random.below(2) == 0 {
            // So that sums certainly fit, and rows share groups.
            (column.min, column.max) = (-5, 5);
        }
        column
    });
    let columns = columns.collect();
    Schema { rows: random.pick(&[1000, 1 << 31, 1 << 33]), columns, unsupported: vec![] }
}

fn compare(random: &mut Random, column: Expr, constant: i64) -> Expr {
    let constant = Expr::constant(constant, column.ty);
    let [left, right] = if random.below(2) == 0 { [column, constant] } else { [constant, column] };
    Expr::compare(random.pick(&OPS), left, right)
}

fn plan(random: &mut Random, schema: &Schema, grouped: bool) -> Plan {
    let count = schema.columns.len();
    let column = |number: usize| Expr::column(number, schema.columns[number].ty);
    let aggregates = (0..random.below(6) + !grouped as usize).map(|_| match random.below(4) {
        0 => Aggregate::CountRows,
        _ => Aggregate::Sum(column(random.below(count))),
    });
    let mut aggregates: Vec<Aggregate> = aggregates.collect();
    aggregates.dedup();
    let mut keys = vec![];
    if grouped {
        let first = random.below(count);
        keys.extend((0..1 + random.below(3.min(count))).map(|i| column((first + i) % count)));
    }

    let input = scan(random, schema);
    let columns: Vec<Expr> = keys.iter().map(|k| k.ty).chain(aggregates.iter().map(|a| a.ty())).enumerate().map(|(i, ty)| Expr::column(i, ty)).collect();
    let mut plan = Plan::Aggregate { input: Box::new(input), keys, aggregates };
    if random.below(2) == 0 {
        let (column, constant) = (random.pick(&columns), random.below(12) as i64 - 4);
        plan = Plan::Filter { input: Box::new(plan), predicate: compare(random, column, constant) };
    }
    ending(random, plan, &columns)
}

/// The table, usually with a filter.
fn scan(random: &mut Random, schema: &Schema) -> Plan {
    let input = Plan::Scan { schema: schema.clone() };
    let filtered = random.below(schema.columns.len());
    let column = &schema.columns[filtered];
    if random.below(5) == 0 || column.ty == Type::Float {
        return input;
    }
    let constant = random.value(column);
    Plan::Filter { input: Box::new(input), predicate: compare(random, Expr::column(filtered, column.ty), constant) }
}

/// Adds the rest of a query, which often sorts the rows.
fn ending(random: &mut Random, mut plan: Plan, columns: &[Expr]) -> Plan {
    if random.below(4) > 0 {
        let count = 1 + random.below(4);
        let key = |_| {
            let column = random.pick(columns);
            let expr = if column.ty != Type::Float && random.below(6) == 0 { compare(random, column, 1) } else { column };
            SortKey { expr, descending: random.below(2) == 0, nulls_first: random.below(2) == 0 }
        };
        let keys = (0..count).map(key).collect();
        plan = Plan::Sort { input: Box::new(plan), keys };
    }
    if random.below(2) == 0 {
        plan = Plan::Limit { input: Box::new(plan), offset: 0, rows: Some(10) };
    }
    let columns = (0..1 + random.below(6)).map(|_| random.pick(columns)).collect();
    Plan::Project { input: Box::new(plan), columns }
}

/// A column the way generated code sees it, starting at an odd address.
struct Data {
    rows: Vec<Option<i64>>,
    values: Vec<u8>,
    valid: Vec<u8>,
}

impl Data {
    fn new(rows: Vec<Option<i64>>, column: &Column, random: &mut Random) -> Data {
        // Nothing may depend on what's in place of nulls or after the end.
        let mut values = vec![0xab];
        for i in 0..rows.len().next_multiple_of(ROWS_PER_STEP) {
            let value = rows.get(i).copied().flatten().unwrap_or_else(|| random.value(column));
            values.extend(&value.to_le_bytes()[..column.ty.stored().width()]);
        }
        let mut valid: Vec<u8> = (0..rows.len().div_ceil(64) * 8).map(|_| random.next() as u8).collect();
        for (i, row) in rows.iter().enumerate() {
            valid[i / 8] = valid[i / 8] & !(1 << (i % 8)) | (row.is_some() as u8) << (i % 8);
        }
        Data { rows, values, valid }
    }
}

/// A batch of random rows for a pipeline.
struct Batch {
    data: Vec<Data>,
    columns: Vec<ColumnBatch>,
    rows: usize,
}

impl Batch {
    fn new(pipeline: &Pipeline, schema: &Schema, nulls: bool, random: &mut Random) -> Batch {
        let rows = random.below(40);
        let column = |c: &PipelineColumn| {
            let column = &schema.columns[c.number];
            let percent = if nulls && c.nullable { random.pick(&[0, 10, 90, 100]) } else { 0 };
            let rows = (0..rows).map(|_| (random.below(100) >= percent).then(|| random.value(column))).collect();
            Data::new(rows, column, random)
        };
        let data: Vec<Data> = pipeline.columns.iter().map(column).collect();
        let columns = data.iter().map(|d| ColumnBatch { values: d.values[1..].as_ptr(), valid: d.valid.as_ptr() }).collect();
        Batch { data, columns, rows }
    }

    fn interpret(&self, pipeline: &Pipeline, results: &mut Results) {
        let columns: Vec<&[Option<i64>]> = self.data.iter().map(|d| &d.rows[..]).collect();
        pipeline.interpret(Rows::Batch(&columns, self.rows), results).unwrap();
    }

    fn memory(&self) -> Vec<Range<usize>> {
        let columns = self.data.iter().flat_map(|d| [range(&d.values), range(&d.valid)]);
        columns.chain([range(&self.columns)]).collect()
    }
}

fn range<T>(slice: &[T]) -> Range<usize> {
    let range = slice.as_ptr_range();
    range.start as usize..range.end as usize
}

/// Runs the machine code, and in half of the cases the interpreter for instructions.
fn run<I, S>(pipeline: &Pipeline, nulls: bool, input: &[I], rows: usize, state: &mut [S], mut memory: Vec<Range<usize>>, random: &mut Random) -> u64 {
    let function = pipeline.generate(nulls).allocate(random.pick(&[Pool::ALL, Pool::first(6)]));
    if random.below(2) == 0 {
        memory.extend([range(state), constants()]);
        return unsafe { function.interpret(&[input.as_ptr() as u64, rows as u64, state.as_mut_ptr() as u64], &memory) };
    }
    unsafe { Kernel::new(&function).function::<PipelineFn>()(input.as_ptr().cast(), rows, state.as_mut_ptr().cast()) }
}

#[test]
fn totals() {
    for seed in 0..3000 {
        let mut random = Random(seed);
        let schema = schema(&mut random);
        let pipelines = Pipelines::new(&plan(&mut random, &schema, false), u32::MAX).unwrap();
        let Kind::Totals(totals) = &pipelines.kind else { panic!() };
        let Totals { aggregate: pipeline, output, .. } = &**totals;
        let nulls = random.below(2) == 0;
        let batch = Batch::new(pipeline, &schema, nulls, &mut random);

        let mut state: Vec<i64> = (0..output.pipeline.layout.fields.len()).map(|i| i as i64 * 1000).collect();
        let mut expected = Results { slots: state.clone(), ..Default::default() };
        batch.interpret(pipeline, &mut expected);
        let status = run(pipeline, nulls, &batch.columns, batch.rows, &mut state, batch.memory(), &mut random);
        assert_eq!((status, &state), (DONE, &expected.slots), "seed {seed}\n{pipelines}");

        // The tag is never 0.
        state[0] = 1;
        make_larger(&mut state, &output.pipeline, &mut random);
        check_output(output, &[state], &mut random, &|| format!("seed {seed}\n{pipelines}"));
    }
}

/// Replaces some of the numbers that are kept for a group, so that sums may not fit. Leaves alone what the
/// statistics have proven to be small.
fn make_larger(group: &mut [i64], output: &Pipeline, random: &mut Random) {
    let steps = &output.loops[0].steps;
    let field = |of: &Value| steps.iter().find_map(|s| if let Step::Field { out, field } = s { (out == of).then_some(*field) } else { None });
    for step in steps {
        if let Step::Whole { low, high, .. } = step {
            for half in [low, high] {
                if random.below(4) == 0 {
                    group[field(half).unwrap()] = random.next() as i64 >> 1 >> random.below(40);
                }
            }
        }
    }
}

/// Returns whether all sums fit.
fn check_output(output: &Output, groups: &[Vec<i64>], random: &mut Random, context: &dyn Fn() -> String) -> bool {
    let Output { pipeline, .. } = output;
    let bytes = write(&pipeline.layout, groups);
    let run = |memory: &mut Memory, random: &mut Random| {
        let mut expected = memory.results();
        let status = if pipeline.interpret(Rows::Groups(groups), &mut expected).is_ok() { DONE } else { SUM_OVERFLOW };
        let ranges = [vec![range(&bytes)], memory.ranges()].concat();
        assert_eq!(run(pipeline, false, &bytes, groups.len(), &mut memory.state, ranges, random), status, "{}", context());
        (status == DONE).then_some(expected.output)
    };
    check_rows(output, groups.len(), random, context, run)
}

/// The first bits of a row, with zeros after them.
fn key(row: &[i64], bits: usize) -> Vec<u64> {
    let words = row[..bits.div_ceil(64)].iter().enumerate();
    words.map(|(i, word)| *word as u64 & !u64::MAX.checked_shr((bits - i * 64) as u32).unwrap_or(0)).collect()
}

/// The next smaller number.
fn before(number: &[u64]) -> Option<Vec<u64>> {
    let last = number.iter().rposition(|word| *word > 0)?;
    let words = number.iter().enumerate();
    Some(words.map(|(i, word)| if i < last { *word } else if i == last { word - 1 } else { u64::MAX }).collect())
}

/// Checks the rows that a pipeline makes, first without a bound and then with one. If they are sorted, also
/// checks what they become in the end. Returns whether there was no error.
fn check_rows(
    output: &Output,
    room: usize,
    random: &mut Random,
    context: &dyn Fn() -> String,
    run: impl Fn(&mut Memory, &mut Random) -> Option<Vec<Vec<i64>>>,
) -> bool {
    let words = output.order.as_ref().map_or(output.width, |order| order.words);
    let mut memory = Memory::new(&output.pipeline.layout, words, room, random);
    let Some(rows) = run(&mut memory, random) else { return false };
    assert_eq!(memory.written(), rows.concat(), "{}", context());
    let Some(order) = output.order.as_ref().filter(|_| !rows.is_empty()) else { return true };

    if output.limit.is_some() {
        // Only rows with a smaller key than this one are good enough.
        let end = key(&random.pick(&rows), order.key_bits);
        let mut bounded = Memory::new(&output.pipeline.layout, words, room, random);
        if let Some(bound) = before(&end) {
            bounded.bound[..bound.len()].copy_from_slice(&bound);
            let best = run(&mut bounded, random).unwrap();
            assert_eq!(bounded.written(), best.concat(), "{}", context());
            let expected = rows.iter().filter(|row| key(row, order.key_bits) < end);
            assert!(best.iter().eq(expected), "{}", context());
        }
    }

    let numbers = rows.concat();
    let pointers: Vec<(u64, *const i64)> = numbers.chunks_exact(words).map(|row| (0, row.as_ptr())).collect();
    let mut memory = Memory::new(&order.output.layout, output.width, room, random);
    let mut expected = Results::default();
    order.output.interpret(Rows::Groups(&rows), &mut expected).unwrap();
    let ranges = [vec![range(&numbers), range(&pointers)], memory.ranges()].concat();
    let status = if order.output.loops[0].input == Input::RowPointers {
        self::run(&order.output, false, &pointers, rows.len(), &mut memory.state, ranges, random)
    } else {
        self::run(&order.output, false, &numbers, rows.len(), &mut memory.state, ranges, random)
    };
    assert_eq!((status, memory.written()), (DONE, &expected.output.concat()[..]), "{}", context());
    true
}

#[test]
fn plain_rows() {
    let (mut wide, mut keys) = (0, 0);
    for seed in 0..3000 {
        let mut random = Random(seed);
        let random = &mut random;
        let mut schema = schema(random);
        for column in &mut schema.columns {
            if column.ty == Type::Int64 && random.below(3) == 0 {
                *column = Column::new(column.name.clone(), Type::Float, column.nullable);
            }
        }
        let columns: Vec<Expr> = schema.columns.iter().enumerate().map(|(i, c)| Expr::column(i, c.ty)).collect();
        let input = scan(random, &schema);
        let pipelines = Pipelines::new(&ending(random, input, &columns), u32::MAX).unwrap();
        let Kind::Rows(output) = &pipelines.kind else { panic!() };
        let nulls = random.below(2) == 0;
        let batch = Batch::new(&output.pipeline, &schema, nulls, random);
        let context = || format!("seed {seed}\n{pipelines}");
        let done = check_rows(output, batch.rows, random, &context, |memory, random| {
            let mut expected = memory.results();
            batch.interpret(&output.pipeline, &mut expected);
            let ranges = [batch.memory(), memory.ranges()].concat();
            assert_eq!(run(&output.pipeline, nulls, &batch.columns, batch.rows, &mut memory.state, ranges, random), DONE);
            Some(expected.output)
        });
        assert!(done);
        wide += output.order.as_ref().is_some_and(|order| order.words > 2) as usize;
        keys += output.order.as_ref().is_some_and(|order| order.key_bits > 64) as usize;
    }
    assert!(wide > 500 && keys > 500, "{wide} with large rows, {keys} with large keys");
}

const PARTITIONS: usize = 64;

/// Everything that a `GroupState` points to.
struct Memory {
    layout: Layout,
    table: Vec<u8>,
    partitions: Vec<Vec<u8>>,
    ends: Vec<*mut u8>,
    hashes: Vec<u32>,
    rows: Vec<u32>,
    output: Vec<i64>,
    bound: Vec<u64>,
    state: Vec<GroupState>,
}

impl Memory {
    /// With room for this many groups in every place.
    fn new(layout: &Layout, cells: usize, room: usize, random: &mut Random) -> Memory {
        // Sometimes the first slots are also the only ones that hashes are mapped to.
        let bits = (room + 1).next_power_of_two().ilog2() as usize + random.below(3);
        let mut memory = Memory {
            layout: layout.clone(),
            table: vec![0; layout.size << bits],
            partitions: vec![vec![0; room * layout.size]; PARTITIONS],
            ends: vec![],
            hashes: vec![0; 48],
            rows: vec![0; 48],
            output: vec![0; room * cells],
            bound: vec![u64::MAX; cells],
            state: vec![],
        };
        memory.ends = memory.partitions.iter_mut().map(|p| p.as_mut_ptr()).collect();
        memory.state.push(GroupState {
            slots: memory.table.as_mut_ptr(),
            slots_end: memory.table.as_mut_ptr_range().end,
            shift: (32 - bits - random.below(8)) as u64,
            mask: (1 << bits) - 1,
            used: 0,
            partitions: memory.ends.as_mut_ptr(),
            partition: 0,
            partition_shift: random.pick(&[0, 7, 20, 26, 29, 31, 32]),
            partition_mask: PARTITIONS as u64 - 1,
            hashes: memory.hashes.as_mut_ptr(),
            rows: memory.rows.as_mut_ptr(),
            buffered: 0,
            output: memory.output.as_mut_ptr(),
            bound: memory.bound.as_ptr(),
        });
        memory
    }

    /// The settings that the interpreter needs as well.
    fn results(&self) -> Results {
        let GroupState { partition, partition_shift, partition_mask, .. } = self.state[0];
        Results { partition, partition_shift, partition_mask, bound: self.bound.clone(), ..Default::default() }
    }

    /// What was appended to the output.
    fn written(&self) -> &[i64] {
        &self.output[..(self.state[0].output as usize - self.output.as_ptr() as usize) / 8]
    }

    fn ranges(&self) -> Vec<Range<usize>> {
        let all = [range(&self.table), range(&self.ends), range(&self.hashes), range(&self.rows), range(&self.output), range(&self.bound)];
        all.into_iter().chain(self.partitions.iter().map(|p| range(p))).collect()
    }

    fn slots(&self) -> usize {
        self.table.len() / self.layout.size
    }

    /// The groups in the hash table, with their key.
    fn groups(&self) -> BTreeMap<Vec<i64>, Vec<i64>> {
        let groups = read(&self.layout, &self.table).into_iter().filter(|g| g[self.layout.marker] != 0);
        let groups: Vec<_> = groups.map(|mut g| { let state = g.split_off(self.layout.keys); (g, state) }).collect();
        assert_eq!(groups.len(), self.state[0].used as usize);
        let map: BTreeMap<_, _> = groups.iter().cloned().collect();
        assert_eq!(map.len(), groups.len(), "a group is in several slots");
        map
    }

    fn partitions(&self) -> BTreeMap<usize, Vec<Vec<i64>>> {
        let filled = |(p, memory): (usize, &Vec<u8>)| {
            let len = self.ends[p] as usize - memory.as_ptr() as usize;
            (len > 0).then(|| (p, read(&self.layout, &memory[..len])))
        };
        self.partitions.iter().enumerate().filter_map(filled).collect()
    }
}

fn read(layout: &Layout, groups: &[u8]) -> Vec<Vec<i64>> {
    let field = |group: &[u8], field: &Field| {
        let bytes = &group[field.offset..];
        match field.ty {
            FieldType::Int32 => i32::from_le_bytes(*bytes.first_chunk().unwrap()) as i64,
            FieldType::Unsigned32 => u32::from_le_bytes(*bytes.first_chunk().unwrap()) as i64,
            FieldType::Int64 => i64::from_le_bytes(*bytes.first_chunk().unwrap()),
        }
    };
    groups.chunks_exact(layout.size).map(|group| layout.fields.iter().map(|f| field(group, f)).collect()).collect()
}

fn write(layout: &Layout, groups: &[Vec<i64>]) -> Vec<u8> {
    let mut bytes = vec![0; groups.len() * layout.size];
    for (group, to) in groups.iter().zip(bytes.chunks_exact_mut(layout.size)) {
        for (value, field) in group.iter().zip(&layout.fields) {
            to[field.offset..][..field.ty.width()].copy_from_slice(&value.to_le_bytes()[..field.ty.width()]);
        }
    }
    bytes
}

fn sorted(mut groups: Vec<Vec<i64>>) -> Vec<Vec<i64>> {
    groups.sort();
    groups
}

fn rows(table: &BTreeMap<Vec<i64>, Vec<i64>>) -> Vec<Vec<i64>> {
    table.iter().map(|(key, state)| [&key[..], state].concat()).collect()
}

#[test]
fn groups() {
    let (mut tested, mut overflows) = (0, 0);
    for seed in 0..3000 {
        let mut random = Random(seed);
        let random = &mut random;
        let schema = schema(random);
        // With few different hashes, most groups aren't in their own slot.
        let mask = random.pick(&[u32::MAX, u32::MAX, 0x8010_0000, 0]);
        let Ok(pipelines) = Pipelines::new(&plan(random, &schema, true), mask) else { continue };
        tested += 1;
        let Kind::Groups(grouping) = &pipelines.kind else { panic!() };
        let Grouping { aggregate, aggregate_new, partition_rows, partition_groups, merge, output } = &**grouping;
        let layout = &aggregate.layout;
        let context = || format!("seed {seed}, {layout:?}\n{pipelines}");

        // Some batches into the table, and the same ones into partitions.
        let mut memory = Memory::new(layout, output.width, 200, random);
        let mut expected = memory.results();
        for _ in 0..random.below(5) {
            let nulls = random.below(2) == 0;
            let batch = Batch::new(aggregate, &schema, nulls, random);
            for pipeline in [random.pick(&[aggregate, aggregate_new]), partition_rows] {
                batch.interpret(pipeline, &mut expected);
                let ranges = [batch.memory(), memory.ranges()].concat();
                assert_eq!(run(pipeline, nulls, &batch.columns, batch.rows, &mut memory.state, ranges, random), DONE);
            }
        }
        assert_eq!(memory.groups(), expected.table, "{}", context());
        assert_eq!(memory.partitions(), expected.partitions, "{}", context());

        // From the table to other partitions.
        let mut emptied = Memory::new(layout, output.width, 200, random);
        let mut expected_emptied = emptied.results();
        partition_groups.interpret(Rows::Groups(&rows(&expected.table)), &mut expected_emptied).unwrap();
        let ranges = [memory.ranges(), emptied.ranges()].concat();
        assert_eq!(run(partition_groups, false, &memory.table, memory.slots(), &mut emptied.state, ranges, random), DONE);
        let sort = |partitions: BTreeMap<usize, Vec<Vec<i64>>>| partitions.into_iter().map(|(p, g)| (p, sorted(g))).collect::<BTreeMap<_, _>>();
        assert_eq!(sort(emptied.partitions()), sort(expected_emptied.partitions), "{}", context());

        // One partition of both, merged into another table.
        let mut merged = Memory::new(layout, output.width, 400, random);
        // If the partition's number was cut off by the mask, all of the groups instead.
        let first = expected.partitions.keys().next().map_or(0, |p| *p as u64);
        let shift = memory.state[0].partition_shift;
        let whole = shift < 32 && u32::MAX as u64 >> shift < PARTITIONS as u64;
        (merged.state[0].partition, merged.state[0].partition_shift) = if whole { (first, shift) } else { (0, 32) };
        let mut expected_merged = merged.results();
        let mut inputs: Vec<(Vec<u8>, Vec<Vec<i64>>)> = vec![(memory.table.clone(), rows(&expected.table))];
        inputs.extend(expected.partitions.values().map(|groups| (write(layout, groups), groups.clone())));
        for (bytes, groups) in &inputs {
            merge.interpret(Rows::Groups(groups), &mut expected_merged).unwrap();
            let ranges = [vec![range(bytes)], merged.ranges()].concat();
            assert_eq!(run(merge, false, bytes, bytes.len() / layout.size, &mut merged.state, ranges, random), DONE);
        }
        assert_eq!(merged.groups(), expected_merged.table, "{}", context());

        // The result, also of groups with much larger sums.
        let mut groups = rows(&expected_merged.table);
        groups.iter_mut().for_each(|group| make_larger(group, &output.pipeline, random));
        overflows += !check_output(output, &groups, random, &context) as usize;
    }
    println!("{tested} queries, {overflows} with sums that don't fit");
    assert!(tested > 2000 && overflows > 200);
}

/// Numbers only take 32 bits, and sums a single number, if the table's statistics prove that it's enough.
#[test]
fn layouts() {
    let types = |rows, max, sql: &str| {
        let column = |name: &str, nullable, max: i64| Column { min: -max, max, ..Column::new(name, Type::Int64, nullable) };
        let columns = vec![column("k", false, i64::MAX), column("n", true, max), column("v", false, max)];
        let query = parse(sql, |_| Ok::<_, Error>(Schema { rows, columns, unsupported: vec![] })).unwrap();
        let pipelines = Pipelines::new(&query.plan, u32::MAX)?;
        let Kind::Groups(grouping) = pipelines.kind else { panic!() };
        let layout = grouping.merge.layout;
        Ok::<_, Error>((layout.fields.iter().map(|f| f.ty).collect::<Vec<_>>(), layout.size))
    };
    use FieldType::{Int64, Unsigned32};
    let sql = "SELECT k, sum(v), count(*) FROM t GROUP BY k";
    let (few, many) = (u32::MAX as usize, 1 << 32);
    assert_eq!(types(few, 1 << 31, sql).unwrap(), (vec![Int64, Int64, Unsigned32], 24));
    assert_eq!(types(few, (1 << 31) + 1, sql).unwrap(), (vec![Int64, Int64, Int64, Unsigned32], 32));
    assert_eq!(types(many, (1 << 31) - 1, sql).unwrap(), (vec![Int64, Int64, Int64], 24));
    assert!(matches!(types(many, 1 << 31, sql), Err(Error::Unsupported(_))));
    // A tag is needed for keys that can be null, and to tell whether a slot is taken.
    assert_eq!(types(few, 1, "SELECT n, count(*) FROM t GROUP BY n").unwrap(), (vec![Unsigned32, Int64, Unsigned32], 16));
    assert_eq!(types(few, 1, "SELECT k, sum(n) FROM t GROUP BY k").unwrap(), (vec![Unsigned32, Int64, Unsigned32, Int64], 24));
}
