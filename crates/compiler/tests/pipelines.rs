//! Runs random pipelines both in the slow interpreter and as machine code.

use backend::{Kernel, Pool};
use compiler::{Aggregate, Column, ColumnBatch, ColumnType, Comparison, Expr, Pipeline, PipelineFn, Plan, ROWS_PER_STEP, Schema};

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

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    fn value(&mut self, ty: ColumnType) -> i64 {
        match self.below(4) {
            0 => self.below(10) as i64 - 5,
            1 => self.pick(&[ty.min(), ty.min() + 1, ty.max() - 1, ty.max()]),
            _ => self.next() as i64 >> if ty == ColumnType::Int32 { 32 } else { 0 },
        }
    }
}

const OPS: [Comparison; 6] =
    [Comparison::Eq, Comparison::Ne, Comparison::Lt, Comparison::Le, Comparison::Gt, Comparison::Ge];

fn plan(random: &mut Random) -> Plan {
    let columns = (0..1 + random.below(6)).map(|i| Column {
        name: format!("c{i}"),
        ty: random.pick(&[ColumnType::Int32, ColumnType::Int64]),
        nullable: random.below(2) == 0,
    });
    let schema = Schema { columns: columns.collect(), unsupported: vec![] };
    let filtered = random.below(schema.columns.len());
    let constant = random.value(schema.columns[filtered].ty);
    let aggregates = (0..1 + random.below(8)).map(|_| match random.below(4) {
        0 => Aggregate::CountRows,
        _ => Aggregate::Sum(random.below(schema.columns.len())),
    });
    let aggregates = aggregates.collect();
    let mut input = Plan::Scan { schema };
    if random.below(5) > 0 {
        let sides = [Expr::Column(filtered), Expr::Constant(constant)].map(Box::new);
        let [left, right] = if random.below(2) == 0 { sides } else { let [a, b] = sides; [b, a] };
        input = Plan::Filter { input: Box::new(input), predicate: Expr::Compare { op: random.pick(&OPS), left, right } };
    }
    Plan::Aggregate { input: Box::new(input), aggregates }
}

/// A column the way generated code sees it, starting at an odd address.
struct Data {
    values: Vec<u8>,
    valid: Vec<u8>,
}

impl Data {
    fn new(rows: &[Option<i64>], ty: ColumnType, random: &mut Random) -> Data {
        // Nothing may depend on what's in place of nulls or after the end.
        let mut values = vec![0xab];
        for i in 0..rows.len().next_multiple_of(ROWS_PER_STEP) {
            let value = rows.get(i).copied().flatten().unwrap_or_else(|| random.value(ty));
            values.extend(&value.to_le_bytes()[..ty.width()]);
        }
        let mut valid = vec![0; rows.len().div_ceil(8)];
        rows.iter().enumerate().for_each(|(i, row)| valid[i / 8] |= (row.is_some() as u8) << (i % 8));
        if let Some(last) = valid.last_mut().filter(|_| !rows.len().is_multiple_of(8)) {
            *last |= random.next() as u8 & 0xff << (rows.len() % 8);
        }
        Data { values, valid }
    }

    fn batch(&self) -> ColumnBatch {
        ColumnBatch { values: self.values[1..].as_ptr(), valid: self.valid.as_ptr() }
    }
}

#[test]
fn interpreter_and_machine_code_agree() {
    for seed in 0..3000 {
        let mut random = Random(seed);
        let pipeline = Pipeline::new(&plan(&mut random));
        let rows = random.below(40);
        let nulls = random.below(2) == 0;
        let columns: Vec<Vec<Option<i64>>> = pipeline
            .columns
            .iter()
            .map(|c| {
                let percent = if nulls && c.nullable { random.pick(&[0, 10, 90, 100]) } else { 0 };
                (0..rows).map(|_| (random.below(100) >= percent).then(|| random.value(c.ty))).collect()
            })
            .collect();
        let data: Vec<Data> = columns.iter().zip(&pipeline.columns).map(|(rows, c)| Data::new(rows, c.ty, &mut random)).collect();
        let batch: Vec<ColumnBatch> = data.iter().map(Data::batch).collect();

        let mut expected: Vec<i64> = (0..pipeline.slots).map(|i| i as i64 * 1000).collect();
        let mut state = expected.clone();
        let slices: Vec<&[Option<i64>]> = columns.iter().map(|c| &c[..]).collect();
        pipeline.interpret(&slices, rows, &mut expected);

        let function = pipeline.generate(nulls);
        let pool = random.pick(&[Pool::ALL, Pool::first(6)]);
        let kernel = Kernel::new(&function.allocate(pool));
        let status = unsafe { kernel.function::<PipelineFn>()(batch.as_ptr(), rows, state.as_mut_ptr()) };
        assert_eq!((status, &state), (0, &expected), "seed {seed}, {rows} rows of {columns:?}\n{pipeline}\n{function}");
    }
}
