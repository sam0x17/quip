//! Codex's JSON-RPC framing: messages without the `jsonrpc` field, told
//! apart by their keys.

use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::value::RawValue;

/// A JSON-RPC id. The client numbers its own requests; the daemon's requests
/// carry a number or a string, and their answers carry it back unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Integer(i64),
    String(String),
}

/// A Codex thread id, as the daemon gave it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadId(String);

impl ThreadId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ThreadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A Codex turn id, as the daemon gave it. Pre-flight echoes carry the turn
/// id `auto-compact-0` (CP §12.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TurnId(String);

impl TurnId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TurnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An error object as the daemon sends it. `data` is skipped.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireError {
    pub(crate) code: i64,
    #[serde(default)]
    pub(crate) message: String,
}

/// One inbound frame's keys. `params` and `result` stay unparsed until the
/// router knows what they are.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(default)]
    id: Option<RequestId>,
    #[serde(default, borrow)]
    method: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    params: Option<&'a RawValue>,
    #[serde(default, borrow)]
    result: Option<&'a RawValue>,
    #[serde(default)]
    error: Option<WireError>,
}

/// An inbound frame, classified as Codex's `JSONRPCMessage` is.
pub(crate) enum Inbound<'a> {
    Response {
        id: RequestId,
        outcome: Result<Option<&'a RawValue>, WireError>,
    },
    Request {
        id: RequestId,
        method: Cow<'a, str>,
        params: Option<&'a RawValue>,
    },
    Notification {
        method: Cow<'a, str>,
        params: Option<&'a RawValue>,
    },
}

impl<'a> Inbound<'a> {
    /// Classifies one text frame. `None` for anything that isn't a JSON-RPC
    /// message: such frames are dropped.
    pub(crate) fn parse(text: &'a str) -> Option<Self> {
        let envelope: Envelope<'a> = serde_json::from_str(text).ok()?;
        match (envelope.id, envelope.method) {
            (Some(id), Some(method)) => Some(Self::Request {
                id,
                method,
                params: envelope.params,
            }),
            (None, Some(method)) => Some(Self::Notification {
                method,
                params: envelope.params,
            }),
            (Some(id), None) => Some(Self::Response {
                id,
                outcome: match envelope.error {
                    Some(error) => Err(error),
                    None => Ok(envelope.result),
                },
            }),
            (None, None) => None,
        }
    }
}

/// `{"id":…,"method":…,"params":…}`.
pub(crate) fn request_frame(
    id: i64,
    method: &'static str,
    params: &impl Serialize,
) -> serde_json::Result<String> {
    struct Frame<'p, P> {
        id: i64,
        method: &'static str,
        params: &'p P,
    }
    impl<P: Serialize> Serialize for Frame<'_, P> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(3))?;
            map.serialize_entry("id", &self.id)?;
            map.serialize_entry("method", self.method)?;
            map.serialize_entry("params", self.params)?;
            map.end()
        }
    }
    serde_json::to_string(&Frame { id, method, params })
}

/// `{"method":…}`, a notification without parameters.
pub(crate) fn notification_frame(method: &'static str) -> serde_json::Result<String> {
    serde_json::to_string(&serde_json::json!({ "method": method }))
}

/// `{"id":…,"result":…}`, the answer to one of the daemon's requests.
pub(crate) fn result_frame(id: &RequestId, result: &impl Serialize) -> serde_json::Result<String> {
    struct Frame<'a, R> {
        id: &'a RequestId,
        result: &'a R,
    }
    impl<R: Serialize> Serialize for Frame<'_, R> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(2))?;
            map.serialize_entry("id", self.id)?;
            map.serialize_entry("result", self.result)?;
            map.end()
        }
    }
    serde_json::to_string(&Frame { id, result })
}

/// `{"id":…,"error":{"code":…,"message":…}}`, declining one of the daemon's
/// requests.
pub(crate) fn error_frame(
    id: &RequestId,
    code: i64,
    message: &'static str,
) -> serde_json::Result<String> {
    serde_json::to_string(&serde_json::json!({
        "id": id,
        "error": { "code": code, "message": message },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_classified_by_their_keys() {
        let Some(Inbound::Response { id, outcome }) = Inbound::parse(r#"{"id":3,"result":{}}"#)
        else {
            panic!("a response");
        };
        assert_eq!(id, RequestId::Integer(3));
        assert_eq!(outcome.unwrap().unwrap().get(), "{}");

        let Some(Inbound::Response { outcome, .. }) =
            Inbound::parse(r#"{"id":"s","error":{"code":-32600,"message":"no","data":[1]}}"#)
        else {
            panic!("an error response");
        };
        let error = outcome.unwrap_err();
        assert_eq!((error.code, error.message.as_str()), (-32600, "no"));

        let Some(Inbound::Request { id, method, params }) =
            Inbound::parse(r#"{"id":"r-1","method":"item/tool/call","params":{"a":1}}"#)
        else {
            panic!("a request");
        };
        assert_eq!(id, RequestId::String("r-1".into()));
        assert_eq!(method, "item/tool/call");
        assert_eq!(params.unwrap().get(), r#"{"a":1}"#);

        let Some(Inbound::Notification { method, params }) =
            Inbound::parse(r#"{"method":"turn/started","params":{},"emittedAtMs":1}"#)
        else {
            panic!("a notification");
        };
        assert_eq!(method, "turn/started");
        assert!(params.is_some());

        assert!(Inbound::parse(r#"{"result":{}}"#).is_none());
        assert!(Inbound::parse("[1,2]").is_none());
        assert!(Inbound::parse("not json").is_none());
    }

    #[test]
    fn frames_have_no_version_field() {
        let request =
            request_frame(7, "turn/start", &serde_json::json!({"threadId": "t"})).unwrap();
        assert_eq!(
            request,
            r#"{"id":7,"method":"turn/start","params":{"threadId":"t"}}"#
        );
        assert_eq!(
            notification_frame("initialized").unwrap(),
            r#"{"method":"initialized"}"#
        );
        let id = RequestId::String("x".into());
        assert_eq!(
            result_frame(&id, &serde_json::json!({})).unwrap(),
            r#"{"id":"x","result":{}}"#
        );
        assert_eq!(
            error_frame(&RequestId::Integer(2), -32601, "declined").unwrap(),
            r#"{"id":2,"error":{"code":-32601,"message":"declined"}}"#
        );
    }
}
