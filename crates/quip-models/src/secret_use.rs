//! Ingress for model-supplied public operation metadata. A stream can fail
//! or be interrupted between any two fragments. Its previews and partial
//! response (saved on failure) must never receive unvalidated arguments.

use crate::{ErrorKind, ModelError, PartialToolCall, Result};
use quip_types::secret_use::{
    ASK, CAPTURE, CLEAR, Call, Capture, Clear, Handoff, MAX_COMMAND_BYTES, MAX_STDIN_BYTES,
    PROTECTED, REQUEST, RUN, Request, Run, SHARE, Share, WAIT, Wait,
};
use serde_json::Value;
use std::{collections::BTreeMap, fmt};

// Allows the longest public fields even with JSON character escapes.
const MAX_BYTES: usize = 4096;

fn max_bytes(name: &str) -> usize {
    // One byte can require six JSON bytes. Keep the smaller limit for
    // operations that cannot contain command or template text.
    match name {
        CAPTURE => MAX_BYTES + 6 * MAX_COMMAND_BYTES,
        RUN => MAX_BYTES + 6 * (MAX_COMMAND_BYTES + MAX_STDIN_BYTES),
        _ => MAX_BYTES,
    }
}

pub(crate) fn protected(name: &str) -> bool {
    PROTECTED.contains(&name)
}

pub(crate) fn invalid() -> ModelError {
    ModelError::new(
        ErrorKind::Protocol,
        "invalid or ambiguous secret tool arguments",
    )
}

/// A previously parsed object cannot establish the absence of repeated keys.
pub(crate) fn require_original(name: &str) -> Result<()> {
    if protected(name) {
        return Err(ModelError::new(
            ErrorKind::Protocol,
            "this provider did not supply original secret tool arguments",
        ));
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Withheld(BTreeMap<u32, String>);

impl fmt::Debug for Withheld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Withheld")
    }
}

impl Withheld {
    /// Return the visible delta. Chat Completions can split names too,
    /// including sending arguments before the first name fragment. Release
    /// buffered ordinary arguments once the name is unambiguous.
    pub(crate) fn append(
        &mut self,
        call: &mut PartialToolCall,
        fragment: &str,
        limit: usize,
        split_name: bool,
    ) -> Result<String> {
        let hold = call.name.is_empty()
            || protected(&call.name)
            || split_name && PROTECTED.iter().any(|name| name.starts_with(&call.name));
        let limit = if protected(&call.name) && !split_name {
            limit.min(max_bytes(&call.name))
        } else {
            limit
        };
        if self.raw(call).len().saturating_add(fragment.len()) > limit {
            return Err(ModelError::new(
                ErrorKind::LimitExceeded,
                "tool call arguments exceeded their size limit",
            ));
        }
        if hold {
            self.0.entry(call.index).or_default().push_str(fragment);
            return Ok(String::new());
        }
        let start = call.arguments.len();
        if let Some(first) = self.0.remove(&call.index) {
            call.arguments.push_str(&first);
        }
        call.arguments.push_str(fragment);
        Ok(call.arguments[start..].to_owned())
    }

    pub(crate) fn raw<'a>(&'a self, call: &'a PartialToolCall) -> &'a str {
        self.0.get(&call.index).unwrap_or(&call.arguments)
    }

    /// Called only after the provider's end marker. Give an ordinary
    /// argument error its own kind only with an explicit tool finish.
    /// Keep protected tools on their stricter validation path.
    pub(crate) fn parse(
        &self,
        call: &PartialToolCall,
        empty_object: bool,
        finish: &crate::FinishReason,
    ) -> Result<Value> {
        let raw = self.raw(call);
        if protected(&call.name) {
            return validate(&call.name, raw);
        }
        if empty_object && raw.trim().is_empty() {
            return Ok(Value::Object(Default::default()));
        }
        let kind = if matches!(finish, crate::FinishReason::ToolCalls) {
            ErrorKind::MalformedToolArguments
        } else {
            ErrorKind::Protocol
        };
        let args: Value = serde_json::from_str(raw)
            .map_err(|_| ModelError::new(kind, "tool call arguments are not valid JSON"))?;
        if !args.is_object() {
            return Err(ModelError::new(
                kind,
                "tool call arguments must be a JSON object",
            ));
        }
        Ok(args)
    }
}

fn validate(name: &str, raw: &str) -> Result<Value> {
    if raw.len() > max_bytes(name) {
        return Err(invalid());
    }
    // Every object in these closed schemas is a derived struct or tagged
    // variant. Decode directly into them FIRST so Serde rejects repeated
    // fields (including escaped keys) before Value could collapse them.
    // Keep this first pass free of open maps and Value fields.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Ask {}

    match name {
        ASK => serde_json::from_str::<Ask>(raw).map(drop),
        REQUEST => serde_json::from_str::<Request>(raw).map(drop),
        SHARE => serde_json::from_str::<Share>(raw).map(drop),
        WAIT => serde_json::from_str::<Wait>(raw)
            .map(drop)
            .or_else(|_| serde_json::from_str::<Handoff>(raw).map(drop)),
        CAPTURE => serde_json::from_str::<Capture>(raw).map(drop),
        RUN => serde_json::from_str::<Run>(raw).map(drop),
        CLEAR => serde_json::from_str::<Clear>(raw).map(drop),
        _ => return Err(invalid()),
    }
    .map_err(|_| invalid())?;
    // Compare with the original JSON shape too. For example, explicit null
    // and normalized IDs can otherwise disappear in typed deserialization.
    let args = serde_json::from_str(raw).map_err(|_| invalid())?;
    Call::parse(name, &args).ok_or_else(invalid)?;
    Ok(args)
}

#[cfg(test)]
pub(crate) const EXAMPLE: &str = r#"{"action":{"operation":"latest_workflow_run","repository":{"owner":"fixture","name":"checks"}}}"#;

#[cfg(test)]
pub(crate) const WAIT_EXAMPLE: &str = r#"{"reference":"{{SECRET_ID=018ef785-bbf1-7a01-8f43-cc4c7c3043a0-1}}","peer":"018ef785-bbf1-7a01-8f43-cc4c7c3043a1","stage":"offer"}"#;

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{CommandId, SessionId, secret_use::Reference};

    #[test]
    fn ask_requires_an_original_empty_object_and_withholds_every_fragment() {
        assert!(require_original(ASK).is_err());
        assert_eq!(validate(ASK, " { } ").unwrap(), serde_json::json!({}));
        for bad in [
            "",
            "null",
            "[]",
            "{}{}",
            r#"{"purpose":"synthetic"}"#,
            r#"{"value":null,"v\u0061lue":null}"#,
        ] {
            let mut held = Withheld::default();
            let mut call = PartialToolCall {
                name: "secret_a".into(),
                ..Default::default()
            };
            let (first, rest) = bad.split_at(bad.len() / 2);
            assert_eq!(held.append(&mut call, first, MAX_BYTES, true).unwrap(), "");
            call.name = ASK.into();
            assert_eq!(held.append(&mut call, rest, MAX_BYTES, true).unwrap(), "");
            assert!(call.arguments.is_empty());
            assert_eq!(
                held.parse(&call, true, &crate::FinishReason::ToolCalls)
                    .unwrap_err(),
                invalid()
            );
        }
    }

    #[test]
    fn native_commands_withhold_split_arguments_and_require_unique_fields() {
        let r = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        for (name, args, duplicate) in [
            (
                CAPTURE,
                serde_json::json!({"command": "x".repeat(MAX_COMMAND_BYTES)}),
                r#""comm\u0061nd":"other""#.to_owned(),
            ),
            (
                RUN,
                serde_json::json!({"command": "consume","stdin":r.label().repeat(256)}),
                format!(r#""st\u0064in":"{}""#, r.label()),
            ),
            (
                CLEAR,
                serde_json::json!({"reference":r}),
                format!(r#""ref\u0065rence":"{}""#, r.label()),
            ),
        ] {
            assert!(require_original(name).is_err());
            let raw = args.to_string();
            let mut held = Withheld::default();
            let mut call = PartialToolCall {
                name: "secret_".into(),
                ..Default::default()
            };
            let (first, rest) = raw.split_at(raw.len() / 2);
            assert_eq!(held.append(&mut call, first, raw.len(), true).unwrap(), "");
            call.name = name.into();
            assert_eq!(held.append(&mut call, rest, raw.len(), true).unwrap(), "");
            assert!(call.arguments.is_empty());
            assert_eq!(
                held.parse(&call, false, &crate::FinishReason::ToolCalls)
                    .unwrap(),
                args
            );
            let bad = raw.replacen('{', &format!("{{{duplicate},"), 1);
            assert_eq!(validate(name, &bad).unwrap_err(), invalid());
            let mut held = Withheld::default();
            assert!(
                held.append(
                    &mut call,
                    &"x".repeat(max_bytes(name) + 1),
                    usize::MAX,
                    false
                )
                .is_err()
            );
            assert!(call.arguments.is_empty());
        }
    }

    #[test]
    fn waits_require_original_unique_fields_and_bounded_public_metadata() {
        assert!(require_original(WAIT).is_err());
        for stage in ["selection", "offer", "released", "send"] {
            let raw = WAIT_EXAMPLE.replace("offer", stage);
            assert_eq!(
                validate(WAIT, &raw).unwrap(),
                serde_json::from_str::<Value>(&raw).unwrap()
            );
        }
        for bad in [
            WAIT_EXAMPLE.replace(r#""stage":"#, r#""st\u0061ge":"released","stage":"#),
            WAIT_EXAMPLE.replace(
                r#""peer":"#,
                r#""peer":"018ef785-bbf1-7a01-8f43-cc4c7c3043a0","peer":"#,
            ),
            WAIT_EXAMPLE.replace(
                r#""reference":"#,
                r#""reference":"{{SECRET_ID=018ef785-bbf1-7a01-8f43-cc4c7c3043a0-2}}","reference":"#,
            ),
            WAIT_EXAMPLE.replace("offer", "synthetic"),
            WAIT_EXAMPLE.replace(r#""stage":"#, r#""extra":"synthetic","stage":"#),
            format!("{}{}", " ".repeat(MAX_BYTES), WAIT_EXAMPLE),
        ] {
            assert_eq!(validate(WAIT, &bad).unwrap_err(), invalid());
        }
    }

    #[test]
    fn secret_handoffs_reject_repeated_escaped_keys_before_normalizing() {
        let send = WAIT_EXAMPLE.replace("offer", "send");
        let receive = r#"{"stage":"receive","peer":"018ef785-bbf1-7a01-8f43-cc4c7c3043a1"}"#;
        for raw in [send.as_str(), receive] {
            assert_eq!(
                validate(WAIT, raw).unwrap(),
                serde_json::from_str::<Value>(raw).unwrap()
            );
            for bad in [
                raw.replace(r#""stage":"#, r#""st\u0061ge":"offer","stage":"#),
                raw.replace(
                    r#""peer":"#,
                    r#""pee\u0072":"018ef785-bbf1-7a01-8f43-cc4c7c3043a0","peer":"#,
                ),
                raw.replace(r#""stage":"#, r#""value":"synthetic","stage":"#),
                raw.replace(r#""stage":"#, r#""reference":null,"stage":"#),
            ] {
                assert_eq!(validate(WAIT, &bad).unwrap_err(), invalid());
            }
        }
        let duplicate = send.replace(r#""reference":"#, r#""refer\u0065nce":"{{SECRET_ID=018ef785-bbf1-7a01-8f43-cc4c7c3043a0-2}}","reference":"#);
        assert_eq!(validate(WAIT, &duplicate).unwrap_err(), invalid());
    }

    #[test]
    fn secret_arguments_require_unique_fields_and_canonical_public_values() {
        let request = validate(REQUEST, EXAMPLE).unwrap();
        let mut share = request.clone();
        share["reference"] =
            serde_json::json!(Reference::new(CommandId::new(), std::num::NonZeroU64::MIN));
        share["recipient"] = serde_json::json!(SessionId::new());
        assert_eq!(validate(SHARE, &share.to_string()).unwrap(), share);
        for (name, valid) in [(REQUEST, request), (SHARE, share)] {
            let raw = valid.to_string();
            assert!(require_original(name).is_err());
            for bad in [
                raw.replace(r#""action":"#, r#""action":{},"action":"#),
                raw.replace(
                    r#""operation":"#,
                    r#""operation":"latest_workflow_run","operation":"#,
                ),
                raw.replace(r#""repository":"#, r#""repository":{},"repository":"#),
                raw.replace(r#""owner":"#, r#""\u006fwner":"other","owner":"#),
                raw.replace("fixture", &"a".repeat(40)),
                raw.replace("checks", &"x".repeat(101)),
                raw.replace(r#""name":"#, r#""url":"dummy","name":"#),
                format!("{}{}", " ".repeat(MAX_BYTES), raw),
            ] {
                assert_eq!(validate(name, &bad).unwrap_err(), invalid());
            }
        }
        let explicit_null = EXAMPLE.replace(r#""action":"#, r#""reference":null,"action":"#);
        assert!(validate(REQUEST, &explicit_null).is_err());
    }
}
