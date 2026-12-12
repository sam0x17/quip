//! The pre-flight echo audit (CP §12.1): before every `turn/start`, what
//! Codex echoed of a thread must be exactly what Quip sent, apart from the
//! normalizations Codex is known to apply (CP §6.2).
//!
//! With raw events on, Codex echoes the thread's initial context and every
//! injected item as `rawResponseItem/completed` with a turn id starting
//! `auto-compact-`, after the inject answer and before any request. On a
//! fresh thread the echoes start with the scaffold:
//!
//! 1. when Codex records the thread's tools and base instructions in its
//!    history ([`tools_in_history`]: a model on the Responses Lite shape,
//!    the catalog's `use_responses_lite`, in practice), an
//!    `additional_tools` item, when there are tools, holding one namespace,
//!    `quip`, with Quip's tools sorted by name, and a developer message
//!    equal to Quip's system prompt. For any other model Codex echoes
//!    neither: it puts the system prompt before the history in each request
//!    and the tools in the request's `tools` field, which calibration
//!    checks instead (CP §12.2);
//! 2. at most one user message starting `# AGENTS.md instructions`, the
//!    global `AGENTS.md`, which `thread/start`'s answer listed.
//!
//! The injected items follow, each equal to what Quip sent apart from ids,
//! Codex's history metadata on every item ([`HISTORY_METADATA`]), the
//! `null` `content` and `encrypted_content` Codex gives reasoning, a
//! dropped image `detail`, and the images Codex re-encodes itself, which
//! must come out in the format and at the size Codex's rules give at the
//! model's detail ([`ImageFacts::as_codex_sends`]). The image `detail` Quip
//! sends is the one Codex records ([`ImageDetail`]), so any other is a
//! change. Anything else, such as another
//! developer or user message, another tool namespace, Codex's own
//! `functions` namespace, a changed or missing item, or an image replaced by
//! text, fails the step before `turn/start` with `codex.pipe_purity`, naming
//! the item by kind, never by content.

use super::encode::{ImageDetail, ImageFacts};
use serde_json::Value;

/// How the global `AGENTS.md` echo starts.
pub const AGENTS_PREFIX: &str = "# AGENTS.md instructions";

/// Codex 0.175's built-in providers whose threads record their tools and
/// base instructions in history whatever the model
/// (`StepContext::incremental_tools_feature`).
const TOOLS_IN_HISTORY_PROVIDERS: [&str; 3] = ["amazon-bedrock", "amazon-bedrock-runtime", "gcp"];

/// Whether Codex 0.175 records a thread's tools and base instructions in
/// its history, its incremental-tools layout: for a model whose catalog
/// entry sets `use_responses_lite` (`lite`), and on the Bedrock and GCP
/// built-in providers, with the features at their defaults. Codex then
/// echoes them on a fresh thread, as an `additional_tools` item and a
/// developer message; otherwise it sends the base instructions as a
/// developer message before the history in every request and the tools in
/// the request's `tools` field, and echoes neither.
pub fn tools_in_history(lite: bool, provider_id: &str) -> bool {
    lite || TOOLS_IN_HISTORY_PROVIDERS.contains(&provider_id)
}

/// What a fresh thread's echoes start with.
#[derive(Clone, Debug)]
pub struct Scaffold<'a> {
    /// Quip's system prompt, the thread's base instructions.
    pub base_instructions: &'a str,
    /// Quip's tool names as the thread declared them, sorted by name.
    pub tools: Vec<String>,
    /// Whether Codex records the tools and the system prompt in the
    /// thread's history ([`tools_in_history`]), and so echoes them.
    pub in_history: bool,
    /// Whether the thread loaded the global `AGENTS.md`.
    pub agents: bool,
}

impl Scaffold<'_> {
    /// How many echoes the scaffold makes.
    pub fn len(&self) -> usize {
        let recorded = if self.in_history {
            usize::from(!self.tools.is_empty()) + 1
        } else {
            0
        };
        recorded + usize::from(self.agents)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Checks the echoes of one inject: a fresh thread's scaffold, when
/// `scaffold` is given, then `injected`, whose images Codex prepared at
/// `detail`. `Err` names the first difference by kind.
pub fn audit(
    echoes: &[Value],
    scaffold: Option<&Scaffold<'_>>,
    injected: &[Value],
    detail: ImageDetail,
) -> Result<(), &'static str> {
    let mut rest = echoes;
    if let Some(scaffold) = scaffold {
        rest = check_scaffold(rest, scaffold)?;
    }
    for sent in injected {
        let Some((echo, tail)) = rest.split_first() else {
            return Err("a history item Codex didn't record");
        };
        if let Err(what) = check_item(sent, echo, detail) {
            // An item Codex added before a faithful copy is an extra one.
            return Err(match tail.first() {
                Some(next) if check_item(sent, next, detail).is_ok() => extra_kind(echo),
                _ => what,
            });
        }
        rest = tail;
    }
    match rest.first() {
        None => Ok(()),
        Some(extra) => Err(extra_kind(extra)),
    }
}

fn check_scaffold<'e>(
    echoes: &'e [Value],
    scaffold: &Scaffold<'_>,
) -> Result<&'e [Value], &'static str> {
    let mut rest = echoes;
    let mut next = || -> Result<&'e Value, &'static str> {
        let (first, tail) = rest
            .split_first()
            .ok_or("a thread without Quip's system prompt")?;
        rest = tail;
        Ok(first)
    };
    if scaffold.in_history {
        if !scaffold.tools.is_empty() {
            let item = next()?;
            if kind(item) != Some("additional_tools") {
                return Err("a thread without Quip's tools");
            }
            check_tools(item, &scaffold.tools)?;
        }
        let developer = next()?;
        if kind(developer) == Some("additional_tools") {
            return Err(tools_kind(developer));
        }
        if !(kind(developer) == Some("message")
            && role(developer) == Some("developer")
            && texts(developer) == [scaffold.base_instructions])
        {
            return Err(if role(developer) == Some("developer") {
                "a developer message other than Quip's system prompt"
            } else {
                "a thread without Quip's system prompt"
            });
        }
    }
    if scaffold.agents
        && let Some(first) = rest.first()
        && kind(first) == Some("message")
        && role(first) == Some("user")
        && texts(first)
            .first()
            .is_some_and(|text| text.starts_with(AGENTS_PREFIX))
    {
        rest = &rest[1..];
    }
    Ok(rest)
}

/// The `additional_tools` item must hold exactly the `quip` namespace with
/// Quip's tools, sorted by name.
fn check_tools(item: &Value, expected: &[String]) -> Result<(), &'static str> {
    let namespaces = item
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if namespaces
        .iter()
        .any(|namespace| name(namespace) == Some("functions"))
    {
        return Err("Codex's own tools (the functions namespace)");
    }
    let [namespace] = namespaces else {
        return Err("a tool namespace other than Quip's");
    };
    if kind(namespace) != Some("namespace")
        || name(namespace) != Some(quip_codex_pipe::tools::NAMESPACE)
    {
        return Err("a tool namespace other than Quip's");
    }
    let names: Vec<&str> = namespace
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| tools.iter().filter_map(name).collect())
        .unwrap_or_default();
    if names != expected {
        return Err("tools other than Quip's");
    }
    Ok(())
}

/// The field Codex 0.175 stamps on every item it records, apart from
/// `additional_tools`: its own history metadata (the turn id, a creation
/// time, each content part's kind and provenance), set where missing when
/// the item enters the thread's history
/// (`Session::stamp_response_item_for_history`). It holds nothing Quip
/// sent, Codex clears it from requests to a provider other than OpenAI, and
/// the audit leaves it out on both sides.
pub const HISTORY_METADATA: &str = "internal_chat_message_metadata_passthrough";

/// `item` without the fields every comparison leaves out: its `id`, which
/// Codex adds where there is none, and Codex's [`HISTORY_METADATA`].
///
/// `status` is kept: Codex records an injected item's `status` exactly as
/// sent and adds none (only its own output items carry one), so a status it
/// dropped or added is a change.
pub fn without_ids(item: &Value) -> Value {
    let mut item = item.clone();
    if let Some(object) = item.as_object_mut() {
        object.remove("id");
        object.remove(HISTORY_METADATA);
    }
    item
}

/// One injected item against its echo, its images prepared at `detail`.
pub fn check_item(sent: &Value, echo: &Value, detail: ImageDetail) -> Result<(), &'static str> {
    if kind(sent) != kind(echo) || role(sent) != role(echo) {
        // Not a copy of the item at all: something Codex added before it.
        return Err(extra_kind(echo));
    }
    let mut sent = without_ids(sent);
    let mut echo = without_ids(echo);
    if kind(&echo) == Some("reasoning")
        && let (Some(sent), Some(echo)) = (sent.as_object(), echo.as_object_mut())
    {
        for key in ["content", "encrypted_content"] {
            if !sent.contains_key(key) && echo.get(key) == Some(&Value::Null) {
                echo.remove(key);
            }
        }
    }
    let field = match kind(&sent) {
        Some("message") => Some("content"),
        Some("function_call_output") => Some("output"),
        _ => None,
    };
    if let Some(field) = field
        && let (Some(Value::Array(sent_parts)), Some(Value::Array(echo_parts))) =
            (sent.get_mut(field), echo.get_mut(field))
        && sent_parts.len() == echo_parts.len()
    {
        for (sent_part, echo_part) in sent_parts.iter_mut().zip(echo_parts.iter_mut()) {
            check_part(sent_part, echo_part, detail)?;
        }
    }
    if sent == echo {
        Ok(())
    } else {
        Err(changed_kind(&sent))
    }
}

/// An image part against its echo, made equal when Codex's only changes
/// are the ones it is known to make at `detail`.
fn check_part(sent: &mut Value, echo: &mut Value, detail: ImageDetail) -> Result<(), &'static str> {
    if kind(sent) != Some("input_image") {
        return Ok(());
    }
    if kind(echo) != Some("input_image") {
        return Err("an image Codex replaced with text");
    }
    if echo.get("detail").is_none()
        && let Some(object) = sent.as_object_mut()
    {
        object.remove("detail");
    }
    let url = |part: &Value| {
        part.get("image_url")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let (Some(sent_url), Some(echo_url)) = (url(sent), url(echo)) else {
        return Ok(());
    };
    if sent_url == echo_url {
        return Ok(());
    }
    let facts = ImageFacts::of(&sent_url).ok_or("an image Codex changed")?;
    if !facts.reencoded_by_codex(detail)
        || ImageFacts::of(&echo_url) != Some(facts.as_codex_sends(detail))
    {
        return Err("an image Codex changed");
    }
    // Re-encoded as Codex's rules say: the same picture, in Codex's bytes.
    echo["image_url"] = Value::String(sent_url);
    Ok(())
}

/// An echo nothing Quip sent accounts for, by kind.
fn extra_kind(item: &Value) -> &'static str {
    match (kind(item), role(item)) {
        (Some("additional_tools"), _) => tools_kind(item),
        (Some("message"), Some("developer" | "system")) => "an extra developer message",
        (Some("message"), Some("user")) => "an extra user message",
        (Some("message"), _) => "an extra message",
        (Some("function_call"), _) => "an extra tool call",
        (Some("function_call_output"), _) => "an extra tool result",
        (Some("reasoning"), _) => "an extra reasoning item",
        _ => "an extra item of another kind",
    }
}

fn tools_kind(item: &Value) -> &'static str {
    let functions = item
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|namespaces| {
            namespaces
                .iter()
                .any(|namespace| name(namespace) == Some("functions"))
        });
    if functions {
        "Codex's own tools (the functions namespace)"
    } else {
        "a tool namespace other than Quip's"
    }
}

/// A sent item Codex recorded differently, by kind.
fn changed_kind(item: &Value) -> &'static str {
    match (kind(item), role(item)) {
        (Some("message"), Some("user")) => "a user message Codex changed",
        (Some("message"), Some("assistant")) => "an assistant message Codex changed",
        (Some("message"), _) => "a system note Codex changed",
        (Some("function_call"), _) => "a tool call Codex changed",
        (Some("function_call_output"), _) => "a tool result Codex changed",
        (Some("reasoning"), _) => "a reasoning item Codex changed",
        _ => "a history item Codex changed",
    }
}

fn kind(item: &Value) -> Option<&str> {
    item.get("type").and_then(Value::as_str)
}

fn role(item: &Value) -> Option<&str> {
    item.get("role").and_then(Value::as_str)
}

fn name(item: &Value) -> Option<&str> {
    item.get("name").and_then(Value::as_str)
}

fn texts(item: &Value) -> Vec<&str> {
    item.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::json;

    fn tools_item(namespaces: Value) -> Value {
        json!({"type": "additional_tools", "id": "at_1", "role": "developer", "tools": namespaces})
    }

    fn quip_tools(names: &[&str]) -> Value {
        json!([{"type": "namespace", "name": "quip", "description": "Quip tools",
                "tools": names.iter().map(|name| json!({"type": "function", "name": name}))
                    .collect::<Vec<_>>()}])
    }

    fn developer(text: &str) -> Value {
        json!({"type": "message", "id": "msg_1", "role": "developer",
               "content": [{"type": "input_text", "text": text}]})
    }

    fn user(text: &str) -> Value {
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
    }

    fn scaffold(in_history: bool) -> Scaffold<'static> {
        Scaffold {
            base_instructions: "You are Quip.",
            tools: vec!["edit".into(), "read".into()],
            in_history,
            agents: true,
        }
    }

    /// A PNG header of this size, which is all the audit reads.
    fn png_url(width: u32, height: u32) -> String {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0]);
        format!("data:image/png;base64,{}", STANDARD.encode(bytes))
    }

    fn with_id(mut item: Value, id: &str) -> Value {
        item["id"] = json!(id);
        item
    }

    #[test]
    fn a_pure_thread_passes() {
        let injected = [user("hi")];
        let echoes = [
            tools_item(quip_tools(&["edit", "read"])),
            developer("You are Quip."),
            user("# AGENTS.md instructions\n\n<INSTRUCTIONS>\nx\n</INSTRUCTIONS>"),
            with_id(user("hi"), "msg_9"),
        ];
        assert_eq!(
            audit(&echoes, Some(&scaffold(true)), &injected, ImageDetail::High),
            Ok(())
        );
        // Without the global AGENTS.md.
        let echoes = [echoes[0].clone(), echoes[1].clone(), echoes[3].clone()];
        assert_eq!(
            audit(&echoes, Some(&scaffold(true)), &injected, ImageDetail::High),
            Ok(())
        );
        // A model that takes its tools in the request: Codex echoes neither
        // them nor the system prompt, which go in each request instead.
        assert!(tools_in_history(true, "openai"));
        assert!(tools_in_history(false, "amazon-bedrock"));
        assert!(!tools_in_history(false, "openai"));
        assert_eq!(scaffold(false).len(), 1);
        assert_eq!(
            audit(
                &echoes[2..],
                Some(&scaffold(false)),
                &injected,
                ImageDetail::High
            ),
            Ok(())
        );
        assert_eq!(
            audit(
                &echoes[1..],
                Some(&scaffold(false)),
                &injected,
                ImageDetail::High
            ),
            Err("an extra developer message")
        );
        // A continued thread: only the new items.
        assert_eq!(
            audit(&echoes[2..], None, &injected, ImageDetail::High),
            Ok(())
        );
    }

    #[test]
    fn anything_else_is_named_by_kind() {
        let injected = [user("hi")];
        let base = || {
            vec![
                tools_item(quip_tools(&["edit", "read"])),
                developer("You are Quip."),
                user("hi"),
            ]
        };
        type Change = fn(&mut Vec<Value>);
        let cases: [(Change, &str); 10] = [
            (
                |e| e.insert(2, developer("Be terse.")),
                "an extra developer message",
            ),
            (
                |e| e.insert(2, user("<environment_context/>")),
                "an extra user message",
            ),
            (
                |e| {
                    e[0] = tools_item(
                        json!([{"type": "namespace", "name": "functions", "tools": []},
                                             quip_tools(&["edit", "read"])[0]]),
                    )
                },
                "Codex's own tools (the functions namespace)",
            ),
            (
                |e| {
                    e[0] = tools_item(json!([quip_tools(&["edit", "read"])[0],
                                             {"type": "namespace", "name": "mcp", "tools": []}]))
                },
                "a tool namespace other than Quip's",
            ),
            (
                |e| e[0] = tools_item(quip_tools(&["read", "edit"])),
                "tools other than Quip's",
            ),
            (
                |e| e[1] = developer("You are Codex."),
                "a developer message other than Quip's system prompt",
            ),
            (|e| e[2] = user("hi there"), "a user message Codex changed"),
            (
                |e| {
                    e.pop();
                },
                "a history item Codex didn't record",
            ),
            (
                |e| {
                    e.push(json!({"type": "function_call_output", "call_id": "c", "output": "aborted"}))
                },
                "an extra tool result",
            ),
            (
                |e| {
                    e.remove(0);
                },
                "a thread without Quip's tools",
            ),
        ];
        for (change, what) in cases {
            let mut echoes = base();
            change(&mut echoes);
            assert_eq!(
                audit(&echoes, Some(&scaffold(true)), &injected, ImageDetail::High),
                Err(what),
                "{what}"
            );
        }
        // A second AGENTS.md is an extra user message.
        let agents = user("# AGENTS.md instructions\n\nx");
        let echoes = [
            base()[0].clone(),
            base()[1].clone(),
            agents.clone(),
            agents,
            user("hi"),
        ];
        assert_eq!(
            audit(&echoes, Some(&scaffold(true)), &injected, ImageDetail::High),
            Err("an extra user message")
        );
    }

    #[test]
    fn codex_known_normalizations_pass() {
        let sent = json!({"type": "reasoning", "summary": [], "encrypted_content": "gAAAA"});
        let echo = json!({"type": "reasoning", "id": "rs_1", "summary": [],
                          "encrypted_content": "gAAAA", "content": null});
        assert_eq!(check_item(&sent, &echo, ImageDetail::High), Ok(()));
        let unsealed = json!({"type": "reasoning", "summary": []});
        let echo =
            json!({"type": "reasoning", "summary": [], "content": null, "encrypted_content": null});
        assert_eq!(check_item(&unsealed, &echo, ImageDetail::High), Ok(()));
        let thought = json!({"type": "reasoning", "summary": [], "content": [{"type": "reasoning_text", "text": "x"}]});
        assert_eq!(
            check_item(&unsealed, &thought, ImageDetail::High),
            Err("a reasoning item Codex changed")
        );

        let url = png_url(2, 2);
        let image = |detail: Option<&str>, url: &str| {
            let mut part = json!({"type": "input_image", "image_url": url});
            if let Some(detail) = detail {
                part["detail"] = json!(detail);
            }
            json!({"type": "message", "role": "user", "content": [part]})
        };
        assert_eq!(
            check_item(
                &image(Some("auto"), &url),
                &image(None, &url),
                ImageDetail::High
            ),
            Ok(())
        );
        assert_eq!(
            check_item(
                &image(Some("auto"), &url),
                &image(Some("high"), &url),
                ImageDetail::High
            ),
            Err("a user message Codex changed")
        );
        let placeholder = json!({"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "image content omitted because it could not be processed"}]});
        assert_eq!(
            check_item(&image(Some("auto"), &url), &placeholder, ImageDetail::High),
            Err("an image Codex replaced with text")
        );
        let other = png_url(2, 3);
        assert_eq!(
            check_item(&image(None, &url), &image(None, &other), ImageDetail::High),
            Err("an image Codex changed")
        );
    }

    /// Codex 0.175's history metadata, with the keys the real daemon's
    /// echoes carry for each kind (the CP spike's captures).
    fn stamped(mut item: Value) -> Value {
        let metadata = match (item["type"].as_str(), item["role"].as_str()) {
            (Some("message"), Some("assistant")) => {
                json!({"turn_id": "auto-compact-0", "content_item_kinds": ["unknown"]})
            }
            (Some("message"), _) => json!({"turn_id": "auto-compact-0",
                "create_time": 1796978327.5, "content_item_kinds": ["unknown"]}),
            (Some("function_call_output"), _) => {
                json!({"turn_id": "auto-compact-0", "create_time": 1796978327.5})
            }
            _ => json!({"turn_id": "auto-compact-0"}),
        };
        item[HISTORY_METADATA] = metadata;
        item
    }

    #[test]
    fn codex_history_metadata_is_left_out_and_status_is_kept() {
        let call = json!({"type": "function_call", "id": "fc_1", "status": "completed",
                          "call_id": "call_1", "name": "read", "namespace": "quip",
                          "arguments": "{}"});
        let injected = [
            user("hi"),
            json!({"type": "reasoning", "summary": [], "encrypted_content": "gAAAA"}),
            call.clone(),
            json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"}),
            json!({"type": "message", "role": "assistant", "phase": "final_answer",
                   "content": [{"type": "output_text", "text": "Done."}]}),
        ];
        let mut developer = stamped(developer("You are Quip."));
        developer[HISTORY_METADATA]["content_item_kinds"] = json!(["model.base_instructions"]);
        developer[HISTORY_METADATA]["content_item_metadata"] =
            json!([{"provenance": {"type": "harness", "hook": false}}]);
        let mut echoes = vec![tools_item(quip_tools(&["edit", "read"])), developer];
        echoes.extend(injected.iter().map(|item| {
            let mut echo = stamped(with_id(item.clone(), "x_1"));
            if item["type"] == "reasoning" {
                echo["content"] = Value::Null;
            }
            echo
        }));
        let detail = ImageDetail::Original;
        assert_eq!(
            audit(&echoes, Some(&scaffold(true)), &injected, detail),
            Ok(())
        );
        // A status Codex dropped, or added, is a change.
        let mut dropped = echoes.clone();
        dropped[4].as_object_mut().unwrap().remove("status");
        assert_eq!(
            audit(&dropped, Some(&scaffold(true)), &injected, detail),
            Err("a tool call Codex changed")
        );
        let mut added = echoes.clone();
        added[2]["status"] = json!("completed");
        assert_eq!(
            audit(&added, Some(&scaffold(true)), &injected, detail),
            Err("a user message Codex changed")
        );
    }

    /// For a model with Codex's unified image budget, Quip sends the
    /// `detail` Codex records; any other detail is a change.
    #[test]
    fn the_image_detail_codex_records_must_be_the_one_sent() {
        let url = png_url(3000, 40);
        let image = |detail: &str| {
            json!({"type": "message", "role": "user", "content": [
                {"type": "input_image", "image_url": url, "detail": detail}]})
        };
        assert_eq!(
            check_item(
                &image("original"),
                &stamped(image("original")),
                ImageDetail::Original
            ),
            Ok(())
        );
        assert_eq!(
            check_item(&image("auto"), &image("original"), ImageDetail::Original),
            Err("a user message Codex changed")
        );
        // Within original detail's limits Codex passes the bytes on; at
        // high detail it would have resized them.
        let resized = json!({"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": png_url(2048, 27), "detail": "original"}]});
        assert_eq!(
            check_item(&image("original"), &resized, ImageDetail::Original),
            Err("an image Codex changed")
        );
        let gif = |width: u16, height: u16| {
            let mut bytes = b"GIF89a".to_vec();
            bytes.extend(width.to_le_bytes());
            bytes.extend(height.to_le_bytes());
            bytes.extend([0, 0, 0]);
            format!("data:image/gif;base64,{}", STANDARD.encode(bytes))
        };
        let item = |url: String| {
            json!({"type": "message", "role": "user", "content": [
                {"type": "input_image", "image_url": url, "detail": "original"}]})
        };
        // A GIF between the two limits comes back as PNG at its own size.
        assert_eq!(
            check_item(
                &item(gif(3000, 40)),
                &item(png_url(3000, 40)),
                ImageDetail::Original
            ),
            Ok(())
        );
        assert_eq!(
            check_item(
                &item(gif(3000, 40)),
                &item(png_url(2048, 27)),
                ImageDetail::Original
            ),
            Err("an image Codex changed")
        );
        assert_eq!(
            check_item(
                &item(gif(3000, 40)),
                &item(png_url(2048, 27)),
                ImageDetail::High
            ),
            Ok(())
        );
    }

    #[test]
    fn a_gif_codex_reencodes_must_come_back_as_png_at_its_size() {
        let gif = |width: u16, height: u16| {
            let mut bytes = b"GIF89a".to_vec();
            bytes.extend(width.to_le_bytes());
            bytes.extend(height.to_le_bytes());
            bytes.extend([0, 0, 0]);
            format!("data:image/gif;base64,{}", STANDARD.encode(bytes))
        };
        let png = png_url;
        let item = |url: String| {
            json!({"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": url}]})
        };
        assert_eq!(
            check_item(&item(gif(10, 20)), &item(png(10, 20)), ImageDetail::High),
            Ok(())
        );
        assert_eq!(
            check_item(&item(gif(10, 20)), &item(png(20, 10)), ImageDetail::High),
            Err("an image Codex changed")
        );
    }
}
