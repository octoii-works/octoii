//! Binary Serde adapter for product types with tagged enums and dynamic values.

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, Error, SeqAccess, Visitor},
};
use serde_json::{Number, Value};
use std::fmt;

// A flat token stream keeps postcard decoding nonrecursive. Reconstruction
// checks nesting before descending into objects and arrays.
const MAX_DEPTH: usize = 128;
const MAX_TOKENS: usize = 1_048_576;

#[derive(Serialize, Deserialize)]
enum Token {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    String(String),
    Array(usize),
    Object(usize),
}

pub(super) fn serialize<T: Serialize, S: Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let value = serde_json::to_value(value).map_err(serde::ser::Error::custom)?;
    let mut tokens = Vec::new();
    flatten(value, &mut tokens, MAX_DEPTH).map_err(serde::ser::Error::custom)?;
    if tokens.len() > MAX_TOKENS {
        return Err(serde::ser::Error::custom("too many IPC value tokens"));
    }
    tokens.serialize(serializer)
}

pub(super) fn deserialize<'de, T: DeserializeOwned, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    let value = deserializer.deserialize_seq(ValueVisitor)?;
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a sequence of IPC value tokens")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut tokens: A) -> Result<Value, A::Error> {
        if tokens.size_hint().is_none_or(|len| len > MAX_TOKENS) {
            return Err(A::Error::custom("invalid IPC value token count"));
        }
        let value = rebuild(&mut tokens, MAX_DEPTH)?;
        if tokens.next_element::<Token>()?.is_some() {
            return Err(A::Error::custom("trailing IPC value tokens"));
        }
        Ok(value)
    }
}

fn flatten(value: Value, tokens: &mut Vec<Token>, depth: usize) -> Result<(), &'static str> {
    let depth = depth
        .checked_sub(1)
        .ok_or("IPC value is nested too deeply")?;
    let token = match value {
        Value::Null => Token::Null,
        Value::Bool(value) => Token::Bool(value),
        Value::Number(value) if value.is_u64() => Token::U64(value.as_u64().unwrap()),
        Value::Number(value) if value.is_i64() => Token::I64(value.as_i64().unwrap()),
        Value::Number(value) => Token::F64(value.as_f64().ok_or("unsupported IPC number")?),
        Value::String(value) => Token::String(value),
        Value::Array(values) => {
            tokens.push(Token::Array(values.len()));
            for value in values {
                flatten(value, tokens, depth)?;
            }
            return Ok(());
        }
        Value::Object(fields) => {
            tokens.push(Token::Object(fields.len()));
            for (key, value) in fields {
                tokens.push(Token::String(key));
                flatten(value, tokens, depth)?;
            }
            return Ok(());
        }
    };
    tokens.push(token);
    Ok(())
}

fn rebuild<'de, A: SeqAccess<'de>>(tokens: &mut A, depth: usize) -> Result<Value, A::Error> {
    let depth = depth
        .checked_sub(1)
        .ok_or_else(|| A::Error::custom("IPC value is nested too deeply"))?;
    let token = tokens
        .next_element()?
        .ok_or_else(|| A::Error::custom("incomplete IPC value"))?;
    Ok(match token {
        Token::Null => Value::Null,
        Token::Bool(value) => Value::Bool(value),
        Token::I64(value) => Value::from(value),
        Token::U64(value) => Value::from(value),
        Token::F64(value) => Value::Number(
            Number::from_f64(value).ok_or_else(|| A::Error::custom("invalid IPC number"))?,
        ),
        Token::String(value) => Value::String(value),
        Token::Array(len) => {
            let mut values = Vec::new();
            for _ in 0..len {
                values.push(rebuild(tokens, depth)?);
            }
            Value::Array(values)
        }
        Token::Object(len) => {
            let mut fields = serde_json::Map::new();
            for _ in 0..len {
                let Some(Token::String(key)) = tokens.next_element()? else {
                    return Err(A::Error::custom("invalid IPC object key"));
                };
                let value = rebuild(tokens, depth)?;
                if fields.insert(key, value).is_some() {
                    return Err(A::Error::custom("duplicate IPC object key"));
                }
            }
            Value::Object(fields)
        }
    })
}
