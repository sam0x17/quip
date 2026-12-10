//! Deserialization helpers shared by the readers.

use serde::{Deserialize, Deserializer};

/// Deserializes `T`, or `None` when the value has another shape, so one odd
/// field never hides the rest of a line. Use it only on small fields: the
/// value is buffered before `T` is tried.
pub(crate) fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Lenient<T> {
        Value(T),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Lenient::<T>::deserialize(deserializer)? {
        Lenient::Value(value) => Some(value),
        Lenient::Other(_) => None,
    })
}
