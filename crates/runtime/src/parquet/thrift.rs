//! The Thrift compact protocol, which Parquet's metadata is written in.

pub struct Reader<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

pub enum Value<'a> {
    Bool(bool),
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    Struct(Struct<'a>),
}

/// Fields by their number. The accessors panic if a required field is missing.
pub struct Struct<'a>(Vec<(i64, Value<'a>)>);

impl<'a> Struct<'a> {
    pub fn get(&self, field: i64) -> Option<&Value<'a>> {
        self.0.iter().find(|(f, _)| *f == field).map(|(_, v)| v)
    }

    pub fn optional_int(&self, field: i64) -> Option<i64> {
        match self.get(field)? {
            Value::Int(v) => Some(*v),
            _ => panic!("field {field} is not an integer"),
        }
    }

    pub fn int(&self, field: i64) -> i64 {
        self.optional_int(field).unwrap_or_else(|| panic!("no field {field}"))
    }

    pub fn string(&self, field: i64) -> String {
        match self.get(field) {
            Some(Value::Bytes(v)) => String::from_utf8_lossy(v).into_owned(),
            _ => panic!("no string in field {field}"),
        }
    }

    pub fn structure(&self, field: i64) -> &Struct<'a> {
        match self.get(field) {
            Some(Value::Struct(v)) => v,
            _ => panic!("no struct in field {field}"),
        }
    }

    pub fn structures(&self, field: i64) -> impl Iterator<Item = &Struct<'a>> {
        let Some(Value::List(list)) = self.get(field) else { panic!("no list in field {field}") };
        list.iter().map(move |v| if let Value::Struct(v) = v { v } else { panic!("field {field} has no structs") })
    }
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    pub fn byte(&mut self) -> u8 {
        self.pos += 1;
        self.data[self.pos - 1]
    }

    pub fn bytes(&mut self, n: usize) -> &'a [u8] {
        self.pos += n;
        &self.data[self.pos - n..self.pos]
    }

    pub fn varint(&mut self) -> u64 {
        let (mut value, mut shift) = (0, 0);
        loop {
            let b = self.byte();
            value |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                return value;
            }
            shift += 7;
        }
    }

    pub fn zigzag(&mut self) -> i64 {
        let v = self.varint();
        (v >> 1) as i64 ^ -((v & 1) as i64)
    }

    pub fn structure(&mut self) -> Struct<'a> {
        let (mut fields, mut id) = (Vec::new(), 0);
        loop {
            let header = self.byte();
            if header == 0 {
                return Struct(fields);
            }
            id = if header >> 4 == 0 { self.zigzag() } else { id + (header >> 4) as i64 };
            let value = match header & 15 {
                1 => Value::Bool(true),
                2 => Value::Bool(false),
                kind => self.value(kind),
            };
            fields.push((id, value));
        }
    }

    fn value(&mut self, kind: u8) -> Value<'a> {
        match kind {
            1 | 2 => Value::Bool(self.byte() == 1),
            3 => Value::Int(self.byte() as i8 as i64),
            4..=6 => Value::Int(self.zigzag()),
            // Doubles, which nothing here needs.
            7 => Value::Bytes(self.bytes(8)),
            8 => {
                let len = self.varint() as usize;
                Value::Bytes(self.bytes(len))
            }
            9 | 10 => {
                let header = self.byte();
                let len = if header >> 4 == 15 { self.varint() as usize } else { (header >> 4) as usize };
                Value::List((0..len).map(|_| self.value(header & 15)).collect())
            }
            12 => Value::Struct(self.structure()),
            _ => panic!("unknown Thrift type {kind}"),
        }
    }
}
