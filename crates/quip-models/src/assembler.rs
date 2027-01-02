use crate::{
    AssistantPart, AssistantResponse, ErrorKind, FinishReason, ModelError, ModelEvent,
    PartialResponse, PartialToolCall, Result, StreamLimits, ToolCall, TransientCause,
    types::{valid_tool_call_id, valid_tool_name},
};
use serde_json::{Map, Value};
use std::collections::HashSet;

const MAX_TOOL_METADATA_BYTES: usize = 256;

pub(crate) struct Assembler {
    limits: StreamLimits,
    partial: PartialResponse,
    withheld: crate::secret_use::Withheld,
    /// Keep missing reports distinct from a measured zero for cold probes.
    pub(crate) peak_cache_read: Option<u64>,
    // Text offsets at the start of each call. Later output must not be
    // reconstructed as a reply that preceded the first tool.
    call_offsets: Vec<usize>,
    retained_bytes: usize,
    failure: Option<ModelError>,
}

impl Assembler {
    pub(crate) fn new(limits: StreamLimits) -> Self {
        Self {
            limits,
            partial: PartialResponse::default(),
            withheld: Default::default(),
            peak_cache_read: None,
            call_offsets: Vec::new(),
            retained_bytes: 0,
            failure: None,
        }
    }

    pub(crate) fn partial(&self) -> &PartialResponse {
        &self.partial
    }

    pub(crate) fn push(&mut self, value: Value) -> Result<Vec<ModelEvent>> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let result = self.apply(value);
        if let Err(error) = &result {
            self.failure = Some(error.clone());
        }
        result
    }

    fn apply(&mut self, value: Value) -> Result<Vec<ModelEvent>> {
        let chunk = object(&value)?;
        let mut events = Vec::new();
        match chunk.get("choices") {
            Some(Value::Array(choices)) if choices.len() <= 1 => {
                if let Some(choice) = choices.first() {
                    self.choice(object(choice)?, &mut events)?;
                }
            }
            Some(Value::Null) | None if chunk.get("usage").is_some_and(Value::is_object) => {}
            _ => return Err(protocol("expected at most one streaming choice")),
        }
        if let Some(usage) = optional_object(chunk, "usage")? {
            self.usage(usage, &mut events)?;
        }
        Ok(events)
    }

    fn choice(&mut self, choice: &Map<String, Value>, events: &mut Vec<ModelEvent>) -> Result<()> {
        if choice.get("index").and_then(Value::as_u64) != Some(0) {
            return Err(protocol("only choice index zero is supported"));
        }
        let finish = optional_string(choice, "finish_reason")?;
        if finish.is_some() && self.partial.finish_reason.is_some() {
            return Err(protocol("received more than one finish reason"));
        }
        if let Some(delta) = optional_object(choice, "delta")? {
            if let Some(role) = optional_string(delta, "role")?
                && role != "assistant"
            {
                return Err(protocol("streaming role is not assistant"));
            }
            if delta.get("function_call").is_some_and(|v| !v.is_null()) {
                return Err(protocol("legacy function-call deltas are unsupported"));
            }
            let reasoning_content = optional_string(delta, "reasoning_content")?;
            let reasoning = optional_string(delta, "reasoning")?;
            if reasoning_content.is_some_and(|text| !text.is_empty())
                && reasoning.is_some_and(|text| !text.is_empty())
            {
                return Err(protocol("stream supplied overlapping reasoning fields"));
            }
            let thinking = reasoning_content
                .filter(|text| !text.is_empty())
                .or(reasoning);
            if let Some(thinking) = thinking.filter(|text| !text.is_empty()) {
                self.require_unfinished()?;
                append_bounded(
                    &mut self.partial.thinking,
                    thinking,
                    self.limits.thinking_bytes,
                    &mut self.retained_bytes,
                    self.limits.aggregate_bytes,
                )?;
                events.push(ModelEvent::Thinking(thinking.to_owned()));
            }
            if let Some(text) = optional_string(delta, "content")?.filter(|text| !text.is_empty()) {
                self.require_unfinished()?;
                append_bounded(
                    &mut self.partial.text,
                    text,
                    self.limits.output_text_bytes,
                    &mut self.retained_bytes,
                    self.limits.aggregate_bytes,
                )?;
                events.push(ModelEvent::Text(text.to_owned()));
            }
            match delta.get("tool_calls") {
                Some(Value::Array(calls)) => {
                    for call in calls {
                        self.tool_fragment(object(call)?, events)?;
                    }
                }
                Some(Value::Null) | None => {}
                _ => return Err(protocol("tool-call delta is not an array")),
            }
        }
        if let Some(reason) = finish {
            let reason = match reason {
                "stop" => FinishReason::Stop,
                "tool_calls" => FinishReason::ToolCalls,
                "length" => FinishReason::Length,
                "content_filter" => FinishReason::ContentFilter,
                other => {
                    let mut bounded = String::new();
                    append_bounded(
                        &mut bounded,
                        other,
                        self.limits.aggregate_bytes,
                        &mut self.retained_bytes,
                        self.limits.aggregate_bytes,
                    )?;
                    FinishReason::Other(bounded)
                }
            };
            self.partial.finish_reason = Some(reason.clone());
            events.push(ModelEvent::Finish(reason));
        }
        Ok(())
    }

    fn require_unfinished(&self) -> Result<()> {
        if self.partial.finish_reason.is_some() {
            Err(protocol("received content after the finish reason"))
        } else {
            Ok(())
        }
    }

    fn tool_fragment(
        &mut self,
        fragment: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        self.require_unfinished()?;
        let index = fragment
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| u32::try_from(index).ok())
            .ok_or_else(|| protocol("tool-call index is invalid"))?;
        let slot = usize::try_from(index).map_err(|_| protocol("tool-call index is invalid"))?;
        if slot > self.partial.tool_calls.len() {
            return Err(protocol("tool-call indexes must be contiguous"));
        }
        if let Some(kind) = optional_string(fragment, "type")?
            && kind != "function"
        {
            return Err(protocol("unsupported tool-call type"));
        }
        let id = optional_string(fragment, "id")?;
        let function = optional_object(fragment, "function")?;
        let name = function
            .map(|function| optional_string(function, "name"))
            .transpose()?
            .flatten();
        let arguments = function
            .map(|function| optional_string(function, "arguments"))
            .transpose()?
            .flatten()
            .unwrap_or("");
        if slot == self.partial.tool_calls.len() {
            if self.partial.tool_calls.len() >= self.limits.tool_calls {
                return Err(limit());
            }
            self.call_offsets.push(self.partial.text.len());
            self.partial.tool_calls.push(PartialToolCall {
                index,
                ..PartialToolCall::default()
            });
        }
        let call = &mut self.partial.tool_calls[slot];
        for (target, fragment) in [(&mut call.id, id), (&mut call.name, name)] {
            if let Some(fragment) = fragment {
                append_bounded(
                    target,
                    fragment,
                    MAX_TOOL_METADATA_BYTES,
                    &mut self.retained_bytes,
                    self.limits.aggregate_bytes,
                )?;
            }
        }
        let retained = self
            .retained_bytes
            .checked_add(arguments.len())
            .ok_or_else(limit)?;
        if retained > self.limits.aggregate_bytes {
            return Err(limit());
        }
        let visible =
            self.withheld
                .append(call, arguments, self.limits.tool_argument_bytes, true)?;
        self.retained_bytes = retained;
        events.push(ModelEvent::ToolCallFragment {
            index,
            id: id.map(str::to_owned),
            name: name.map(str::to_owned),
            arguments: visible,
        });
        Ok(())
    }

    fn usage(&mut self, usage: &Map<String, Value>, events: &mut Vec<ModelEvent>) -> Result<()> {
        let input = optional_counter(usage, "prompt_tokens")?;
        let output = optional_counter(usage, "completion_tokens")?;
        let _total = optional_counter(usage, "total_tokens")?;
        let cache_read = optional_counter(usage, "cache_read_input_tokens")?;
        let cache_write = optional_counter(usage, "cache_creation_input_tokens")?;
        let cached = optional_object(usage, "prompt_tokens_details")?
            .map(|details| optional_counter(details, "cached_tokens"))
            .transpose()?
            .flatten();
        if let (Some(direct), Some(nested)) = (cache_read, cached)
            && direct != nested
        {
            return Err(protocol("conflicting cache-read usage counters"));
        }
        let counters = &mut self.partial.usage;
        if let Some(input) = input {
            counters.input = input;
        }
        if let Some(output) = output {
            counters.output = output;
        }
        if let Some(cache_read) = cache_read.or(cached) {
            self.peak_cache_read = Some(cache_read.max(self.peak_cache_read.unwrap_or(0)));
            counters.cache_read = cache_read;
        }
        if let Some(cache_write) = cache_write {
            counters.cache_write = cache_write;
        }
        events.push(ModelEvent::Usage(counters.clone()));
        Ok(())
    }

    pub(crate) fn finish(&self) -> Result<AssistantResponse> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let reason = match &self.partial.finish_reason {
            Some(FinishReason::Stop) if self.partial.tool_calls.is_empty() => FinishReason::Stop,
            Some(FinishReason::ToolCalls) if !self.partial.tool_calls.is_empty() => {
                FinishReason::ToolCalls
            }
            Some(FinishReason::Stop | FinishReason::ToolCalls) => {
                return Err(protocol(
                    "finish reason does not match assembled tool calls",
                ));
            }
            Some(FinishReason::Length) => {
                return Err(ModelError::new(
                    ErrorKind::Truncated,
                    "model output reached its length limit",
                ));
            }
            // These are retried, as OpenRouter and similar gateways send them
            // when an upstream fails mid-stream.
            Some(FinishReason::Other(reason)) if reason == "error" || reason == "network_error" => {
                return Err(ModelError::transient(
                    ErrorKind::UncertainResponse,
                    format!("Provider finish_reason: {reason}"),
                    TransientCause::ProviderFinishError,
                ));
            }
            Some(FinishReason::ContentFilter | FinishReason::Other(_)) | None => {
                return Err(ModelError::new(
                    ErrorKind::UncertainResponse,
                    "model output has no validated completion reason",
                ));
            }
        };
        let mut ids = HashSet::new();
        let mut calls = Vec::new();
        for call in &self.partial.tool_calls {
            if !valid_tool_call_id(&call.id) || !valid_tool_name(&call.name) {
                return Err(protocol("completed tool call has an invalid ID or name"));
            }
            if !ids.insert(call.id.as_str()) {
                return Err(protocol("completed tool-call IDs are duplicated"));
            }
            let arguments = self.withheld.parse(call, false)?;
            if !arguments.is_object() {
                return Err(protocol("completed tool arguments must be a JSON object"));
            }
            calls.push(ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments,
            });
        }
        // The bridge already handles the usual text-then-calls layout.
        // Supply ordered parts only when the compact form would lose order.
        let mut parts = Vec::new();
        let text = &self.partial.text;
        if self.call_offsets.first().is_some_and(|&i| i < text.len()) {
            if !self.partial.thinking.is_empty() {
                parts.push(AssistantPart::thinking(&self.partial.thinking));
            }
            let mut start = 0;
            for (&offset, call) in self.call_offsets.iter().zip(&calls) {
                if start < offset {
                    parts.push(AssistantPart::text(&text[start..offset]));
                }
                parts.push(AssistantPart::tool_call(call.clone()));
                start = offset;
            }
            if start < text.len() {
                parts.push(AssistantPart::text(&text[start..]));
            }
        }
        Ok(AssistantResponse {
            text: self.partial.text.clone(),
            thinking: self.partial.thinking.clone(),
            tool_calls: calls,
            usage: self.partial.usage.clone(),
            finish_reason: reason,
            parts,
            refusal: None,
        })
    }
}

fn object(value: &Value) -> Result<&Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| protocol("streaming field is not an object"))
}

fn optional_object<'a>(
    object: &'a Map<String, Value>,
    field: &str,
) -> Result<Option<&'a Map<String, Value>>> {
    match object.get(field) {
        Some(Value::Object(value)) => Ok(Some(value)),
        None | Some(Value::Null) => Ok(None),
        _ => Err(protocol("streaming field is not an object")),
    }
}

fn optional_string<'a>(object: &'a Map<String, Value>, field: &str) -> Result<Option<&'a str>> {
    match object.get(field) {
        Some(Value::String(value)) => Ok(Some(value)),
        None | Some(Value::Null) => Ok(None),
        _ => Err(protocol("streaming field is not a string")),
    }
}

fn optional_counter(object: &Map<String, Value>, field: &str) -> Result<Option<u64>> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| protocol("usage counter is not an unsigned integer")),
    }
}

fn append_bounded(
    target: &mut String,
    fragment: &str,
    field_limit: usize,
    retained: &mut usize,
    aggregate_limit: usize,
) -> Result<()> {
    let length = target.len().checked_add(fragment.len()).ok_or_else(limit)?;
    let aggregate = retained.checked_add(fragment.len()).ok_or_else(limit)?;
    if length > field_limit || aggregate > aggregate_limit {
        return Err(limit());
    }
    target.push_str(fragment);
    *retained = aggregate;
    Ok(())
}

fn protocol(message: &'static str) -> ModelError {
    ModelError::new(ErrorKind::Protocol, message)
}

fn limit() -> ModelError {
    ModelError::new(
        ErrorKind::LimitExceeded,
        "assembled output exceeds its limit",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::TokenUsage;
    use serde_json::json;

    fn delta(value: Value) -> Value {
        json!({"choices": [{"index": 0, "delta": value, "finish_reason": null}]})
    }

    fn finish(reason: &str) -> Value {
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
    }

    fn call(index: u32, id: &str, name: &str, arguments: &str) -> Value {
        json!({"index": index, "id": id, "type": "function",
            "function": {"name": name, "arguments": arguments}})
    }

    #[test]
    fn secret_arguments_stay_out_of_partial_output_even_before_the_full_name() {
        use crate::secret_use::{EXAMPLE, WAIT_EXAMPLE};
        let duplicate = EXAMPLE.replace(r#""owner":"#, r#""owner":"discarded","owner":"#);
        let repeated_stage =
            WAIT_EXAMPLE.replace(r#""stage":"#, r#""\u0073tage":"selection","stage":"#);
        let malformed = WAIT_EXAMPLE.replace("offer", "synthetic");
        for (prefix, suffix, input, valid) in [
            ("secret_", "request", duplicate.as_str(), false),
            ("secret_", "request", EXAMPLE, true),
            ("secret_wa", "it", repeated_stage.as_str(), false),
            ("secret_wa", "it", malformed.as_str(), false),
            ("secret_wa", "it", WAIT_EXAMPLE, true),
        ] {
            let mut stream = Assembler::new(StreamLimits::default());
            for (name, fragment) in [
                ("", &input[..12]),
                (prefix, &input[12..70]),
                (suffix, &input[70..]),
            ] {
                let events = stream
                    .push(delta(json!({"tool_calls":[call(0, "", name, fragment)]})))
                    .unwrap();
                assert!(
                    matches!(&events[0], ModelEvent::ToolCallFragment { arguments, .. } if arguments.is_empty())
                );
                assert!(stream.partial().tool_calls[0].arguments.is_empty());
            }
            stream
                .push(delta(json!({"tool_calls":[call(0, "id", "", "")]})))
                .unwrap();
            stream.push(finish("tool_calls")).unwrap();
            if valid {
                assert_eq!(
                    stream.finish().unwrap().tool_calls[0].arguments,
                    serde_json::from_str::<Value>(input).unwrap()
                );
            } else {
                assert_eq!(stream.finish().unwrap_err(), crate::secret_use::invalid());
            }
            assert!(stream.partial().tool_calls[0].arguments.is_empty());
        }
    }

    #[test]
    fn ordinary_tools_keep_their_arguments_after_a_shared_prefix() {
        let mut stream = Assembler::new(StreamLimits::default());
        stream
            .push(delta(
                json!({"tool_calls":[call(0, "id", "se", "{\"x\":0,")]}),
            ))
            .unwrap();
        let events = stream
            .push(delta(
                json!({"tool_calls":[call(0, "", "arch", "\"x\":1}")]}),
            ))
            .unwrap();
        assert!(
            matches!(&events[0], ModelEvent::ToolCallFragment { arguments, .. } if arguments == r#"{"x":0,"x":1}"#)
        );
        stream.push(finish("tool_calls")).unwrap();
        assert_eq!(
            stream.finish().unwrap().tool_calls[0].arguments,
            json!({"x":1})
        );
    }

    #[test]
    fn reasoning_text_and_fragmented_tools_assemble_only_after_validation() {
        let mut assembler = Assembler::new(StreamLimits::default());
        assert_eq!(
            assembler
                .push(delta(
                    json!({"role": "assistant", "reasoning_content": "think λ"})
                ))
                .unwrap(),
            [ModelEvent::Thinking("think λ".into())]
        );
        assembler
            .push(delta(json!({"reasoning": " then", "content": "answer"})))
            .unwrap();
        assembler
            .push(delta(
                json!({"tool_calls": [call(0, "call_", "read_", "{\"path\":")]}),
            ))
            .unwrap();
        assert!(assembler.finish().is_err());
        assert_eq!(assembler.partial().tool_calls[0].arguments, "{\"path\":");
        let events = assembler
            .push(delta(
                json!({"tool_calls": [call(0, "1", "file", "\"λ\"}")]}),
            ))
            .unwrap();
        assert_eq!(
            events,
            [ModelEvent::ToolCallFragment {
                index: 0,
                id: Some("1".into()),
                name: Some("file".into()),
                arguments: "\"λ\"}".into()
            }]
        );
        assembler.push(finish("tool_calls")).unwrap();
        let response = assembler.finish().unwrap();
        assert_eq!(response.text, "answer");
        assert_eq!(response.thinking, "think λ then");
        assert_eq!(
            response.tool_calls,
            [ToolCall {
                id: "call_1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "λ"})
            }]
        );
    }

    #[test]
    fn only_provider_error_finish_reasons_are_transient() {
        for reason in ["error", "network_error"] {
            let mut assembler = Assembler::new(StreamLimits::default());
            assembler
                .push(delta(json!({"content": "partial"})))
                .unwrap();
            assembler.push(finish(reason)).unwrap();
            let error = assembler.finish().unwrap_err();
            assert_eq!(error.kind, ErrorKind::UncertainResponse);
            assert_eq!(error.transient, Some(TransientCause::ProviderFinishError));
            assert_eq!(error.message, format!("Provider finish_reason: {reason}"));
            assert_eq!(assembler.partial().text, "partial");
        }
        for reason in ["content_filter", "end_turn", "errors"] {
            let mut assembler = Assembler::new(StreamLimits::default());
            assembler.push(finish(reason)).unwrap();
            let error = assembler.finish().unwrap_err();
            assert_eq!(error.kind, ErrorKind::UncertainResponse, "{reason}");
            assert_eq!(error.transient, None, "{reason}");
        }
        let mut assembler = Assembler::new(StreamLimits::default());
        assembler.push(finish("length")).unwrap();
        let error = assembler.finish().unwrap_err();
        assert_eq!((error.kind, error.transient), (ErrorKind::Truncated, None));
        let unfinished = Assembler::new(StreamLimits::default())
            .finish()
            .unwrap_err();
        assert_eq!(unfinished.transient, None);
    }

    #[test]
    fn usage_only_chunks_merge_counters_and_accept_null_fields() {
        let mut assembler = Assembler::new(StreamLimits::default());
        assert!(
            assembler
                .push(delta(json!({"role": null, "content": null,
            "reasoning": null, "reasoning_content": null, "tool_calls": null})))
                .unwrap()
                .is_empty()
        );
        assembler
            .push(json!({"choices": [], "usage": {"prompt_tokens": 10,
            "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 4}}}))
            .unwrap();
        assembler.push(finish("stop")).unwrap();
        let expected = TokenUsage {
            input: 10,
            output: 3,
            cache_read: 4,
            cache_write: 2,
            generation: None,
        };
        assert_eq!(
            assembler
                .push(json!({"choices": null, "usage": {
            "prompt_tokens": null, "completion_tokens": 3, "cache_read_input_tokens": 4,
            "cache_creation_input_tokens": 2, "prompt_tokens_details": null}}))
                .unwrap(),
            [ModelEvent::Usage(expected.clone())]
        );
        assembler
            .push(json!({"usage": {"completion_tokens": 3}}))
            .unwrap();
        assert_eq!(assembler.finish().unwrap().usage, expected);
    }

    #[test]
    fn cache_evidence_requires_a_counter_and_keeps_prior_hits() {
        let mut assembler = Assembler::new(StreamLimits::default());
        for (usage, expected) in [
            (json!({"prompt_tokens": 100}), None),
            (
                json!({"prompt_tokens_details": {"cached_tokens": null}}),
                None,
            ),
            (
                json!({"prompt_tokens_details": {"cached_tokens": 0}}),
                Some(0),
            ),
            (json!({"cache_read_input_tokens": 12}), Some(12)),
            (json!({"cache_read_input_tokens": 0}), Some(12)),
        ] {
            assembler.push(json!({"usage": usage})).unwrap();
            assert_eq!(assembler.peak_cache_read, expected);
        }
        assert_eq!(assembler.partial().usage.cache_read, 0);
    }

    #[test]
    fn malformed_usage_never_overwrites_valid_counters() {
        for bad in [
            json!(-1),
            json!(1.5),
            json!("1"),
            json!(18446744073709551616.0),
        ] {
            for field in [
                "prompt_tokens",
                "completion_tokens",
                "total_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ] {
                let mut assembler = Assembler::new(StreamLimits::default());
                assembler
                    .push(json!({"usage": {"prompt_tokens": 7}}))
                    .unwrap();
                let mut usage = Map::new();
                usage.insert(field.into(), bad.clone());
                assert_eq!(
                    assembler.push(json!({"usage": usage})).unwrap_err().kind,
                    ErrorKind::Protocol
                );
                assert_eq!(assembler.partial().usage.input, 7);
            }
        }
        let mut assembler = Assembler::new(StreamLimits::default());
        assert_eq!(
            assembler
                .push(json!({"usage": {"prompt_tokens_details": {
            "cached_tokens": -1}}}))
                .unwrap_err()
                .kind,
            ErrorKind::Protocol
        );
    }

    #[test]
    fn finish_reason_classification_preserves_partial_text() {
        for (reason, kind) in [
            ("length", ErrorKind::Truncated),
            ("content_filter", ErrorKind::UncertainResponse),
            ("future_reason", ErrorKind::UncertainResponse),
        ] {
            let mut assembler = Assembler::new(StreamLimits::default());
            assembler
                .push(delta(json!({"content": "visible"})))
                .unwrap();
            assembler.push(finish(reason)).unwrap();
            assert_eq!(assembler.finish().unwrap_err().kind, kind);
            assert_eq!(assembler.partial().text, "visible");
        }
        let mut assembler = Assembler::new(StreamLimits::default());
        assembler
            .push(delta(json!({"content": "unfinished"})))
            .unwrap();
        assert_eq!(
            assembler.finish().unwrap_err().kind,
            ErrorKind::UncertainResponse
        );
    }

    #[test]
    fn tool_arguments_must_be_complete_json_objects() {
        for arguments in ["", "{", "{} trailing", "[]", "null", "1", "\"text\""] {
            let mut assembler = Assembler::new(StreamLimits::default());
            assembler
                .push(delta(
                    json!({"tool_calls": [call(0, "id", "name", arguments)]}),
                ))
                .unwrap();
            assembler.push(finish("tool_calls")).unwrap();
            assert_eq!(assembler.finish().unwrap_err().kind, ErrorKind::Protocol);
            assert_eq!(assembler.partial().tool_calls[0].arguments, arguments);
        }
    }

    #[test]
    fn rejects_missing_duplicate_and_sparse_tool_identifiers() {
        let long_name = "a".repeat(65);
        for (id, name) in [
            ("", "tool"),
            ("id", ""),
            (" ", "tool"),
            ("call\n1", "tool"),
            ("call\0id", "tool"),
            ("id", "tool name"),
            ("id", "工具"),
            ("id", long_name.as_str()),
        ] {
            let mut assembler = Assembler::new(StreamLimits::default());
            assembler
                .push(delta(json!({"tool_calls": [call(0, id, name, "{}")]})))
                .unwrap();
            assembler.push(finish("tool_calls")).unwrap();
            assert_eq!(assembler.finish().unwrap_err().kind, ErrorKind::Protocol);
        }
        let mut assembler = Assembler::new(StreamLimits::default());
        assembler
            .push(delta(
                json!({"tool_calls": [call(0, "id", "one", "{}"), call(1, "id", "two", "{}")]}),
            ))
            .unwrap();
        assembler.push(finish("tool_calls")).unwrap();
        assert_eq!(assembler.finish().unwrap_err().kind, ErrorKind::Protocol);
        let mut assembler = Assembler::new(StreamLimits::default());
        assert_eq!(
            assembler
                .push(delta(json!({"tool_calls": [call(1, "id", "tool", "{}")]})))
                .unwrap_err()
                .kind,
            ErrorKind::Protocol
        );
        assert!(assembler.partial().tool_calls.is_empty());
    }

    #[test]
    fn finish_reason_must_match_tool_presence() {
        let mut assembler = Assembler::new(StreamLimits::default());
        assembler.push(finish("tool_calls")).unwrap();
        assert_eq!(assembler.finish().unwrap_err().kind, ErrorKind::Protocol);
        let mut assembler = Assembler::new(StreamLimits::default());
        assembler
            .push(delta(json!({"tool_calls": [call(0, "id", "tool", "{}")]})))
            .unwrap();
        assembler.push(finish("stop")).unwrap();
        assert_eq!(assembler.finish().unwrap_err().kind, ErrorKind::Protocol);
    }

    #[test]
    fn errors_after_finish_poison_executable_output() {
        for invalid in [
            finish("stop"),
            delta(json!({"content": "late"})),
            delta(json!({"reasoning": "late"})),
            delta(json!({"tool_calls": [call(0, "id", "tool", "{}")]})),
        ] {
            let mut assembler = Assembler::new(StreamLimits::default());
            assembler.push(delta(json!({"content": "kept"}))).unwrap();
            assembler.push(finish("stop")).unwrap();
            let error = assembler.push(invalid).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Protocol);
            assert_eq!(assembler.finish().unwrap_err(), error);
            assert_eq!(assembler.partial().text, "kept");
            assert!(assembler.push(json!({"choices": []})).is_err());
        }
    }

    #[test]
    fn malformed_chunk_fields_and_multiple_choices_are_rejected() {
        for invalid in [
            json!([]),
            json!({}),
            json!({"choices": {}}),
            json!({"choices": [{"index": 1, "delta": {}}]}),
            json!({"choices": [{"index": 0}, {"index": 0}]}),
            delta(json!({"content": []})),
            delta(json!({"role": "user"})),
            delta(json!({"tool_calls": {}})),
            delta(json!({"reasoning": 7})),
            delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": {}}}]})),
            delta(json!({"tool_calls": [{"index": -1}]})),
        ] {
            let mut assembler = Assembler::new(StreamLimits::default());
            assert_eq!(
                assembler.push(invalid).unwrap_err().kind,
                ErrorKind::Protocol
            );
        }
    }

    #[test]
    fn text_thinking_and_arguments_are_bounded_before_growth() {
        for field in ["content", "reasoning"] {
            let mut assembler = Assembler::new(StreamLimits {
                output_text_bytes: 2,
                thinking_bytes: 2,
                ..StreamLimits::default()
            });
            let mut data = Map::new();
            data.insert(field.into(), json!("λ"));
            assembler.push(delta(Value::Object(data.clone()))).unwrap();
            data.insert(field.into(), json!("x"));
            assert_eq!(
                assembler.push(delta(Value::Object(data))).unwrap_err().kind,
                ErrorKind::LimitExceeded
            );
            assert_eq!(
                assembler.partial().text.len() + assembler.partial().thinking.len(),
                2
            );
        }
        let mut assembler = Assembler::new(StreamLimits {
            tool_argument_bytes: 2,
            ..StreamLimits::default()
        });
        assembler
            .push(delta(json!({"tool_calls": [call(0, "id", "tool", "{}")]})))
            .unwrap();
        assert_eq!(
            assembler
                .push(delta(json!({"tool_calls": [call(0, "", "", " ")]})))
                .unwrap_err()
                .kind,
            ErrorKind::LimitExceeded
        );
        assert_eq!(assembler.partial().tool_calls[0].arguments, "{}");
    }

    #[test]
    fn tool_count_metadata_and_aggregate_arguments_are_bounded() {
        let mut assembler = Assembler::new(StreamLimits {
            tool_calls: 1,
            ..StreamLimits::default()
        });
        assembler
            .push(delta(json!({"tool_calls": [call(0, "a", "t", "{}")]})))
            .unwrap();
        assert_eq!(
            assembler
                .push(delta(json!({"tool_calls": [call(1, "b", "t", "{}")]})))
                .unwrap_err()
                .kind,
            ErrorKind::LimitExceeded
        );
        assert_eq!(assembler.partial().tool_calls.len(), 1);
        for (id, name) in [("i".repeat(257), "n".into()), ("i".into(), "n".repeat(257))] {
            let mut assembler = Assembler::new(StreamLimits::default());
            assert_eq!(
                assembler
                    .push(delta(json!({"tool_calls": [call(0, &id, &name, "{}")]})))
                    .unwrap_err()
                    .kind,
                ErrorKind::LimitExceeded
            );
        }
        let mut assembler = Assembler::new(StreamLimits {
            aggregate_bytes: 7,
            ..StreamLimits::default()
        });
        assembler
            .push(delta(json!({"tool_calls": [call(0, "a", "t", "{}")]})))
            .unwrap();
        assert_eq!(
            assembler
                .push(delta(json!({"tool_calls": [call(1, "b", "t", "{}")]})))
                .unwrap_err()
                .kind,
            ErrorKind::LimitExceeded
        );
        assert_eq!(assembler.partial().tool_calls[1].arguments, "");
        assert!(assembler.retained_bytes <= 7);
    }
}
