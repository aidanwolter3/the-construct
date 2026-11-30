//! A value's `"type"` tag, read without serializing the rest of it.
//!
//! [`crate::ast::UiNode`] is an internally tagged enum, so serde writes the
//! tag as a struct's (or map's) first field. [`tag`] serializes into a
//! serializer that keeps that field and stops there: a node's children are
//! never visited, where `serde_json::to_value` would copy its whole subtree
//! (deep, for a page's outer nodes) to read one string.

use serde::Serialize;
use serde::ser::{self, Impossible, SerializeMap, SerializeStruct, Serializer};

/// The `"type"` field of `v` serialized as a struct or map, if it is a
/// string and comes before any other field.
pub fn tag<T: Serialize + ?Sized>(v: &T) -> Option<String> {
    let mut found = None;
    let _ = v.serialize(Tag { found: &mut found });
    found
}

/// Serialization stopped: the tag was read, or there is none to read.
#[derive(Debug)]
struct Stop;

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped after the type tag")
    }
}

impl std::error::Error for Stop {}

impl ser::Error for Stop {
    fn custom<M: std::fmt::Display>(_: M) -> Self {
        Stop
    }
}

struct Tag<'a> {
    found: &'a mut Option<String>,
}

impl Tag<'_> {
    /// Reads the field if it is the tag; stops either way (the tag comes
    /// first, so a later field is never it).
    fn field<V: Serialize + ?Sized>(&mut self, key: &str, value: &V) -> Result<(), Stop> {
        if key == "type" {
            *self.found = value.serialize(Str).ok();
        }
        Err(Stop)
    }
}

impl SerializeStruct for Tag<'_> {
    type Ok = ();
    type Error = Stop;
    fn serialize_field<V: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        v: &V,
    ) -> Result<(), Stop> {
        self.field(key, v)
    }
    fn end(self) -> Result<(), Stop> {
        Err(Stop)
    }
}

impl SerializeMap for Tag<'_> {
    type Ok = ();
    type Error = Stop;
    fn serialize_key<K: Serialize + ?Sized>(&mut self, _: &K) -> Result<(), Stop> {
        Err(Stop)
    }
    fn serialize_value<V: Serialize + ?Sized>(&mut self, _: &V) -> Result<(), Stop> {
        Err(Stop)
    }
    fn serialize_entry<K: Serialize + ?Sized, V: Serialize + ?Sized>(
        &mut self,
        k: &K,
        v: &V,
    ) -> Result<(), Stop> {
        match k.serialize(Str) {
            Ok(key) => self.field(&key, v),
            Err(_) => Err(Stop),
        }
    }
    fn end(self) -> Result<(), Stop> {
        Err(Stop)
    }
}

/// Fails unless the value is a struct or a map.
macro_rules! stop {
    ($($f:ident($t:ty)),* $(,)?) => {
        $(fn $f(self, _: $t) -> Result<Self::Ok, Stop> { Err(Stop) })*
    };
}

impl<'a> Serializer for Tag<'a> {
    type Ok = ();
    type Error = Stop;
    type SerializeSeq = Impossible<(), Stop>;
    type SerializeTuple = Impossible<(), Stop>;
    type SerializeTupleStruct = Impossible<(), Stop>;
    type SerializeTupleVariant = Impossible<(), Stop>;
    type SerializeMap = Tag<'a>;
    type SerializeStruct = Tag<'a>;
    type SerializeStructVariant = Impossible<(), Stop>;

    stop!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
        serialize_unit_struct(&'static str),
    );
    fn serialize_none(self) -> Result<(), Stop> {
        Err(Stop)
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<(), Stop> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), Stop> {
        Err(Stop)
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<(), Stop> {
        Err(Stop)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<(), Stop> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), Stop> {
        Err(Stop)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Stop> {
        Err(Stop)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Stop> {
        Err(Stop)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Stop> {
        Err(Stop)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Stop> {
        Err(Stop)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Stop> {
        Ok(self)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct, Stop> {
        Ok(self)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Stop> {
        Err(Stop)
    }
}

/// A string, or nothing.
struct Str;

impl Serializer for Str {
    type Ok = String;
    type Error = Stop;
    type SerializeSeq = Impossible<String, Stop>;
    type SerializeTuple = Impossible<String, Stop>;
    type SerializeTupleStruct = Impossible<String, Stop>;
    type SerializeTupleVariant = Impossible<String, Stop>;
    type SerializeMap = Impossible<String, Stop>;
    type SerializeStruct = Impossible<String, Stop>;
    type SerializeStructVariant = Impossible<String, Stop>;

    fn serialize_str(self, v: &str) -> Result<String, Stop> {
        Ok(v.to_owned())
    }
    stop!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_char(char),
        serialize_bytes(&[u8]),
        serialize_unit_struct(&'static str),
    );
    fn serialize_none(self) -> Result<String, Stop> {
        Err(Stop)
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<String, Stop> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<String, Stop> {
        Err(Stop)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        v: &'static str,
    ) -> Result<String, Stop> {
        Ok(v.to_owned())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<String, Stop> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<String, Stop> {
        Err(Stop)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Stop> {
        Err(Stop)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Stop> {
        Err(Stop)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Stop> {
        Err(Stop)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Stop> {
        Err(Stop)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Stop> {
        Err(Stop)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct, Stop> {
        Err(Stop)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Stop> {
        Err(Stop)
    }
}

#[cfg(test)]
mod tests {
    use crate::ast::UiNode;
    use serde_json::json;

    #[test]
    fn a_deep_tree_is_read_without_visiting_it() {
        // Building, parsing and dropping so deep a tree needs room; reading
        // its tag doesn't (`features` checks every node type's tag).
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(|| {
                let mut raw = json!({ "type": "core://Text", "style": "Body", "value_expr": "x" });
                for _ in 0..500 {
                    raw = json!({ "type": "core://Box", "content": raw });
                }
                let node: UiNode = serde_json::from_value(raw).unwrap();
                node
            })
            .unwrap()
            .join()
            .map(|node| {
                let tagged = std::thread::Builder::new()
                    .stack_size(128 << 10)
                    .spawn(move || (node.type_tag(), node))
                    .unwrap()
                    .join()
                    .unwrap();
                assert_eq!(tagged.0, "core://Box");
                std::thread::Builder::new()
                    .stack_size(256 << 20)
                    .spawn(move || drop(tagged))
                    .unwrap()
                    .join()
                    .unwrap();
            })
            .unwrap();
    }
}
