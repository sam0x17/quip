//! Base64 keeps JSON escaping from pushing a prompt past the frame limit.

use super::MAX_STORED_TEXT_BYTES;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serializer, de, ser};

const MAX_ENCODED_BYTES: usize = MAX_STORED_TEXT_BYTES.div_ceil(3) * 4;
const TOO_LONG: &str = "prompt text exceeds its byte limit";

fn encode<E: ser::Error>(text: &str) -> Result<String, E> {
    if text.len() > MAX_STORED_TEXT_BYTES {
        return Err(E::custom(TOO_LONG));
    }
    Ok(STANDARD.encode(text))
}

fn decode<E: de::Error>(text: &str) -> Result<String, E> {
    if text.len() > MAX_ENCODED_BYTES {
        return Err(E::custom(TOO_LONG));
    }
    let bytes = STANDARD
        .decode(text)
        .map_err(|_| E::custom("invalid base64 prompt text"))?;
    if bytes.len() > MAX_STORED_TEXT_BYTES {
        return Err(E::custom(TOO_LONG));
    }
    String::from_utf8(bytes).map_err(|_| E::custom("prompt text is not valid UTF-8"))
}

pub(super) fn serialize<S: Serializer>(text: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&encode::<S::Error>(text)?)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    decode(&String::deserialize(deserializer)?)
}

pub(super) mod optional {
    use super::*;

    pub(in super::super) fn serialize<S: Serializer>(
        text: &Option<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match text {
            Some(text) => serializer.serialize_some(&encode::<S::Error>(text)?),
            None => serializer.serialize_none(),
        }
    }

    pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .as_deref()
            .map(decode)
            .transpose()
    }
}
