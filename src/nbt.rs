//! Minimal NBT (Named Binary Tag) reader.
//!
//! Only the parts needed to read Minecraft world data are implemented: a
//! lossless reader that produces owned [`Nbt`] values. Big-endian byte order,
//! as specified by the format.

/// A named binary tag value.
#[derive(Debug, Clone)]
pub enum Nbt {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(Vec<u8>),
    String(String),
    List(Vec<Nbt>),
    Compound(Vec<(String, Nbt)>),
    IntArray(Vec<i32>),
    LongArray(Vec<i64>),
}

impl Nbt {
    /// Looks up a child tag inside a compound.
    pub fn get(&self, key: &str) -> Option<&Nbt> {
        match self {
            Nbt::Compound(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Returns this tag as a compound, or `None`.
    pub fn as_compound(&self) -> Option<&[(String, Nbt)]> {
        match self {
            Nbt::Compound(fields) => Some(fields),
            _ => None,
        }
    }

    /// Returns this tag as a list, or `None`.
    pub fn as_list(&self) -> Option<&[Nbt]> {
        match self {
            Nbt::List(items) => Some(items),
            _ => None,
        }
    }

    /// Returns this tag as a string, or `None`.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Nbt::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i32(&self) -> Option<i32> {
        match self {
            Nbt::Int(v) => Some(*v),
            Nbt::Long(v) => Some(*v as i32),
            Nbt::Short(v) => Some(*v as i32),
            Nbt::Byte(v) => Some(*v as i32),
            _ => None,
        }
    }

    pub fn as_i8(&self) -> Option<i8> {
        match self {
            Nbt::Byte(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_long_array(&self) -> Option<&[i64]> {
        match self {
            Nbt::LongArray(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_byte_array(&self) -> Option<&[u8]> {
        match self {
            Nbt::ByteArray(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Nbt::Double(v) => Some(*v),
            Nbt::Float(v) => Some(*v as f64),
            Nbt::Int(v) => Some(*v as f64),
            Nbt::Long(v) => Some(*v as f64),
            Nbt::Short(v) => Some(*v as f64),
            Nbt::Byte(v) => Some(*v as f64),
            _ => None,
        }
    }
}

mod tag_id {
    pub const END: u8 = 0;
    pub const BYTE: u8 = 1;
    pub const SHORT: u8 = 2;
    pub const INT: u8 = 3;
    pub const LONG: u8 = 4;
    pub const FLOAT: u8 = 5;
    pub const DOUBLE: u8 = 6;
    pub const BYTE_ARRAY: u8 = 7;
    pub const STRING: u8 = 8;
    pub const LIST: u8 = 9;
    pub const COMPOUND: u8 = 10;
    pub const INT_ARRAY: u8 = 11;
    pub const LONG_ARRAY: u8 = 12;
}

#[derive(Debug)]
enum ParseError {
    UnexpectedEnd,
    TooDeep,
    InvalidString { msg: String },
    InvalidTagId(u8),
}

impl ParseError {
    fn describe(&self) -> String {
        match self {
            ParseError::TooDeep => "NBT nesting limit exceeded".into(),
            ParseError::UnexpectedEnd => "unexpected end of NBT data".to_string(),
            ParseError::InvalidString { msg } => format!("invalid string in NBT: {msg}"),
            ParseError::InvalidTagId(id) => format!("unknown NBT tag id {id}"),
        }
    }
}

/// A cursor over a byte slice used during NBT parsing.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    depth: u16,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Reader {
            data,
            pos: 0,
            depth: 0,
        }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], ParseError> {
        if self.remaining() < n {
            return Err(ParseError::UnexpectedEnd);
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, ParseError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_i8(&mut self) -> Result<i8, ParseError> {
        Ok(self.read_u8()? as i8)
    }

    fn read_u16(&mut self) -> Result<u16, ParseError> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn read_i16(&mut self) -> Result<i16, ParseError> {
        Ok(self.read_u16()? as i16)
    }

    fn read_i32(&mut self) -> Result<i32, ParseError> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u32(&mut self) -> Result<u32, ParseError> {
        Ok(self.read_i32()? as u32)
    }

    fn read_i64(&mut self) -> Result<i64, ParseError> {
        let b = self.read_bytes(8)?;
        Ok(i64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_f32(&mut self) -> Result<f32, ParseError> {
        Ok(f32::from_bits(self.read_u32()?))
    }

    fn read_f64(&mut self) -> Result<f64, ParseError> {
        Ok(f64::from_bits(self.read_u64()?))
    }

    fn read_u64(&mut self) -> Result<u64, ParseError> {
        Ok(self.read_i64()? as u64)
    }

    fn read_string(&mut self) -> Result<String, ParseError> {
        let len = self.read_u16()? as usize;
        let bytes = self.read_bytes(len)?;
        // Java's DataOutput.writeUTF uses modified UTF-8 for NUL and
        // supplementary characters. Ordinary UTF-8 stays on the fast path.
        cesu8::from_java_cesu8(bytes)
            .map(|text| text.into_owned())
            .map_err(|e| ParseError::InvalidString { msg: e.to_string() })
    }

    fn read_name(&mut self) -> Result<String, ParseError> {
        // A name of zero length is used for root compounds / list elements.
        self.read_string()
    }

    /// Reads a single tag value (with a name if `named` is true).
    fn read_tag(&mut self, named: bool) -> Result<(u8, String, Nbt), ParseError> {
        let id = self.read_u8()?;
        if id == tag_id::END {
            return Ok((id, String::new(), Nbt::Byte(0)));
        }
        let name = if named {
            self.read_name()?
        } else {
            String::new()
        };
        let value = self.read_value(id)?;
        Ok((id, name, value))
    }

    fn read_value(&mut self, id: u8) -> Result<Nbt, ParseError> {
        if self.depth >= 128 {
            return Err(ParseError::TooDeep);
        }
        self.depth += 1;
        let value = match id {
            tag_id::BYTE => Ok(Nbt::Byte(self.read_i8()?)),
            tag_id::SHORT => Ok(Nbt::Short(self.read_i16()?)),
            tag_id::INT => Ok(Nbt::Int(self.read_i32()?)),
            tag_id::LONG => Ok(Nbt::Long(self.read_i64()?)),
            tag_id::FLOAT => Ok(Nbt::Float(self.read_f32()?)),
            tag_id::DOUBLE => Ok(Nbt::Double(self.read_f64()?)),
            tag_id::BYTE_ARRAY => {
                let len = self.read_u32()? as usize;
                Ok(Nbt::ByteArray(self.read_bytes(len)?.to_vec()))
            }
            tag_id::STRING => Ok(Nbt::String(self.read_string()?)),
            tag_id::LIST => self.read_list(),
            tag_id::COMPOUND => self.read_compound(),
            tag_id::INT_ARRAY => {
                let len = self.read_u32()? as usize;
                if len > self.remaining() / 4 {
                    return Err(ParseError::UnexpectedEnd);
                }
                let mut out = Vec::with_capacity(len);
                for _ in 0..len {
                    out.push(self.read_i32()?);
                }
                Ok(Nbt::IntArray(out))
            }
            tag_id::LONG_ARRAY => {
                let len = self.read_u32()? as usize;
                if len > self.remaining() / 4 {
                    return Err(ParseError::UnexpectedEnd);
                }
                let mut out = Vec::with_capacity(len);
                for _ in 0..len {
                    out.push(self.read_i64()?);
                }
                Ok(Nbt::LongArray(out))
            }
            other => Err(ParseError::InvalidTagId(other)),
        };
        self.depth -= 1;
        value
    }

    fn read_list(&mut self) -> Result<Nbt, ParseError> {
        let element_id = self.read_u8()?;
        let len = self.read_u32()? as usize;
        if len == 0 {
            return Ok(Nbt::List(Vec::new()));
        }
        // Homogeneous lists without compounds can be read element by element.
        if len > self.remaining() || len > 1_048_576 {
            return Err(ParseError::UnexpectedEnd);
        }
        let mut items = Vec::with_capacity(len);
        for _ in 0..len {
            if element_id == tag_id::COMPOUND {
                // List elements of compound type have no name prefix.
                items.push(self.read_compound()?);
            } else {
                items.push(self.read_value(element_id)?);
            }
        }
        Ok(Nbt::List(items))
    }

    fn read_compound(&mut self) -> Result<Nbt, ParseError> {
        let mut fields: Vec<(String, Nbt)> = Vec::new();
        loop {
            let (id, name, value) = self.read_tag(true)?;
            if id == tag_id::END {
                return Ok(Nbt::Compound(fields));
            }
            fields.push((name, value));
        }
    }
}

/// Reads a complete named NBT tree from `data`, returning the root tag and
/// its name.
pub fn read(data: &[u8]) -> Result<(String, Nbt), String> {
    let mut r = Reader::new(data);
    let id = r.read_u8().map_err(|e| e.describe())?;
    if id != tag_id::COMPOUND {
        return Err(format!("expected root compound tag, found tag id {id}"));
    }
    let name = r.read_name().map_err(|e| e.describe())?;
    let root = r.read_compound().map_err(|e| e.describe())?;
    Ok((name, root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_java_modified_utf8_in_names_and_string_tags() {
        // DataOutputStream.writeUTF encodes NUL as two bytes and each
        // surrogate of a supplementary character as three bytes.
        let bytes = [
            10, 0, 2, 0xc0, 0x80, 8, 0, 6, 0xed, 0xa0, 0xbd, 0xed, 0xb8, 0x80, 0, 9, b'a', 0xc0,
            0x80, 0xed, 0xa0, 0xbd, 0xed, 0xb8, 0x80, 0,
        ];
        let (name, root) = read(&bytes).unwrap();
        assert_eq!(name, "\0");
        assert_eq!(
            root.get("\u{1f600}").and_then(Nbt::as_str),
            Some("a\0\u{1f600}")
        );
    }

    #[test]
    fn accepts_standard_utf8_and_rejects_invalid_string_bytes() {
        let (name, _) = read(&[10, 0, 4, 0xf0, 0x9f, 0x98, 0x80, 0]).unwrap();
        assert_eq!(name, "\u{1f600}");
        assert!(read(&[10, 0, 1, 0xc0, 0]).is_err());
        assert!(read(&[10, 0, 3, 0xed, 0xa0, 0xbd, 0]).is_err());
    }

    #[test]
    fn roundtrip_read_simple() {
        // A hand-built NBT: compound { "name": "value", "num": 5 }
        let mut data = Vec::new();
        data.push(0x0a); // compound
        data.extend_from_slice(&0u16.to_be_bytes()); // empty root name
                                                     // "name" -> string
        data.push(0x08);
        data.extend_from_slice(&4u16.to_be_bytes());
        data.extend_from_slice(b"name");
        data.extend_from_slice(&5u16.to_be_bytes());
        data.extend_from_slice(b"value");
        // "num" -> int
        data.push(0x03);
        data.extend_from_slice(&3u16.to_be_bytes());
        data.extend_from_slice(b"num");
        data.extend_from_slice(&5i32.to_be_bytes());
        data.push(0x00); // end

        let (name, root) = read(&data).unwrap();
        assert_eq!(name, "");
        assert_eq!(root.get("name").and_then(|n| n.as_str()), Some("value"));
        assert_eq!(root.get("num").and_then(|n| n.as_i32()), Some(5));
    }
}
