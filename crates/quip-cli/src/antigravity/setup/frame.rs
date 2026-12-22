//! Reject duplicate members before conversion to Value can discard them.
//! Includes nested and escaped keys in options and permission messages.

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

pub(super) fn decode(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Unique>(bytes)
        .ok()
        .map(|value| value.0)
}

struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_any(UniqueVisitor)
    }
}

struct UniqueVisitor;
impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON with unique object members")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut data: A) -> Result<Unique, A::Error> {
        let mut object = Map::new();
        while let Some(key) = data.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom("duplicate ACP field"));
            }
            object.insert(key, data.next_value::<Unique>()?.0);
        }
        Ok(Unique(Value::Object(object)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut data: A) -> Result<Unique, A::Error> {
        let mut array = Vec::new();
        while let Some(item) = data.next_element::<Unique>()? {
            array.push(item.0);
        }
        Ok(Unique(Value::Array(array)))
    }

    fn visit_unit<E>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }

    fn visit_bool<E>(self, value: bool) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }

    fn visit_str<E>(self, value: &str) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
}
