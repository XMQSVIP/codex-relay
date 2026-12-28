//! Parse function envelopes before interpreting them or matching a callback.
//! Deserializing straight to Value would silently keep the last duplicate key.
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::{cell::Cell, fmt};

#[derive(Debug, Clone, Copy)]
pub(super) enum ParseError {
    Duplicate,
    InvalidJson,
}

impl ParseError {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Duplicate => "arguments 含有重复字段",
            Self::InvalidJson => "arguments 不是有效的 JSON",
        }
    }
}

pub(super) fn parse(text: &str) -> Result<Value, ParseError> {
    let mut de = serde_json::Deserializer::from_str(text);
    let duplicate = Cell::new(false);
    let value = Argument(&duplicate).deserialize(&mut de).map_err(|_| {
        if duplicate.get() {
            ParseError::Duplicate
        } else {
            ParseError::InvalidJson
        }
    })?;
    de.end().map_err(|_| ParseError::InvalidJson)?;
    Ok(value)
}

#[derive(Clone, Copy)]
struct Argument<'a>(&'a Cell<bool>);

impl<'de> DeserializeSeed<'de> for Argument<'_> {
    type Value = Value;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Argument<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON with unique object keys")
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element_seed(self)? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if fields.contains_key(&key) {
                self.0.set(true);
                return Err(de::Error::custom("duplicate key"));
            }
            fields.insert(key, map.next_value_seed(self)?);
        }
        Ok(Value::Object(fields))
    }
}

#[test]
fn preserves_json_values_and_rejects_trailing_input() {
    let text = r#" {"a":[null,true,-1,18446744073709551615,1.25,"\u65e5",{"x":1},{"x":2}]} "#;
    assert_eq!(
        parse(text).unwrap(),
        serde_json::from_str::<Value>(text).unwrap()
    );
    for malformed in ["", "null[]", "{} {}", "{", r#""foo" bar"#] {
        assert!(parse(malformed).is_err());
    }
}
