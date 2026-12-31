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
    flat::{Table, u16_at},
    conditions::{Conditions, in_both, rows_of},
    layout::{Layout, LayoutKind, Segments, Zones},
    scan::Scan,
    statistics::{self, Statistics},
    types::{DType, Kind, Path, Step},
    values::Room,
};
use extension::{Error, Facts, FileBytes, FileColumn, Memory, Piece, Result, Schema, Storage, TEXT_SLACK, Type, UnsupportedColumn, Zone, broken, reading, require};
use std::{
    collections::BTreeSet,
    io,
    ops::Range,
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
    /// Everything that's [stored](Type::stored_types) for these.
    stored: Vec<StoredColumn>,
    /// All of them, also those that can't be used.
    columns: Vec<FileColumn>,
    schema: Schema,
}

struct StoredColumn {
    name: String,
    /// Which part of the file's type it is.
    path: Path,
    ty: Type,
    can_be_null: bool,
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
        let of_file = &ty;
        let (mut stored, mut columns) = (vec![], vec![]);
        for (name, path, field) in fields {
            let as_type = field.ty(zone);
            if let Ok(as_type) = as_type {
                let parts = field.parts(zone).into_iter().zip(as_type.stored_names(&name));
                stored.extend(parts.map(|((part, ty), name)| {
                    let path = [&path[..], &part].concat();
                    // Those of a struct say whether it's there.
                    let statistics = known.iter().find(|(of, _)| *of == path).map(|(_, known)| known.clone()).unwrap_or_default();
                    StoredColumn { name, can_be_null: can_be_null(of_file, &path), path, ty, statistics }
                }));
            }
            columns.push(FileColumn { name, ty: as_type });
        }
        let stored: Vec<StoredColumn> = stored;
        let of_stored: Vec<Type> = stored.iter().map(|column| column.ty).collect();
        let facts = Facts::of_pieces(&[Piece { rows: layout.rows, file: 0 }], &of_stored, |_, column| stored[column].known());
        let (names, types): (Vec<String>, Vec<Type>) = columns.iter().filter_map(|column| Some((column.name.clone(), *column.ty.as_ref().ok()?))).unzip();
        let unsupported = columns.iter().filter_map(|column| Some(UnsupportedColumn { name: column.name.clone(), reason: column.ty.as_ref().err()?.clone() })).collect();
        let schema = Schema { unsupported, ..Schema::with_types(names, &types, facts) };
        let encodings = footer.vector(0).tables().map(|table| table.text(0).to_string()).collect();
        Ok(VortexFile { storage, size, encodings, segments, ty, layout, stored, columns, schema })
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

    /// All columns, as SQL sees them.
    pub fn columns(&self) -> &[FileColumn] {
        &self.columns
    }

    /// What the file says about a whole column.
    pub fn statistics(&self, column: usize) -> &Statistics {
        &self.stored[column].statistics
    }

    /// The same for the rules of the engine.
    pub fn known(&self, column: usize) -> extension::Statistics<'_> {
        self.stored[column].known()
    }

    /// How many rows each zone of a column has, if it has any.
    pub fn rows_of_zone(&self, column: usize) -> Option<usize> {
        self.zones_of(column).map(|(zones, _)| zones.rows)
    }

    /// What the file says about each zone of a column, which has to be read first.
    pub async fn zones(&self, column: usize, memory: &(dyn Memory + Send)) -> Result<Vec<Statistics>> {
        let fetched = self.fetch(self.segments_of_zones(&[column])).await?;
        self.decode_zones(column, &fetched, memory)
    }

    /// Which rows can match these conditions, in order and without gaps between those that follow each other. That goes by the statistics of the file, and then by those of its zones, which are
    /// read at once for all columns with a condition.
    pub async fn needed_rows(&self, conditions: &Conditions<'_>, memory: &(dyn Memory + Send)) -> Result<Vec<Range<usize>>> {
        let (rows, columns) = (self.rows(), conditions.columns());
        let can_match = |column: usize, rows: usize, known: &Statistics| conditions.can_match(column, rows, &known.known(self.stored[column].ty));
        if rows == 0 || !columns.iter().all(|column| can_match(*column, rows, self.statistics(*column))) {
            return Ok(vec![]);
        }
        let fetched = self.fetch(self.segments_of_zones(&columns)).await?;
        let mut needed = vec![0..rows];
        for column in columns {
            let Some(of_zone) = self.rows_of_zone(column) else { continue };
            let zones = self.decode_zones(column, &fetched, memory)?;
            let can_match = |(zone, known): (usize, &Statistics)| can_match(column, of_zone.min(rows - zone * of_zone), known);
            needed = in_both(&needed, &rows_of(zones.iter().enumerate().map(can_match), of_zone, rows));
        }
        Ok(needed)
    }

    fn segments_of_zones(&self, columns: &[usize]) -> BTreeSet<u32> {
        let mut segments = BTreeSet::new();
        for (zones, _) in columns.iter().filter_map(|column| self.zones_of(*column)) {
            zones.known().for_each(|(_, path)| zones.table.segments(0..zones.table.rows, &path, &mut segments));
        }
        segments
    }

    /// Given the bytes of at least these zones.
    fn decode_zones(&self, column: usize, fetched: &Fetched, memory: &dyn Memory) -> Result<Vec<Statistics>> {
        let Some((zones, ty)) = self.zones_of(column) else { return Ok(vec![]) };
        let table = Zones::ty(&zones.columns, ty);
        reading(|| self.place(column), || {
            let room = Room::new(memory);
            room.take(zones.table.rows, size_of::<Statistics>() * (zones.columns.len() + 1));
            let rows: Vec<usize> = (0..zones.table.rows).collect();
            let decode = |path: &[Step]| {
                let segments = Segments::new(fetched, &self.encodings, memory);
                zones.table.decode(&rows, &table, path, &segments)
            };
            let columns = zones.known().map(|(column, path)| (column, decode(&path))).collect();
            Ok(statistics::of_zones(zones.table.rows, columns, ty, self.stored[column].ty))
        })
    }

    /// The zones of a column with their type, if they can be used.
    fn zones_of(&self, column: usize) -> Option<(&Zones, &DType)> {
        let (mut layout, mut ty, mut is_in_struct) = (&self.layout, &self.ty, false);
        let mut path = &self.stored[column].path[..];
        loop {
            match (&layout.kind, path) {
                (LayoutKind::Struct { fields, .. }, [Step::Field(number), rest @ ..]) => {
                    let Kind::Struct(types) = &ty.kind else { return None };
                    is_in_struct |= ty.nullable;
                    (layout, ty, path) = (&fields[*number], &types[*number].1, rest);
                }
                // What it says about lists isn't about the values in them.
                (LayoutKind::Zoned { zones: Some(zones), .. }, []) if !self.stored[column].ty.is_composite() => return (zones.are_logical || !is_in_struct).then_some((zones, ty)),
                (LayoutKind::Zoned { data, .. }, _) => layout = data,
                _ => return None,
            }
        }
    }

    /// Which segments have some rows of these columns.
    fn segments_of(&self, columns: &[usize], rows: Range<usize>) -> BTreeSet<u32> {
        let mut segments = BTreeSet::new();
        columns.iter().for_each(|column| self.layout.segments(rows.clone(), &self.stored[*column].path, &mut segments));
        segments
    }

    /// What has to be fetched for some rows of these columns.
    pub fn needed(&self, columns: &[usize], rows: Range<usize>) -> Result<Needed> {
        self.places_of(self.segments_of(columns, rows))
    }

    fn places_of(&self, segments: BTreeSet<u32>) -> Result<Needed> {
        reading(|| self.storage.name(), || {
            let ranges: Vec<Range<u64>> = segments.iter().map(|segment| self.place_of(*segment)).collect();
            // If many of them had the same bytes, a small file would need any amount of memory.
            require(ranges.iter().map(|range| range.end - range.start).sum::<u64>() <= self.size, "its parts are larger than the file");
            Ok(Needed { segments: segments.into_iter().collect(), ranges })
        })
    }

    /// Reads what's needed for some rows of these columns.
    pub async fn read(&self, columns: &[usize], rows: Range<usize>) -> Result<Fetched<'static>> {
        self.fetch(self.segments_of(columns, rows)).await
    }

    async fn fetch(&self, segments: BTreeSet<u32>) -> Result<Fetched<'static>> {
        let Needed { segments, ranges } = self.places_of(segments)?;
        let mut fetched: Vec<Option<FileBytes>> = ranges.iter().map(|range| self.storage.cached(range.clone(), PADDING)).collect();
        let missing: Vec<&Range<u64>> = ranges.iter().zip(&fetched).filter(|(_, bytes)| bytes.is_none()).map(|(range, _)| range).collect();
        if !missing.is_empty() {
            let len = |range: &Range<u64>| (range.end - range.start) as usize;
            let buffers = missing.iter().map(|range| ((*range).clone(), vec![0; len(range) + PADDING])).collect();
            let read = self.storage.read(buffers).await.map_err(|source| Error::Io { name: self.storage.name(), source })?;
            let mut read = missing.into_iter().map(len).zip(read).map(|(len, bytes)| FileBytes::Buffer(bytes, len));
            fetched.iter_mut().filter(|bytes| bytes.is_none()).for_each(|bytes| *bytes = read.next());
        }
        Ok(Fetched { segments, bytes: Bytes::Own(fetched.into_iter().map(|bytes| bytes.expect("all of them were read")).collect()) })
    }

    fn place_of(&self, segment: u32) -> Range<u64> {
        let Some((place, is_changed)) = self.segments.get(segment as usize) else { broken("a part of it isn't in its list of parts") };
        require(!is_changed, "it's compressed or encrypted as a whole, which can't be read yet");
        place.clone()
    }

    /// For reading its rows, given the bytes of everything that these need.
    pub fn scan<'a>(&'a self, fetched: &'a Fetched<'a>, memory: &'a dyn Memory) -> Scan<'a> {
        Scan::new(self, fetched, memory)
    }

    pub(crate) fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The type of the whole file, and where in it a column is.
    pub(crate) fn ty_of(&self, column: usize) -> (&DType, &[Step]) {
        (&self.ty, &self.stored[column].path)
    }

    /// As a query sees it.
    pub(crate) fn type_of(&self, column: usize) -> Type {
        self.stored[column].ty
    }

    /// Those that the file has, by number.
    pub(crate) fn encodings(&self) -> &[String] {
        &self.encodings
    }

    /// The names of all encodings among the segments that were read.
    pub fn encodings_in<'a>(&'a self, fetched: &'a Fetched<'a>) -> Result<BTreeSet<&'a str>> {
        let mut names = BTreeSet::new();
        reading(|| self.storage.name(), || {
            // The trees of some files are in their layouts, but these have them in both places.
            fetched.all().iter().for_each(|segment| Node::parse(segment, None, &self.encodings).encodings(&mut names));
            Ok(())
        })?;
        Ok(names)
    }

    /// For errors.
    pub(crate) fn place(&self, column: usize) -> String {
        format!("{}, column `{}`", self.storage.name(), self.stored[column].name)
    }
}

/// Whether a part of a type can be null, also because of a struct around it.
fn can_be_null(ty: &DType, path: &[Step]) -> bool {
    ty.nullable || matches!((&ty.kind, path), (Kind::Struct(fields), [Step::Field(number), rest @ ..]) if can_be_null(&fields[*number].1, rest))
}

impl StoredColumn {
    fn known(&self) -> extension::Statistics<'_> {
        let known = self.statistics.known(self.ty);
        if self.can_be_null { known } else { extension::Statistics { nulls: Some(0), ..known } }
    }
}

/// How many bytes can be read after each segment. Texts can refer to it, and are read a bit further than they are long.
pub const PADDING: usize = TEXT_SLACK;

/// Some segments, and where they are in the file.
pub struct Needed {
    /// In order.
    segments: Vec<u32>,
    pub ranges: Vec<Range<u64>>,
}

/// The bytes of some segments.
pub struct Fetched<'f> {
    segments: Vec<u32>,
    bytes: Bytes<'f>,
}

enum Bytes<'f> {
    Own(Vec<FileBytes>),
    /// What the engine has fetched.
    Given(&'f [FileBytes]),
}

impl<'f> Fetched<'f> {
    /// The bytes of each range. After these, [`PADDING`] more can be read.
    pub fn new(Needed { segments, .. }: Needed, bytes: &'f [FileBytes]) -> Self {
        assert_eq!(segments.len(), bytes.len(), "each range was fetched");
        Fetched { segments, bytes: Bytes::Given(bytes) }
    }

    fn all(&self) -> &[FileBytes] {
        match &self.bytes {
            Bytes::Own(bytes) => bytes,
            Bytes::Given(bytes) => bytes,
        }
    }

    pub fn get(&self, segment: u32) -> &[u8] {
        let Ok(number) = self.segments.binary_search(&segment) else { broken("a part of it is needed that wasn't read") };
        &self.all()[number]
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
