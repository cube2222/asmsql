//! A Vortex file: what it says about itself, and reading some rows of some columns.
//!
//! ```text
//! VTXF │ segments │ schema │ layout │ statistics │ footer │ postscript │ version (u16) │ length of the postscript (u16) │ VTXF
//! ```
//!
//! The order of the segments, and what's between them, is up to the writer. The postscript says where the schema, the layout, the statistics and the footer are. The footer has the places of all
//! segments, and the names of the encodings and layouts.

use crate::{
    array::Node,
    batch::{Batch, Spaces},
    flat::{Table, u16_at},
    layout::{Layout, LayoutKind, Piece, Segments, ZoneColumn, Zones},
    numbers::Target,
    statistics::{self, Statistics},
    types::{DType, Kind, Path, Shape, Step},
    values::Room,
};
use extension::{ColumnType, Error, Facts, FileBytes, Memory, Result, Schema, Storage, TEXT_SLACK, Type, UnsupportedColumn, Zone, broken, reading, require};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io,
    ops::Range,
    rc::Rc,
    sync::Arc,
};

const MAGIC: &[u8; 4] = b"VTXF";

/// After the postscript: the version, its length, and the magic number again.
const TAIL: usize = 8;

/// How much of the end is read at first. The postscript has at most 64 KB. For most files, everything about the structure is in there as well.
const FIRST_READ: usize = 64 << 10;

pub struct VortexFile {
    storage: Arc<dyn Storage>,
    /// How many bytes it has.
    size: u64,
    /// The names of all encodings, by their numbers.
    encodings: Vec<String>,
    /// The places of all segments, and whether they're compressed or encrypted.
    segments: Vec<(Range<u64>, bool)>,
    ty: DType,
    layout: Layout,
    columns: Vec<FileColumn>,
    schema: Schema,
}

/// A column that a query can use. Structs are [several of them](Type::stored_types).
struct FileColumn {
    name: String,
    /// Which part of the file's type it is.
    path: Path,
    ty: Type,
    statistics: Statistics,
}

/// Where the parts of the file are that say what's in it.
struct Places {
    ty: Range<u64>,
    layout: Range<u64>,
    statistics: Option<Range<u64>>,
    footer: Range<u64>,
}

impl VortexFile {
    /// Reads what the file says about itself. Timestamps with a time zone are shown in this one.
    pub async fn open(storage: Arc<dyn Storage>, zone: Zone) -> Result<Self> {
        let failed = |source: io::Error| Error::Io { name: storage.name(), source };
        let end = storage.read_end(storage.first_read().max(FIRST_READ)).await.map_err(failed)?;
        let places = reading(|| storage.name(), || Ok(Places::parse(&end.bytes, end.size)))?;
        // What isn't in the end yet.
        let before = end.size - end.bytes.len() as u64;
        let all = [Some(places.ty), Some(places.layout), places.statistics, Some(places.footer)];
        let missing = all.iter().flatten().filter(|place| place.start < before).map(|place| (place.clone(), vec![0; (place.end - place.start) as usize])).collect::<Vec<_>>();
        let mut read = if missing.is_empty() { vec![] } else { storage.read(missing).await.map_err(failed)? }.into_iter();
        let mut part = |place: &Range<u64>| if place.start < before { read.next().expect("it was asked for") } else { end.bytes[(place.start - before) as usize..(place.end - before) as usize].to_vec() };
        let [ty, layout, known, footer] = all.map(|place| place.map(|place| part(&place)));
        reading(|| storage.name(), || VortexFile::parse(storage.clone(), end.size, [ty, layout, footer].map(|part| part.expect("these are always there")), known, zone))
    }

    fn parse(storage: Arc<dyn Storage>, size: u64, [ty, layout, footer]: [Vec<u8>; 3], known: Option<Vec<u8>>, zone: Zone) -> Result<Self> {
        let footer = Table::root(&footer);
        let names = |field: usize| footer.vector(field).tables().map(|table| table.text(0).to_string()).collect::<Vec<_>>();
        let places = footer.vector(2);
        let segment = |number: usize| {
            // Where it starts (u64), its length (u32), its alignment (u8), and how it's compressed (u8) and encrypted (u16).
            let place: [u8; 16] = places.value(number);
            let start = u64::from_le_bytes(place[..8].try_into().expect("it has 8 bytes"));
            let end = start.checked_add(u32::from_le_bytes(place[8..12].try_into().expect("it has 4 bytes")) as u64);
            (start..end.filter(|end| *end <= size).unwrap_or_else(|| broken("a part of it is outside of the file")), place[13..] != [0; 3])
        };
        let segments = (0..places.len).map(segment).collect();
        let ty = DType::parse(&ty);
        let layout = Layout::parse(&layout, &names(1), &ty);

        let known = known.map(|known| statistics::of_file(&known, &ty, |ty| ty.ty(zone).ok().map(|ty| if let Type::Small(small) = ty { small.stored() } else { ty }))).unwrap_or_default();
        // Usually, each column is a field of a struct. If the file is something else, it has a single column.
        let fields: Vec<(String, Path, &DType)> = match &ty.kind {
            Kind::Struct(fields) => fields.iter().enumerate().map(|(number, (name, ty))| (name.clone(), vec![Step::Field(number)], ty)).collect(),
            _ => vec![("value".into(), vec![], &ty)],
        };
        let (mut columns, mut names, mut types, mut unsupported) = (vec![], vec![], vec![], vec![]);
        for (name, path, field) in fields {
            match field.ty(zone) {
                Err(reason) => unsupported.push(UnsupportedColumn { name, reason }),
                Ok(as_type) => {
                    let parts = field.parts(zone).into_iter().zip(as_type.stored_names(&name));
                    columns.extend(parts.map(|((part, ty), name)| {
                        let path = [&path[..], &part].concat();
                        // Those of a struct say whether it's there.
                        let statistics = known.iter().find(|(of, _)| *of == path).map(|(_, known)| known.clone()).unwrap_or_default();
                        FileColumn { name, path, ty, statistics }
                    }));
                    names.push(name);
                    types.push(as_type);
                }
            }
        }
        let facts = columns.iter().map(|column| column.statistics.column(column.ty, layout.rows, can_be_null(&ty, &column.path))).collect();
        let schema = Schema { unsupported, ..Schema::with_types(names, &types, Facts::exact(layout.rows, facts)) };
        let encodings = footer.vector(0).tables().map(|table| table.text(0).to_string()).collect();
        Ok(VortexFile { storage, size, encodings, segments, ty, layout, columns, schema })
    }

    pub fn rows(&self) -> usize {
        self.layout.rows
    }

    /// How many bytes the file has.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Its columns are numbered as in the facts, so a struct has several.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// What the file says about a whole column.
    pub fn statistics(&self, column: usize) -> &Statistics {
        &self.columns[column].statistics
    }

    /// How many rows each zone of a column has, if it has any.
    pub fn rows_of_zone(&self, column: usize) -> Option<usize> {
        self.zones_of(column).map(|(zones, _)| zones.rows)
    }

    /// What the file says about each zone of a column, which has to be read first.
    pub async fn zones(&self, column: usize, memory: &(dyn Memory + Send)) -> Result<Vec<Statistics>> {
        let Some((zones, ty)) = self.zones_of(column) else { return Ok(vec![]) };
        let table = Zones::ty(&zones.columns, ty);
        let mut segments = BTreeSet::new();
        let known = zones.columns.iter().enumerate().filter(|(_, column)| **column != ZoneColumn::Other);
        let known: Vec<(ZoneColumn, Path)> = known.map(|(number, column)| (*column, if *column == ZoneColumn::CutLargest { vec![Step::Field(number), Step::Field(0)] } else { vec![Step::Field(number)] })).collect();
        known.iter().for_each(|(_, path)| zones.table.segments(0..zones.table.rows, path, &mut segments));
        let fetched = self.fetch(&segments).await?;
        reading(|| self.place(column), || {
            let room = Room::new(memory);
            room.take(zones.table.rows, size_of::<Statistics>() * (zones.columns.len() + 1));
            let rows: Vec<usize> = (0..zones.table.rows).collect();
            let decode = |path: &Path| {
                let segments = Segments::new(&fetched, &self.encodings, memory);
                zones.table.decode(&rows, &table, path, &segments)
            };
            let columns = known.iter().map(|(column, path)| (*column, decode(path))).collect();
            Ok(statistics::of_zones(zones.table.rows, columns, ty, self.columns[column].ty))
        })
    }

    /// The zones of a column with their type, if they can be used.
    fn zones_of(&self, column: usize) -> Option<(&Zones, &DType)> {
        let (mut layout, mut ty, mut is_in_struct) = (&self.layout, &self.ty, false);
        let mut path = &self.columns[column].path[..];
        loop {
            match (&layout.kind, path) {
                (LayoutKind::Struct { fields, .. }, [Step::Field(number), rest @ ..]) => {
                    let Kind::Struct(types) = &ty.kind else { return None };
                    is_in_struct |= ty.nullable;
                    (layout, ty, path) = (&fields[*number], &types[*number].1, rest);
                }
                // What it says about lists isn't about the values in them.
                (LayoutKind::Zoned { zones: Some(zones), .. }, []) if !self.columns[column].ty.is_composite() => return (zones.are_logical || !is_in_struct).then_some((zones, ty)),
                (LayoutKind::Zoned { data, .. }, _) => layout = data,
                _ => return None,
            }
        }
    }

    /// Which segments have some rows of these columns.
    fn segments_of(&self, columns: &[usize], rows: Range<usize>) -> BTreeSet<u32> {
        let mut segments = BTreeSet::new();
        columns.iter().for_each(|column| self.layout.segments(rows.clone(), &self.columns[*column].path, &mut segments));
        segments
    }

    /// Where these are in the file.
    pub fn needed(&self, columns: &[usize], rows: Range<usize>) -> Vec<Range<u64>> {
        self.segments_of(columns, rows).into_iter().filter_map(|segment| Some(self.segments.get(segment as usize)?.0.clone())).collect()
    }

    /// Reads what's needed for some rows of these columns.
    pub async fn read(&self, columns: &[usize], rows: Range<usize>) -> Result<Fetched> {
        self.fetch(&self.segments_of(columns, rows)).await
    }

    async fn fetch(&self, segments: &BTreeSet<u32>) -> Result<Fetched> {
        let (mut fetched, mut missing, mut bytes) = (BTreeMap::new(), vec![], 0);
        for segment in segments {
            let place = reading(|| self.storage.name(), || {
                let place = self.place_of(*segment);
                bytes += place.end - place.start;
                // If many of them had the same bytes, a small file would need any amount of memory.
                require(bytes <= self.size, "its parts are larger than the file");
                Ok(place)
            })?;
            match self.storage.cached(place.clone(), PADDING) {
                Some(bytes) => _ = fetched.insert(*segment, bytes),
                None => missing.push((*segment, place)),
            }
        }
        if !missing.is_empty() {
            let buffers = missing.iter().map(|(_, place)| (place.clone(), vec![0; (place.end - place.start) as usize + PADDING])).collect();
            let read = self.storage.read(buffers).await.map_err(|source| Error::Io { name: self.storage.name(), source })?;
            fetched.extend(missing.into_iter().zip(read).map(|((segment, place), bytes)| (segment, FileBytes::Buffer(bytes, (place.end - place.start) as usize))));
        }
        Ok(Fetched { segments: fetched })
    }

    fn place_of(&self, segment: u32) -> Range<u64> {
        let Some((place, is_changed)) = self.segments.get(segment as usize) else { broken("a part of it isn't in its list of parts") };
        require(!is_changed, "it's compressed or encrypted as a whole, which can't be read yet");
        place.clone()
    }

    /// Goes through some rows of these columns, given their bytes. Each one comes with its type from the schema. Only a decimal that [can be large](Type::can_be_large) can have a
    /// [`Type::LargeDecimal`] instead. Otherwise, it's an error if one of its values needs more than 64 bits.
    pub fn batches<'a>(&'a self, columns: &[(usize, Type)], rows: Range<usize>, fetched: &'a Fetched, memory: &'a dyn Memory) -> Batches<'a> {
        let columns = columns.iter().map(|(number, ty)| Wanted { number: *number, ty: *ty, segments: Segments::new(fetched, &self.encodings, memory), piece: RefCell::default() }).collect();
        Batches { file: self, columns, left: rows.start..rows.end.min(self.rows()), memory, spaces: Spaces::default() }
    }

    /// The names of all encodings among the segments that were read.
    pub fn encodings<'a>(&'a self, fetched: &'a Fetched) -> Result<BTreeSet<&'a str>> {
        let mut names = BTreeSet::new();
        reading(|| self.storage.name(), || {
            // The trees of some files are in their layouts, but these have them in both places.
            fetched.segments.values().for_each(|segment| Node::parse(segment, None, &self.encodings).encodings(&mut names));
            Ok(())
        })?;
        Ok(names)
    }

    /// For errors.
    fn place(&self, column: usize) -> String {
        format!("{}, column `{}`", self.storage.name(), self.columns[column].name)
    }
}

/// Whether a part of a type can be null, also because of a struct around it.
fn can_be_null(ty: &DType, path: &[Step]) -> bool {
    ty.nullable || matches!((&ty.kind, path), (Kind::Struct(fields), [Step::Field(number), rest @ ..]) if can_be_null(&fields[*number].1, rest))
}

/// How many bytes can be read after each segment. Texts can refer to it, and are read a bit further than they are long.
const PADDING: usize = TEXT_SLACK;

/// The bytes of some segments.
pub struct Fetched {
    segments: BTreeMap<u32, FileBytes>,
}

impl Fetched {
    pub fn get(&self, segment: u32) -> &[u8] {
        self.segments.get(&segment).unwrap_or_else(|| broken("a part of it is needed that wasn't read"))
    }
}

/// See [`VortexFile::batches`].
pub struct Batches<'a> {
    file: &'a VortexFile,
    columns: Vec<Wanted<'a>>,
    left: Range<usize>,
    memory: &'a dyn Memory,
    /// Room for the next batches.
    pub(crate) spaces: Spaces<'a>,
}

/// A column that somebody reads.
struct Wanted<'a> {
    number: usize,
    ty: Type,
    segments: Segments<'a>,
    /// The last piece of it. Usually, the next batch belongs to it as well.
    piece: RefCell<Option<Rc<Piece<'a>>>>,
}

impl<'a> Batches<'a> {
    /// The next rows, of which the last ones can be fewer.
    pub fn next(&mut self) -> Option<Batch<'_, 'a>> {
        let rows = self.left.start..self.left.end.min(self.left.start + extension::BATCH);
        self.left.start = rows.end;
        self.columns.iter().for_each(|column| column.segments.next_batch());
        (!rows.is_empty()).then(|| Batch::new(self, rows))
    }

    pub(crate) fn stored(&self, column: usize) -> ColumnType {
        self.columns[column].ty.stored()
    }

    pub(crate) fn memory(&self) -> &'a dyn Memory {
        self.memory
    }

    /// The same for numbers, with all pieces of the column that have some of the rows. Each one comes with its rows, counted from its first one, and how many rows there were before. Returns whether
    /// all of them have a fast way.
    pub(crate) fn pieces(&self, column: usize, rows: Range<usize>, mut then: impl FnMut(&Piece<'a>, Range<usize>, usize)) -> Result<bool> {
        let Wanted { number, ty, segments, piece: last } = &self.columns[column];
        let path = &self.file.columns[*number].path;
        let Shape::Single(of) = self.file.ty.shape(path) else { return Ok(false) };
        if ty.stored() == ColumnType::Text {
            return Ok(false);
        }
        reading(|| self.file.place(*number), || {
            let mut row = rows.start;
            while row < rows.end {
                let mut last = last.borrow_mut();
                let piece = match last.take().filter(|piece| piece.rows.contains(&row)) {
                    Some(piece) => piece,
                    None => match self.file.layout.piece(row, &self.file.ty, path, Target::Batch(of, *ty), segments) {
                        Some(piece) => Rc::new(piece),
                        None => return Ok(false),
                    },
                };
                *last = Some(piece.clone());
                if piece.column.is_none() {
                    return Ok(false);
                }
                let end = piece.rows.end.min(rows.end);
                then(&piece, row - piece.rows.start..end - piece.rows.start, row - rows.start);
                row = end;
            }
            Ok(true)
        })
    }

    /// The values of a column in these rows, as somebody turns them into a batch.
    pub(crate) fn decode<T>(&self, column: usize, rows: &[usize], then: impl FnOnce(crate::values::Values<'a>, &DType, &[Step], Type) -> T) -> Result<T> {
        let Wanted { number, ty, segments, .. } = &self.columns[column];
        let path = &self.file.columns[*number].path;
        reading(|| self.file.place(*number), || Ok(then(self.file.layout.decode(rows, &self.file.ty, path, segments), &self.file.ty, path, *ty)))
    }
}

impl Places {
    /// Given the end of the file, and how long the file is.
    fn parse(end: &[u8], size: u64) -> Self {
        let before = |bytes: usize| end.len().checked_sub(bytes).unwrap_or_else(|| broken("not a Vortex file"));
        require(size >= (MAGIC.len() + TAIL) as u64 && end[before(MAGIC.len())..] == *MAGIC, "not a Vortex file");
        let version = u16_at(end, before(TAIL));
        require(version == 1, "it has a newer version of the format, which can't be read yet");
        let len = u16_at(end, before(TAIL - 2)) as usize;
        let postscript = Table::root(&end[before(TAIL + len)..end.len() - TAIL]);
        let place = |field: usize| {
            let table = postscript.table(field)?;
            require(table.table(3).is_none_or(|compression| compression.u8(0) == 0) && !table.has(4), "it's compressed or encrypted as a whole, which can't be read yet");
            let start = table.u64(0);
            let end = start.checked_add(table.u32(1) as u64).filter(|end| *end <= size);
            Some(start..end.unwrap_or_else(|| broken("a part of it is outside of the file")))
        };
        let needed = |field: usize| place(field).unwrap_or_else(|| broken("it doesn't say what's in it"));
        Places { ty: place(0).unwrap_or_else(|| broken("it was written without its schema")), layout: needed(1), statistics: place(2), footer: needed(3) }
    }
}
