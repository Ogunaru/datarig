//! Strict, order-preserving RFC 8259 JSON parser for MongoDB command documents.
//!
//! Enforces size ([`MAX_BYTES`]) and nesting depth ([`MAX_DEPTH`]) limits iteratively before
//! invoking `serde_json` so deeply nested input never overflows the stack, preserves exact
//! source key order (required by MongoDB `OP_MSG`, where the first key is the command name,
//! and by ordered documents such as `sort`), and rejects duplicate keys within any object.

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use std::collections::HashSet;
use std::fmt;

/// Maximum accepted command document length in bytes.
pub const MAX_BYTES: usize = 512 * 1024;

/// Maximum accepted container (`{}` / `[]`) nesting depth.
pub const MAX_DEPTH: usize = 64;

/// Why [`parse_command`] rejected an input document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    TooLarge,
    TooDeep,
    InvalidJson(String),
    NotObject,
    EmptyObject,
    DuplicateKey(String),
}

/// JSON value that preserves exact source key order in objects.
#[derive(Clone, Debug, PartialEq)]
pub enum OrderedJson {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<OrderedJson>),
    Object(Vec<(String, OrderedJson)>),
}

impl OrderedJson {
    pub fn as_object(&self) -> Option<&[(String, OrderedJson)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[OrderedJson]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(n) => n.as_i64(),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => n.as_u64(),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&OrderedJson> {
        self.as_object()?.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

/// A parsed MongoDB command document with preserved source key order.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedCommand {
    /// First key of the root JSON object in source order (the MongoDB command name).
    pub name: String,
    /// Non-empty string value of the first key, when it names a target collection/object.
    pub target: Option<String>,
    /// All root object entries in exact source order.
    pub entries: Vec<(String, OrderedJson)>,
}

impl ParsedCommand {
    pub fn get(&self, key: &str) -> Option<&OrderedJson> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

/// Parse a single strict RFC 8259 JSON MongoDB command document.
pub fn parse_command(src: &str) -> Result<ParsedCommand, ParseError> {
    if src.len() > MAX_BYTES {
        return Err(ParseError::TooLarge);
    }
    if src.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r')) {
        return Err(ParseError::Empty);
    }
    check_depth(src)?;

    let mut de = serde_json::Deserializer::from_str(src);
    let mut custom_err: Option<ParseError> = None;
    let parsed = OrderedSeed { depth: 0, err: &mut custom_err }.deserialize(&mut de);
    if let Some(err) = custom_err {
        return Err(err);
    }
    let root = parsed.map_err(|e| ParseError::InvalidJson(e.to_string()))?;
    de.end().map_err(|e| ParseError::InvalidJson(e.to_string()))?;

    let OrderedJson::Object(entries) = root else {
        return Err(ParseError::NotObject);
    };
    if entries.is_empty() {
        return Err(ParseError::EmptyObject);
    }

    let name = entries[0].0.clone();
    let target = entries[0].1.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    Ok(ParsedCommand { name, target, entries })
}

/// Iteratively verify that container nesting depth outside strings does not exceed
/// [`MAX_DEPTH`], preventing stack overflow before `serde_json` parses the input.
fn check_depth(src: &str) -> Result<(), ParseError> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth: usize = 0;

    while i < len {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < len {
                    match bytes[i] {
                        b'"' => {
                            i += 1;
                            break;
                        }
                        b'\\' => {
                            i += 1;
                            if i < len {
                                i += src[i..].chars().next().map_or(1, char::len_utf8);
                            }
                        }
                        _ => i += 1,
                    }
                }
            }
            b'{' | b'[' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(ParseError::TooDeep);
                }
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    Ok(())
}

struct OrderedSeed<'a> {
    depth: usize,
    err: &'a mut Option<ParseError>,
}

impl<'de> DeserializeSeed<'de> for OrderedSeed<'_> {
    type Value = OrderedJson;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for OrderedSeed<'_> {
    type Value = OrderedJson;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OrderedJson::Null)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OrderedJson::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OrderedJson::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OrderedJson::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OrderedJson::Number(v.into()))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        serde_json::Number::from_f64(v)
            .map(OrderedJson::Number)
            .ok_or_else(|| de::Error::custom("non-finite floating point number"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OrderedJson::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OrderedJson::String(v))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        if self.depth >= MAX_DEPTH {
            *self.err = Some(ParseError::TooDeep);
            return Err(de::Error::custom("nesting depth exceeded"));
        }
        let next_depth = self.depth + 1;
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(OrderedSeed { depth: next_depth, err: &mut *self.err })? {
            items.push(elem);
        }
        Ok(OrderedJson::Array(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        if self.depth >= MAX_DEPTH {
            *self.err = Some(ParseError::TooDeep);
            return Err(de::Error::custom("nesting depth exceeded"));
        }
        let next_depth = self.depth + 1;
        let mut seen: HashSet<String> = HashSet::new();
        let mut entries: Vec<(String, OrderedJson)> = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                *self.err = Some(ParseError::DuplicateKey(key));
                return Err(de::Error::custom("duplicate object key"));
            }
            let val = map.next_value_seed(OrderedSeed { depth: next_depth, err: &mut *self.err })?;
            entries.push((key, val));
        }
        Ok(OrderedJson::Object(entries))
    }
}
