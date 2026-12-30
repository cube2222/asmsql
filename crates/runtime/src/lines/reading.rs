//! How columns are read if a query says so, for example with `read_csv('x.csv', types = {'price': 'DECIMAL(10, 2)'}, dateformat = '%d.%m.%Y')`.
//!
//! The format knows numbers, dates and a few other types. For everything else, it only reads the text of a value, and the query calculates the rest from that, see [`ReadAs`].

use crate::{Bounds, Error, Result, Type};
use compiler::{ColumnTypes, Expr, FileOptions, MomentFormat, ReadAs, Zone, moment_format, parse_value, type_named};
use std::sync::Arc;

/// How to read a column.
pub struct Reading {
    /// What the format makes of a value.
    pub stored: Type,
    /// What the query makes of that, unless it's the same.
    pub read_as: Option<ReadAs>,
    /// Whether the sample has any value, or the query says what the type is. Otherwise, it could just as well be another one.
    pub is_certain: bool,
}

impl Reading {
    /// As it is.
    pub fn plain(stored: Type) -> Reading {
        Reading { stored, read_as: None, is_certain: true }
    }

    /// The type that the format can read if the column should have this one. `None` if it's only the text.
    pub fn parsed(ty: Type) -> Option<Type> {
        match ty {
            Type::Int32 | Type::Int64 | Type::Small(_) => Some(Type::Int64),
            Type::Float32 | Type::Float64 => Some(Type::Float64),
            Type::UInt64 | Type::Boolean | Type::Date | Type::Time | Type::TimeNs => Some(ty),
            _ if ty.is_timestamp() => Some(ty),
            _ => None,
        }
    }

    /// For CSV: a column with this type. `formats` are those of dates and timestamps.
    pub fn new(ty: Type, nulls: &[Vec<u8>], formats: &[Option<Arc<MomentFormat>>; 2]) -> Result<Reading> {
        let format = match ty {
            Type::Date => formats[0].clone(),
            _ if ty.is_timestamp() => formats[1].clone(),
            _ => None,
        };
        // If something that stands for null could also be a value, only the text says which one it is.
        let stored = Self::parsed(ty).filter(|ty| format.is_none() && !nulls.iter().any(|null| parse_value(null, *ty).is_some())).unwrap_or(Type::Text);
        let nulls = if stored == Type::Text { nulls.to_vec() } else { vec![] };
        Self::of(stored, ReadAs { nulls, format, ty })
    }

    /// It's an error if one type can't be cast to the other one.
    pub fn of(stored: Type, read_as: ReadAs) -> Result<Reading> {
        if stored == read_as.ty && read_as.nulls.is_empty() && read_as.format.is_none() {
            return Ok(Reading::plain(stored));
        }
        read_as.value(Expr::column(0, stored))?;
        Ok(Reading { stored, read_as: Some(read_as), is_certain: true })
    }
}

/// When a value doesn't fit into its column, although the format could read it.
#[derive(Clone)]
pub enum Check {
    /// The type of the column has fewer numbers than what's read.
    Range(Bounds),
    /// It's read as text, but has to be one of these, or something that stands for null.
    Type(Type, Arc<[Vec<u8>]>),
    Format(Arc<MomentFormat>, Arc<[Vec<u8>]>),
}

impl Check {
    pub fn fits_text(&self, text: &[u8]) -> bool {
        match self {
            Check::Range(_) => unreachable!("that's about numbers"),
            Check::Type(ty, nulls) => parse_value(text, *ty).is_some() || nulls.iter().any(|null| null == text),
            Check::Format(format, nulls) => format.read(text).is_some() || nulls.iter().any(|null| null == text),
        }
    }
}

impl Reading {
    /// What has to be true for a value, so that the query can read it. `None` if it always can, or if the format says that already.
    pub fn check(&self, name: &str, nulls: &[String]) -> Result<Option<Check>> {
        let Some(ReadAs { format, ty, .. }) = &self.read_as else { return Ok(None) };
        let nulls: Arc<[Vec<u8>]> = nulls.iter().map(|null| null.clone().into_bytes()).collect();
        match (self.stored, format) {
            (Type::Text, Some(format)) => Ok(Some(Check::Format(format.clone(), nulls))),
            (Type::Text, None) if *ty == Type::Text => Ok(None),
            (Type::Text, None) if let Some(stored) = Self::parsed(*ty).filter(|stored| stored == ty) => Ok(Some(Check::Type(stored, nulls))),
            (Type::Int64, _) => Ok(Some(Check::Range(ty.limits()))),
            (Type::Float64, _) => Ok(None),
            _ => Err(Error::File(format!("`ignore_errors` isn't supported for column `{name}`, because its type is {ty}"))),
        }
    }
}

/// The formats of dates and of timestamps, if a query says what they are.
pub fn moment_formats(options: &FileOptions, zone: Zone) -> Result<[Option<Arc<MomentFormat>>; 2]> {
    let format = |format: &Option<String>, is_date: bool| format.as_ref().map(|format| moment_format(format, is_date, zone).map(Arc::new)).transpose();
    Ok([format(&options.date_format, true)?, format(&options.timestamp_format, false)?])
}

/// The types that a query wants for columns with these names, if it says something about them.
pub fn given_types(options: &FileOptions, names: &[String], zone: Zone) -> Result<Vec<Option<Type>>> {
    let mut types = vec![None; names.len()];
    match &options.types {
        ColumnTypes::InOrder(all) if all.len() > names.len() => {
            return Err(Error::File(format!("there are {} types for {} columns", all.len(), names.len())));
        }
        ColumnTypes::InOrder(all) => {
            for (ty, given) in types.iter_mut().zip(all) {
                *ty = Some(type_named(given, zone)?);
            }
        }
        ColumnTypes::ByName(all) => {
            for (name, given) in all {
                let Some(number) = names.iter().position(|other| other.eq_ignore_ascii_case(name)) else {
                    return Err(Error::File(format!("there's no column `{name}` for the type {given}. The files have {}", names.join(", "))));
                };
                types[number] = Some(type_named(given, zone)?);
            }
        }
    }
    Ok(types)
}
