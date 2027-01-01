//! Layouts, which say where the values of a column are: a tree of pieces, shared dictionaries and structs, with a [segment](crate::array) at the end of each branch.

use crate::{
    array::{Array, MOST_NESTED, Node, SMALLEST_TABLE, pieces, some_of},
    file::Fetched,
    flat::Table,
    list_columns::ListColumn,
    numbers::{Column, Entries, Target},
    text_columns::{Given, TextColumn, TextEntries},
    proto::Message,
    scan::Scan,
    types::{DType, Kind, Number, Path, Step},
    values::{Room, Values},
};
use extension::{Error, MOST_PLACES, Memory, Type, broken, fail, require};
use std::{cell::RefCell, collections::{BTreeSet, HashMap}, ops::Range, rc::Rc, sync::Arc};

pub struct Layout {
    pub rows: usize,
    pub kind: LayoutKind,
}

pub enum LayoutKind {
    /// A single array. Its tree can be here instead of in the segment.
    Flat { segment: u32, tree: Option<Vec<u8>> },
    /// Where each piece starts, and where the last one ends.
    Chunked { starts: Vec<usize>, chunks: Vec<Layout> },
    /// All of it shares a dictionary.
    Dictionary { codes_type: DType, codes: Box<Layout>, values: Box<Layout> },
    Zoned { data: Box<Layout>, zones: Option<Zones> },
    Struct { valid: Option<Box<Layout>>, fields: Vec<Layout> },
    /// One that can't be read, with its name.
    Unsupported(String),
}

/// A small table with what's known about each zone of a column.
pub struct Zones {
    /// How many rows each of them has, apart from the last one.
    pub rows: usize,
    pub table: Box<Layout>,
    /// What its columns are.
    pub columns: Vec<ZoneColumn>,
    /// Whether values are left out that are in a struct that isn't there. Older files don't say so.
    pub are_logical: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ZoneColumn {
    Smallest,
    Largest,
    /// The same, but a long text can be cut off.
    CutSmallest,
    /// If a long text is cut off, the limit has to be a larger one, and sometimes there's none. So it's a struct with the text, and whether that's the case.
    CutLargest,
    /// Whether the text in the column before it was cut off.
    IsCut,
    Nulls,
    Nans,
    /// Nothing that we use.
    Other,
}

/// The most rows of a file. The engine can't number more of them, and no number of rows gets anywhere near 64 bits then.
pub const MOST_ROWS: usize = MOST_PLACES - 1;

impl Layout {
    /// `names` are those of all layouts in the file.
    pub fn parse(bytes: &[u8], names: &[String], ty: &DType) -> Self {
        // All columns without rows can share a layout.
        Layout::of(Table::root(bytes), names, ty, 0, &mut (bytes.len() / SMALLEST_TABLE + 4 * ty.count() + 16))
    }

    fn of(table: Table, names: &[String], ty: &DType, depth: usize, left: &mut usize) -> Self {
        require(depth < MOST_NESTED, "its layouts are nested too deep");
        *left = left.checked_sub(1).unwrap_or_else(|| broken("it has far more layouts than there are bytes for"));
        let Some(name) = names.get(table.u16(0) as usize) else { broken("it has a layout without a name") };
        let (rows, metadata, children) = (table.u64(1) as usize, table.bytes(2), table.vector(3));
        require(rows <= MOST_ROWS, "it has too many rows");
        let mut child = |number: usize, ty: &DType, rows: Option<usize>| {
            let child = Layout::of(children.table(number), names, ty, depth + 1, left);
            require(rows.is_none_or(|rows| child.rows == rows), "a part of a column has more rows than the column, or fewer");
            child
        };
        let kind = match &name[..] {
            "vortex.flat" => {
                require(table.vector(4).len == 1 && children.len == 0, "a part of a column isn't in a single place");
                LayoutKind::Flat { segment: table.vector(4).u32(0), tree: Message::parse(metadata).bytes(1).map(<[u8]>::to_vec) }
            }
            "vortex.chunked" => {
                let chunks: Vec<Layout> = (0..children.len).map(|number| child(number, ty, None)).collect();
                let mut starts = vec![0];
                chunks.iter().for_each(|chunk| starts.push(starts[starts.len() - 1] + chunk.rows));
                require(starts[chunks.len()] == rows, "the parts of a column have more rows than the column, or fewer");
                LayoutKind::Chunked { starts, chunks }
            }
            "vortex.dict" => {
                let message = Message::parse(metadata);
                let codes = message.number_type(1);
                require(!codes.is_float(), "it has codes that aren't whole numbers");
                let codes_type = DType { kind: Kind::Number(codes), nullable: message.optional(2).map_or(ty.nullable, |nullable| nullable != 0) };
                LayoutKind::Dictionary { values: Box::new(child(0, ty, None)), codes: Box::new(child(1, &codes_type, Some(rows))), codes_type }
            }
            "vortex.zoned" | "vortex.stats" => {
                let data = Box::new(child(0, ty, Some(rows)));
                // Without zones, more has to be read, but that's all.
                let zones = Zones::described(name, metadata, ty).filter(|(of_zone, ..)| *of_zone > 0 && children.len == 2).map(|(of_zone, columns, are_logical)| Zones { rows: of_zone, table: Box::new(child(1, &Zones::ty(&columns, ty), None)), columns, are_logical });
                LayoutKind::Zoned { data, zones: zones.filter(|zones| zones.table.rows == rows.div_ceil(zones.rows)) }
            }
            "vortex.struct" => {
                let Kind::Struct(fields) = &ty.stored().kind else { broken("it has a struct where there should be something else") };
                let nulls = ty.nullable as usize;
                require(children.len == fields.len() + nulls, "a struct in it has more fields than its type, or fewer");
                let valid = ty.nullable.then(|| Box::new(child(0, &DType::new(Kind::Boolean), Some(rows))));
                LayoutKind::Struct { valid, fields: fields.iter().enumerate().map(|(number, (_, ty))| child(nulls + number, ty, Some(rows))).collect() }
            }
            other => LayoutKind::Unsupported(other.into()),
        };
        Layout { rows, kind }
    }

    /// Which segments have the values of these rows.
    pub fn segments(&self, rows: Range<usize>, path: &[Step], into: &mut BTreeSet<u32>) {
        if rows.is_empty() {
            return;
        }
        match &self.kind {
            LayoutKind::Flat { segment, .. } => {
                into.insert(*segment);
            }
            LayoutKind::Chunked { starts, chunks } => {
                let first = starts.partition_point(|start| *start <= rows.start) - 1;
                for (chunk, start) in chunks.iter().zip(starts).skip(first).take_while(|(_, start)| **start < rows.end) {
                    chunk.segments(rows.start.max(*start) - start..rows.end.min(start + chunk.rows).max(*start) - start, path, into);
                }
            }
            LayoutKind::Dictionary { codes, values, .. } => {
                codes.segments(rows, &[], into);
                values.segments(0..values.rows, path, into);
            }
            LayoutKind::Zoned { data, .. } => data.segments(rows, path, into),
            LayoutKind::Struct { valid, fields } => {
                if let Some(valid) = valid {
                    valid.segments(rows.clone(), &[], into);
                }
                if let [Step::Field(number), path @ ..] = path {
                    fields[*number].segments(rows, path, into);
                }
            }
            // It's an error once somebody decodes it.
            LayoutKind::Unsupported(_) => {}
        }
    }

    /// The values of some rows, in any order.
    pub fn decode<'a>(&'a self, rows: &[usize], ty: &DType, path: &[Step], from: &Segments<'a>) -> Values<'a> {
        require(rows.iter().all(|row| *row < self.rows), "it refers to something that isn't there");
        if rows.is_empty() {
            return Values::nulls(0, ty, path);
        }
        match &self.kind {
            LayoutKind::Flat { segment, tree } => {
                let opened = from.open(*segment, tree.as_deref(), self.rows, ty, path, self);
                opened.array.decode(rows, &opened.room)
            }
            LayoutKind::Chunked { starts, chunks } => pieces(rows, starts, ty, path, |number, rows| chunks[number].decode(rows, ty, path, from)),
            LayoutKind::Dictionary { codes_type, codes, values } => {
                let codes = codes.decode(rows, codes_type, &[], from);
                some_of(&codes.as_places(), |rows| values.decode(rows, ty, path, from))
            }
            LayoutKind::Zoned { data, .. } => data.decode(rows, ty, path, from),
            LayoutKind::Struct { valid, fields } => {
                let Kind::Struct(types) = &ty.stored().kind else { unreachable!("it was checked when the layout was read") };
                let valid = valid.as_ref().map(|valid| valid.decode(rows, &DType::new(Kind::Boolean), &[], from).as_numbers().iter().map(|valid| *valid != 0).collect());
                let values = match path {
                    [Step::Field(number), path @ ..] => fields[*number].decode(rows, &types[*number].1, path, from),
                    _ => Values::numbers(vec![1; rows.len()]),
                };
                values.and_valid(valid)
            }
            LayoutKind::Unsupported(name) => fail(Error::Unreadable(format!("it's stored in a layout called `{name:.60}`, which can't be read yet"))),
        }
    }
}

/// Some rows of a column that have a fast way, and the segment whose bytes they refer to.
pub struct Piece {
    pub values: PieceValues,
    pub segment: u32,
    /// The segment with the entries of its dictionary, which can be the same.
    pub of_entries: u32,
    /// Whether any of its rows can match the conditions of the query.
    pub can_match: bool,
}

pub enum PieceValues {
    Numbers(Column),
    Texts(TextColumn),
    Lists(ListColumn),
}

/// A dictionary that several pieces share.
#[derive(Clone)]
pub enum SharedEntries {
    Numbers(Arc<Entries>),
    Texts(Arc<TextEntries>),
}

/// What somebody wants of a column.
#[derive(Clone, Copy)]
pub enum For<'t> {
    Numbers(Target<'t>),
    Texts,
    /// What's in them, the path from there to what's needed of it, and its type.
    Lists(&'t DType, &'t [Step], Type),
}

impl SharedEntries {
    /// Whether nobody else has them.
    pub fn is_idle(&self) -> bool {
        match self {
            SharedEntries::Numbers(entries) => Arc::strong_count(entries) == 1,
            SharedEntries::Texts(entries) => Arc::strong_count(entries) == 1,
        }
    }
}

impl Piece {
    /// How many rows it has.
    pub fn len(&self) -> usize {
        match &self.values {
            PieceValues::Numbers(column) => column.len,
            PieceValues::Texts(column) => column.len,
            PieceValues::Lists(column) => column.len,
        }
    }

    pub fn numbers(&self) -> &Column {
        if let PieceValues::Numbers(column) = &self.values { column } else { unreachable!("nobody asks for numbers of a column with texts") }
    }

    pub fn texts(&self) -> &TextColumn {
        if let PieceValues::Texts(column) = &self.values { column } else { unreachable!("nobody asks for texts of a column with numbers") }
    }

    pub fn lists(&self) -> &ListColumn {
        if let PieceValues::Lists(column) = &self.values { column } else { unreachable!("nobody asks for lists of a column with something else") }
    }
}

/// What somebody wants from a layout.
struct Search<'q> {
    row: usize,
    /// The number of its column.
    column: usize,
    target: For<'q>,
    /// The entries of its dictionary, if the layout has codes.
    entries: Option<SharedEntries>,
    /// If it's about the entries themselves, whose rows aren't those of the file: where their memory is counted. They are only opened once anyway, so nobody has to keep the piece.
    for_entries: Option<&'q Room<'q>>,
}

impl Layout {
    /// The piece of a column with a certain row, and the first row of that. `None` if there's no fast way to decode it.
    pub fn piece(&self, row: usize, ty: &DType, path: &[Step], target: For, column: usize, scan: &Scan) -> Option<(usize, Arc<Piece>)> {
        self.search(0, ty, path, Search { row, column, target, entries: None, for_entries: None }, scan)
    }

    /// `before` is how many rows come before this layout.
    fn search(&self, before: usize, ty: &DType, path: &[Step], mut wanted: Search, scan: &Scan) -> Option<(usize, Arc<Piece>)> {
        match &self.kind {
            LayoutKind::Flat { segment, tree } => {
                let is_shared = wanted.for_entries.is_none() && scan.is_shared(&(before..before + self.rows));
                let open = |room: &Room| {
                    let bytes = scan.fetched.get(*segment);
                    let array = Array::open(&Node::parse(bytes, tree.as_deref(), scan.encodings()), ty, self.rows, path, room);
                    let mut of_entries = *segment;
                    let (values, can_match) = match wanted.target {
                        For::Numbers(target) => {
                            let column = match &wanted.entries {
                                Some(SharedEntries::Numbers(entries)) => Column::of_codes(&array, entries.clone(), bytes, room)?,
                                _ => Column::of(&array, target, bytes, room)?,
                            };
                            let can_match = scan.can_match_number(wanted.column, &column);
                            (PieceValues::Numbers(column), can_match)
                        }
                        For::Texts => {
                            let column = match &wanted.entries {
                                Some(SharedEntries::Texts(entries)) => {
                                    of_entries = entries.segment.unwrap_or(*segment);
                                    TextColumn::of_codes(&array, entries.clone(), bytes, room)?
                                }
                                _ => scan.with_wanted_texts(wanted.column, |texts| TextColumn::of(&array, Given { segment: bytes, room, wanted: texts, lasts: is_shared }))?,
                            };
                            let can_match = column.can_match();
                            (PieceValues::Texts(column), can_match)
                        }
                        For::Lists(of, path, ty) => {
                            let column = scan.with_wanted_texts(wanted.column, |texts| ListColumn::of(&array, (of, path), ty, Given { segment: bytes, room, wanted: texts, lasts: is_shared }))?;
                            (PieceValues::Lists(column), true)
                        }
                    };
                    Some(Piece { values, segment: *segment, of_entries, can_match })
                };
                let piece = match wanted.for_entries {
                    Some(room) => open(room).map(Arc::new),
                    None => scan.piece(wanted.column, self, is_shared, open),
                };
                Some((before, piece?))
            }
            LayoutKind::Chunked { starts, chunks } => {
                let number = starts.partition_point(|start| before + start <= wanted.row) - 1;
                chunks[number].search(before + starts[number], ty, path, wanted, scan)
            }
            LayoutKind::Dictionary { codes_type, codes, values } => {
                let has_fast_way = wanted.entries.is_none() && !matches!(wanted.target, For::Lists(..));
                (has_fast_way && Entries::are_worth_it(values.rows, self.rows)).then_some(())?;
                let entries = scan.entries(wanted.column, self, |room| {
                    let (_, piece) = values.search(0, ty, path, Search { row: 0, entries: None, for_entries: Some(room), ..wanted }, scan)?;
                    let piece = Arc::into_inner(piece).expect("nobody has kept it");
                    let segment = scan.fetched.get(piece.segment);
                    (piece.len() == values.rows).then(|| match piece.values {
                        PieceValues::Numbers(column) => {
                            let For::Numbers(target) = wanted.target else { unreachable!("it has what was asked for") };
                            SharedEntries::Numbers(Arc::new(Entries::new(&column, target, segment, room)))
                        }
                        PieceValues::Texts(column) => scan.with_wanted_texts(wanted.column, |texts| {
                            let given = Given { segment, room, wanted: texts, lasts: true };
                            SharedEntries::Texts(Arc::new(TextEntries::new(None, column, self.rows, Some(piece.segment), given)))
                        }),
                        PieceValues::Lists(_) => unreachable!("they have no dictionary"),
                    })
                });
                wanted.entries = Some(entries?);
                codes.search(before, codes_type, &[], wanted, scan)
            }
            LayoutKind::Zoned { data, .. } => data.search(before, ty, path, wanted, scan),
            LayoutKind::Struct { valid: None, fields } => {
                let (Kind::Struct(types), [Step::Field(number), path @ ..]) = (&ty.stored().kind, path) else { return None };
                fields[*number].search(before, &types[*number].1, path, wanted, scan)
            }
            LayoutKind::Struct { .. } | LayoutKind::Unsupported(_) => None,
        }
    }
}

impl Zones {
    /// How many rows a zone has, and what's known about each of them. `None` if that can't be used.
    fn described(name: &str, metadata: &[u8], ty: &DType) -> Option<(usize, Vec<ZoneColumn>, bool)> {
        use ZoneColumn::*;
        let is_float = matches!(ty.stored().kind, Kind::Number(number) if number.is_float());
        if name == "vortex.stats" {
            // The number of rows (u32), and a bit for each kind of statistics that there is. The files of the oldest versions have the same columns.
            let (rows, bits) = metadata.split_first_chunk()?;
            let has = |bit: usize| bits.get(bit / 8).is_some_and(|byte| byte >> (bit % 8) & 1 == 1);
            let mut columns = vec![];
            for bit in (0..8 * bits.len()).filter(|bit| has(*bit)) {
                match bit {
                    3 => columns.extend([Largest, IsCut]),
                    4 => columns.extend([Smallest, IsCut]),
                    5 if !matches!(ty.stored().kind, Kind::Boolean | Kind::Number(_) | Kind::Decimal { .. }) => {}
                    6 => columns.push(Nulls),
                    8 if is_float => columns.push(Nans),
                    8 => {}
                    0..=2 | 5 | 7 => columns.push(Other),
                    _ => return None,
                }
            }
            return Some((u32::from_le_bytes(*rows) as usize, columns, false));
        }
        // The version of what follows.
        let message = Message::parse(metadata.strip_prefix(&[1])?);
        let column = |of: &[u8]| match Message::parse(of).bytes(1) {
            Some(b"vortex.max") => Some(Largest),
            Some(b"vortex.min") => Some(Smallest),
            Some(b"vortex.bounded_max") => Some(CutLargest),
            Some(b"vortex.bounded_min") => Some(CutSmallest),
            Some(b"vortex.null_count") => Some(Nulls),
            Some(b"vortex.nan_count") => Some(Nans),
            _ => None,
        };
        Some((message.size(1), message.list(2).map(column).collect::<Option<_>>()?, message.number(3) != 0))
    }

    /// The columns of the table that we know, and where each of them is.
    pub fn known(&self) -> impl Iterator<Item = (ZoneColumn, Path)> + '_ {
        let known = self.columns.iter().enumerate().filter(|(_, column)| **column != ZoneColumn::Other);
        known.map(|(number, column)| (*column, if *column == ZoneColumn::CutLargest { vec![Step::Field(number), Step::Field(0)] } else { vec![Step::Field(number)] }))
    }

    /// The type of the table.
    pub fn ty(columns: &[ZoneColumn], of: &DType) -> DType {
        let nullable = |ty: &DType| DType { nullable: true, ..ty.clone() };
        let ty = |column: &ZoneColumn| match column {
            ZoneColumn::Smallest | ZoneColumn::Largest | ZoneColumn::CutSmallest => nullable(of),
            ZoneColumn::CutLargest => nullable(&DType::new(Kind::Struct(vec![("bound".into(), nullable(of)), ("unknown".into(), DType::new(Kind::Boolean))].into()))),
            ZoneColumn::IsCut => DType::new(Kind::Boolean),
            ZoneColumn::Nulls | ZoneColumn::Nans => nullable(&Number::U64.ty()),
            // Such as a sum, whose type depends on the one of the column.
            ZoneColumn::Other => DType::new(Kind::Other("another statistic")),
        };
        DType::new(Kind::Struct(columns.iter().map(|column| (String::new(), ty(column))).collect::<Vec<_>>().into()))
    }
}

/// The segments that were read, and what was opened of them.
pub struct Segments<'a> {
    pub fetched: &'a Fetched<'a>,
    /// Of all encodings.
    pub names: &'a [String],
    pub memory: &'a dyn Memory,
    /// For each layout that has a segment. They are kept as long as a batch needs them.
    opened: RefCell<HashMap<*const Layout, (Rc<Opened<'a>>, bool)>>,
}

struct Opened<'a> {
    array: Array<'a>,
    room: Room<'a>,
}

impl<'a> Segments<'a> {
    pub fn new(fetched: &'a Fetched<'a>, names: &'a [String], memory: &'a dyn Memory) -> Self {
        Segments { fetched, names, memory, opened: RefCell::default() }
    }

    fn open(&self, segment: u32, tree: Option<&'a [u8]>, rows: usize, ty: &DType, path: &[Step], layout: &'a Layout) -> Rc<Opened<'a>> {
        if let Some((opened, is_used)) = self.opened.borrow_mut().get_mut(&(layout as *const Layout)) {
            *is_used = true;
            return opened.clone();
        }
        let room = Room::new(self.memory);
        let array = Array::open(&Node::parse(self.fetched.get(segment), tree, self.names), ty, rows, path, &room);
        let opened = Rc::new(Opened { array, room });
        self.opened.borrow_mut().insert(layout, (opened.clone(), true));
        opened
    }

    /// Forgets what the last batch didn't need.
    pub fn next_batch(&self) {
        self.opened.borrow_mut().retain(|_, (_, is_used)| std::mem::take(is_used));
    }
}
