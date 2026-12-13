//! Reading JSON with little code.
//!
//! The list page's WebAssembly is limited to 800 KB before compression, and it is sent compressed
//! (the owner raised the limit from 500 KB on 2026-12-12). serde's readers are most of it. Two
//! things keep them small. Both give what serde's own readers give for the JSON that serde writes,
//! and differ for some that it doesn't:
//!
//! - [`from_json`] reads from a [`Value`] as `serde_json::from_value` does. A struct, or the fields
//!   of a variant, written as a list is refused, where serde takes the list's elements in order.
//! - [`read_tagged`] reads an enum kept as an object whose tag field names the variant, such as
//!   `{"op":"is",...}`. serde's own reader for these first copies the object into a form of its
//!   own, with over 100 KB of code. Going through a [`Value`] instead, a field given twice has its
//!   last value, where serde refuses it, and a variant written as a list is refused, where serde
//!   takes the tag and the fields in order.

use serde::de::{
    DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, Error, IntoDeserializer,
    MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::{Deserialize, forward_to_deserialize_any};
use serde_json::{Map, Value};

/// Reads `value` as a `T`.
///
/// # Errors
/// Returns the reader's error when `value` does not have the shape of a `T`.
pub fn from_json<T: DeserializeOwned>(value: Value) -> Result<T, serde_json::Error> {
    T::deserialize(Json(value))
}

/// Reads an object as the variant of `T` its `tag` field names, from the fields beside it. Fields
/// the variant does not have are ignored. `T` derives `Deserialize` without a `tag` attribute, and
/// a variant without fields is written `Name {}`.
///
/// # Errors
/// Returns the reader's error when the tag is missing or unknown, or a field does not fit.
pub fn read_tagged<'de, T, D>(reader: D, tag: &'static str) -> Result<T, D::Error>
where
    T: DeserializeOwned,
    D: Deserializer<'de>,
{
    let mut fields = Map::deserialize(reader)?;
    let Some(Value::String(variant)) = fields.remove(tag) else {
        return Err(D::Error::missing_field(tag));
    };
    let tagged = Map::from_iter([(variant, Value::Object(fields))]);
    from_json(Value::Object(tagged)).map_err(D::Error::custom)
}

/// The reader behind [`from_json`].
struct Json(Value);

fn wrong_shape(expected: &str) -> serde_json::Error {
    Error::custom(expected)
}

/// Hands a value without parts to `Value`'s own reader.
macro_rules! read_plain {
    ($($method:ident)*) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                self.0.$method(visitor)
            }
        )*
    };
}

impl<'de> Deserializer<'de> for Json {
    type Error = serde_json::Error;

    read_plain! {
        deserialize_bool deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64
        deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64 deserialize_f32
        deserialize_f64 deserialize_char deserialize_str deserialize_string deserialize_unit
        deserialize_identifier deserialize_ignored_any
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.0 {
            Value::Array(values) => visitor.visit_seq(Elements(values.into_iter())),
            Value::Object(object) => visitor.visit_map(Fields::new(object)),
            // Not handed on to `Value`, which would bring its readers of lists and objects along.
            Value::Null => visitor.visit_unit(),
            Value::Bool(value) => visitor.visit_bool(value),
            Value::Number(value) => value.deserialize_any(visitor),
            Value::String(value) => visitor.visit_string(value),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.0 {
            Value::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.0 {
            Value::Array(values) => visitor.visit_seq(Elements(values.into_iter())),
            _ => Err(wrong_shape("expected a list")),
        }
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self.0 {
            Value::Object(object) => visitor.visit_map(Fields::new(object)),
            _ => Err(wrong_shape("expected an object")),
        }
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_map(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let (name, value) = match self.0 {
            Value::String(name) => (name, Value::Null),
            Value::Object(object) if object.len() == 1 => {
                object.into_iter().next().unwrap_or_default()
            }
            _ => return Err(wrong_shape("expected one variant")),
        };
        visitor.visit_enum(Variant {
            name,
            value: Json(value),
        })
    }

    forward_to_deserialize_any! { i128 u128 bytes byte_buf unit_struct tuple tuple_struct }
}

/// The elements of a list that are still to be read.
struct Elements(std::vec::IntoIter<Value>);

impl<'de> SeqAccess<'de> for Elements {
    type Error = serde_json::Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        self.0
            .next()
            .map(|value| seed.deserialize(Json(value)))
            .transpose()
    }
}

/// The fields of an object that are still to be read.
struct Fields {
    rest: serde_json::map::IntoIter,
    /// The value of the field whose name was read last.
    value: Value,
}

impl Fields {
    fn new(object: Map<String, Value>) -> Self {
        Self {
            rest: object.into_iter(),
            value: Value::Null,
        }
    }
}

impl<'de> MapAccess<'de> for Fields {
    type Error = serde_json::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        let Some((name, value)) = self.rest.next() else {
            return Ok(None);
        };
        self.value = value;
        seed.deserialize(name.into_deserializer()).map(Some)
    }

    fn next_value_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<T::Value, Self::Error> {
        seed.deserialize(Json(self.value.take()))
    }
}

/// A variant's name, and its contents or `null`.
struct Variant {
    name: String,
    value: Json,
}

impl<'de> EnumAccess<'de> for Variant {
    type Error = serde_json::Error;
    type Variant = Json;

    fn variant_seed<T: DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<(T::Value, Json), Self::Error> {
        let variant = seed.deserialize(self.name.into_deserializer())?;
        Ok((variant, self.value))
    }
}

impl<'de> VariantAccess<'de> for Json {
    type Error = serde_json::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        Deserialize::deserialize(self)
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<T::Value, Self::Error> {
        seed.deserialize(self)
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.deserialize_map(visitor)
    }
}

/// Declares an enum that is written with serde's `tag` attribute and read with [`read_tagged`].
/// `$fields` names a private twin that serde reads the variant's fields into.
///
/// The enum may have doc comments and one `derive`, and its variants and fields only doc comments.
/// The twin has none of them, so a serde attribute such as `default` or `rename` would change what
/// is written but not what is read. With the attributes spelled out here, it doesn't compile.
macro_rules! tagged_enum {
    (
        $tag:literal, $fields:ident;
        $(#[doc = $doc:literal])*
        #[derive($($derived:ident),*)]
        pub enum $name:ident {
            $(
                $(#[doc = $variant_doc:literal])*
                $variant:ident {
                    $( $(#[doc = $field_doc:literal])* $field:ident: $type:ty, )*
                },
            )*
        }
    ) => {
        $(#[doc = $doc])*
        #[derive($($derived,)* serde::Serialize)]
        #[serde(tag = $tag, rename_all = "snake_case")]
        pub enum $name {
            $(
                $(#[doc = $variant_doc])*
                $variant { $( $(#[doc = $field_doc])* $field: $type, )* },
            )*
        }

        #[derive(serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum $fields {
            $( $variant { $( $field: $type, )* }, )*
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(reader: D) -> Result<Self, D::Error> {
                Ok(match crate::json::read_tagged(reader, $tag)? {
                    $( $fields::$variant { $( $field, )* } => Self::$variant { $( $field, )* }, )*
                })
            }
        }
    };
}

pub(crate) use tagged_enum;
