//! What a file says about the values of its columns. Nobody checks any of it, so it can decide about plans and what's skipped, but never about the size of memory.

use crate::{
    batch::number,
    flat::Table,
    layout::ZoneColumn,
    proto::{Message, Scalar, split, varint},
    types::{DType, Kind, Path, Step},
    values::{Content, Values},
};
use extension::{Type, float_order};

/// About some rows of a column.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Statistics {
    /// `None` if it isn't known, or if there are only nulls. A `NaN` isn't among them.
    pub smallest: Option<Limit>,
    pub largest: Option<Limit>,
    pub nulls: Option<usize>,
    /// How many `NaN`s there are.
    pub nans: Option<usize>,
    /// Of whole numbers.
    pub sum: Option<i128>,
}

/// The smallest or the largest value.
#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    pub value: LimitValue,
    /// Whether it's a value of the column. If not, all values are only within it.
    pub is_exact: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LimitValue {
    /// As in a batch, but for a float, it's its [order](float_order). For decimals beyond 64 bits, it's the first or the last number.
    Number(i64),
    Text(Vec<u8>),
}

impl Limit {
    fn new(scalar: &Scalar, is_exact: bool, ty: &DType, as_type: Type) -> Option<Self> {
        let (value, is_exact) = match scalar {
            Scalar::Number(value) if !as_type.is_text() => {
                let value = number(*value, ty, as_type)?;
                let clamped = value.clamp(i64::MIN as i128, i64::MAX as i128);
                let value = clamped as i64;
                (LimitValue::Number(if as_type.is_float() { float_order(value, as_type.stored()) } else { value }), is_exact && clamped == value as i128)
            }
            Scalar::Text(bytes) if matches!(as_type, Type::Text | Type::Blob) => (LimitValue::Text(bytes.to_vec()), is_exact),
            _ => return None,
        };
        Some(Limit { value, is_exact })
    }
}

impl Statistics {
    /// For the rules of the engine, given the type of the column.
    pub fn known(&self, ty: Type) -> extension::Statistics<'_> {
        let number = |limit: &Option<Limit>| if let Some(Limit { value: LimitValue::Number(value), .. }) = limit { Some(*value) } else { None };
        let is_exact = |limit: &Option<Limit>| limit.as_ref().is_some_and(|limit| limit.is_exact);
        extension::Statistics {
            min: number(&self.smallest),
            max: number(&self.largest),
            texts: [text_of(&self.smallest), text_of(&self.largest)],
            nulls: self.nulls,
            are_exact: is_exact(&self.smallest) && is_exact(&self.largest),
            can_have_nan: ty.is_float() && self.nans != Some(0),
        }
    }

    /// From the older way to store them, which is only for the columns of the file.
    fn older(table: Table, ty: &DType, as_type: Type) -> Self {
        let limit = |bytes: usize, precision: usize| table.has(bytes).then(|| Limit::new(&Scalar::parse(table.bytes(bytes), ty), table.u8(precision) == 1, ty, as_type)).flatten();
        let count = |field: usize| table.has(field).then(|| table.u64(field) as usize);
        Statistics { smallest: limit(0, 1), largest: limit(2, 3), nulls: count(8), nans: count(10), sum: table.has(4).then(|| sum(table.bytes(4), ty)).flatten() }
    }

    /// Adds something that has its name, as newer files store it.
    fn add(&mut self, name: &str, bytes: &[u8], ty: &DType, as_type: Type) {
        let count = || Message::parse(bytes).optional(4).map(|count| count as usize);
        let limit = |is_exact: bool| Limit::new(&Scalar::parse(bytes, ty), is_exact, ty, as_type);
        // Either only the text, or also whether there's no limit.
        let cut = || {
            if Message::parse(bytes).bytes(9).is_none() {
                return limit(false);
            }
            let parts = DType::new(Kind::Struct(vec![("bound".into(), ty.clone()), ("unknown".into(), DType::new(Kind::Boolean))].into()));
            let Scalar::Several(parts) = Scalar::parse(bytes, &parts) else { return None };
            Limit::new(&parts[0], false, ty, as_type)
        };
        match name {
            "vortex.min" => self.smallest = limit(true),
            "vortex.max" => self.largest = limit(true),
            "vortex.bounded_min" => self.smallest = cut(),
            "vortex.bounded_max" => self.largest = cut(),
            "vortex.null_count" => self.nulls = count(),
            "vortex.nan_count" => self.nans = count(),
            "vortex.sum" => self.sum = sum(bytes, ty),
            _ => {}
        }
    }
}

fn text_of(limit: &Option<Limit>) -> Option<&[u8]> {
    if let Some(Limit { value: LimitValue::Text(text), .. }) = limit { Some(text) } else { None }
}

/// The sum of whole numbers. It has a larger type than these, and isn't there if it doesn't fit.
fn sum(bytes: &[u8], ty: &DType) -> Option<i128> {
    if !matches!(ty.kind, Kind::Number(number) if !number.is_float()) {
        return None;
    }
    let message = Message::parse(bytes);
    let signed = message.optional(3).map(|sum| ((sum >> 1) as i64 ^ -((sum & 1) as i64)) as i128);
    signed.or(message.optional(4).map(|sum| sum as i128))
}

/// Those of a whole file, for the parts of its type that aren't in lists. Whatever isn't among them isn't known.
pub fn of_file(bytes: &[u8], ty: &DType, as_type: impl Fn(&DType) -> Option<Type>) -> Vec<(Path, Statistics)> {
    let table = Table::root(bytes);
    if !table.has(3) {
        let (all, Kind::Struct(fields)) = (table.vector(0), &ty.kind) else {
            return table.vector(0).tables().take(1).filter_map(|of| Some((vec![], Statistics::older(of, ty, as_type(ty)?)))).collect();
        };
        if all.len != fields.len() {
            return vec![];
        }
        let of = |(number, (table, (_, ty))): (usize, (Table, &(String, DType)))| Some((vec![Step::Field(number)], Statistics::older(table, ty, as_type(ty)?)));
        return all.tables().zip(&**fields).enumerate().filter_map(of).collect();
    }
    // First the kinds, then lists of these, and then for each column which list it has. After that, all values come one after the other.
    let kinds: Vec<&str> = table.vector(1).tables().map(|kind| kind.text(0)).collect();
    let (lists, of_column, mut values) = (table.vector(2), table.vector(3), table.bytes(4));
    let mut columns = vec![];
    in_order(ty, &mut vec![], &mut columns);
    if columns.len() != of_column.len {
        return vec![];
    }
    let mut all = vec![];
    for (number, (path, ty)) in columns.into_iter().enumerate() {
        let list = lists.table(of_column.u16(number) as usize).vector(0);
        let (mut known, as_type) = (Statistics::default(), as_type(ty));
        for kind in (0..list.len).map(|i| list.u16(i) as usize) {
            let len = varint(&mut values);
            let bytes = split(&mut values, len);
            if let (Some(name), Some(as_type)) = (kinds.get(kind), as_type) {
                known.add(name, bytes, ty, as_type);
            }
        }
        all.push((path, known));
    }
    all
}

/// The columns of a type that have statistics: all fields before the struct that has them, which only has some if it can be null.
fn in_order<'t>(ty: &'t DType, path: &mut Path, into: &mut Vec<(Path, &'t DType)>) {
    if let Kind::Struct(fields) = &ty.kind {
        for (number, (_, field)) in fields.iter().enumerate() {
            path.push(Step::Field(number));
            in_order(field, path, into);
            path.pop();
        }
        if ty.nullable {
            into.push(([&path[..], &[Step::There]].concat(), ty));
        }
    } else if !has_variant(ty) {
        into.push((path.clone(), ty));
    }
}

fn has_variant(ty: &DType) -> bool {
    match &ty.kind {
        Kind::Other(name) => *name == "variant",
        Kind::List(of) | Kind::FixedList(of, _) | Kind::Map(of) => has_variant(of),
        Kind::Struct(fields) => fields.iter().any(|(_, ty)| has_variant(ty)),
        Kind::Extension(of) => has_variant(&of.storage),
        _ => false,
    }
}

/// What's known about several zones together, given how many rows each of them has.
pub fn together(zones: &[Statistics], ty: Type, rows: impl Fn(usize) -> usize) -> extension::Statistics<'_> {
    let mut all: Option<extension::Statistics> = None;
    let mut nulls = Some(0);
    for (zone, known) in zones.iter().map(|known| known.known(ty)).enumerate() {
        nulls = nulls.zip(known.nulls).map(|(before, nulls)| before + nulls);
        // Without any value, it doesn't change the others.
        if known.nulls == Some(rows(zone)) {
            continue;
        }
        let Some(before) = all else {
            all = Some(known);
            continue;
        };
        let [first, last] = [before.texts, known.texts];
        all = Some(extension::Statistics {
            min: before.min.zip(known.min).map(|(a, b)| a.min(b)),
            max: before.max.zip(known.max).map(|(a, b)| a.max(b)),
            texts: [first[0].zip(last[0]).map(|(a, b)| a.min(b)), first[1].zip(last[1]).map(|(a, b)| a.max(b))],
            nulls: None,
            are_exact: before.are_exact && known.are_exact,
            can_have_nan: before.can_have_nan || known.can_have_nan,
        });
    }
    extension::Statistics { nulls, ..all.unwrap_or_default() }
}

/// Those of each zone, given the columns of the table with them, one after the other.
pub fn of_zones(zones: usize, columns: Vec<(ZoneColumn, Values)>, ty: &DType, as_type: Type) -> Vec<Statistics> {
    let mut all = vec![Statistics::default(); zones];
    let mut last = None;
    for (column, values) in columns {
        for (zone, known) in all.iter_mut().enumerate() {
            if column == ZoneColumn::IsCut {
                let limit = if last == Some(ZoneColumn::Smallest) { &mut known.smallest } else { &mut known.largest };
                if let Some(limit) = limit {
                    limit.is_exact = values.as_numbers()[zone] == 0;
                }
                continue;
            }
            let scalar = match &values.content {
                _ if !values.is_valid(zone) => Scalar::Null,
                Content::Numbers(numbers) => Scalar::Number(numbers[zone]),
                Content::Texts(texts) => Scalar::Text(texts[zone].bytes()),
                Content::Lists(..) => Scalar::Null,
            };
            let count = || if let Scalar::Number(count) = scalar { usize::try_from(count).ok() } else { None };
            let limit = |is_exact: bool| Limit::new(&scalar, is_exact, ty, as_type);
            match column {
                ZoneColumn::Smallest => known.smallest = limit(true),
                ZoneColumn::Largest => known.largest = limit(true),
                ZoneColumn::CutSmallest => known.smallest = limit(false),
                ZoneColumn::CutLargest => known.largest = limit(false),
                ZoneColumn::Nulls => known.nulls = count(),
                ZoneColumn::Nans => known.nans = count(),
                ZoneColumn::IsCut | ZoneColumn::Other => {}
            }
        }
        last = Some(column);
    }
    all
}
