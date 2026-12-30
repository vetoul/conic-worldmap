//! Minimal NBT (Named Binary Tag) reader.
//!
//! Read big-endian tags. Keep UTF-8 names and values in the input buffer.
//! Modified UTF-8 sequences that need conversion own their decoded text.

use std::borrow::Cow;

/// A named binary tag value.
#[derive(Debug, Clone)]
pub enum Nbt<'a> {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(Vec<u8>),
    String(Cow<'a, str>),
    List(Vec<Nbt<'a>>),
    Compound(Vec<(Cow<'a, str>, Nbt<'a>)>),
    IntArray(Vec<i32>),
    // Keep wire order until the consumer chooses signed heights or unsigned
    // palette indices. No alignment or host byte order assumptions.
    LongArray(Cow<'a, [[u8; 8]]>),
}

impl<'a> Nbt<'a> {
    /// Looks up a child tag inside a compound.
    pub fn get(&self, key: &str) -> Option<&Nbt<'a>> {
        match self {
            Nbt::Compound(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Returns this tag as a compound, or `None`.
    pub fn as_compound(&self) -> Option<&[(Cow<'a, str>, Nbt<'a>)]> {
        match self {
            Nbt::Compound(fields) => Some(fields),
            _ => None,
        }
    }

    /// Returns this tag as a list, or `None`.
    pub fn as_list(&self) -> Option<&[Nbt<'a>]> {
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

    pub fn as_long_array(&self) -> Option<&[[u8; 8]]> {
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
    InvalidProcessingRows,
    InvalidString { msg: String },
    InvalidTagId(u8),
}

impl ParseError {
    fn describe(&self) -> String {
        match self {
            ParseError::TooDeep => "NBT nesting limit exceeded".into(),
            ParseError::InvalidProcessingRows => "invalid PostProcessing rows".into(),
            ParseError::UnexpectedEnd => "unexpected end of NBT data".to_string(),
            ParseError::InvalidString { msg } => format!("invalid string in NBT: {msg}"),
            ParseError::InvalidTagId(id) => format!("unknown NBT tag id {id}"),
        }
    }
}

/// Only the streamed renderer can discard fields. Keep unfiltered subtrees
/// for palettes (including arbitrary state properties), data and biomes.
/// Discarded fields still go through the same decoder and validation limits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Projection {
    Full,
    Chunk,
    Level,
    Section,
    Heightmaps,
    Discard,
}

impl Projection {
    fn field(self, name: &str) -> Self {
        use Projection::*;
        match (self, name) {
            (Full, _) => Full,
            (Chunk | Level, "xPos" | "yPos" | "zPos") | (Chunk, "DataVersion" | "status") => Full,
            (Chunk, "Level") => Level,
            (Chunk | Level, "sections" | "Sections") => Section,
            (Level, "Biomes") => Full,
            (Level, "Heightmaps") => Heightmaps,
            (Heightmaps, "WORLD_SURFACE") => Full,
            (
                Section,
                "Y" | "block_states" | "biomes" | "noise_biomes" | "Palette" | "BlockStates"
                | "Blocks" | "Data" | "Add",
            ) => Full,
            _ => Discard,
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

    fn read_text(&mut self) -> Result<Cow<'a, str>, ParseError> {
        let len = self.read_u16()? as usize;
        let bytes = self.read_bytes(len)?;
        // Java's DataOutput.writeUTF uses modified UTF-8 for NUL and
        // supplementary characters. Ordinary UTF-8 stays on the fast path.
        cesu8::from_java_cesu8(bytes).map_err(|e| ParseError::InvalidString { msg: e.to_string() })
    }

    fn array_bytes(
        &mut self,
        width: usize,
        projection: Projection,
    ) -> Result<&'a [u8], ParseError> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len.checked_mul(width).ok_or(ParseError::UnexpectedEnd)?)?;
        Ok(if projection == Projection::Discard {
            &[]
        } else {
            bytes
        })
    }

    fn read_value(&mut self, id: u8, projection: Projection) -> Result<Nbt<'a>, ParseError> {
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
            tag_id::BYTE_ARRAY => Ok(Nbt::ByteArray(self.array_bytes(1, projection)?.to_vec())),
            tag_id::STRING => Ok(Nbt::String(self.read_text()?)),
            tag_id::LIST => self.read_list(projection),
            tag_id::COMPOUND => self.read_compound(projection),
            tag_id::INT_ARRAY => Ok(Nbt::IntArray(
                self.array_bytes(4, projection)?
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(i32::from_be_bytes)
                    .collect(),
            )),
            tag_id::LONG_ARRAY => Ok(Nbt::LongArray(Cow::Borrowed(
                self.array_bytes(8, projection)?.as_chunks::<8>().0,
            ))),
            other => Err(ParseError::InvalidTagId(other)),
        };
        self.depth -= 1;
        value
    }

    fn read_list(&mut self, projection: Projection) -> Result<Nbt<'a>, ParseError> {
        let element_id = self.read_u8()?;
        let len = self.read_u32()? as usize;
        if len == 0 {
            return Ok(Nbt::List(Vec::new()));
        }
        // Homogeneous lists without compounds can be read element by element.
        if len > self.remaining() || len > 1_048_576 {
            return Err(ParseError::UnexpectedEnd);
        }
        let keep = projection != Projection::Discard;
        let mut items = Vec::with_capacity(if keep { len } else { 0 });
        for _ in 0..len {
            let item = if element_id == tag_id::COMPOUND {
                // List elements of compound type have no name prefix.
                self.read_compound(projection)?
            } else {
                self.read_value(element_id, projection)?
            };
            if keep {
                items.push(item);
            }
        }
        Ok(Nbt::List(items))
    }

    fn read_compound(&mut self, projection: Projection) -> Result<Nbt<'a>, ParseError> {
        let mut fields = Vec::new();
        let mut processing = None;
        loop {
            let id = self.read_u8()?;
            if id == tag_id::END {
                break;
            }
            let name = self.read_text()?;
            let field = projection.field(&name);
            let start = self.pos;
            let value = self.read_value(id, field)?;
            if projection == Projection::Level && name == "PostProcessing" {
                // The discard decoder has validated the entire list. Delay
                // allocating even its shape until we know Biomes is absent.
                processing = Some((id, &self.data[start..self.pos]));
            } else if field != Projection::Discard {
                // A palette entry often has just a name. Avoid allocating
                // room for four fields when its end tag is already next.
                if fields.is_empty()
                    && processing.is_none()
                    && self.data.get(self.pos) == Some(&tag_id::END)
                {
                    self.pos += 1;
                    return Ok(Nbt::Compound(vec![(name, value)]));
                }
                fields.push((name, value));
            }
        }
        if let Some((id, bytes)) =
            processing.filter(|_| !fields.iter().any(|(key, _)| key == "Biomes"))
        {
            let (tag_id::LIST, Some(&[kind, a, b, c, d])) = (id, bytes.first_chunk::<5>()) else {
                return Err(ParseError::InvalidProcessingRows);
            };
            let rows = u32::from_be_bytes([a, b, c, d]) as usize;
            if rows > 256 || (rows != 0 && kind != tag_id::LIST) {
                return Err(ParseError::InvalidProcessingRows);
            }
            fields.push((
                "PostProcessing".into(),
                Nbt::List(vec![Nbt::List(Vec::new()); rows]),
            ));
        }
        Ok(Nbt::Compound(fields))
    }
}

/// Reads a complete named NBT tree from `data`, returning the root tag and
/// its name.
pub fn read(data: &[u8]) -> Result<(String, Nbt<'_>), String> {
    read_projected(data, Projection::Full)
}

pub(crate) fn read_terrain(data: &[u8]) -> Result<Nbt<'_>, String> {
    read_projected(data, Projection::Chunk).map(|(_, root)| root)
}

fn read_projected(data: &[u8], projection: Projection) -> Result<(String, Nbt<'_>), String> {
    let mut r = Reader::new(data);
    let id = r.read_u8().map_err(|e| e.describe())?;
    if id != tag_id::COMPOUND {
        return Err(format!("expected root compound tag, found tag id {id}"));
    }
    let name = r.read_text().map_err(|e| e.describe())?.into_owned();
    let root = r.read_compound(projection).map_err(|e| e.describe())?;
    Ok((name, root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_names_text_and_unaligned_words_borrow_the_input() {
        let bytes = b"\x0a\0\0\x08\0\x06status\0\x04full\x0c\0\x04Test\0\0\0\x01\xff\xff\xff\xff\xff\xff\xff\xfe\0";
        let raw = read(bytes).unwrap().1;
        let Some(
            [(Cow::Borrowed("status"), Nbt::String(Cow::Borrowed("full"))), (Cow::Borrowed("Test"), Nbt::LongArray(Cow::Borrowed(words)))],
        ) = raw.as_compound()
        else {
            panic!("plain fields should share input storage")
        };
        assert_eq!(words.len(), 1);
        assert_eq!(i64::from_be_bytes(words[0]), -2);
        let projected = read_terrain(bytes).unwrap();
        assert!(matches!(
            projected.as_compound(),
            Some([(Cow::Borrowed("status"), Nbt::String(Cow::Borrowed("full")))])
        ));
        // A single surviving field cannot hide a truncated following tag.
        assert!(read_terrain(&bytes[..18]).is_err());
    }

    #[test]
    fn projected_processing_keeps_only_missing_grid_dimensions() {
        let level = b"\x0a\0\0\x0a\0\x05Level";
        let rows = b"\x09\0\x0ePostProcessing\x09\0\0\0\x02\x02\0\0\0\x01\0\x17\0\0\0\0\0";
        let biomes = b"\x0b\0\x06Biomes\0\0\0\x01\0\0\0\x02";
        let bytes = [level.as_slice(), rows, &[0, 0]].concat();
        let full = read(&bytes).unwrap().1;
        let projected = read_terrain(&bytes).unwrap();
        for (root, expected) in [(&full, 1), (&projected, 0)] {
            let rows = root
                .get("Level")
                .unwrap()
                .get("PostProcessing")
                .unwrap()
                .as_list()
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].as_list().unwrap().len(), expected);
            assert!(rows[1].as_list().unwrap().is_empty());
        }
        for (first, second) in [
            (rows.as_slice(), biomes.as_slice()),
            (biomes.as_slice(), rows.as_slice()),
        ] {
            let bytes = [level.as_slice(), first, second, &[0, 0]].concat();
            let root = read_terrain(&bytes).unwrap();
            let level = root.get("Level").unwrap();
            assert!(level.get("Biomes").is_some());
            assert!(level.get("PostProcessing").is_none());
        }
        for len in level.len()..bytes.len() {
            assert!(read_terrain(&bytes[..len]).is_err());
        }
    }

    #[test]
    fn projected_processing_rejects_invalid_shapes_before_allocating_rows() {
        let mut bytes = b"\x0a\0\0\x0a\0\x05Level\x09\0\x0ePostProcessing".to_vec();
        let start = bytes.len();
        bytes.extend(b"\x02\0\0\0\x01\0\x17\0\0");
        assert!(read(&bytes).is_ok());
        assert!(read_terrain(&bytes).is_err());
        for count in [0_u32, 256, 257] {
            bytes.truncate(start);
            bytes.push(tag_id::LIST);
            bytes.extend(count.to_be_bytes());
            bytes.resize(bytes.len() + 5 * count as usize + 2, 0);
            assert!(read(&bytes).is_ok());
            assert_eq!(read_terrain(&bytes).is_ok(), count <= 256);
        }
    }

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
    fn discarded_fields_are_still_validated() {
        // An unused compound list with a modified UTF-8 string and an array.
        let mut bytes = b"\x0a\0\0\x09\0\x04List\x0a\0\0\0\x01\x08\0\x01s\0\x02\xc0\x80".to_vec();
        bytes.extend_from_slice(b"\x0c\0\x01a\0\0\0\x01abcdefgh\0\x03\0\x04xPos\0\0\0\x07\0");
        let projected = read_terrain(&bytes).unwrap();
        assert!(projected.get("List").is_none());
        assert_eq!(projected.get("xPos").and_then(Nbt::as_i32), Some(7));
        assert!(read(&bytes).unwrap().1.get("List").is_some());
        for i in 0..bytes.len() {
            assert_eq!(
                read_terrain(&bytes[..i]).unwrap_err(),
                read(&bytes[..i]).unwrap_err()
            );
        }
        for (i, &original) in bytes.iter().enumerate() {
            let mut mutated = bytes.clone();
            mutated[i] = !original;
            assert_eq!(
                read_terrain(&mutated).err(),
                read(&mutated).err(),
                "byte {i}"
            );
        }
        let mut deep = b"\x0a\0\0".repeat(130);
        deep.extend([0; 130]);
        assert_eq!(
            read_terrain(&deep).unwrap_err(),
            "NBT nesting limit exceeded"
        );
    }

    #[test]
    fn terrain_keeps_legacy_grid_and_arrays_with_signed_values() {
        let mut data = b"\x0a\0\0\x0a\0\x05Level\x0b\0\x06Biomes\0\0\0\x02".to_vec();
        data.extend(i32::MIN.to_be_bytes());
        data.extend(1234i32.to_be_bytes());
        data.extend_from_slice(b"\x0a\0\x0aHeightmaps\x0c\0\x0dWORLD_SURFACE\0\0\0\x01");
        data.extend((-123456789i64).to_be_bytes());
        data.extend([0; 3]);
        let root = read_terrain(&data).unwrap();
        let level = root.get("Level").unwrap();
        assert!(matches!(level.get("Biomes"),Some(Nbt::IntArray(ids)) if ids == &[i32::MIN,1234]));
        let height = level
            .get("Heightmaps")
            .unwrap()
            .get("WORLD_SURFACE")
            .unwrap();
        assert_eq!(
            height.as_long_array().unwrap(),
            &[(-123456789i64).to_be_bytes()]
        );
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
