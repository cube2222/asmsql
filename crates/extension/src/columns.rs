//! Several files as one table: which columns it has, and where these are in each file.
//!
//! Usually, the first file says what the columns are. Others can have them in another order, and more of them. If one is missing, nobody can use it, and the reason says in which file. If it has
//! another type there, it's converted to the one of the first file, as long as there's a cast for that.
//!
//! With `union_by_name`, all files say together what the columns are. Then a column that a file doesn't have is null, and types become as large as they have to be.

use crate::{Error, Result, SmallInt, StructFields, Type, UnsupportedColumn, can_convert, common_in_files};
use std::{collections::BTreeSet, iter::successors};

/// A column of a file, as SQL sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct FileColumn {
    pub name: String,
    /// Or why nobody can use it, which continues a sentence after the name.
    pub ty: std::result::Result<Type, String>,
}

/// The files of a table, or one for each different list of columns.
pub struct SeveralFiles<'f> {
    /// Each with its name, and there's at least one.
    pub files: Vec<(String, &'f [FileColumn])>,
    /// Whether all of them say what the columns are, and not only the first one.
    pub by_name: bool,
}

/// What a table of several files has.
#[derive(Debug, Default, PartialEq)]
pub struct TableColumns {
    pub names: Vec<String>,
    pub types: Vec<Type>,
    pub unsupported: Vec<UnsupportedColumn>,
    /// Those that are [stored](Type::stored_types) for all of these, in the same order.
    pub stored: Vec<StoredColumn>,
}

/// A column that's stored. Structs have several of them.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredColumn {
    pub name: String,
    pub ty: Type,
    /// What it is in each file.
    pub files: Vec<InFile>,
}

/// What a stored column of the table is in a file. It has a number there, which counts everything that's stored for the columns of the file that can be used.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InFile {
    Same(usize),
    /// Its values become the ones of the table when they are read. The types can have [small numbers](Type::Small).
    Converted { number: usize, from: Type, to: Type },
    /// All of its values are null.
    Missing,
}

/// What's wrong with a column that isn't the same in all files.
pub const DIFFERENT: &str = "which isn't the same in all files";

/// What to do about it.
pub const ADVICE: &str = "The option `union_by_name` allows that, and a filter about `filename` can leave out files like that";
const ADVICE_FOR_NAMES: &str = "A filter about `filename` can leave out files like that";

/// A column of a file, or a part of one, with the number of the first one that's stored for it.
#[derive(Clone, Copy)]
struct Part<'f> {
    ty: std::result::Result<Type, &'f str>,
    first: usize,
}

type Possible<'f, T> = std::result::Result<T, &'f str>;

impl<'f> SeveralFiles<'f> {
    pub fn table(&self) -> TableColumns {
        let mut table = TableColumns::default();
        for (place, name) in self.names() {
            let parts = self.parts(place, name);
            match self.in_all(name, &parts, 0, &mut table.stored) {
                Ok(ty) => {
                    table.names.push(name.into());
                    table.types.push(ty);
                }
                Err(reason) => table.unsupported.push(UnsupportedColumn { name: name.into(), reason: if reason == DIFFERENT { self.difference(name, &parts) } else { reason.into() } }),
            }
        }
        table
    }

    /// Where the columns of this table are in more files, which can't change anymore what it has. A scan only reads some of the columns, by their numbers among those that are stored. It's an error if
    /// one of these can't be read. `None` if all files together have to say what one of them is.
    pub fn in_more(&self, more: SeveralFiles<'f>, reads: &BTreeSet<usize>) -> Result<Option<Vec<StoredColumn>>> {
        // Those that say what the columns are.
        let first = SeveralFiles { files: self.files[..if self.by_name { self.files.len() } else { 1 }].to_vec(), by_name: self.by_name };
        let count = first.files.len();
        let all = SeveralFiles { files: first.files.iter().cloned().chain(more.files).collect(), by_name: self.by_name };
        let mut columns: Vec<StoredColumn> = vec![];
        for (place, name) in first.names() {
            let (mut own, mut found) = (vec![], vec![]);
            let Ok(ty) = first.in_all(name, &first.parts(place, name), 0, &mut own) else { continue };
            let parts = all.parts(place, name);
            let of_all = all.in_all(name, &parts, 0, &mut found);
            if self.by_name && of_all != Ok(ty) && reads.range(columns.len()..columns.len() + own.len()).next().is_some() {
                return Ok(None);
            }
            for StoredColumn { name: own, ty, .. } in own {
                // Fields of structs can be missing, and there can be others.
                let files = match found.iter_mut().find(|found| found.name == own) {
                    Some(found) => found.files.split_off(count),
                    None if reads.contains(&columns.len()) => {
                        let reason = if own == name { all.difference(name, &parts) } else { format!("{DIFFERENT}. {ADVICE}") };
                        return Err(Error::Unsupported(format!("column `{own}`, {reason}")));
                    }
                    // Nobody looks at it, but the others keep their numbers.
                    None => vec![InFile::Missing; all.files.len() - count],
                };
                columns.push(StoredColumn { name: own, ty, files });
            }
        }
        Ok(Some(columns))
    }

    /// The names of the columns, each with its place in the first file that has it.
    fn names(&self) -> Vec<(usize, &'f str)> {
        let mut all: Vec<(usize, &str)> = vec![];
        for (_, columns) in &self.files[..if self.by_name { self.files.len() } else { 1 }] {
            let before = all.len();
            for (place, column) in columns.iter().enumerate() {
                // A file can have the same name twice, but not one of an earlier file.
                if !all[..before].iter().any(|(_, name)| name.eq_ignore_ascii_case(&column.name)) {
                    all.push((place, &column.name));
                }
            }
        }
        all
    }

    /// The column with this name in each file. Usually, all of them have it in the same place.
    fn parts(&self, place: usize, name: &str) -> Vec<Option<Part<'f>>> {
        let of_file = |(_, columns): &(String, &'f [FileColumn])| {
            let place = if columns.get(place).is_some_and(|column| column.name == name) { place } else { find(columns.iter().map(|column| &column.name[..]), name)? };
            let first = columns[..place].iter().filter_map(|column| column.ty.as_ref().ok()).map(|ty| ty.stored_types().len()).sum();
            Some(Part { ty: columns[place].ty.as_ref().map(|ty| *ty).map_err(|reason| &reason[..]), first })
        };
        self.files.iter().map(of_file).collect()
    }

    /// The type of a column that at least one of the files has, or why it can't be used: because it's missing in another one, or has a type there that can't be [converted](can_convert). Adds what's
    /// stored for it. In structs, that can be about single fields, and then only these can't be used. All of it is in so many lists already.
    fn in_all(&self, name: &str, files: &[Option<Part<'f>>], lists: usize, stored: &mut Vec<StoredColumn>) -> Possible<'f, Type> {
        let first = files.iter().flatten().next().expect("one of them has it").ty?;
        let there = |part: &Option<Part<'f>>| match part {
            Some(Part { ty, first }) => ty.map(|ty| Some((ty, *first))).map_err(|_| DIFFERENT),
            None if self.by_name => Ok(None),
            None => Err(DIFFERENT),
        };
        let files: Vec<Option<(Type, usize)>> = files.iter().map(there).collect::<Possible<_>>()?;
        let in_lists = |ty: Type| (0..lists).fold(ty, |ty, _| Type::list(ty));
        let before = stored.len();
        match first {
            Type::Struct(_) => {
                let structs = all_of(&files, |ty, first| if let Type::Struct(of) = ty { Some((of, first)) } else { None })?;
                stored.push(StoredColumn { name: name.into(), ty: in_lists(Type::Boolean), files: structs.iter().map(|of| of.map_or(InFile::Missing, |(_, first)| InFile::Same(first))).collect() });
                let mut names: Vec<&str> = vec![];
                for (of, _) in structs.iter().flatten().take(if self.by_name { usize::MAX } else { 1 }) {
                    let known = names.len();
                    for name in of.fields.iter().map(|(name, _)| name).chain(of.unsupported.iter().map(|(name, _)| name)) {
                        if !names[..known].iter().any(|known| known.eq_ignore_ascii_case(name)) {
                            names.push(name);
                        }
                    }
                }
                let (mut fields, mut unsupported) = (vec![], vec![]);
                for field in names {
                    let of_field = |(of, first): (&'static StructFields, usize)| {
                        let place = find(of.fields.iter().map(|(name, _)| &name[..]).chain(of.unsupported.iter().map(|(name, _)| &name[..])), field)?;
                        // One column says whether the struct is there.
                        let first = first + 1 + of.fields[..place.min(of.fields.len())].iter().map(|(_, ty)| ty.stored_types().len()).sum::<usize>();
                        Some(Part { ty: of.fields.get(place).map(|(_, ty)| *ty).ok_or_else(|| &of.unsupported[place - of.fields.len()].1[..]), first })
                    };
                    let parts: Vec<Option<Part>> = structs.iter().map(|of| of.and_then(of_field)).collect();
                    match self.in_all(&format!("{name}.{field}"), &parts, lists, stored) {
                        Ok(ty) => fields.push((field.into(), ty)),
                        Err(reason) => unsupported.push((field.into(), reason.into())),
                    }
                }
                if fields.is_empty() {
                    stored.truncate(before);
                    return Err(DIFFERENT);
                }
                Ok(Type::of_fields(StructFields { fields, unsupported }))
            }
            Type::Map(_) => {
                let maps = all_of(&files, |ty, first| if let Type::Map(of) = ty { Some((of, first)) } else { None })?;
                let keys: Vec<Option<Part>> = maps.iter().map(|of| of.map(|((key, _), first)| Part { ty: Ok(*key), first })).collect();
                let values: Vec<Option<Part>> = maps.iter().map(|of| of.map(|((key, value), first)| Part { ty: Ok(*value), first: first + Type::list(*key).stored_types().len() })).collect();
                let mut in_all = |name: String, parts: &[Option<Part<'f>>]| self.in_all(&name, parts, lists + 1, stored);
                let both = in_all(format!("{name}.key"), &keys).and_then(|key| Ok(Type::map(key, in_all(format!("{name}.value"), &values)?)));
                if both.is_err() {
                    stored.truncate(before);
                }
                both
            }
            Type::List(of) if has_parts(*of) => {
                let inside = all_of(&files, |ty, first| if let Type::List(of) = ty { Some(Part { ty: Ok(*of), first }) } else { None })?;
                self.in_all(name, &inside, lists + 1, stored).map(Type::list)
            }
            first => {
                let files = all_of(&files, |ty, number| (!has_parts(ty)).then_some((ty, number)))?;
                let mut to = first;
                if self.by_name {
                    for (from, _) in files.iter().flatten() {
                        to = common_in_files(to, *from).ok_or(DIFFERENT)?;
                    }
                }
                let in_file = |file: Option<(Type, usize)>| match file {
                    None => Ok(InFile::Missing),
                    Some((from, number)) if always_fits(from, to) => Ok(InFile::Same(number)),
                    Some((from, number)) if can_convert(from, to) => Ok(InFile::Converted { number, from: in_lists(from), to: in_lists(to) }),
                    Some(_) => Err(DIFFERENT),
                };
                stored.push(StoredColumn { name: name.into(), ty: in_lists(to.without_small()), files: files.into_iter().map(in_file).collect::<Possible<_>>()? });
                Ok(to)
            }
        }
    }

    /// What's different about a column, with the first file that has another one than the first one of all.
    fn difference(&self, name: &str, files: &[Option<Part<'f>>]) -> String {
        let in_files = |files: &[Option<Part<'f>>]| files.iter().flatten().next().map_or(Err(DIFFERENT), |_| self.in_all(name, files, 0, &mut vec![]));
        // With several files, they can also be fine one by one.
        let first = files.iter().position(Option::is_some).unwrap_or(0);
        let other = (0..files.len()).find(|other| in_files(&[files[first], files[*other]]).is_err()).or((0..files.len()).find(|other| in_files(&files[..*other + 1]).is_err())).unwrap_or(0);
        let what = |file: usize| {
            let name = &self.files[file].0;
            match files[file].map(|part| part.ty) {
                None => format!("{name} doesn't have it"),
                Some(Err(_)) => format!("nobody can read it in {name}"),
                Some(Ok(ty)) => format!("it's {} in {name}", ty.name()),
            }
        };
        format!("{DIFFERENT}: {}, and {}. {}", what(first), what(other), if self.by_name { ADVICE_FOR_NAMES } else { ADVICE })
    }
}

/// The place of a name. Only capital letters can be different, if there's none that's exactly the same.
fn find<'n>(names: impl Iterator<Item = &'n str> + Clone, name: &str) -> Option<usize> {
    names.clone().position(|other| other == name).or_else(|| names.clone().position(|other| other.eq_ignore_ascii_case(name)))
}

/// What all files with a column have in common, unless one of them has something else.
fn all_of<'f, T>(files: &[Option<(Type, usize)>], of: impl Fn(Type, usize) -> Option<T>) -> Possible<'f, Vec<Option<T>>> {
    files.iter().map(|file| file.map(|(ty, first)| of(ty, first).ok_or(DIFFERENT)).transpose()).collect()
}

/// Whether it's a struct or a map, or if there are any in its lists.
fn has_parts(ty: Type) -> bool {
    successors(Some(ty), |ty| if let Type::List(of) = ty { Some(**of) } else { None }).any(|ty| matches!(ty, Type::Struct(_) | Type::Map(_)))
}

/// Whether nothing has to be done for a number of one type to be one of another, because they are stored in the same way.
fn always_fits(from: Type, to: Type) -> bool {
    let has_room = |from: SmallInt, to: SmallInt| from.stored() == to.stored() && from.limits().min >= to.limits().min && from.limits().max <= to.limits().max;
    from == to || from.without_small() == to || matches!((from, to), (Type::Small(from), Type::Small(to)) if has_room(from, to))
}

#[cfg(test)]
mod tests {
    use super::*;
    use InFile::{Missing, Same};

    fn columns(all: &[(&str, Type)]) -> Vec<FileColumn> {
        all.iter().map(|(name, ty)| FileColumn { name: name.to_string(), ty: Ok(*ty) }).collect()
    }

    fn several<'f>(files: &'f [Vec<FileColumn>], by_name: bool) -> SeveralFiles<'f> {
        SeveralFiles { files: files.iter().enumerate().map(|(number, columns)| (format!("{number}.x"), &columns[..])).collect(), by_name }
    }

    fn of_struct(fields: &[(&str, Type)]) -> Type {
        Type::with_fields(fields.iter().map(|(name, ty)| (name.to_string(), *ty)).collect())
    }

    /// The name, type and place in each file of all columns that are stored.
    fn stored(columns: &[StoredColumn]) -> Vec<(&str, Type, &[InFile])> {
        columns.iter().map(|column| (&column.name[..], column.ty, &column.files[..])).collect()
    }

    const SMALL: Type = Type::Small(SmallInt::Int16);

    #[test]
    fn another_order() {
        let point = of_struct(&[("x", Type::Int32), ("y", Type::Text)]);
        let files = [
            columns(&[("a", Type::Int64), ("point", point), ("b", Type::list(point)), ("c", SMALL)]),
            // More columns, and other fields in another order.
            columns(&[("C", Type::Int32), ("more", point), ("b", Type::list(of_struct(&[("y", Type::Text), ("z", Type::Date), ("x", Type::Int32)]))), ("point", point), ("a", Type::Int64)]),
        ];
        let table = several(&files, false).table();
        assert_eq!((&table.names[..], &table.types[..], &table.unsupported[..]), (&["a", "point", "b", "c"].map(String::from)[..], &[Type::Int64, point, Type::list(point), SMALL][..], &[][..]));
        let list = Type::list;
        let small = InFile::Converted { number: 0, from: Type::Int32, to: SMALL };
        assert_eq!(stored(&table.stored), [
            ("a", Type::Int64, &[Same(0), Same(11)][..]),
            ("point", Type::Boolean, &[Same(1), Same(8)]),
            ("point.x", Type::Int32, &[Same(2), Same(9)]),
            ("point.y", Type::Text, &[Same(3), Same(10)]),
            ("b", list(Type::Boolean), &[Same(4), Same(4)]),
            ("b.x", list(Type::Int32), &[Same(5), Same(7)]),
            ("b.y", list(Type::Text), &[Same(6), Same(5)]),
            ("c", Type::Int32, &[Same(7), small]),
        ]);
        // They are the types that the table says.
        assert_eq!(table.stored.iter().map(|column| column.ty).collect::<Vec<_>>(), table.types.iter().flat_map(|ty| ty.stored_types()).collect::<Vec<_>>());
    }

    #[test]
    fn columns_that_nobody_can_use() {
        let mut files = [columns(&[("a", Type::Int64), ("b", Type::Text), ("c", Type::Int64), ("d", Type::Int64)]), columns(&[("b", Type::Text), ("c", Type::list(Type::Int64)), ("d", Type::Int64)])];
        files[1][2].ty = Err("which is unusual".into());
        files[0].insert(1, FileColumn { name: "own".into(), ty: Err("which is unusual".into()) });
        let table = several(&files, false).table();
        let reason = |what: &str| format!("{DIFFERENT}: {what}. {ADVICE}");
        assert_eq!(table.unsupported, [
            ("a", reason("it's BIGINT in 0.x, and 1.x doesn't have it")),
            ("own", "which is unusual".into()),
            ("c", reason("it's BIGINT in 0.x, and it's BIGINT[] in 1.x")),
            ("d", reason("it's BIGINT in 0.x, and nobody can read it in 1.x")),
        ].map(|(name, reason)| UnsupportedColumn { name: name.into(), reason }));
        // Nothing is stored for a column that can't be used, so it doesn't count.
        assert_eq!(stored(&table.stored), [("b", Type::Text, &[Same(1), Same(0)][..])]);
    }

    #[test]
    fn all_files_together() {
        let entries = Type::map(Type::Text, of_struct(&[("n", Type::Int32)]));
        let files = [
            columns(&[("a", SMALL), ("s", of_struct(&[("x", Type::Int32), ("y", Type::Text)])), ("m", entries)]),
            columns(&[("b", Type::Date), ("m", Type::map(Type::Text, of_struct(&[("k", Type::Date), ("n", Type::Int64)]))), ("A", Type::Float64), ("s", of_struct(&[("z", Type::Date), ("X", Type::Int64)]))]),
        ];
        let table = several(&files, true).table();
        let all = of_struct(&[("x", Type::Int64), ("y", Type::Text), ("z", Type::Date)]);
        assert_eq!(table.types, [Type::Float64, all, Type::map(Type::Text, of_struct(&[("n", Type::Int64), ("k", Type::Date)])), Type::Date]);
        assert_eq!((table.names, table.unsupported), (["a", "s", "m", "b"].map(String::from).to_vec(), vec![]));
        let to = |number: usize, from: Type, to: Type| InFile::Converted { number, from, to };
        let list = Type::list;
        assert_eq!(stored(&table.stored), [
            ("a", Type::Float64, &[to(0, SMALL, Type::Float64), Same(5)][..]),
            ("s", Type::Boolean, &[Same(1), Same(6)]),
            ("s.x", Type::Int64, &[to(2, Type::Int32, Type::Int64), Same(8)]),
            ("s.y", Type::Text, &[Same(3), Missing]),
            ("s.z", Type::Date, &[Missing, Same(7)]),
            ("m.key", list(Type::Text), &[Same(4), Same(1)]),
            ("m.value", list(Type::Boolean), &[Same(5), Same(2)]),
            ("m.value.n", list(Type::Int64), &[to(6, list(Type::Int32), list(Type::Int64)), Same(4)]),
            ("m.value.k", list(Type::Date), &[Missing, Same(3)]),
            ("b", Type::Date, &[Missing, Same(0)]),
        ]);
    }

    #[test]
    fn files_that_come_later() {
        let point = of_struct(&[("x", Type::Int32), ("y", Type::Text)]);
        let first = [columns(&[("a", Type::Int64), ("p", point), ("b", Type::Date)])];
        let more = [columns(&[("p", of_struct(&[("x", Type::Int32)])), ("a", Type::Int64)]), columns(&[("b", Type::Date), ("a", Type::Text), ("p", point)])];
        let read = |by_name: bool, reads: &[usize]| several(&first, by_name).in_more(several(&more, by_name), &reads.iter().copied().collect());
        // The numbers of the table stay the same: a, p, p.x, p.y, b.
        let found = read(false, &[0, 1, 2]).unwrap().unwrap();
        let text = InFile::Converted { number: 1, from: Type::Text, to: Type::Int64 };
        assert_eq!(found.iter().map(|column| &column.files[..]).collect::<Vec<_>>(), [&[Same(2), text][..], &[Same(0), Same(2)], &[Same(1), Same(3)], &[Missing; 2], &[Missing; 2]]);
        let error = |reads: &[usize]| read(false, reads).unwrap_err().to_string();
        assert_eq!(error(&[3]), format!("not supported: column `p.y`, {DIFFERENT}. {ADVICE}"));
        assert_eq!(error(&[4]), format!("not supported: column `b`, {DIFFERENT}: it's DATE in 0.x, and 0.x doesn't have it. {ADVICE}"));
        // With all files, a text makes a text of all numbers, so it's too early for that. A date that's missing doesn't change anything.
        assert_eq!(read(true, &[0]).unwrap(), None);
        assert_eq!(read(true, &[4]).unwrap().unwrap()[4].files, [Missing, Same(0)]);
    }
}
