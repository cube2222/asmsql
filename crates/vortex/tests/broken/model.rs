//! A file as a tree of everything that it says about itself, which can be changed and written again.

use extension::flat::{Table, Vector, u32_at};

/// A value in a [FlatBuffer](extension::flat).
#[derive(Clone, Debug)]
pub enum Flat {
    /// With its size in bytes.
    Number(u64, usize),
    /// Bytes that can be a message of Protobuf, after this many others.
    Bytes(Vec<u8>, Option<(usize, Proto)>),
    Table(Vec<Option<Flat>>),
    /// Tables or texts.
    Several(Vec<Flat>),
    Numbers(Vec<u64>, usize),
    /// Values that have several numbers each, one right after the other.
    Structs(Vec<Vec<(u64, usize)>>),
}

/// The fields of a message.
#[derive(Clone, Debug, PartialEq)]
pub struct Proto(Vec<(u64, Field)>);

#[derive(Clone, Debug, PartialEq)]
enum Field {
    Number(u64),
    Fixed(u64, usize),
    Bytes(Vec<u8>),
    Message(Proto),
}

/// What to expect in a table.
#[derive(Clone, Copy)]
enum Shape {
    Number(usize),
    Bytes,
    Table(fn() -> Vec<Shape>),
    Tables(fn() -> Vec<Shape>),
    Texts,
    Numbers(usize),
    Structs(&'static [usize]),
    /// A type, whose number is in the field before it.
    Type,
}

fn footer() -> Vec<Shape> {
    let name = || vec![Shape::Bytes];
    vec![Shape::Tables(name), Shape::Tables(name), Shape::Structs(&[8, 4, 1, 1, 2])]
}

fn layout() -> Vec<Shape> {
    vec![Shape::Number(2), Shape::Number(8), Shape::Bytes, Shape::Tables(layout), Shape::Numbers(4)]
}

fn array() -> Vec<Shape> {
    // Nobody reads the statistics that come after these.
    fn node() -> Vec<Shape> {
        vec![Shape::Number(2), Shape::Bytes, Shape::Tables(node), Shape::Numbers(2)]
    }
    vec![Shape::Table(node), Shape::Structs(&[2, 1, 1, 4])]
}

fn dtype() -> Vec<Shape> {
    vec![Shape::Number(1), Shape::Type]
}

fn fields_of_type(number: u8) -> Vec<Shape> {
    use Shape::*;
    match number {
        2 | 5 | 6 | 11 => vec![Number(1)],
        3 => vec![Number(1); 2],
        4 => vec![Number(1); 3],
        7 => vec![Texts, Tables(dtype), Number(1)],
        8 => vec![Table(dtype), Number(1)],
        9 => vec![Bytes, Table(dtype), Bytes],
        10 => vec![Table(dtype), Number(4), Number(1)],
        13 => vec![Table(dtype), Table(dtype), Number(1), Number(1)],
        _ => vec![],
    }
}

fn statistics() -> Vec<Shape> {
    let older = || vec![Shape::Bytes, Shape::Number(1), Shape::Bytes, Shape::Number(1), Shape::Bytes, Shape::Number(1), Shape::Number(1), Shape::Number(1), Shape::Number(8), Shape::Number(8), Shape::Number(8)];
    vec![Shape::Tables(older), Shape::Tables(|| vec![Shape::Bytes; 2]), Shape::Tables(|| vec![Shape::Numbers(2)]), Shape::Numbers(2), Shape::Bytes]
}

impl Flat {
    fn parse(table: Table, shape: &[Shape]) -> Self {
        let field = |(number, shape): (usize, &Shape)| {
            let tables = |shape: fn() -> Vec<Shape>| table.vector(number).tables().map(|table| Flat::parse(table, &shape())).collect();
            table.has(number).then(|| match *shape {
                Shape::Number(1) => Flat::Number(table.u8(number) as u64, 1),
                Shape::Number(2) => Flat::Number(table.u16(number) as u64, 2),
                Shape::Number(4) => Flat::Number(table.u32(number) as u64, 4),
                Shape::Number(_) => Flat::Number(table.u64(number), 8),
                Shape::Bytes => Flat::bytes(table.bytes(number)),
                Shape::Table(shape) => Flat::parse(table.table(number).unwrap(), &shape()),
                Shape::Tables(shape) => Flat::Several(tables(shape)),
                Shape::Texts => Flat::Several((0..table.vector(number).len).map(|i| Flat::Bytes(table.vector(number).text(i).into(), None)).collect()),
                Shape::Numbers(size) => Flat::Numbers((0..table.vector(number).len).map(|i| if size == 2 { table.vector(number).u16(i) as u64 } else { table.vector(number).u32(i) as u64 }).collect(), size),
                Shape::Structs(sizes) => {
                    let of = |vector: Vector, i: usize| {
                        let bytes = if sizes.len() == 5 { vector.value::<16>(i).to_vec() } else { vector.value::<8>(i).to_vec() };
                        let mut at = 0;
                        sizes.iter().map(|size| { at += size; (little(&bytes[at - size..at]), *size) }).collect()
                    };
                    Flat::Structs((0..table.vector(number).len).map(|i| of(table.vector(number), i)).collect())
                }
                Shape::Type => Flat::parse(table.table(number).unwrap(), &fields_of_type(table.u8(0))),
            })
        };
        Flat::Table(shape.iter().enumerate().map(field).collect())
    }

    fn bytes(bytes: &[u8]) -> Self {
        // Zones have a byte with a version first.
        let proto = [0, 1].into_iter().filter(|before| *before < bytes.len()).find_map(|before| Some((before, Proto::parse(&bytes[before..])?)));
        Flat::Bytes(bytes.to_vec(), proto)
    }

    pub fn write(&self) -> Vec<u8> {
        let mut out = vec![0; 4];
        self.add(0, &mut out);
        out
    }

    /// Writes something with a size of its own after everything else, and a reference to it at a place that has room for that.
    fn add(&self, reference: usize, out: &mut Vec<u8>) {
        let start = match self {
            Flat::Table(fields) => {
                let sizes: Vec<usize> = fields.iter().map(|field| field.as_ref().map_or(0, |field| if let Flat::Number(_, size) = field { *size } else { 4 })).collect();
                let description = out.len();
                out.extend((4 + 2 * fields.len() as u16).to_le_bytes());
                out.extend((4 + sizes.iter().sum::<usize>() as u16).to_le_bytes());
                let mut at = 4;
                for size in &sizes {
                    out.extend((if *size == 0 { 0 } else { at as u16 }).to_le_bytes());
                    at += size;
                }
                let start = out.len();
                out.extend(((start - description) as i32).to_le_bytes());
                let mut references = vec![];
                for (field, size) in fields.iter().zip(sizes) {
                    match field {
                        Some(Flat::Number(number, size)) => out.extend(&number.to_le_bytes()[..*size]),
                        Some(other) => {
                            references.push((out.len(), other));
                            out.extend([0; 4]);
                        }
                        None => assert_eq!(size, 0),
                    }
                }
                references.into_iter().for_each(|(at, other)| other.add(at, out));
                start
            }
            Flat::Several(values) => {
                let start = out.len();
                out.extend((values.len() as u32).to_le_bytes());
                out.extend(vec![0; 4 * values.len()]);
                values.iter().enumerate().for_each(|(i, value)| value.add(start + 4 + 4 * i, out));
                start
            }
            Flat::Bytes(bytes, proto) => {
                let bytes = proto.as_ref().map_or(bytes.clone(), |(before, proto)| [&bytes[..*before], &proto.write()].concat());
                let start = out.len();
                out.extend((bytes.len() as u32).to_le_bytes());
                out.extend(bytes);
                start
            }
            Flat::Numbers(numbers, size) => {
                let start = out.len();
                out.extend((numbers.len() as u32).to_le_bytes());
                numbers.iter().for_each(|number| out.extend(&number.to_le_bytes()[..*size]));
                start
            }
            Flat::Structs(values) => {
                let start = out.len();
                out.extend((values.len() as u32).to_le_bytes());
                values.iter().flatten().for_each(|(number, size)| out.extend(&number.to_le_bytes()[..*size]));
                start
            }
            Flat::Number(..) => unreachable!("numbers are in their table"),
        };
        out[reference..reference + 4].copy_from_slice(&((start - reference) as u32).to_le_bytes());
    }

    /// Calls something for each number, with its size. Lists also get longer and shorter that way: their length is a number as well.
    pub fn numbers(&mut self, visit: &mut dyn FnMut(&mut u64, usize)) {
        fn len<T: Clone>(values: &mut Vec<T>, visit: &mut dyn FnMut(&mut u64, usize)) {
            let mut len = values.len() as u64;
            visit(&mut len, 1);
            if let Some(last) = values.last().cloned() {
                values.resize((len as usize).min(300), last);
            }
        }
        match self {
            Flat::Number(number, size) => visit(number, *size),
            Flat::Table(fields) => fields.iter_mut().flatten().for_each(|field| field.numbers(visit)),
            Flat::Several(values) => {
                values.iter_mut().for_each(|value| value.numbers(visit));
                len(values, visit);
            }
            Flat::Bytes(bytes, proto) => {
                if let Some((_, proto)) = proto {
                    return proto.numbers(visit);
                }
                // Only the first ones, because all of a name are the same.
                for byte in bytes.iter_mut().take(5) {
                    let mut number = *byte as u64;
                    visit(&mut number, 1);
                    *byte = number as u8;
                }
                len(bytes, visit);
            }
            Flat::Numbers(numbers, size) => {
                numbers.iter_mut().for_each(|number| visit(number, *size));
                len(numbers, visit);
            }
            Flat::Structs(values) => {
                values.iter_mut().flatten().for_each(|(number, size)| visit(number, *size));
                len(values, visit);
            }
        }
    }

    /// The value of a field.
    pub fn field(&mut self, number: usize) -> &mut Flat {
        let Flat::Table(fields) = self else { panic!("it's a table") };
        fields[number].as_mut().unwrap()
    }
}

fn little(bytes: &[u8]) -> u64 {
    bytes.iter().rev().fold(0, |number, byte| number << 8 | *byte as u64)
}

impl Proto {
    /// `None` if it isn't a message that can be written again.
    fn parse(all: &[u8]) -> Option<Self> {
        fn varint(bytes: &mut &[u8]) -> Option<u64> {
            let len = bytes.iter().take(10).position(|byte| *byte < 0x80)? + 1;
            let number = bytes[..len].iter().rev().fold(0u64, |number, byte| number.wrapping_shl(7) | (byte & 0x7f) as u64);
            *bytes = &bytes[len..];
            Some(number)
        }
        let (mut bytes, mut fields) = (all, vec![]);
        while !bytes.is_empty() {
            let key = varint(&mut bytes)?;
            let field = match key & 7 {
                0 => Field::Number(varint(&mut bytes)?),
                1 | 5 => {
                    let size = if key & 7 == 1 { 8 } else { 4 };
                    let number = little(bytes.get(..size)?);
                    bytes = &bytes[size..];
                    Field::Fixed(number, size)
                }
                2 => {
                    let len = varint(&mut bytes)? as usize;
                    let inner = bytes.get(..len)?;
                    bytes = &bytes[len..];
                    Proto::parse(inner).filter(|_| len > 0).map_or(Field::Bytes(inner.to_vec()), Field::Message)
                }
                _ => return None,
            };
            fields.push((key >> 3, field));
        }
        let proto = Proto(fields);
        (proto.0.iter().all(|(number, _)| (1..=16).contains(number)) && proto.write() == all).then_some(proto)
    }

    fn write(&self) -> Vec<u8> {
        fn varint(mut number: u64, out: &mut Vec<u8>) {
            while number >= 0x80 {
                out.push(number as u8 | 0x80);
                number >>= 7;
            }
            out.push(number as u8);
        }
        let mut out = vec![];
        for (number, field) in &self.0 {
            let mut bytes = |bytes: &[u8]| {
                varint(number << 3 | 2, &mut out);
                varint(bytes.len() as u64, &mut out);
                out.extend(bytes);
            };
            match field {
                Field::Bytes(inner) => bytes(inner),
                Field::Message(inner) => bytes(&inner.write()),
                Field::Number(value) => {
                    varint(number << 3, &mut out);
                    varint(*value, &mut out);
                }
                Field::Fixed(value, size) => {
                    varint(number << 3 | if *size == 8 { 1 } else { 5 }, &mut out);
                    out.extend(&value.to_le_bytes()[..*size]);
                }
            }
        }
        out
    }

    fn numbers(&mut self, visit: &mut dyn FnMut(&mut u64, usize)) {
        for (number, field) in &mut self.0 {
            // Another field, also one that nobody knows.
            visit(number, 1);
            match field {
                Field::Number(value) => visit(value, 8),
                Field::Fixed(value, size) => visit(value, *size),
                Field::Message(inner) => inner.numbers(visit),
                Field::Bytes(bytes) => {
                    for byte in bytes.iter_mut().take(5) {
                        let mut number = *byte as u64;
                        visit(&mut number, 1);
                        *byte = number as u8;
                    }
                }
            }
        }
    }
}

/// A file. Its segments keep their places as long as nobody changes these.
#[derive(Clone)]
pub struct Model {
    pub segments: Vec<Segment>,
    pub ty: Flat,
    pub layout: Flat,
    pub statistics: Option<Flat>,
    pub footer: Flat,
    /// What's added to each number of the postscript. The right ones are only known when the file is written.
    pub postscript: Vec<(usize, u64)>,
}

#[derive(Clone)]
pub struct Segment {
    /// All of its buffers, with what's between them.
    pub buffers: Vec<u8>,
    pub tree: Flat,
}

impl Model {
    pub fn parse(file: &[u8]) -> Self {
        let end = file.len() - 8;
        let post = Table::root(&file[end - u16::from_le_bytes([file[end + 2], file[end + 3]]) as usize..end]);
        let part = |number: usize| post.table(number).map(|place| &file[place.u64(0) as usize..][..place.u32(1) as usize]);
        let footer = Flat::parse(Table::root(part(3).unwrap()), &footer());
        let Flat::Table(fields) = &footer else { unreachable!() };
        let Some(Flat::Structs(places)) = &fields[2] else { panic!("it has no segments") };
        let segment = |place: &Vec<(u64, usize)>| {
            let bytes = &file[place[0].0 as usize..][..place[1].0 as usize];
            let end = bytes.len() - 4;
            let start = end - u32_at(bytes, end) as usize;
            Segment { buffers: bytes[..start].to_vec(), tree: Flat::parse(Table::root(&bytes[start..end]), &array()) }
        };
        let segments = places.iter().map(segment).collect();
        Model {
            segments,
            ty: Flat::parse(Table::root(part(0).unwrap()), &dtype()),
            layout: Flat::parse(Table::root(part(1).unwrap()), &layout()),
            statistics: part(2).map(|bytes| Flat::parse(Table::root(bytes), &statistics())),
            footer,
            postscript: vec![],
        }
    }

    /// `change` can change the places of the segments once these are known.
    pub fn write(&self, change: impl FnOnce(&mut Flat)) -> Vec<u8> {
        let mut out = b"VTXF".to_vec();
        let mut footer = self.footer.clone();
        let Flat::Structs(places) = footer.field(2) else { unreachable!() };
        for (segment, place) in self.segments.iter().zip(places) {
            let start = out.len();
            let tree = segment.tree.write();
            out.extend(&segment.buffers);
            out.extend(&tree);
            out.extend((tree.len() as u32).to_le_bytes());
            (place[0].0, place[1].0) = (start as u64, (out.len() - start) as u64);
        }
        change(&mut footer);
        let mut numbers = vec![];
        for part in [Some(&self.ty), Some(&self.layout), self.statistics.as_ref(), Some(&footer)] {
            let start = out.len();
            out.extend(part.map(Flat::write).unwrap_or_default());
            numbers.push(part.map(|_| [start as u64, (out.len() - start) as u64]));
        }
        for (number, to) in &self.postscript {
            if let Some(numbers) = &mut numbers[number / 2] {
                numbers[number % 2] = numbers[number % 2].wrapping_add(*to);
            }
        }
        let table = |[start, len]: [u64; 2]| Flat::Table(vec![Some(Flat::Number(start, 8)), Some(Flat::Number(len & u32::MAX as u64, 4)), Some(Flat::Number(3, 1))]);
        let postscript = Flat::Table(numbers.into_iter().map(|numbers| numbers.map(table)).collect()).write();
        out.extend(&postscript);
        out.extend(1u16.to_le_bytes());
        out.extend((postscript.len() as u16).to_le_bytes());
        out.extend(b"VTXF");
        out
    }
}
