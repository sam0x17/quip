use crate::{ErrorKind, ModelError, Result, TokenCount, TokenCountExactness};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, SeqAccess, Visitor},
};
use std::fmt;

pub(crate) fn decode_llama_count(bytes: &[u8]) -> Result<TokenCount> {
    #[derive(Deserialize)]
    struct InputTokens {
        object: String,
        input_tokens: u64,
        error: Option<IgnoredAny>,
    }
    let response: InputTokens = serde_json::from_slice(bytes)
        .map_err(|_| ModelError::new(ErrorKind::Protocol, "invalid llama.cpp input token count"))?;
    if response.object != "response.input_tokens"
        || response.input_tokens == 0
        || response.error.is_some()
    {
        return Err(ModelError::new(
            ErrorKind::Protocol,
            "inconsistent llama.cpp input token count",
        ));
    }
    Ok(TokenCount {
        input_tokens: response.input_tokens,
        backend_max_model_len: None,
        exactness: TokenCountExactness::BackendTextAndTools,
    })
}

#[derive(Deserialize)]
struct CountResponse {
    count: u64,
    max_model_len: Option<u64>,
    #[serde(deserialize_with = "count_token_ids")]
    tokens: u64,
    #[serde(default)]
    error: Option<IgnoredAny>,
}

// Do not allocate the million-entry token array returned by the backend. Count
// and validate IDs while serde consumes the already byte-bounded response.
fn count_token_ids<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<u64, D::Error> {
    struct TokenIds;
    impl<'de> Visitor<'de> for TokenIds {
        type Value = u64;
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an array of unsigned token IDs")
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> std::result::Result<u64, A::Error> {
            let mut count = 0_u64;
            while sequence.next_element::<u64>()?.is_some() {
                count = count
                    .checked_add(1)
                    .ok_or_else(|| serde::de::Error::custom("token count overflow"))?;
            }
            Ok(count)
        }
    }
    deserializer.deserialize_seq(TokenIds)
}

pub(crate) fn decode_count(bytes: &[u8]) -> Result<TokenCount> {
    let response: CountResponse = serde_json::from_slice(bytes).map_err(|_| {
        ModelError::new(
            ErrorKind::Protocol,
            "tokenizer returned an invalid count response",
        )
    })?;
    if response.error.is_some()
        || response.count != response.tokens
        || response.max_model_len == Some(0)
    {
        return Err(ModelError::new(
            ErrorKind::Protocol,
            "tokenizer returned inconsistent count metadata",
        ));
    }
    Ok(TokenCount {
        input_tokens: response.count,
        backend_max_model_len: response.max_model_len,
        exactness: TokenCountExactness::BackendTextAndTools,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_counts_without_retaining_token_ids_or_strings() {
        let response = decode_count(br#"{"count":3,"max_model_len":1048576,"tokens":[1,10000,200000],"token_strs":["one","two","three"]}"#).unwrap();
        assert_eq!(response.input_tokens, 3);
        assert_eq!(response.backend_max_model_len, Some(1_048_576));
        assert_eq!(response.exactness, TokenCountExactness::BackendTextAndTools);
    }

    #[test]
    fn rejects_missing_invalid_and_inconsistent_count_fields_without_echoing_data() {
        for bytes in [
            br#"{"count":2,"tokens":[1]}"#.as_slice(),
            br#"{"count":1,"tokens":[-1]}"#,
            br#"{"count":1,"tokens":[1.2]}"#,
            br#"{"count":1,"tokens":[1],"max_model_len":0}"#,
            br#"{"count":0,"tokens":[],"error":"private credential"}"#,
            br#"{"count":0}"#,
            br#"{"count":"private credential","tokens":[]}"#,
        ] {
            let error = decode_count(bytes).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Protocol);
            assert!(!format!("{error:?}").contains("private credential"));
        }
    }
}
