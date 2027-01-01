//! Files that no official writer would write.

use crate::model::Flat;

/// What it is, whether it's a valid file, and how it's made.
pub const HANDMADE: &[(&str, bool, fn() -> Vec<u8>)] = &[
    ("an empty file", false, Vec::new),
    ("only the start", false, || b"VTXF".to_vec()),
    ("only the start and the end", false, || b"VTXF\x01\0\0\0VTXF".to_vec()),
    ("another version", false, || {
        let mut file = numbers(NUMBER, 3);
        let at = file.len() - 8;
        file[at] = 2;
        file
    }),
    ("a file that's fine", true, || numbers(NUMBER, 3)),
    ("very many rows with the same number", true, || numbers(NUMBER, 1 << 39)),
    ("too many rows", false, || numbers(NUMBER, 1 << 40)),
    ("far too many rows", false, || numbers(NUMBER, 1 << 60)),
    ("a few layouts that are the same", true, || with_layout(doubled(3, 1))),
    ("a few types that are the same", true, || with_type(doubled_types(3, 2))),
    ("layouts that lead to the same one again and again", false, || with_layout(doubled(62, 1))),
    ("layouts that are nested too deep", false, || with_layout(doubled(5000, 0))),
    ("types that lead to the same one again and again", false, || with_type(doubled_types(30, 2))),
    ("types that are nested too deep", false, || with_type(doubled_types(5000, 1))),
    ("encodings that lead to the same one again and again", false, || with_array(doubled_arrays(60, 2))),
    ("encodings that are nested too deep", false, || with_array(doubled_arrays(5000, 1))),
    // Where each run ends would need far more memory than there is.
    ("more runs than fit into memory", false, || single(&[("vortex.runend", vec![(1, 3), (2, 1 << 35)], vec![1, 2], vec![]), ("vortex.sequence", vec![], vec![], vec![]), (CONSTANT, vec![], vec![], NUMBER.to_vec())], 1 << 35, &[(1, sequence(1, 1))])),
    ("runs whose ends are runs as well", false, || {
        // Each one would have to be decoded for each value of the one around it.
        let mut nodes: Vec<Node> = (0..40).map(|i| ("vortex.runend", vec![(1, 3), (2, 1 << 35)], vec![i + 1, 41], vec![])).collect();
        nodes.extend([("vortex.sequence", vec![], vec![], vec![]), (CONSTANT, vec![], vec![], NUMBER.to_vec())]);
        single(&nodes, 1 << 35, &[(40, sequence(1, 1))])
    }),
    ("a dictionary with more entries than there could be", true, || single(&[("vortex.dict", vec![(1, u32::MAX as u64), (2, 0)], vec![1, 2], vec![]), (CONSTANT, vec![], vec![], vec![0x20, 9]), (CONSTANT, vec![], vec![], NUMBER.to_vec())], 100, &[])),
    ("a text as a text", true, || text_as(5, vec![])),
    // Its bytes would be a list with two billion values.
    ("a text as a list", false, || text_as(8, vec![Some(whole_number())])),
    ("a text as a list of lists", false, || text_as(8, vec![Some(Flat::Table(vec![Some(Flat::Number(8, 1)), Some(Flat::Table(vec![Some(whole_number())]))]))])),
    ("a text as a decimal with many digits", false, || text_as(4, vec![Some(Flat::Number(30, 1)), Some(Flat::Number(2, 1))])),
    ("a text as a number", false, || text_as(3, vec![Some(Flat::Number(7, 1))])),
    ("a decimal with more digits than its type", false, || {
        let ty = Flat::Table(vec![Some(Flat::Number(4, 1)), Some(Flat::Table(vec![Some(Flat::Number(20, 1)), Some(Flat::Number(2, 1))]))]);
        let value = [&[0x42, 9][..], &(10i128.pow(20)).to_le_bytes()[..9]].concat();
        single_of(ty.write(), &[(CONSTANT, vec![], vec![], value)], 1, &[])
    }),
    ("very many rows with a dictionary of very many equal texts", true, || single_of(Flat::Table(vec![Some(Flat::Number(5, 1)), Some(Flat::Table(vec![]))]).write(), &[("vortex.dict", vec![(1, 1 << 38), (2, 3)], vec![1, 2], vec![]), (CONSTANT, vec![], vec![], vec![0x20, 9]), (CONSTANT, vec![], vec![], vec![0x3a, 1, b'a'])], 1 << 39, &[])),
    ("a dictionary of plain texts", true, || plain_texts(200)),
    ("several pieces of these", true, || pieces_of_texts(5, 700)),
    ("several pieces of numbers with a dictionary", true, || pieces_of_numbers(5, 5000)),
    ("an empty dictionary, and only nulls", true, || single(&[("vortex.dict", vec![(1, 0), (2, 0)], vec![1, 2], vec![]), (CONSTANT, vec![], vec![], vec![0x08, 0]), (CONSTANT, vec![], vec![], NUMBER.to_vec())], 100, &[])),
    ("a code that isn't in its dictionary", false, || single(&[("vortex.dict", vec![(1, 5), (2, 0)], vec![1, 2], vec![]), (CONSTANT, vec![], vec![], vec![0x20, 9]), (CONSTANT, vec![], vec![], NUMBER.to_vec())], 100, &[])),
];

/// The number 5, as a [single value](https://github.com/vortex-data/vortex/blob/develop/vortex-array/proto/scalar.proto).
const NUMBER: &[u8] = &[0x18, 10];
const CONSTANT: &str = "vortex.constant";

/// An encoding, its settings, the numbers of its children among all of them, and its buffer.
type Node = (&'static str, Vec<(u64, u64)>, Vec<usize>, Vec<u8>);

fn message(fields: &[(u64, u64)]) -> Vec<u8> {
    let mut out = vec![];
    for (number, value) in fields {
        out.push((number << 3) as u8);
        let mut value = *value;
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }
    out
}

/// The settings of a sequence, with small numbers that aren't negative.
fn sequence(first: u8, step: u8) -> Vec<u8> {
    vec![0x0a, 2, 0x20, first, 0x12, 2, 0x20, step]
}

/// A file with a single column of whole numbers, which is a single array. `settings` are for some of the encodings, instead of the ones that they have.
fn single(nodes: &[Node], rows: u64, settings: &[(usize, Vec<u8>)]) -> Vec<u8> {
    single_of(number_type(), nodes, rows, settings)
}

/// A file with a short text in a column of another type.
fn text_as(kind: u64, fields: Vec<Option<Flat>>) -> Vec<u8> {
    let text = [&4u32.to_le_bytes()[..], &[255; 4], &[0; 8]].concat();
    single_of(Flat::Table(vec![Some(Flat::Number(kind, 1)), Some(Flat::Table(fields))]).write(), &[("vortex.varbinview", vec![], vec![], text)], 1, &[])
}

/// A file with [`PLAIN`] texts in turns, in a dictionary that has them as they are. The official writer would compress them.
pub fn plain_texts(rows: u64) -> Vec<u8> {
    pieces_of_texts(1, rows)
}

/// The same in several pieces, with so many rows each. They all have the same bytes.
pub fn pieces_of_texts(pieces: usize, rows: u64) -> Vec<u8> {
    let ends = (0..=PLAIN.len()).map(|count| PLAIN[..count].iter().map(|text| text.len() as u32).sum::<u32>());
    let nodes: Vec<Node> = vec![
        ("vortex.dict", vec![(1, PLAIN.len() as u64), (2, 0)], vec![1, 2], vec![]),
        ("vortex.primitive", vec![], vec![], (0..rows).map(|row| (row % PLAIN.len() as u64) as u8).collect()),
        ("vortex.varbin", vec![(1, 2)], vec![3], PLAIN.concat().into()),
        ("vortex.primitive", vec![], vec![], ends.flat_map(u32::to_le_bytes).collect()),
    ];
    let (segment, names) = array_of(&nodes, &[]);
    in_pieces(&Flat::Table(vec![Some(Flat::Number(5, 1)), Some(Flat::Table(vec![]))]).write(), &vec![0; pieces], rows, &[segment], &names)
}

/// Several pieces of numbers with so many rows each, and a dictionary of their own. In piece 2, it has 200, 201 and 202, which come in turns.
pub fn pieces_of_numbers(pieces: usize, rows: u64) -> Vec<u8> {
    let (segments, names): (Vec<_>, Vec<_>) = (0..pieces as i64)
        .map(|piece| {
            let nodes: Vec<Node> = vec![
                ("vortex.dict", vec![(1, 3), (2, 0)], vec![1, 2], vec![]),
                ("vortex.primitive", vec![], vec![], (0..rows).map(|row| (row % 3) as u8).collect()),
                ("vortex.primitive", vec![], vec![], (0..3).flat_map(|code| (100 * piece + code).to_le_bytes()).collect()),
            ];
            array_of(&nodes, &[])
        })
        .unzip();
    in_pieces(&number_type(), &(0..pieces as u64).collect::<Vec<_>>(), rows, &segments, &names[0])
}

/// A file with a column in several pieces. `of_pieces` are the numbers of their segments.
fn in_pieces(ty: &[u8], of_pieces: &[u64], rows: u64, segments: &[Vec<u8>], names: &[&str]) -> Vec<u8> {
    let piece = |segment: &u64| Flat::Table(vec![Some(Flat::Number(0, 2)), Some(Flat::Number(rows, 8)), None, None, Some(Flat::Numbers(vec![*segment], 4))]);
    let all = || Flat::Table(vec![Some(Flat::Number(1, 2)), Some(Flat::Number(rows * of_pieces.len() as u64, 8)), None, Some(Flat::Several(of_pieces.iter().map(piece).collect()))]);
    let layout = if let [only] = of_pieces { piece(only) } else { all() };
    file_with(ty, &layout.write(), segments, names, &["vortex.flat", "vortex.chunked"])
}

pub const PLAIN: [&str; 3] = ["a text that's too long for sixteen bytes", "short", "another one that has to be somewhere else"];

fn single_of(ty: Vec<u8>, nodes: &[Node], rows: u64, settings: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let (segment, names) = array_of(nodes, settings);
    let layout = Flat::Table(vec![Some(Flat::Number(0, 2)), Some(Flat::Number(rows, 8)), None, None, Some(Flat::Numbers(vec![0], 4))]).write();
    file(&ty, &layout, Some(segment), &names)
}

/// The bytes of an array, and the names of its encodings.
fn array_of(nodes: &[Node], settings: &[(usize, Vec<u8>)]) -> (Vec<u8>, Vec<&'static str>) {
    let mut names: Vec<&'static str> = nodes.iter().map(|node| node.0).collect();
    names.sort_unstable();
    names.dedup();
    fn tree(number: usize, nodes: &[Node], names: &[&str], settings: &[(usize, Vec<u8>)], buffers: &mut Vec<Vec<u8>>, left: &mut usize) -> Flat {
        let (name, fields, children, buffer) = &nodes[number];
        *left -= 1;
        let of_node = settings.iter().find(|(of, _)| *of == number).map_or_else(|| message(fields), |(_, settings)| settings.clone());
        let numbers = if buffer.is_empty() { vec![] } else { buffers.push(buffer.clone()); vec![buffers.len() as u64 - 1] };
        let children = children.iter().map(|child| tree(*child, nodes, names, settings, buffers, left)).collect();
        Flat::Table(vec![Some(Flat::Number(names.iter().position(|other| other == name).unwrap() as u64, 2)), Some(Flat::Bytes(of_node, None)), Some(Flat::Several(children)), Some(Flat::Numbers(numbers, 2))])
    }
    let mut buffers = vec![];
    let root = tree(0, nodes, &names, settings, &mut buffers, &mut 1000);
    let places = buffers.iter().map(|buffer| vec![(0, 2), (0, 1), (0, 1), (buffer.len() as u64, 4)]).collect();
    let array = Flat::Table(vec![Some(root), Some(Flat::Structs(places))]).write();
    ([&buffers.concat()[..], &array, &(array.len() as u32).to_le_bytes()].concat(), names)
}

fn numbers(value: &[u8], rows: u64) -> Vec<u8> {
    single(&[(CONSTANT, vec![], vec![], value.to_vec())], rows, &[])
}

/// Whole numbers with 64 bits.
fn number_type() -> Vec<u8> {
    whole_number().write()
}

fn whole_number() -> Flat {
    Flat::Table(vec![Some(Flat::Number(3, 1)), Some(Flat::Table(vec![Some(Flat::Number(7, 1))]))])
}

/// Puts a file together.
fn file(ty: &[u8], layout: &[u8], segment: Option<Vec<u8>>, encodings: &[&str]) -> Vec<u8> {
    file_with(ty, layout, &[segment.unwrap_or_default()], encodings, &["vortex.flat"])
}

fn file_with(ty: &[u8], layout: &[u8], segments: &[Vec<u8>], encodings: &[&str], layouts: &[&str]) -> Vec<u8> {
    let names = |names: &[&str]| Some(Flat::Several(names.iter().map(|name| Flat::Table(vec![Some(Flat::Bytes(name.as_bytes().to_vec(), None))])).collect()));
    let mut out = b"VTXF".to_vec();
    let mut add = |bytes: &[u8]| {
        let start = out.len() as u64;
        out.extend(bytes);
        (start, bytes.len() as u64)
    };
    let segments = segments.iter().map(|segment| add(segment)).map(|(start, len)| vec![(start, 8), (len, 4), (0, 4)]).collect();
    let footer = Flat::Table(vec![names(encodings), names(layouts), Some(Flat::Structs(segments))]).write();
    let places = [add(ty), add(layout), (0, 0), add(&footer)];
    let place = |(start, len): (u64, u64)| (len > 0).then(|| Flat::Table(vec![Some(Flat::Number(start, 8)), Some(Flat::Number(len, 4))]));
    let postscript = Flat::Table(places.into_iter().map(place).collect()).write();
    out.extend(&postscript);
    out.extend(1u16.to_le_bytes());
    out.extend((postscript.len() as u16).to_le_bytes());
    out.extend(b"VTXF");
    out
}

/// A file whose only column has an encoding with nothing in it.
pub fn with_encoding(name: &'static str) -> Vec<u8> {
    single(&[(name, vec![], vec![], vec![])], 10, &[])
}

/// A file without rows, with a column for each of these types, given the number of its kind and the numbers in it.
pub fn with_types(types: &[(&str, u64, &[u64])]) -> Vec<u8> {
    let ty = |(_, kind, numbers): &(&str, u64, &[u64])| Flat::Table(vec![Some(Flat::Number(*kind, 1)), Some(Flat::Table(numbers.iter().map(|number| Some(Flat::Number(*number, 1))).collect()))]);
    let names = types.iter().map(|(name, ..)| Flat::Bytes(name.as_bytes().to_vec(), None)).collect();
    let all = Flat::Table(vec![Some(Flat::Number(7, 1)), Some(Flat::Table(vec![Some(Flat::Several(names)), Some(Flat::Several(types.iter().map(ty).collect()))]))]);
    with_type(all.write())
}

fn with_layout(layout: Vec<u8>) -> Vec<u8> {
    file_with(&number_type(), &layout, &[vec![]], &[], &["vortex.chunked"])
}

fn with_type(ty: Vec<u8>) -> Vec<u8> {
    file_with(&ty, &Flat::Table(vec![None]).write(), &[vec![]], &[], &["vortex.chunked"])
}

fn with_array(array: Vec<u8>) -> Vec<u8> {
    let segment = [&array[..], &(array.len() as u32).to_le_bytes()].concat();
    let layout = Flat::Table(vec![Some(Flat::Number(0, 2)), Some(Flat::Number(10, 8)), None, None, Some(Flat::Numbers(vec![0], 4))]).write();
    file(&number_type(), &layout, Some(segment), &["vortex.masked"])
}

/// Tables with a vector of references, all of which lead to the next table. `inline` are the other fields of each one, and `field` is the number of the one with the references.
fn chain(depth: usize, references: usize, field: usize, inline: &[(usize, u64, usize)]) -> Vec<u8> {
    let mut out = 4u32.to_le_bytes().to_vec();
    // The first table comes after its description, and all have the same one.
    let fields = field.max(inline.iter().map(|(field, ..)| *field).max().unwrap_or(0)) + 1;
    let size = 4 + 4 + inline.iter().map(|(.., size)| size).sum::<usize>();
    let mut places = vec![0u16; fields];
    places[field] = 4;
    let mut at = 8;
    for (field, _, size) in inline {
        places[*field] = at;
        at += *size as u16;
    }
    for _ in 0..depth {
        let description = out.len();
        out.extend((4 + 2 * fields as u16).to_le_bytes());
        out.extend((size as u16).to_le_bytes());
        places.iter().for_each(|place| out.extend(place.to_le_bytes()));
        if description == 4 {
            let start = out.len() as u32;
            out[..4].copy_from_slice(&start.to_le_bytes());
        }
        out.extend(((out.len() - description) as i32).to_le_bytes());
        // The vector is right after the table.
        out.extend((size as u32 - 4).to_le_bytes());
        inline.iter().for_each(|(_, value, size)| out.extend(&value.to_le_bytes()[..*size]));
        out.extend((references as u32).to_le_bytes());
        let next = out.len() + 4 * references + 4 + 2 * fields;
        (0..references).for_each(|_| out.extend(((next - out.len()) as u32).to_le_bytes()));
    }
    // The last one has nothing.
    out.extend(4u16.to_le_bytes());
    out.extend(4u16.to_le_bytes());
    out.extend(vec![0; 2 * fields]);
    out.extend((4 + 2 * fields as i32).to_le_bytes());
    out
}

/// Pieces of pieces. They have no rows, so that their number is always right.
fn doubled(depth: usize, more: usize) -> Vec<u8> {
    chain(depth, 1 + more, 3, &[(0, 0, 2)])
}

fn doubled_arrays(depth: usize, references: usize) -> Vec<u8> {
    let node = chain(depth, references, 2, &[(0, 0, 2)]);
    // The table around it has it as its only field.
    let root = u32::from_le_bytes(node[..4].try_into().unwrap());
    let mut out = 10u32.to_le_bytes().to_vec();
    out.extend([6, 0, 8, 0, 4, 0]);
    out.extend(6i32.to_le_bytes());
    out.extend((4 + root - 4).to_le_bytes());
    out.extend(&node[4..]);
    out
}

/// Structs in structs.
fn doubled_types(depth: usize, fields: usize) -> Vec<u8> {
    // Each type has two tables: which kind it is, and its fields. A small one is written for each level, and all of its fields lead to the next one.
    let mut out = vec![0; 4];
    let mut waiting = vec![0];
    for _ in 0..depth {
        let description = out.len();
        out.extend([8, 0, 9, 0, 8, 0, 4, 0]);
        let table = out.len();
        waiting.drain(..).for_each(|at: usize| out[at..at + 4].copy_from_slice(&((table - at) as u32).to_le_bytes()));
        out.extend(((table - description) as i32).to_le_bytes());
        let reference = out.len();
        out.extend([0; 4]);
        out.push(7);
        let description = out.len();
        out.extend([8, 0, 12, 0, 4, 0, 8, 0]);
        let table = out.len();
        out[reference..reference + 4].copy_from_slice(&((table - reference) as u32).to_le_bytes());
        out.extend(((table - description) as i32).to_le_bytes());
        // Names, all of which are empty, and then types.
        let (names, types) = (out.len() + 8, out.len() + 8 + 4 + 4 * fields + 4);
        let at = out.len();
        out.extend(((names - at) as u32).to_le_bytes());
        out.extend(((types - at - 4) as u32).to_le_bytes());
        out.extend((fields as u32).to_le_bytes());
        let empty = names + 4 + 4 * fields;
        (0..fields).for_each(|_| out.extend(((empty - out.len()) as u32).to_le_bytes()));
        out.extend([0; 4]);
        out.extend((fields as u32).to_le_bytes());
        for _ in 0..fields {
            waiting.push(out.len());
            out.extend([0; 4]);
        }
    }
    // The last one is a boolean, which has nothing in it.
    let table = out.len() + 8;
    waiting.iter().for_each(|at| out[*at..*at + 4].copy_from_slice(&((table - at) as u32).to_le_bytes()));
    out.extend([8, 0, 9, 0, 8, 0, 4, 0]);
    out.extend(8i32.to_le_bytes());
    out.extend(9u32.to_le_bytes());
    out.push(2);
    out.extend([4, 0, 4, 0]);
    out.extend(4i32.to_le_bytes());
    out
}
